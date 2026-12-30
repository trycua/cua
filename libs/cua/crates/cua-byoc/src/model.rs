// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The records every provider shares: a connection (where Spaces go in an
//! account), a resource (one thing Cua created there, with its tags), what
//! a provision asks for, and the tag rules that make ownership provable.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// The record type of a relay machine Cua registered and could not remove
/// (the relay was unreachable): the sweeper removes it.
pub const RELAY_MACHINE: &str = "relay_machine";

/// Tag keys every resource Cua creates carries (labels on Google Cloud,
/// tags on AWS and Modal). The values are provider-safe: lowercase
/// letters, digits and `-` (see [`label_value`]).
pub mod tag {
    /// `true` on everything Cua created.
    pub const MANAGED: &str = "cua-managed";
    /// The owner id of the cua home that created it ([`crate::Store::owner_id`]).
    pub const OWNER: &str = "cua-owner";
    /// The sandbox (and Space) it belongs to, by name; empty for shared
    /// resources.
    pub const SPACE: &str = "cua-space";
    /// The cua version that created it (`0-1-0`).
    pub const CREATED_BY: &str = "cua-created-by";
    /// Unix seconds after which it may be deleted (`0`: never).
    pub const EXPIRES: &str = "cua-expires";
    /// The relay machine the sandbox joined as (`cloud-...`).
    pub const MACHINE: &str = "cua-machine";
    /// On a security group: what it is for (`pool-hosts`; absent: the
    /// outbound-only group of sandboxes).
    pub const GROUP: &str = "cua-group";
    /// What a machine is for: `host` (an elastic pool host that provides
    /// Spaces) or `sandbox` (one sandbox's machine). Absent: `sandbox`.
    pub const ROLE: &str = "cua-role";
}

/// The `cua-role` of an elastic pool host.
pub const ROLE_HOST: &str = "host";
/// The `cua-role` of a one-sandbox machine.
pub const ROLE_SANDBOX: &str = "sandbox";

/// What a cloud supplies to the elastic pool (`provider-contract.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Supplies {
    /// Nothing: the cloud only runs one sandbox per machine (no elastic
    /// pool there).
    #[default]
    Nothing,
    /// Machines the pool controls: each runs cua-spacesd as a host and many
    /// Spaces run on it (AWS, GCP, Hetzner).
    Hosts,
    /// Spaces directly, one platform sandbox per Space; no host the pool
    /// controls (Modal). The solver prices each Space as a one-Space host.
    Spaces,
}

impl Supplies {
    /// The wire word: `hosts`, `spaces` (empty for nothing).
    pub fn as_str(self) -> &'static str {
        match self {
            Supplies::Nothing => "",
            Supplies::Hosts => "hosts",
            Supplies::Spaces => "spaces",
        }
    }
}

/// How a cloud bills a machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Billing {
    /// Billed in steps of this many seconds (Hetzner 3600, AWS 1).
    pub granularity_secs: u64,
    /// Minimum billed per machine (Hetzner 3600, AWS 60).
    pub minimum_secs: u64,
    /// A stopped machine is still billed (Hetzner).
    pub stopped_bills: bool,
}

/// What a cloud supplies, how it bills, where, and its limits.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    /// What it supplies.
    pub supplies: Supplies,
    /// How it bills.
    pub billing: Billing,
    /// Regions a host may be added in (the connection's first).
    pub regions: Vec<String>,
    /// Most machines Cua may run there at once.
    pub max_machines: u32,
    /// The cloud deletes a machine on its own when it shuts down (AWS).
    pub self_deletes: bool,
    /// vCPU limits per quota pool, when the cloud says them (`shared` ->
    /// 10). A pool not listed is learned from a refused create.
    #[serde(default)]
    pub vcpu_quotas: std::collections::BTreeMap<String, u32>,
}

/// One machine type a cloud offers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HostType {
    /// The cloud's type name.
    pub name: String,
    /// `amd64` or `arm64`.
    pub arch: String,
    /// vCPUs.
    pub vcpus: u32,
    /// Memory, MiB.
    pub memory_mb: u64,
    /// Boot disk it comes with, GiB (0: Cua picks).
    pub disk_gb: u32,
    /// `/dev/kvm` on the machine.
    pub kvm: bool,
    /// Accelerator or empty.
    pub gpu: String,
    /// On-demand USD per hour with what every machine of it carries.
    pub usd_per_hour: f64,
    /// Where it is offered now.
    pub regions: Vec<String>,
    /// Typical seconds from create to ready.
    pub boot_secs: u32,
    /// The quota pool its vCPUs count against (`shared`, `dedicated`,
    /// `standard`, `g`); empty: none known.
    #[serde(default)]
    pub quota_pool: String,
}

