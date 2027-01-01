// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! [`CloudSandboxes`]: one cloud as a sandbox-layer
//! [`cua_sandbox_core::Provider`]. The provider-independent flow of a
//! create, get, delete, stop and start: the relay machine the sandbox joins
//! as, the record before the cloud call, tags, the wait until it is online,
//! and rollback of everything a failed create made. The cloud's own calls
//! are its [`CloudApi`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cua_sandbox_core::byoc::DETAIL_RELAY_MACHINE;
use cua_sandbox_core::provider::{
    ImageMode, PortExposure, ProviderCapabilities, ProviderCreate, ProviderInstance, RunKind,
};
use cua_sandbox_core::{Error, ServiceEndpoint, Status};

use crate::api::{CloudApi, Result};
use crate::audit;
use crate::bootlog;
use crate::bootstrap::{VmBoot, cloud_init};
use crate::model::{self, Connection, ProvisionSpec, Resource, Tier, now};
use crate::relay::RelayAccess;
use crate::state::Store;

/// How long a new cloud machine may take to come online on the relay: a
/// VM's first boot installs Docker and pulls the image.
pub const ONLINE_WAIT: Duration = Duration::from_secs(15 * 60);

/// Instance details (`provider_details`).
pub mod detail {
    /// Where it runs ("AWS · us-west-2").
    pub const PLACE: &str = cua_sandbox_core::byoc::DETAIL_PLACE;
    /// The machine type.
    pub const MACHINE_TYPE: &str = "machine_type";
    /// The estimated cost per hour (US dollars).
    pub const USD_PER_HOUR: &str = "usd_per_hour";
    /// When it expires (RFC 3339), when it does.
    pub const EXPIRES: &str = "expires";
    /// The engine it runs on, when the cloud offers a choice (`vm`).
    pub const RUNTIME: &str = "runtime";
}

/// The image family a reference belongs to (what [`CloudApi::kinds`]
/// prices).
pub fn family_of(reference: &str) -> &'static str {
    let r = reference.to_ascii_lowercase();
    if r.contains("windows") {
        "windows"
    } else if r.contains("omarchy") {
        "omarchy"
    } else if r.contains("macos") {
        "macos"
    } else if r.contains("-slim") {
        "linux-slim"
    } else {
        "linux"
    }
}

/// One cloud as a sandbox provider.
pub struct CloudSandboxes {
    api: Arc<dyn CloudApi>,
    store: Arc<Store>,
    relay: RelayAccess,
}

impl CloudSandboxes {
    /// `api`, recording into `store`, joining its sandboxes to `relay`.
    pub fn new(api: Arc<dyn CloudApi>, store: Arc<Store>, relay: RelayAccess) -> Self {
        CloudSandboxes { api, store, relay }
    }

    /// The cloud's API.
    pub fn api(&self) -> &Arc<dyn CloudApi> {
        &self.api
    }

    fn io(e: std::io::Error) -> Error {
        Error::Io(e)
    }

    fn connection(&self) -> Result<Connection> {
        self.store
            .connection(self.api.name())
            .map_err(Self::io)?
            .ok_or_else(|| {
                Error::ContribNotConfigured(format!(
                    "{} is not connected: run `cua cloud connect {}` first (it checks the \
                     account without creating anything)",
                    self.api.title(),
                    self.api.name()
                ))
            })
    }

    /// What the sandbox's relay machine says about it (no secrets): every
    /// device of the account labels it with it and knows where it can be
    /// deleted permanently.
    fn meta(&self, conn: &Connection, sandbox: &str, owner: &str) -> BTreeMap<String, String> {
        use cua_sandbox_core::byoc::meta;
        let mut m = BTreeMap::from([
            (meta::PROVIDER.to_string(), self.api.name().to_string()),
            (meta::PLACE.to_string(), conn.label(self.api.title())),
            (meta::SANDBOX.to_string(), sandbox.to_string()),
            (meta::OWNER.to_string(), owner.to_string()),
            (meta::DEVICE.to_string(), cua_host::device_name()),
        ]);
        // This home is a host on the relay: other devices ask it to delete.
        if let Some(home) = self.store.home()
            && let Ok(Some(c)) = cua_host::Host::new(&home).config()
            && c.mode == "relay"
            && let Some(id) = c.machine_id.filter(|i| !i.is_empty())
        {
            m.insert(meta::HOST.to_string(), id);
        }
        m.retain(|_, v| !v.is_empty());
        for v in m.values_mut() {
            if v.chars().count() > 256 {
                *v = v.chars().take(256).collect();
            }
        }
        m
    }