/// How a cloud runs a Space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// One VM per sandbox: Docker runs the image on it.
    Vm,
    /// One platform sandbox per sandbox (Modal).
    Sandbox,
}

impl Tier {
    /// `vm` or `sandbox`.
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Vm => "vm",
            Tier::Sandbox => "sandbox",
        }
    }
}

/// How a connection reaches the cloud. Never a secret: the role ARN and
/// connection id are identifiers, useless without a token Cua's issuer
/// signed for this account.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Auth {
    /// The cloud CLI's own sign-in on this device (profiles, SSO, gcloud,
    /// a stored token): every connection made before federation.
    #[default]
    Cli,
    /// OIDC federation: Cua's issuer signs a short-lived token for this
    /// account's connection `conn_id`, and the cloud trusts it: to assume
    /// `role_arn` (AWS), through the workload identity provider
    /// `gcp_provider` (Google Cloud), or as the managed identity
    /// `client_id` of tenant `tenant_id` (Azure). No cloud key is stored
    /// anywhere.
    Oidc {
        /// The account connection on the issuer (`conn_...`).
        conn_id: String,
        /// AWS: the role the token assumes
        /// (`arn:aws:iam::<acct>:role/cua-spaces`).
        #[serde(default)]
        role_arn: String,
        /// Google Cloud: the workload identity provider's full resource
        /// name, the token's audience
        /// (`//iam.googleapis.com/projects/<number>/locations/global/workloadIdentityPools/cua/providers/cua`).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        gcp_provider: String,
        /// Google Cloud: a service account to act as (empty: the federated
        /// identity calls Google directly).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        service_account: String,
        /// Azure: the Entra tenant id.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        tenant_id: String,
        /// Azure: the client id of the `cua-spaces` managed identity.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        client_id: String,
    },
    /// An API token sealed to the account's devices (Hetzner, Modal; not
    /// built yet).
    Sealed {
        /// The account connection on the issuer.
        conn_id: String,
    },
}

impl Auth {
    /// AWS OIDC: tokens for `conn_id` assume `role_arn`.
    pub fn aws(conn_id: impl Into<String>, role_arn: impl Into<String>) -> Auth {
        Auth::Oidc {
            conn_id: conn_id.into(),
            role_arn: role_arn.into(),
            gcp_provider: String::new(),
            service_account: String::new(),
            tenant_id: String::new(),
            client_id: String::new(),
        }
    }

    /// Google Cloud OIDC: tokens for `conn_id` are exchanged through the
    /// workload identity provider `provider` (its full resource name), and
    /// act as `service_account` when one is given.
    pub fn gcp(
        conn_id: impl Into<String>,
        provider: impl Into<String>,
        service_account: impl Into<String>,
    ) -> Auth {
        Auth::Oidc {
            conn_id: conn_id.into(),
            role_arn: String::new(),
            gcp_provider: provider.into(),
            service_account: service_account.into(),
            tenant_id: String::new(),
            client_id: String::new(),
        }
    }

    /// Azure OIDC: tokens for `conn_id` sign in as the managed identity
    /// `client_id` of tenant `tenant_id`.
    pub fn azure(
        conn_id: impl Into<String>,
        tenant_id: impl Into<String>,
        client_id: impl Into<String>,
    ) -> Auth {
        Auth::Oidc {
            conn_id: conn_id.into(),
            role_arn: String::new(),
            gcp_provider: String::new(),
            service_account: String::new(),
            tenant_id: tenant_id.into(),
            client_id: client_id.into(),
        }
    }

    /// The wire word: `cli`, `oidc`, `sealed`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Auth::Cli => "cli",
            Auth::Oidc { .. } => "oidc",
            Auth::Sealed { .. } => "sealed",
        }
    }

    /// Whether it is the CLI sign-in (the default, not written to the file).
    pub fn is_cli(&self) -> bool {
        matches!(self, Auth::Cli)
    }

    /// The account connection id on the issuer (empty for CLI sign-in).
    pub fn conn_id(&self) -> &str {
        match self {
            Auth::Cli => "",
            Auth::Oidc { conn_id, .. } | Auth::Sealed { conn_id } => conn_id,
        }
    }
}

/// The largest machine a connection may create.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaxSize {
    /// vCPUs.
    pub vcpu: u32,
    /// Memory, GiB.
    pub mem_gib: u32,
}

impl MaxSize {
    /// Parses `4x16` (4 vCPUs, 16 GiB).
    pub fn parse(s: &str) -> Option<MaxSize> {
        let (c, m) = s
            .trim()
            .to_ascii_lowercase()
            .split_once('x')
            .map(|(a, b)| {
                (
                    a.trim().to_string(),
                    b.trim()
                        .trim_end_matches("gb")
                        .trim_end_matches("gib")
                        .to_string(),
                )
            })?;
        let m = MaxSize {
            vcpu: c.parse().ok()?,
            mem_gib: m.parse().ok()?,
        };
        (m.vcpu > 0 && m.mem_gib > 0).then_some(m)
    }

    /// Whether a machine of `vcpus` and `memory_mb` fits.
    pub fn fits(&self, vcpus: u32, memory_mb: u64) -> bool {
        vcpus <= self.vcpu && memory_mb <= u64::from(self.mem_gib) * 1024
    }
}

impl std::fmt::Display for MaxSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.vcpu, self.mem_gib)
    }
}

/// Where Spaces go in one cloud account: names only, never a secret.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Connection {
    /// `aws`, `gcp`, `modal`.
    pub provider: String,
    /// AWS or Modal profile.
    #[serde(default)]
    pub profile: String,
    /// Region.
    #[serde(default)]
    pub region: String,
    /// GCP zone.
    #[serde(default)]
    pub zone: String,
    /// GCP project (its id; the project number when only that is known),
    /// or Azure resource group.
    #[serde(default)]
    pub project: String,
    /// Modal environment.
    #[serde(default)]
    pub environment: String,
    /// The account the credentials reached at connect (AWS account id,
    /// GCP project number, Azure subscription id, Modal workspace).
    #[serde(default)]
    pub account: String,
    /// Hours after which a Space deletes itself (0: never).
    #[serde(default = "default_ttl")]
    pub ttl_hours: u32,
    /// When it was connected (RFC 3339).
    #[serde(default)]
    pub connected_at: String,
    /// How it reaches the cloud (absent: the CLI sign-in, as every
    /// connection made before federation).
    #[serde(default, skip_serializing_if = "Auth::is_cli")]
    pub auth: Auth,
    /// The most Cua may spend here per calendar month (UTC), US dollars.
    /// New machines are refused once it is reached; stop and delete still
    /// work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_usd_month: Option<f64>,
    /// The largest machine Cua may create here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<MaxSize>,
}

fn default_ttl() -> u32 {
    DEFAULT_TTL_HOURS
}

/// A Space's lifetime unless the connection says otherwise.
pub const DEFAULT_TTL_HOURS: u32 = 8;

impl Connection {
    /// "AWS · us-west-2", "Google Cloud · my-project", "Modal · main".
    pub fn label(&self, title: &str) -> String {
        let place = [&self.region, &self.project, &self.environment]
            .into_iter()
            .find(|v| !v.is_empty())
            .cloned()
            .unwrap_or_default();
        if place.is_empty() {
            title.to_string()
        } else {
            format!("{title} \u{b7} {place}")
        }
    }

    /// Whether `region` is where this connection already asks: its region,
    /// or its zone (GCP pool hosts are placed, and recorded, by zone).
    pub fn covers(&self, region: &str) -> bool {
        region == self.region || (!region.is_empty() && region == self.zone)
    }

    /// This connection, asking where `r` is recorded: its region, zone and
    /// project (GCP project, Azure resource group, Modal environment).
    /// Another region never keeps this connection's zone, which is not in it.
    pub fn at(&self, r: &Resource) -> Connection {
        let mut c = self.clone();
        if !r.region.is_empty() && !self.covers(&r.region) {
            c.region = r.region.clone();
            c.zone = String::new();
        }
        if !r.zone.is_empty() {
            c.zone = r.zone.clone();
        }
        if !r.project.is_empty() {
            match self.provider.as_str() {
                "modal" => c.environment = r.project.clone(),
                _ => c.project = r.project.clone(),
            }
        }
        c
    }