    fn record_of(&self, id: &str) -> Result<Option<Resource>> {
        Ok(self
            .store
            .resources()
            .map_err(Self::io)?
            .into_iter()
            .find(|r| {
                r.provider == self.api.name()
                    && matches!(r.resource_type.as_str(), "instance" | "sandbox")
                    && r.id == id
            }))
    }

    fn instance(&self, r: &Resource, status: Status, conn: &Connection) -> ProviderInstance {
        let mut i = ProviderInstance::new(
            r.id.clone(),
            r.sandbox
                .split_once(':')
                .map_or(r.sandbox.clone(), |(_, n)| n.to_string()),
            status,
        );
        if !r.machine.is_empty() {
            i.details
                .insert(DETAIL_RELAY_MACHINE.into(), r.machine.clone());
        }
        i.details
            .insert(detail::PLACE.into(), conn.label(self.api.title()));
        for k in [detail::MACHINE_TYPE, detail::USD_PER_HOUR, detail::RUNTIME] {
            if let Some(v) = r.extra.get(k) {
                i.details.insert(k.into(), v.clone());
            }
        }
        if r.expires > 0 {
            i.details
                .insert(detail::EXPIRES.into(), model::rfc3339(r.expires));
        }
        i
    }

    /// A check the wait runs between polls: fails at once when the machine
    /// is gone or stopped.
    async fn alive(&self, conn: &Connection, r: &Resource) -> Result<()> {
        match self.api.describe(conn, r).await {
            Ok(Some((state, _))) if is_dead(&state) => Err(Error::Cloud(format!(
                "{}: {} {} is {state} before its sandbox came online (its boot log is saved before cleanup)",
                self.api.name(),
                r.resource_type,
                r.id
            ))),
            Ok(None) => Err(Error::Cloud(format!(
                "{}: {} {} is gone before its sandbox came online",
                self.api.name(),
                r.resource_type,
                r.id
            ))),
            // A transient API error is not a verdict on the machine.
            _ => Ok(()),
        }
    }

    /// Deletes what a failed create made (best effort; what could not be
    /// deleted stays recorded, for the sweeper).
    async fn rollback(&self, conn: &Connection, owner: &str, made: &[Resource], machine: &str) {
        for r in made {
            if r.id.is_empty() {
                // An error can hide a machine that was made: unless the
                // cloud says there is none, the record stays, marked for the
                // sweeper.
                let ended = match self.api.list_owned(&conn.at(r), owner).await {
                    Ok(listed) if !listed.iter().any(|x| x.name == r.name) => {
                        self.store.forget_unchanged(r)
                    }
                    _ => self.store.modify(r, |x| x.state = "failed".into()),
                };
                match ended {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(name = %r.name, "failed create: its record changed meanwhile and is left alone")
                    }
                    Err(e) => {
                        tracing::warn!(name = %r.name, "failed create still recorded as pending: {e}")
                    }
                }
                continue;
            }
            match self.api.delete(&conn.at(r), r, owner).await {
                Ok(()) => {
                    let _ = self.store.forget(r);
                    self.store.audit(audit::of_resource(
                        "resource_deleted",
                        r,
                        "rollback",
                        "ok",
                        "the create failed",
                    ));
                }
                Err(e) => {
                    self.store.audit(audit::of_resource(
                        "resource_deleted",
                        r,
                        "rollback",
                        "failed",
                        &e.to_string(),
                    ));
                    // Kept, marked: the sweeper deletes it at once (no grace
                    // period for a create that already failed).
                    tracing::warn!(resource = %r.id, "rollback left it for the sweeper: {e}");
                    let _ = self.store.modify(r, |x| x.state = "failed".into());
                }
            }
        }
        if !machine.is_empty() {
            self.forget_machine(machine).await;
        }
    }

    /// Reads `r`'s boot log (bounded, never failing), keeps the filtered
    /// tail under `<home>/cloud/boot-logs/` and returns what the error
    /// should add (`None`: the cloud had nothing to show).
    async fn keep_boot_log(
        &self,
        conn: &Connection,
        r: &Resource,
        secrets: &[&str],
    ) -> Option<String> {
        let raw = match tokio::time::timeout(bootlog::FETCH_TIMEOUT, self.api.boot_log(conn, r))
            .await
        {
            Ok(Ok(Some(raw))) => raw,
            Ok(Ok(None)) => return None,
            Ok(Err(e)) => {
                tracing::warn!(resource = %r.id, "boot log not read: {e}");
                return None;
            }
            Err(_) => {
                tracing::warn!(resource = %r.id, "boot log not read: the cloud did not answer in time");
                return None;
            }
        };
        let lines = bootlog::filter(&raw, secrets);
        if lines.is_empty() {
            return None;
        }
        let path = self
            .store
            .home()
            .and_then(|h| match bootlog::save(&h, &r.id, &lines) {
                Ok(p) => Some(p),
                Err(e) => {
                    tracing::warn!(resource = %r.id, "boot log not saved: {e}");
                    None
                }
            });
        Some(bootlog::summary(path.as_deref(), &lines))
    }

    /// Removes a relay machine; when the relay cannot be reached it is
    /// recorded for the sweeper instead of leaking.
    async fn forget_machine(&self, machine: &str) {
        if let Err(e) = self.relay.forget(machine).await {
            tracing::warn!(machine, "relay machine left for the sweeper: {e}");
            let _ = self.store.record(Resource {
                provider: self.api.name().into(),
                id: machine.into(),
                resource_type: model::RELAY_MACHINE.into(),
                name: machine.into(),
                machine: machine.into(),
                created: now(),
                state: "orphaned".into(),
                ..Default::default()
            });
        }
    }
}

/// A state a machine does not come back from on its own.
/// `e` with the boot log evidence appended to its message.
fn with_evidence(e: Error, evidence: Option<String>) -> Error {
    let Some(ev) = evidence else { return e };
    match e {
        Error::Timeout(m) => Error::Timeout(format!("{m}\n{ev}")),
        Error::Cloud(m) => Error::Cloud(format!("{m}\n{ev}")),
        other => other,
    }
}

pub(crate) fn is_dead(state: &str) -> bool {
    matches!(
        state,
        "terminated" | "shutting-down" | "stopping" | "stopped" | "gone" | "deleted"
    )
}

fn status_of(state: &str) -> Status {
    match state {
        "running" => Status::Running,
        // A stopped VM is what `suspend` makes (its disk stays; `resume`
        // starts it): the sandbox layer shows it as suspended, not exited.
        "stopped" | "stopping" | "suspended" => Status::Suspended,
        "pending" | "starting" | "provisioning" => Status::Provisioning,
        other => Status::Unknown(other.to_string()),
    }
}

/// The runtime word a create asked for, checked against what the cloud
/// offers (empty: its default).
pub fn runtime_word(
    api: &dyn CloudApi,
    asked: &cua_sandbox_core::placement::Runtime,
) -> Result<String> {
    use cua_sandbox_core::placement::{Axis, PlacementError, Runtime};
    if *asked == Runtime::Auto {
        return Ok(String::new());
    }
    let offered = api.runtimes();
    if offered.contains(asked) {
        return Ok(asked.as_str().to_string());
    }
    let mut valid = vec!["auto".to_string()];
    valid.extend(offered.iter().map(|r| r.as_str().to_string()));
    Err(PlacementError::new(
        Axis::Runtime,
        asked.as_str(),
        format!(
            "--runtime {asked} does not apply to {} (it offers: {})",
            api.name(),
            valid.join(", ")
        ),
        valid,
    )
    .into())
}