    /// Notes on `r` the account it is made in, where the account has an id of
    /// its own (AWS, Azure). A GCP project is [`Resource::project`]; Modal
    /// and Hetzner name no account that a token could be checked against.
    pub fn stamp(&self, r: &mut Resource) {
        if matches!(self.provider.as_str(), "aws" | "azure") && !self.account.is_empty() {
            r.extra.insert(ACCOUNT.into(), self.account.clone());
        }
    }

    /// Whether this connection is to the account `r` was made in (`true`
    /// when either is not known). In another account the cloud answers "not
    /// there" for a machine that still runs and bills.
    pub fn reaches(&self, r: &Resource) -> bool {
        r.extra
            .get(ACCOUNT)
            .is_none_or(|a| self.account.is_empty() || *a == self.account)
    }

    /// [`Connection::at`], refused when `r` was made in another account.
    pub fn reach(&self, r: &Resource) -> crate::api::Result<Connection> {
        if self.reaches(r) {
            return Ok(self.at(r));
        }
        Err(cua_sandbox_core::Error::Cloud(format!(
            "{}: {} was made in account {}, and this connection is to {}: connect that account \
             again first (`cua cloud connect {}`)",
            self.provider,
            if r.id.is_empty() { &r.name } else { &r.id },
            r.extra.get(ACCOUNT).map(String::as_str).unwrap_or_default(),
            self.account,
            self.provider
        )))
    }

    /// Whether `other` asks the same account in the same place: the parts of
    /// a link that say where things are, not its limits, sign-in or date.
    pub fn same_place(&self, other: &Connection) -> bool {
        let place = |c: &Connection| {
            (
                c.provider.clone(),
                c.account.clone(),
                c.region.clone(),
                c.zone.clone(),
                c.project.clone(),
                c.environment.clone(),
            )
        };
        place(self) == place(other)
    }
}

/// The [`Resource::extra`] key of the account it was made in.
pub const ACCOUNT: &str = "account";

/// One thing Cua created in a cloud, as this cua home records it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    /// `aws`, `gcp`, `modal`.
    pub provider: String,
    /// The cloud's id (`i-...`, the instance name, `sb-...`). Empty while
    /// the create is under way ([`Resource::pending`]).
    pub id: String,
    /// `instance`, `security_group`, `firewall`, `sandbox`.
    #[serde(rename = "type")]
    pub resource_type: String,
    /// A name Cua chose before creating it (the instance name, the client
    /// token): how a create that died before recording its id is found.
    #[serde(default)]
    pub name: String,
    /// Region.
    #[serde(default)]
    pub region: String,
    /// Zone (GCP).
    #[serde(default)]
    pub zone: String,
    /// Project (GCP) or environment (Modal).
    #[serde(default)]
    pub project: String,
    /// The sandbox it belongs to (`aws:<name>`), empty for a shared
    /// resource.
    #[serde(default)]
    pub sandbox: String,
    /// The relay machine the sandbox joined as.
    #[serde(default)]
    pub machine: String,
    /// Unix seconds.
    #[serde(default)]
    pub created: u64,
    /// Unix seconds (0: never).
    #[serde(default)]
    pub expires: u64,
    /// The tags it was created with (what the cloud must show before Cua
    /// touches it again).
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
    /// The last state seen (`pending`, `running`, `stopped`, `gone`).
    #[serde(default)]
    pub state: String,
    /// Provider details (the security group it uses, the machine type).
    #[serde(default)]
    pub extra: BTreeMap<String, String>,
}

impl Resource {
    /// Whether the create is under way (no cloud id recorded yet).
    pub fn pending(&self) -> bool {
        self.id.is_empty()
    }

    /// Whether `other` is the same resource: the same cloud id or, while the
    /// create of either is under way, the name Cua chose. Two with ids of
    /// their own are never one: a shared part (AWS's group, VPC, gateway) has
    /// the same name in every region. Where the name is the id (Google Cloud,
    /// Azure) the project tells them apart.
    pub(crate) fn same(&self, other: &Resource) -> bool {
        self.provider == other.provider
            && self.resource_type == other.resource_type
            && (self.project.is_empty()
                || other.project.is_empty()
                || self.project == other.project)
            && if self.pending() || other.pending() {
                !self.name.is_empty() && self.name == other.name
            } else {
                self.id == other.id
            }
    }

    /// Whether it is past its expiry.
    pub fn expired(&self, now: u64) -> bool {
        self.expires > 0 && now >= self.expires
    }

    /// The wire row.
    pub fn wire(&self, now: u64) -> cua_sandbox_core::byoc::CloudResource {
        cua_sandbox_core::byoc::CloudResource {
            provider: self.provider.clone(),
            id: if self.id.is_empty() {
                self.name.clone()
            } else {
                self.id.clone()
            },
            resource_type: self.resource_type.clone(),
            sandbox: self.sandbox.clone(),
            machine: self.machine.clone(),
            region: if self.zone.is_empty() {
                self.region.clone()
            } else {
                self.zone.clone()
            },
            state: self.state.clone(),
            created: rfc3339(self.created),
            expires: if self.expires == 0 {
                String::new()
            } else {
                rfc3339(self.expires)
            },
            expired: self.expired(now),
            started_by: self.extra.get(STARTED_BY).cloned().unwrap_or_default(),
            cost_usd: crate::limits::cost_so_far(self, now),
        }
    }
}

/// The [`Resource::extra`] key that says who started it: an agent's name,
/// or `user`. Records made before it was kept have none.
pub const STARTED_BY: &str = "started_by";

/// The [`Resource::extra`] key that marks one of our machines still in the
/// account's default VPC (placed before Cua had a VPC of its own): the
/// sweep says so, and it leaves on its next replacement.
pub const DEFAULT_VPC: &str = "default_vpc";

/// What one Space asks a provider for.
#[derive(Clone, Default)]
pub struct ProvisionSpec {
    /// The resource name Cua chose (`cua-space-<hex>`), unique per create.
    pub name: String,
    /// The image family (`linux`, `linux-slim`, `windows`, `omarchy`).
    pub family: String,
    /// The image reference (pinned by digest when it could be resolved).
    pub image: String,
    /// `container` or `vm` (what the Space is).
    pub kind: String,
    /// The machine type Cua picked ([`crate::Provider::kinds`]).
    pub machine_type: String,
    /// Boot disk in GiB.
    pub disk_gb: u32,
    /// VM tier: the cloud-init user data (runs the image with Docker and
    /// joins the relay).
    pub user_data: String,
    /// Sandbox tier: the guest environment (secret: the machine token and
    /// the spacesd token).
    pub env: BTreeMap<String, String>,
    /// Sandbox tier: the command (`None`: the image's).
    pub command: Option<Vec<String>>,
    /// The CPU architecture of the image variant (`amd64`, `arm64`).
    pub arch: String,
    /// The engine asked for (`--runtime`), one of
    /// [`crate::CloudApi::runtimes`]; empty: the cloud's default.
    pub runtime: String,
    /// vCPUs and memory, when the caller asked.
    pub cpus: Option<u32>,
    /// MiB.
    pub memory_mb: Option<u64>,
    /// Tags applied to the per-instance resources of this create (shared,
    /// reused infrastructure uses [`tags`] directly instead).
    pub tags: BTreeMap<String, String>,
    /// Seconds until it expires (0: never).
    pub ttl_secs: u64,
    /// VM tier: boot this image, named by a public SSM parameter that
    /// holds its id (`/aws/service/...`), instead of the provider's
    /// default image (pool hosts: Ubuntu 24.04 or the AWS Deep Learning
    /// Base GPU image). Empty: the default.
    pub image_parameter: String,
    /// VM tier: a TCP port range the instances of this kind open to each
    /// other only (pool hosts: every port, since a framework's ranks open
    /// ports of their own choosing, as PyTorch's NCCL and Gloo do), and
    /// every UDP port (the mesh's direct path). Such instances get their own
    /// group, whose ingress rules name the group itself; nothing is opened
    /// to any address. `None`: the outbound-only group.
    pub peer_ports: Option<(u16, u16)>,
    /// Expose hardware virtualization extensions when the host type supports it.
    pub nested_virtualization: bool,
    /// [`ROLE_HOST`] (an elastic pool host: exactly `machine_type` in
    /// `region`, user data passed through) or [`ROLE_SANDBOX`] / empty.
    pub role: String,
    /// The region for this machine (empty: the connection's).
    pub region: String,
    /// Network rules the Space asked for, for a cloud that enforces them
    /// on its own side (Modal; [`crate::CloudApi::takes_network_rules`]).
    pub network: Option<crate::modal_net::NetworkRequest>,
}