/// The boot disk a family needs, in GiB.
pub fn disk_for(family: &str) -> u32 {
    match family {
        "windows" => 100,
        "omarchy" | "linux-vm" => 50,
        _ => 30,
    }
}

#[async_trait]
impl cua_sandbox_core::Provider for CloudSandboxes {
    fn name(&self) -> &'static str {
        self.api.name()
    }

    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities {
            kinds: vec![RunKind::Container],
            // The default engine (`--runtime` picks another where offered).
            runtime: match (self.api.tier(), self.api.runtimes().first()) {
                (_, Some(cua_sandbox_core::placement::Runtime::Gvisor)) => "gvisor",
                (Tier::Vm, _) => "docker-on-vm",
                (Tier::Sandbox, _) => "platform",
            },
            arches: self.api.arches(),
            image_mode: ImageMode::Direct,
            // Every port is reached through the relay (cua-spacesd's own
            // gRPC-Web and WebSocket there).
            ports: PortExposure::Https,
            command: self.api.tier() == Tier::Sandbox,
            env_to_entrypoint: true,
            private_registry: false,
            suspend: self.api.tier() == Tier::Vm,
            max_cpus: None,
            max_memory_mb: None,
            credential_env: &[],
            // No GPU in your cloud (yet): GPU machine types are off.
            gpus: vec![],
        }
    }

    fn check_configured(&self) -> Result<()> {
        self.connection().map(|_| ())
    }

    fn joins_relay(&self) -> bool {
        true
    }

    fn takes_network_rules(&self) -> bool {
        self.api.takes_network_rules()
    }

    /// A VM-per-sandbox cloud: the computer's own firewall (installed by
    /// bootstrap before the sandbox starts, [`crate::hostnet`]) keeps it to
    /// the internet.
    fn keeps_internet_only(&self) -> bool {
        matches!(self.api.tier(), Tier::Vm)
    }

    async fn create(&self, spec: &ProviderCreate) -> Result<ProviderInstance> {
        let conn = self.connection()?;
        let family = family_of(&spec.image.reference);
        let kinds = self.api.kinds(&conn);
        let offer = kinds.iter().find(|k| k.image == family).ok_or_else(|| {
            Error::UnsupportedImage(format!(
                "{} does not run {family} sandboxes (it runs: {})",
                self.api.title(),
                kinds
                    .iter()
                    .filter(|k| k.supported)
                    .map(|k| k.image.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })?;
        if !offer.supported {
            return Err(Error::UnsupportedImage(format!(
                "{family} on {}: {}",
                self.api.title(),
                offer.reason
            )));
        }
        // Say a budget share passed before a new machine adds to it.
        crate::alerts::check_all(&self.store, now());
        crate::limits::check_new_machine(
            &conn,
            self.api.title(),
            Some(spec.cpus).filter(|c| *c > 0),
            Some(spec.memory_mb).filter(|m| *m > 0),
            offer.usd_per_hour,
            self.store
                .spent_for_limits(&conn, now())
                .await
                .map_err(Self::io)?,
        )?;
        let owner = self.store.owner_id().map_err(Self::io)?;
        let created = now();
        let ttl_secs = match spec.ttl {
            Some(t) => t.as_secs(),
            None => u64::from(conn.ttl_hours) * 3600,
        };
        let expires = if ttl_secs == 0 {
            0
        } else {
            created.saturating_add(ttl_secs)
        };
        let runtime = runtime_word(self.api.as_ref(), &spec.runtime)?;
        let suffix = format!("{:016x}", rand::random::<u64>());
        let machine = format!("cloud-{suffix}");
        let resource_name = format!("cua-{}-{}", self.api.name(), &suffix[..12]);
        let sandbox = format!("{}:{}", self.api.name(), spec.name);
        // The network rules the Space asked for: kept by the cloud itself or
        // refused, before anything is made (never created without them).
        let network = if spec.egress.is_empty() && !spec.no_network && !spec.protect {
            None
        } else if self.api.takes_network_rules() {
            crate::modal_net::request(&spec.egress, spec.no_network, spec.protect, &self.relay.url)?
        } else if spec.egress.is_empty() && !spec.no_network && matches!(self.api.tier(), Tier::Vm)
        {
            // Internet only, kept by the computer's own firewall.
            None
        } else {
            return Err(Error::InvalidArgument(format!(
                "{} cannot keep a Space's network rules: it runs the Space on a computer cua \
                 does not control the network of. Use Modal, or run the Space on this machine \
                 or one of yours",
                self.api.title()
            )));
        };
        // 1. The relay machine the sandbox joins as.
        let join = self
            .relay
            .register_with(&machine, &spec.name, self.meta(&conn, &spec.name, &owner))
            .await?;
        // The relay must be readable by this device before anything is
        // created: a sign-in or enrollment problem found after the cloud
        // call would bill a machine for nothing.
        if let Err(e) = self.relay.online(&machine).await
            && crate::relay::is_fatal(&e)
        {
            self.forget_machine(&machine).await;
            return Err(e);
        }
        let mut rec = Resource {
            provider: self.api.name().into(),
            resource_type: match self.api.tier() {
                Tier::Vm => "instance".into(),
                Tier::Sandbox => "sandbox".into(),
            },
            name: resource_name.clone(),
            region: conn.region.clone(),
            zone: conn.zone.clone(),
            project: if conn.project.is_empty() {
                conn.environment.clone()
            } else {
                conn.project.clone()
            },
            sandbox: sandbox.clone(),
            machine: machine.clone(),
            created,
            expires,
            tags: model::tags(&owner, &spec.name, &machine, expires),
            state: "pending".into(),
            ..Default::default()
        };
        rec.extra
            .insert(detail::MACHINE_TYPE.into(), offer.machine_type.clone());
        rec.extra.insert(
            detail::USD_PER_HOUR.into(),
            format!("{:.4}", offer.usd_per_hour),
        );
        conn.stamp(&mut rec);
        // 2. Recorded before the cloud call.
        if let Err(e) = self.store.record(rec.clone()) {
            self.forget_machine(&machine).await;
            return Err(Self::io(e));
        }
        self.store.audit(audit::of_resource(
            "resource_recorded",
            &rec,
            "user",
            "ok",
            "recorded before the cloud call",
        ));
        let mut provision = ProvisionSpec {
            name: resource_name,
            family: family.into(),
            image: spec.image.pinned_ref.clone(),
            kind: "container".into(),
            machine_type: offer.machine_type.clone(),
            disk_gb: disk_for(family),
            cpus: Some(spec.cpus),
            memory_mb: Some(spec.memory_mb),
            tags: rec.tags.clone(),
            ttl_secs,
            arch: spec.image.arch.clone(),
            runtime,
            network,
            ..Default::default()
        };
        match self.api.tier() {
            Tier::Vm => {
                let (net_guard, share_slots) = VmBoot::switches();
                provision.user_data = cloud_init(&VmBoot {
                    join: &join,
                    image: &spec.image.pinned_ref,
                    env: &spec.env,
                    expires,
                    ttl_secs,
                    shm_mb: 2048,
                    provider: self.api.name(),
                    net_guard,
                    share_slots,
                });
            }
            Tier::Sandbox => {
                let mut env = spec.env.clone();
                env.extend(join.guest_env());
                provision.env = env;
                provision.command = spec.command.clone();
            }
        }
        // 3. The cloud call.
        let made = match self.api.provision(&conn, &provision).await {
            Ok(m) => m,
            Err(e) => {
                self.store.audit(audit::of_resource(
                    "resource_created",
                    &rec,
                    "user",
                    "failed",
                    &e.to_string(),
                ));
                self.rollback(&conn, &owner, &[rec], &machine).await;
                return Err(e);
            }
        };
        let pending = rec.clone();
        let mut all = Vec::new();
        for (i, r) in made.into_iter().enumerate() {
            let r = if i == 0 {
                rec.id = r.id.clone();
                rec.state = r.state.clone();
                rec.extra.extend(r.extra.clone());
                rec.clone()
            } else {
                let mut r = r;
                conn.stamp(&mut r);
                r
            };
            all.push(r);
        }
        if let Err(e) = self.store.commit(&pending, all.clone()) {
            self.store.audit(audit::of_resource(
                "resource_created",
                &rec,
                "user",
                "failed",
                &e.to_string(),
            ));
            return Err(Error::Cloud(format!(
                "{} created {}, but cua could not save its record ({e}). It is running and still \
                 recorded as being created: `cua cloud sweep` lists it",
                self.api.title(),
                rec.id
            )));
        }
        for r in &all {
            self.store.audit(audit::of_resource(
                "resource_created",
                r,
                "user",
                "ok",
                "the cloud created it",
            ));
        }
        // 4. The guest boots and joins the relay.
        let budget = spec.timeout.max(ONLINE_WAIT);
        let there = conn.at(&rec);
        let joined = self
            .relay
            .wait_online(&machine, budget, || self.alive(&there, &rec))
            .await;
        if let Err(e) = joined {
            // The evidence first: the rollback deletes the machine and its
            // log with it.
            let mut secrets: Vec<&str> = vec![&join.machine_token, &join.jwks_json];
            secrets.extend(spec.env.values().map(String::as_str));
            let evidence = self.keep_boot_log(&there, &all[0], &secrets).await;
            self.rollback(&conn, &owner, &all[..1], &machine).await;
            return Err(with_evidence(e, evidence));
        }
        rec.state = "running".into();
        // Not `record`: a Space deleted while it booted is not brought back.
        self.store
            .modify(&rec, |x| x.state = "running".into())
            .map_err(Self::io)?;
        self.store.audit(audit::of_resource(
            "resource_confirmed",
            &rec,
            "user",
            "ok",
            "joined the relay",
        ));
        Ok(self.instance(&rec, Status::Running, &conn))
    }

    async fn get(&self, id: &str) -> Result<ProviderInstance> {
        let conn = self.connection()?;
        let rec = self
            .record_of(id)?
            .ok_or_else(|| Error::NotFound(format!("{}:{id}", self.api.name())))?;
        // Where it was made: the link may point elsewhere by now.
        let there = conn.reach(&rec)?;
        match self.api.describe(&there, &rec).await? {
            Some((state, _)) => Ok(self.instance(&rec, status_of(&state), &there)),
            None => Err(Error::NotFound(format!("{}:{id}", self.api.name()))),
        }
    }

    async fn list(&self) -> Result<Vec<ProviderInstance>> {
        let conn = self.connection()?;
        let owner = self.store.owner_id().map_err(Self::io)?;
        let records = self.store.resources().map_err(Self::io)?;
        let runs = |r: &&Resource| matches!(r.resource_type.as_str(), "instance" | "sandbox");
        // The link's own place, and every other one a machine was made in.
        let mut places = vec![conn.clone()];
        for r in records
            .iter()
            .filter(|r| r.provider == self.api.name() && conn.reaches(r))
            .filter(runs)
        {
            let there = conn.at(r);
            if !places.iter().any(|p| p.same_place(&there)) {
                places.push(there);
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        for place in &places {
            let listed = self.api.list_owned(place, &owner).await?;
            for r in listed.iter().filter(runs) {
                if !seen.insert(r.id.clone()) {
                    continue;
                }
                let rec = records
                    .iter()
                    .find(|x| x.provider == r.provider && x.id == r.id)
                    .unwrap_or(r);
                out.push(self.instance(rec, status_of(&r.state), &place.at(rec)));
            }
        }
        Ok(out)
    }

    async fn delete(&self, id: &str) -> Result<()> {
        let conn = self.connection()?;
        let owner = self.store.owner_id().map_err(Self::io)?;
        let rec = match self.record_of(id)? {
            Some(r) => r,
            None => {
                // Not recorded here: only a resource tagged with this owner
                // is deleted (a create from this home that died before its
                // record was written).
                let listed = self.api.list_owned(&conn, &owner).await?;
                match listed.into_iter().find(|r| r.id == id) {
                    Some(r) => r,
                    None => return Ok(()),
                }
            }
        };
        // Asked where it was made. In any other region the cloud answers "not
        // there", which would forget a machine that still runs and bills.
        let deleted = match conn.reach(&rec) {
            Ok(there) => self.api.delete(&there, &rec, &owner).await,
            Err(e) => Err(e),
        };
        if let Err(e) = deleted {
            self.store.audit(audit::of_resource(
                "resource_deleted",
                &rec,
                "user",
                "failed",
                &e.to_string(),
            ));
            return Err(e);
        }
        self.store.forget(&rec).map_err(Self::io)?;
        self.store.audit(audit::of_resource(
            "resource_deleted",
            &rec,
            "user",
            "ok",
            "deleted with its sandbox",
        ));
        if !rec.machine.is_empty() {
            self.forget_machine(&rec.machine).await;
        }
        Ok(())
    }

    fn endpoint(&self, instance: &ProviderInstance, _port: u16) -> Result<ServiceEndpoint> {
        let machine = instance
            .details
            .get(DETAIL_RELAY_MACHINE)
            .ok_or_else(|| Error::NotFound(format!("the relay computer of {}", instance.id)))?;
        Ok(ServiceEndpoint {
            url: self.relay.machine_url(machine),
            headers: vec![],
        })
    }

    fn connect_options(
        &self,
        instance: &ProviderInstance,
        _port: u16,
    ) -> Option<Result<cua_spacesd_client::ConnectOptions>> {
        let machine = instance.details.get(DETAIL_RELAY_MACHINE)?;
        Some(self.relay.connect_options(machine))
    }

    // A cloud VM stops (compute billing stops, its disk stays) and starts
    // again; a cloud sandbox platform (Modal) cannot.
    fn power(&self) -> Option<cua_sandbox_core::PowerControl> {
        (self.api.tier() == Tier::Vm).then_some(cua_sandbox_core::PowerControl::Stop)
    }

    async fn suspend(&self, id: &str) -> Result<()> {
        cua_sandbox_core::Provider::stop(self, id).await
    }

    async fn resume(&self, id: &str) -> Result<ProviderInstance> {
        cua_sandbox_core::Provider::start(self, id).await
    }

    async fn stop(&self, id: &str) -> Result<()> {
        let conn = self.connection()?;
        let owner = self.store.owner_id().map_err(Self::io)?;
        let rec = self
            .record_of(id)?
            .ok_or_else(|| Error::NotFound(format!("{}:{id}", self.api.name())))?;
        self.api.stop(&conn.reach(&rec)?, &rec, &owner).await?;
        self.store
            .modify(&rec, |x| x.state = "stopped".into())
            .map(|_| ())
            .map_err(Self::io)
    }

    async fn start(&self, id: &str) -> Result<ProviderInstance> {
        let conn = self.connection()?;
        let owner = self.store.owner_id().map_err(Self::io)?;
        let mut rec = self
            .record_of(id)?
            .ok_or_else(|| Error::NotFound(format!("{}:{id}", self.api.name())))?;
        let there = conn.reach(&rec)?;
        self.api.start(&there, &rec, &owner).await?;
        if !rec.machine.is_empty() {
            self.relay
                .wait_online(&rec.machine, ONLINE_WAIT, || self.alive(&there, &rec))
                .await?;
        }
        rec.state = "running".into();
        self.store
            .modify(&rec, |x| x.state = "running".into())
            .map_err(Self::io)?;
        Ok(self.instance(&rec, Status::Running, &conn))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn families_and_states() {
        assert_eq!(family_of("ghcr.io/trycua/linux:24.04"), "linux");
        assert_eq!(family_of("ghcr.io/trycua/linux:24.04-slim"), "linux-slim");
        assert_eq!(family_of("ghcr.io/trycua/windows:2022"), "windows");
    }
}