/// Without the first-boot script and the environment's values: both hold the
/// machine's tokens.
impl std::fmt::Debug for ProvisionSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvisionSpec")
            .field("name", &self.name)
            .field("family", &self.family)
            .field("image", &self.image)
            .field("kind", &self.kind)
            .field("machine_type", &self.machine_type)
            .field("disk_gb", &self.disk_gb)
            .field("user_data", &"<redacted>")
            .field("env", &self.env.keys())
            .field("command", &self.command)
            .field("arch", &self.arch)
            .field("runtime", &self.runtime)
            .field("cpus", &self.cpus)
            .field("memory_mb", &self.memory_mb)
            .field("tags", &self.tags)
            .field("ttl_secs", &self.ttl_secs)
            .field("image_parameter", &self.image_parameter)
            .field("peer_ports", &self.peer_ports)
            .field("nested_virtualization", &self.nested_virtualization)
            .field("role", &self.role)
            .field("region", &self.region)
            .field("network", &self.network)
            .finish()
    }
}

impl ProvisionSpec {
    /// Whether this is an elastic pool host.
    pub fn is_host(&self) -> bool {
        self.role == ROLE_HOST
    }

    /// The region to create it in.
    pub fn region_or<'a>(&'a self, conn: &'a Connection) -> &'a str {
        if self.region.is_empty() {
            &conn.region
        } else {
            &self.region
        }
    }
}

/// Unix seconds now.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The last second RFC 3339 can write (`9999-12-31T23:59:59Z`).
const RFC3339_MAX: u64 = 253_402_300_799;

/// Unix seconds as RFC 3339 (UTC, seconds). A later time (a tag read back
/// from a cloud can say anything) is shown as the last one it can write.
pub fn rfc3339(secs: u64) -> String {
    let at = UNIX_EPOCH + Duration::from_secs(secs.min(RFC3339_MAX));
    humantime::format_rfc3339_seconds(at).to_string()
}

/// Unix seconds of the RFC 3339 time a cloud answered, to the second (its
/// fraction and offset are ignored); `None` when it is not one.
#[cfg(any(
    feature = "azure",
    feature = "federation",
    feature = "gcp",
    feature = "hetzner"
))]
pub(crate) fn parse_time(t: &str) -> Option<u64> {
    humantime::parse_rfc3339_weak(t.get(..19).unwrap_or(t))
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// A tag value every provider accepts: lowercase ASCII letters, digits and
/// `-` (Google Cloud labels are the strictest: `[a-z0-9_-]{0,63}`), so
/// `0.1.0` is `0-1-0`.
pub fn label_value(v: &str) -> String {
    let mut out: String = v
        .chars()
        .map(|c| {
            let c = c.to_ascii_lowercase();
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    out.truncate(63);
    out
}

/// The tags of one create: managed, this home's owner, the sandbox, its
/// relay machine, the cua version and the expiry.
pub fn tags(owner: &str, sandbox: &str, machine: &str, expires: u64) -> BTreeMap<String, String> {
    let mut t = BTreeMap::from([
        (tag::MANAGED.to_string(), "true".to_string()),
        (tag::OWNER.to_string(), label_value(owner)),
        (tag::SPACE.to_string(), label_value(sandbox)),
        (
            tag::CREATED_BY.to_string(),
            label_value(env!("CARGO_PKG_VERSION")),
        ),
        (tag::EXPIRES.to_string(), expires.to_string()),
    ]);
    if !machine.is_empty() {
        t.insert(tag::MACHINE.to_string(), label_value(machine));
    }
    t
}

/// Whether `tags` say Cua created it for `owner`: `cua-managed=true` and
/// `cua-owner=<owner>`. Nothing without both is ever touched.
pub fn is_ours(tags: &BTreeMap<String, String>, owner: &str) -> bool {
    tags.get(tag::MANAGED).map(String::as_str) == Some("true")
        && !owner.is_empty()
        && tags.get(tag::OWNER).map(String::as_str) == Some(label_value(owner).as_str())
}

/// The expiry a resource's tags carry (0: none or unreadable).
pub fn tag_expires(tags: &BTreeMap<String, String>) -> u64 {
    tags.get(tag::EXPIRES)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clouds_time_is_read_or_refused_never_a_panic() {
        assert_eq!(parse_time("1970-01-01T00:01:00.123+00:00"), Some(60));
        // Byte 19 falls inside a character in the last two.
        for bad in [
            "",
            "soon",
            "2026-01-01T00:00:0\u{e9}Z",
            "2026-01-01T00:00:\u{1f600}",
        ] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_expiry_no_calendar_holds_is_shown_not_a_panic() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        for secs in [RFC3339_MAX, RFC3339_MAX + 1, u64::MAX] {
            assert_eq!(rfc3339(secs), "9999-12-31T23:59:59Z");
        }
        let r = Resource {
            expires: u64::MAX,
            ..Default::default()
        };
        assert_eq!(r.wire(1).expires, "9999-12-31T23:59:59Z");
    }

    #[test]
    fn a_connection_asks_where_a_record_is_and_never_with_a_foreign_zone() {
        let conn = Connection {
            region: "us-central1".into(),
            zone: "us-central1-a".into(),
            ..Default::default()
        };
        let place = |region: &str, zone: &str| {
            let c = conn.at(&Resource {
                region: region.into(),
                zone: zone.into(),
                ..Default::default()
            });
            (c.region, c.zone)
        };
        let is = |r: &str, z: &str| (r.to_string(), z.to_string());
        let home = is("us-central1", "us-central1-a");
        assert_eq!(place("", ""), home);
        assert_eq!(place("us-central1", ""), home);
        // A pool host placed by the connection's zone.
        assert_eq!(place("us-central1-a", ""), home);
        assert_eq!(place("europe-west4", ""), is("europe-west4", ""));
        assert_eq!(
            place("europe-west4", "europe-west4-b"),
            is("europe-west4", "europe-west4-b")
        );
    }

    #[test]
    fn ownership_needs_both_tags_and_the_same_owner() {
        let t = tags("abc123", "space-1", "cloud-1", 100);
        assert!(is_ours(&t, "abc123"));
        assert!(!is_ours(&t, "someone-else"));
        assert!(!is_ours(&t, ""));
        let mut unmanaged = t.clone();
        unmanaged.remove(tag::MANAGED);
        assert!(!is_ours(&unmanaged, "abc123"));
        let mut other = t.clone();
        other.insert(tag::MANAGED.into(), "false".into());
        assert!(!is_ours(&other, "abc123"));
        assert!(!is_ours(&BTreeMap::new(), "abc123"));
        assert_eq!(tag_expires(&t), 100);
    }

    #[test]
    fn tag_values_fit_every_provider() {
        assert_eq!(label_value("0.1.0"), "0-1-0");
        assert_eq!(label_value("Space:ABC"), "space-abc");
        assert!(label_value(&"x".repeat(100)).len() <= 63);
        let t = tags("o", "space-1", "", 0);
        for (k, v) in &t {
            assert!(
                v.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'),
                "{k}={v}"
            );
        }
        assert!(!t.contains_key(tag::MACHINE));
    }

    #[test]
    fn a_connection_asks_where_a_resource_was_made() {
        let gcp = Connection {
            provider: "gcp".into(),
            region: "us-central1".into(),
            zone: "us-central1-a".into(),
            project: "new".into(),
            ..Default::default()
        };
        let there = gcp.at(&Resource {
            region: "europe-west1".into(),
            zone: "europe-west1-b".into(),
            project: "old".into(),
            ..Default::default()
        });
        assert_eq!(
            (there.zone.as_str(), there.project.as_str()),
            ("europe-west1-b", "old")
        );
        // Modal records its environment as the project.
        let modal = Connection {
            provider: "modal".into(),
            environment: "main".into(),
            ..Default::default()
        };
        let there = modal.at(&Resource {
            project: "dev".into(),
            ..Default::default()
        });
        assert_eq!(
            (there.environment.as_str(), there.project.as_str()),
            ("dev", "")
        );
    }

    #[test]
    fn a_provision_spec_does_not_print_its_secrets() {
        let spec = ProvisionSpec {
            user_data: "#cloud-config secret-in-user-data".into(),
            env: BTreeMap::from([("CUA_RELAY_TOKEN".into(), "secret-in-env".into())]),
            ..Default::default()
        };
        let shown = format!("{spec:?}");
        assert!(shown.contains("CUA_RELAY_TOKEN"), "{shown}");
        assert!(!shown.contains("secret-in"), "{shown}");
    }
}
