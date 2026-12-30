//! Egress policies of container sandboxes, enforced on the engine's host
//! ([`crate::egress`]).
//!
//! The rules live in the engine's own network namespace (the Linux host,
//! or the engine VM of Docker Desktop, Colima or the built-in runtime),
//! written as root through the engine's privileged helper container
//! ([`super::snapshot::Helper`]): nothing in a container, gVisor or runc,
//! root or not, can reach them.
//!
//! Every container gets a MAC address of its own at create
//! ([`crate::egress::new_engine_mac`], recorded in [`LABEL_MAC`]), so its rules
//! are in place before the container starts, keyed by that MAC; once it
//! runs, they are also bound to its bridge port, which must carry that
//! MAC (no frame can pass for another container's). A container created
//! with a policy runs without `CAP_NET_RAW` (it could otherwise send frames
//! with another MAC in the moment between its start and that binding; ping
//! still works through ICMP datagram sockets). A container started with a
//! policy it was not created for is first recreated with both, from a
//! commit of its filesystem.
//!
//! The policy is kept per container under `~/.cua/docker/egress/<name>.json`:
//! every start applies it again (an engine or host restart drops the
//! rules), and forks inherit it. The record says which container it belongs
//! to ([`Kept::mac`]): one that is going away takes only its own rules and
//! record with it, not those of a container that has its name by then. A
//! checkpoint's is kept apart, under `checkpoints/`: a checkpoint may have
//! the name of a container.
//!
//! **Secure default** ([`crate::network`]). Unless `CUA_SECURE_DEFAULT=0`,
//! every container is policed, policy or not: its network settings
//! (`internet` when none were given; an old egress policy becomes `custom`)
//! are compiled with what the engine host says (its resolvers, its own
//! addresses, its host aliases, the tree's subnet and other trees'), and the
//! rules always include the platform denies, `fib daddr type local` for
//! the engine host's own addresses and the default denies. Every container
//! runs without `CAP_NET_RAW`, with its own MAC and the anti-spoof rules,
//! on a Docker network of its own tree (`cua-t-<12 hex>`, inter-container
//! traffic on inside the tree): Spaces of other trees are on other bridges
//! and blocked.
//!
//! **DNS.** A user-defined network gives a container `nameserver
//! 127.0.0.11` (Docker's embedded resolver), which gVisor cannot reach. So
//! every policed container gets its own `/etc/resolv.conf`, a file kept on
//! the engine host and bind-mounted over the guest's
//! ([`crate::resolver`]): the engine host's resolvers, or the configured or
//! public ones when it has none a guest can reach. Exactly those servers
//! are allowed on port 53 ([`NetworkContext::resolvers`]); a Space whose
//! network is `none` gets a file without a server. The file is rewritten at
//! every start and every change of the network settings. A container made
//! before this has no such mount: its `resolv.conf` is written through an
//! exec once it runs.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::{ContainerRuntime, engine_err};
use crate::egress::{self, BridgePort, EgressPolicy, EngineTarget, Net};
use crate::error::{Result, VmmError};
use crate::host;
use crate::network::{Mode, NetworkContext, NetworkPreset, NetworkSettings};
use crate::resolver;
use sha2::{Digest, Sha256};
use std::net::IpAddr;

/// On a container: the MAC address it was created with.
pub const LABEL_MAC: &str = "ai.cua.mac";

/// The Docker network a container joins when it names none.
const DEFAULT_NETWORK: &str = "bridge";

/// On a tree's Docker network: the tree it is for.
pub const LABEL_TREE: &str = "ai.cua.tree";

/// The name prefix of a tree's Docker network.
pub const TREE_NETWORK_PREFIX: &str = "cua-t-";

/// On a tree's network: the Linux bridge interface name passed in
/// [`OPT_BRIDGE_NAME`] at creation. Podman's Docker-compatible inspect strips
/// `com.docker.network.bridge.name`, so the label preserves it when the libpod
/// inspect endpoint cannot be reached (for example over a named pipe or proxy).
pub const LABEL_BRIDGE: &str = "ai.cua.bridge";

/// Docker-API network option naming the Linux bridge device (also honored by
/// Podman's Docker-compatible create endpoint, which stores it in
/// `network_interface`).
const OPT_BRIDGE_NAME: &str = "com.docker.network.bridge.name";

/// Maximum byte length of a Linux network interface name (`IFNAMSIZ - 1`).
const MAX_IFNAME_LEN: usize = 15;

/// Prefix length of each IPv4 subnet allocated for a tree network (`/24` gives
/// 253 usable container addresses per tree).
const TREE_SUBNET_PREFIX: u8 = 24;

/// Maximum attempts when creating a tree network whose chosen subnet overlaps
/// a concurrently created network or an engine-host route.
const TREE_SUBNET_MAX_ATTEMPTS: usize = 32;

/// Slot stride added after an overlap rejection so retries jump across `/16`
/// boundaries (256 `/24`s) while remaining coprime with 256.
const TREE_SUBNET_RETRY_STRIDE: usize = 257;

/// RFC 1918 IPv4 pools carved into `/24` subnets (5,376 total) for per-tree
/// Docker bridge networks.
///
/// Excludes `172.16.0.0/16` (microVMs), `172.17.0.0/16` (default `docker0`),
/// `172.31.0.0/16` (AWS default VPCs), `10.88.0.0/16` (Podman default bridge),
/// `10.230.0.0/24` and `10.232.0.0/24` (managed Windows runtime), and
/// `192.168.0.0/16` (common LANs, Docker Desktop, Lima, and macOS vmnet).
const TREE_SUBNET_POOLS: &[(Ipv4Addr, u8)] = &[
    (Ipv4Addr::new(172, 20, 0, 0), 14),
    (Ipv4Addr::new(172, 24, 0, 0), 14),
    (Ipv4Addr::new(172, 28, 0, 0), 15),
    (Ipv4Addr::new(172, 30, 0, 0), 16),
    (Ipv4Addr::new(172, 18, 0, 0), 15),
    (Ipv4Addr::new(10, 231, 0, 0), 16),
    (Ipv4Addr::new(10, 233, 0, 0), 16),
    (Ipv4Addr::new(10, 234, 0, 0), 15),
    (Ipv4Addr::new(10, 236, 0, 0), 14),
];

/// Host aliases of Docker Desktop's VM (`host.docker.internal`, the
/// gateway), blocked when the engine host is on its network.
const DESKTOP_ALIASES: [&str; 3] = ["192.168.65.254", "192.168.65.1", "192.168.65.2"];
/// The host alias of a Lima VM (Colima: `host.lima.internal`).
const LIMA_ALIASES: [&str; 1] = ["192.168.5.2"];

/// How long one engine-host command may take.
const HELPER_TIMEOUT: Duration = Duration::from_secs(30);

/// What is kept for one container.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Kept {
    /// The policy (empty: none, set on purpose).
    pub policy: EgressPolicy,
    /// The MAC of the container this belongs to ([`LABEL_MAC`]); `None`: kept
    /// from before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    /// The nft table its rules were last written to, so a new MAC (a
    /// recreate) does not leave the old one behind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    /// Its network settings ([`crate::network`]); `None`: kept from
    /// before them (migrated from `policy` at its next start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkSettings>,
    /// The tree it belongs to; `None`: its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<String>,
    /// The counted (drop) rules of `table`, in order, with their reason and
    /// network, for `cua network log` ([`egress::drop_labels`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop_labels: Vec<(String, String)>,
}

impl Kept {
    /// What a copy of this container starts with: its policy and network
    /// settings, and its tree unless the copy stands `apart`.
    pub(crate) fn copied(self, apart: bool) -> Self {
        Self {
            policy: self.policy,
            mac: None,
            table: None,
            network: self.network,
            tree: self.tree.filter(|_| !apart),
            drop_labels: vec![],
        }
    }

    /// Whether this may be the record of the container with MAC `mac`: not
    /// when it names another one's.
    fn belongs_to(&self, mac: Option<&str>) -> bool {
        match (self.mac.as_deref(), mac) {
            (Some(own), Some(mac)) => own == mac,
            _ => true,
        }
    }
}

fn dir() -> PathBuf {
    host::cua_home().join("docker").join("egress")
}

fn path(name: &str) -> PathBuf {
    dir().join(format!("{name}.json"))
}

fn checkpoint_path(name: &str) -> PathBuf {
    dir().join("checkpoints").join(format!("{name}.json"))
}

/// The record at `path`; `None` only when there is none. One that is there
/// but cannot be read or understood is an error: taken for none, its
/// container would start with the default network instead of the one it was
/// given.
fn read(path: &std::path::Path) -> Result<Option<Kept>> {
    let refused = |why: String| {
        VmmError::other(format!(
            "the network settings in {} {why}, so Cua will not use them or replace them by the \
             default ones",
            path.display()
        ))
    };
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(refused(format!("cannot be read ({e})"))),
    };
    serde_json::from_slice(&data)
        .map(Some)
        .map_err(|e| refused(format!("are damaged or from a newer Cua ({e})")))
}

/// Where the record of a container that is being policed is.
enum Record<'a> {
    /// On disk, under the sandbox's name.
    Named,
    /// In memory: a replacement's, while the sandbox's record is still that of
    /// the container it is to replace.
    Held(&'a mut Option<Kept>),
}

impl Record<'_> {
    fn get(&self, name: &str) -> Result<Option<Kept>> {
        match self {
            Self::Named => kept(name),
            Self::Held(k) => Ok((*k).clone()),
        }
    }

    fn put(&mut self, name: &str, k: Kept) -> Result<()> {
        match self {
            Self::Named => keep(name, &k),
            Self::Held(held) => {
                **held = Some(k);
                Ok(())
            }
        }
    }
}

/// The policy a container with record `k` is started under; `None`: no rules.
pub(crate) fn enforced(k: Option<&Kept>) -> Option<EgressPolicy> {
    // Under the secure default every container is policed.
    k.map(|k| k.policy.clone())
        .filter(|p| secure() || policy_blocks(p))
        .or_else(|| secure().then(EgressPolicy::default))
}

/// What [`take_over`] found.
pub(crate) struct TakenOver {
    /// The table of the container that was replaced.
    pub(crate) old_table: Option<String>,
    /// The policy or settings were changed while the replacement was made: its
    /// rules are not theirs yet.
    pub(crate) changed: bool,
}

/// Makes the record of sandbox `name` that of the container with MAC `mac`,
/// which has replaced the one before. `held`: the record it was started with,
/// made from `seen`. The policy, settings and tree stay as they are on disk by
/// now: they are the sandbox's, not the container's.
pub(crate) fn take_over(
    name: &str,
    seen: Option<&Kept>,
    held: Option<Kept>,
    mac: &str,
) -> TakenOver {
    // The replacement has the name by now: a record damaged since `seen` was
    // read is written again from that.
    let now = kept(name).unwrap_or_else(|e| {
        tracing::warn!(container = name, error = %e, "keeping the egress record read before");
        seen.cloned()
    });
    let changed = now
        .as_ref()
        .is_some_and(|n| seen.is_none_or(|s| (&s.policy, &s.network) != (&n.policy, &n.network)));
    let old_table = now.as_ref().or(seen).and_then(|k| k.table.clone());
    let new = match (now, held) {
        (Some(now), held) => {
            let held = held.unwrap_or_default();
            Some(Kept {
                mac: held.mac.or_else(|| Some(mac.to_string())),
                table: held.table,
                drop_labels: held.drop_labels,
                network: now.network.or(held.network.filter(|_| !changed)),
                policy: now.policy,
                tree: now.tree,
            })
        }
        (None, held) => held,
    };
    let table = new.as_ref().and_then(|k| k.table.clone());
    if let Some(k) = &new
        && let Err(e) = keep(name, k)
    {
        tracing::warn!(container = name, error = %e, "could not keep a container's egress record");
    }
    TakenOver {
        old_table: old_table.filter(|t| Some(t) != table.as_ref()),
        changed,
    }
}

/// The policy kept for container `name`; `None` when none was ever set. An
/// error when there is one that cannot be used ([`read`]).
pub(crate) fn kept(name: &str) -> Result<Option<Kept>> {
    read(&path(name)).map_err(|e| {
        VmmError::other(format!(
            "{e}. Set the network of {name} again with `cua network set {name} --network \
             internet` (or the network it should have)"
        ))
    })
}

/// Keeps `k` for container `name`, whole also after a crash or a power loss.
pub(crate) fn keep(name: &str, k: &Kept) -> Result<()> {
    std::fs::create_dir_all(dir())?;
    let data = serde_json::to_vec_pretty(k)?;
    host::write_durable(&path(name), &data)?;
    Ok(())
}

/// Computes the on-disk [`Kept`] record a fresh create of `spec` should store
/// once Docker accepts container creation (`None` means no record should stay).
pub(crate) fn planned_kept(spec: &crate::StartSpec) -> Option<Kept> {
    if spec.egress.is_empty() && spec.network.is_none() && spec.tree.is_none() {
        None
    } else {
        Some(Kept {
            policy: spec.egress.clone(),
            mac: None,
            table: None,
            network: spec.network.clone(),
            tree: spec.tree.clone(),
            drop_labels: vec![],
        })
    }
}

/// Forgets what is kept for container `name`.
pub(crate) fn forget(name: &str) {
    let _ = std::fs::remove_file(path(name));
}

/// Forgets what is kept for container `name`, unless another container took the
/// name since `seen` was read. A record that cannot be read counts as none, here
/// and in `seen`: its container is gone.
pub(crate) fn forget_unchanged(name: &str, seen: Option<&Kept>) {
    if kept(name).ok().flatten().as_ref() == seen {
        forget(name);
    }
}

/// Keeps the policy, network settings and tree of container `from` for its
/// checkpoint `checkpoint`: forks of the checkpoint start with them.
pub(crate) fn keep_for_checkpoint(from: &str, checkpoint: &str) -> Result<()> {
    let path = checkpoint_path(checkpoint);
    std::fs::create_dir_all(dir().join("checkpoints"))?;
    // Written even without a policy: an earlier checkpoint of this name may
    // have left one.
    let k = kept(from)?.unwrap_or_default().copied(false);
    host::write_durable(&path, &serde_json::to_vec_pretty(&k)?)?;
    Ok(())
}

/// Forgets what is kept for checkpoint `checkpoint`.
pub(crate) fn forget_checkpoint(checkpoint: &str) {
    let _ = std::fs::remove_file(checkpoint_path(checkpoint));
}

/// What a fork of checkpoint or base `source` starts with. A checkpoint made
/// before checkpoints had records of their own has it under its plain name.
pub(crate) fn kept_for_checkpoint(source: &str) -> Result<Option<Kept>> {
    match read(&checkpoint_path(source))? {
        Some(k) => Ok(Some(k)),
        None => kept(source),
    }
}

/// After a warm-pool claim renamed container `from` to `to`: its record moves
/// with it, still naming its MAC and the table its rules are in. It stays in the
/// tree it was in (its own when it had none), since the container did not move
/// networks when it was renamed.
pub(crate) fn rename_claimed(from: &str, to: &str) -> Result<()> {
    let Some(mut k) = kept(from)? else {
        return Ok(());
    };
    k.tree = Some(claimed_tree(k.tree, from));
    keep(to, &k)?;
    forget(from);
    Ok(())
}

/// The tree a claimed container stays in: the one the member had, else the member's own.
pub(crate) fn claimed_tree(member_tree: Option<String>, member: &str) -> String {
    member_tree.unwrap_or_else(|| member.to_string())
}

/// Whether the secure default applies ([`Mode::from_env`]).
pub(crate) fn secure() -> bool {
    Mode::from_env() == Mode::Secure
}

/// The network settings in force for a container with kept record `k` under the
/// secure default (`None` under the old open default), without touching disk.
pub(crate) fn settings_from(k: Option<&Kept>) -> Option<NetworkSettings> {
    if !secure() {
        return None;
    }
    Some(match k {
        Some(k) => k
            .network
            .clone()
            .unwrap_or_else(|| NetworkSettings::migrate(&k.policy, false)),
        None => NetworkSettings::migrate(&EgressPolicy::default(), false),
    })
}

/// The network settings in force for `name` under the secure default
/// (`None` under the old open default): its own, or its old policy
/// migrated.
pub(crate) fn settings(name: &str) -> Result<Option<NetworkSettings>> {
    if !secure() {
        return Ok(None);
    }
    Ok(settings_from(kept(name)?.as_ref()))
}

/// The tree `name` belongs to given its kept record `k` (without reading
/// `name`'s own on-disk record).
pub(crate) fn tree_of_from(name: &str, k: Option<&Kept>) -> Result<String> {
    let tree = k
        .and_then(|k| k.tree.clone())
        .unwrap_or_else(|| name.to_string());
    canonical_tree(&tree, |root| {
        // The root names a file: only a real container name is looked up.
        if crate::types::validate_name(root).is_err() {
            return Ok(None);
        }
        Ok(kept(root)?.and_then(|k| k.tree))
    })
}

/// The tree `name` belongs to.
pub(crate) fn tree_of(name: &str) -> Result<String> {
    tree_of_from(name, kept(name)?.as_ref())
}

/// A tree named by its root Space (`local:<name>`, what a child is told) is the tree the root's container really sits
/// in: a warm-claimed home keeps its pool member's tree, so its children must join THAT network, not a new one.
pub(crate) fn canonical_tree(
    tree: &str,
    root_tree: impl Fn(&str) -> Result<Option<String>>,
) -> Result<String> {
    let real = match tree.strip_prefix("local:") {
        Some(root) => root_tree(root)?,
        None => None,
    };
    Ok(real.unwrap_or_else(|| tree.to_string()))
}

#[cfg(test)]
mod canonical_tree_tests {
    use super::canonical_tree;

    #[test]
    fn the_children_of_a_claimed_home_join_the_homes_real_network() {
        let kept = |root: &str| Ok((root == "fancy-civet").then(|| "cua-pool-1".to_string()));
        assert_eq!(
            canonical_tree("local:fancy-civet", kept).unwrap(),
            "cua-pool-1"
        );
        // A home made cold has no kept tree: its tree is its id, as before.
        assert_eq!(canonical_tree("local:cold", kept).unwrap(), "local:cold");
        assert_eq!(
            canonical_tree("not-a-space-id", kept).unwrap(),
            "not-a-space-id"
        );
    }

    #[test]
    fn a_tree_never_names_a_file_outside_the_kept_records() {
        crate::host::temp_home();
        let outside = super::dir().parent().unwrap().join("outside.json");
        std::fs::create_dir_all(super::dir()).unwrap();
        let kept = super::Kept {
            tree: Some("theirs".into()),
            ..Default::default()
        };
        std::fs::write(&outside, serde_json::to_vec(&kept).unwrap()).unwrap();
        let member = super::Kept {
            tree: Some("local:../outside".into()),
            ..Default::default()
        };
        assert_eq!(
            super::tree_of_from("member", Some(&member)).unwrap(),
            "local:../outside"
        );
    }
}

/// The name container `name` of tree `tree` answers to on its tree's
/// network: `<space>.<tree>`.
pub fn tree_alias(name: &str, tree: &str) -> String {
    crate::tree::member_name(name, tree)
}

/// Tree networks this process made lately, by name: one in flight has no container yet and must not be pruned.
fn made_lately() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>
{
    static M: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

fn note_made(name: &str) {
    if let Ok(mut m) = made_lately().lock() {
        m.retain(|_, t| t.elapsed() < std::time::Duration::from_secs(300));
        m.insert(name.to_string(), std::time::Instant::now());
    }
}

fn recently_made(name: &str) -> bool {
    made_lately().lock().is_ok_and(|m| {
        m.get(name)
            .is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(300))
    })
}

/// Whether a tree network may be removed: no endpoint is on it and no container, running or stopped, is attached to it.
/// A stopped container has no endpoint but still names the network by id, so removing it makes the container's next
/// start fail with "network not found" (#9621).
pub(crate) fn network_unused(endpoints: usize, attached_containers: usize) -> bool {
    endpoints == 0 && attached_containers == 0
}

/// Whether an engine error says the network a container was created on is gone.
pub(crate) fn is_missing_network(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("network") && e.contains("not found")
}

/// The Docker network of tree `tree` for the cua home tagged `home_tag`:
/// `cua-t-<12 hex>`.
pub fn tree_network(home_tag: &str, tree: &str) -> String {
    let d = Sha256::digest(format!("{home_tag}:{tree}").as_bytes());
    let hex: String = d.iter().map(|b| format!("{b:02x}")).collect();
    format!("{TREE_NETWORK_PREFIX}{}", &hex[..12])
}

/// The explicit Linux bridge interface name for a tree network (`cua-t-<12 hex>`
/// -> `br-<12 hex>`), staying within Linux's 15-byte `IFNAMSIZ - 1` limit and
/// reusing the `br-` prefix expected by Docker and host bridge matchers.
pub(crate) fn tree_bridge_name(net: &str) -> Option<String> {
    let suffix = net.strip_prefix(TREE_NETWORK_PREFIX)?;
    if suffix.is_empty() || !suffix.is_ascii() {
        return None;
    }
    let prefix = "br-";
    let max_suffix = MAX_IFNAME_LEN.saturating_sub(prefix.len());
    let candidate = format!("{prefix}{}", &suffix[..suffix.len().min(max_suffix)]);
    egress::valid_ifname(&candidate).then_some(candidate)
}

/// Subnets currently being requested by in-flight `create_network` calls in
/// this process, keyed by `(engine_uri, network_addr, prefix)` so concurrent
/// tasks pick distinct subnets before Docker lists them.
fn in_flight_subnets()
-> &'static std::sync::Mutex<std::collections::HashSet<(String, Ipv4Addr, u8)>> {
    static M: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<(String, Ipv4Addr, u8)>>,
    > = std::sync::OnceLock::new();
    M.get_or_init(Default::default)
}

/// Drops an in-flight subnet reservation once `create_network` finishes or is
/// cancelled.
struct SubnetLease {
    key: (String, Ipv4Addr, u8),
}

impl Drop for SubnetLease {
    fn drop(&mut self) {
        in_flight_subnets()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.key);
    }
}

/// Parses a non-default IPv4 CIDR string (`address/prefix` with `prefix > 0`,
/// clearing host bits). IPv6 CIDRs, `/0` routes, and malformed strings
/// (including bare addresses without `/`) return `None`.
fn parse_ipv4_cidr(raw: &str) -> Option<Net> {
    let trimmed = raw.trim();
    if !trimmed.contains('/') {
        return None;
    }
    match Net::parse(trimmed).ok()? {
        net @ Net::V4(_, p) if p > 0 => Some(net),
        _ => None,
    }
}

/// Extracts every valid IPv4 subnet or IP range reported by `GET /networks`.
fn collect_network_subnets(networks: &[bollard::models::Network]) -> Vec<Net> {
    networks
        .iter()
        .filter_map(|n| n.ipam.as_ref()?.config.as_deref())
        .flatten()
        .flat_map(|c| [c.subnet.as_deref(), c.ip_range.as_deref()])
        .flatten()
        .filter_map(parse_ipv4_cidr)
        .collect()
}

/// Parses active, directly-attached on-link IPv4 routes (prefix >= 8) from
/// Linux's `/proc/net/route`.
#[cfg(any(target_os = "linux", test))]
fn parse_proc_net_route(contents: &str) -> Vec<Net> {
    const RTF_UP: u32 = 0x1;
    const RTF_GATEWAY: u32 = 0x2;
    let mut out = Vec::new();
    for line in contents.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let _iface = cols.next();
        let Some(dest_hex) = cols.next() else {
            continue;
        };
        let _gateway = cols.next();
        let Some(flags_hex) = cols.next() else {
            continue;
        };
        let Some(mask_hex) = cols.nth(3) else {
            continue;
        };
        let (Ok(raw_dest), Ok(flags), Ok(raw_mask)) = (
            u32::from_str_radix(dest_hex, 16),
            u32::from_str_radix(flags_hex, 16),
            u32::from_str_radix(mask_hex, 16),
        ) else {
            continue;
        };
        // Skip inactive routes and gateway routes so only directly-attached
        // on-link routes hard-exclude subnets (matching Moby's SCOPE_LINK
        // filter for moby/moby#42598).
        if flags & RTF_UP == 0 || flags & RTF_GATEWAY != 0 {
            continue;
        }
        let mask = u32::from_be_bytes(raw_mask.to_ne_bytes());
        let prefix = mask.leading_ones();
        // Skip default, split-default (such as OpenVPN/WireGuard 0.0.0.0/1 and
        // 128.0.0.0/1 on tun/wg with RTF_UP only), super-broad routes (< /8),
        // and non-contiguous masks.
        if prefix < 8 || prefix + mask.trailing_zeros() != 32 {
            continue;
        }
        let dest = u32::from_be_bytes(raw_dest.to_ne_bytes()) & mask;
        out.push(Net::V4(Ipv4Addr::from(dest), prefix as u8));
    }
    out
}

fn pool_subnet_count(pool_prefix: u8, subnet_prefix: u8) -> usize {
    if subnet_prefix == 0 || subnet_prefix > 32 || subnet_prefix < pool_prefix {
        return 0;
    }
    let shift = u32::from(subnet_prefix - pool_prefix);
    1usize.checked_shl(shift).unwrap_or(0)
}

fn total_tree_subnets(pools: &[(Ipv4Addr, u8)], subnet_prefix: u8) -> usize {
    pools
        .iter()
        .map(|&(_, pool_prefix)| pool_subnet_count(pool_prefix, subnet_prefix))
        .fold(0usize, usize::saturating_add)
}

fn subnet_at(pools: &[(Ipv4Addr, u8)], subnet_prefix: u8, mut index: usize) -> Option<Net> {
    if subnet_prefix == 0 || subnet_prefix > 32 {
        return None;
    }
    let step = 1u32 << (32 - u32::from(subnet_prefix));
    for &(base, pool_prefix) in pools {
        let count = pool_subnet_count(pool_prefix, subnet_prefix);
        if index < count {
            let base_mask = if pool_prefix == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(pool_prefix))
            };
            let offset = u32::try_from(index).ok()?.checked_mul(step)?;
            let addr = (u32::from(base) & base_mask).checked_add(offset)?;
            return Some(Net::V4(Ipv4Addr::from(addr), subnet_prefix));
        }
        index -= count;
    }
    None
}

fn tree_subnet_start_index(net: &str, total_slots: usize) -> usize {
    if total_slots == 0 {
        return 0;
    }
    let digest = Sha256::digest(net.as_bytes());
    let n = u64::from_be_bytes(digest[..8].try_into().expect("sha256 is 32 bytes"));
    (n % total_slots as u64) as usize
}

/// Returns the first `(slot_index, subnet)` in `pools` (starting at
/// `start_index` and wrapping around) that does not overlap any CIDR in `used`.
fn select_tree_subnet_index(
    used: &[Net],
    pools: &[(Ipv4Addr, u8)],
    subnet_prefix: u8,
    start_index: usize,
) -> Option<(usize, Net)> {
    let total = total_tree_subnets(pools, subnet_prefix);
    if total == 0 {
        return None;
    }
    let start = start_index % total;
    for offset in 0..total {
        let idx = (start + offset) % total;
        let candidate = subnet_at(pools, subnet_prefix, idx)?;
        if !used.iter().any(|u| u.overlaps(&candidate)) {
            return Some((idx, candidate));
        }
    }
    None
}

fn claim_tree_subnet(
    endpoint_uri: &str,
    base_used: &[Net],
    pools: &[(Ipv4Addr, u8)],
    subnet_prefix: u8,
    start_index: usize,
) -> Option<(usize, Net, SubnetLease)> {
    let mut held = in_flight_subnets()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut used = Vec::with_capacity(base_used.len() + held.len());
    used.extend_from_slice(base_used);
    for (uri, addr, prefix) in held.iter() {
        if uri == endpoint_uri {
            used.push(Net::V4(*addr, *prefix));
        }
    }
    let (idx, subnet) = select_tree_subnet_index(&used, pools, subnet_prefix, start_index)?;
    let Net::V4(addr, prefix) = subnet else {
        return None;
    };
    let key = (endpoint_uri.to_string(), addr, prefix);
    held.insert(key.clone());
    Some((idx, subnet, SubnetLease { key }))
}

/// Whether a Docker or Podman `POST /networks/create` error indicates the
/// requested IPAM subnet overlapped another network or an engine-host route.
fn is_subnet_overlap_response(status_code: u16, message: &str) -> bool {
    if !matches!(status_code, 400 | 403 | 409 | 500) {
        return false;
    }
    let msg = message.to_ascii_lowercase();
    msg.contains("pool overlaps")
        || msg.contains("overlapping ipv4")
        || msg.contains("conflicts with non-docker")
        || (msg.contains("address space") && msg.contains("overlap"))
        || (msg.contains("route") && msg.contains("overlap"))
        || (msg.contains("subnet")
            && (msg.contains("overlap") || msg.contains("already used") || msg.contains("in use")))
}

fn is_subnet_overlap_error(err: &bollard::errors::Error) -> bool {
    matches!(
        err,
        bollard::errors::Error::DockerResponseServerError {
            status_code,
            message,
        } if is_subnet_overlap_response(*status_code, message)
    )
}

struct TreeSubnetPlan<'a> {
    pools: &'a [(Ipv4Addr, u8)],
    prefix: u8,
    start_index: usize,
    max_attempts: usize,
}

/// Builds the Docker-compatible network creation request for tree network `net`,
/// pinning its Linux bridge name via [`OPT_BRIDGE_NAME`] and [`LABEL_BRIDGE`]
/// so Docker and Podman both create a deterministic `br-*` device, and setting
/// an explicit compact IPv4 IPAM subnet so stock Docker does not exhaust its
/// default `/16` and `/20` address pools after ~31 networks.
pub(crate) fn tree_network_request(
    net: &str,
    tree: &str,
    home_tag: &str,
    subnet: Net,
) -> bollard::models::NetworkCreateRequest {
    let mut options = std::collections::HashMap::from([(
        "com.docker.network.bridge.enable_icc".to_string(),
        "true".to_string(),
    )]);
    let mut labels = std::collections::HashMap::from([
        (LABEL_TREE.to_string(), tree.to_string()),
        ("ai.cua.home".to_string(), home_tag.to_string()),
    ]);
    if let Some(bridge) = tree_bridge_name(net) {
        options.insert(OPT_BRIDGE_NAME.to_string(), bridge.clone());
        labels.insert(LABEL_BRIDGE.to_string(), bridge);
    }
    let ipam = bollard::models::Ipam {
        config: Some(vec![bollard::models::IpamConfig {
            subnet: Some(subnet.cidr()),
            ..Default::default()
        }]),
        ..Default::default()
    };
    bollard::models::NetworkCreateRequest {
        name: net.to_string(),
        driver: Some("bridge".into()),
        enable_ipv6: Some(false),
        ipam: Some(ipam),
        options: Some(options),
        labels: Some(labels),
        ..Default::default()
    }
}

/// Whether container `name` is policed: always under the secure default,
/// else when its policy blocks anything.
pub(crate) fn blocks(name: &str) -> Result<bool> {
    Ok(secure() || kept(name)?.is_some_and(|k| policy_blocks(&k.policy)))
}

/// The MAC address a container's rules are keyed by: the one its endpoint
/// reports, else, for a container that is not running, the one labelled
/// at creation. Docker 29 reports no MAC for a stopped container (the
/// endpoint's `MacAddress` is empty until it runs again), so without the
/// label every stopped Space "must be recreated" and none could restart
/// under the secure default. The MAC is pinned at creation next to the
/// label, and the rules are keyed again by the address the running
/// container really has right after it starts, so a mismatch cannot go
/// unnoticed.
pub(crate) fn rules_mac(
    reported: Option<&str>,
    labelled: Option<&str>,
    running: bool,
) -> Option<String> {
    reported.and_then(egress::normalize_mac).or_else(|| {
        (!running)
            .then(|| labelled.and_then(egress::normalize_mac))
            .flatten()
    })
}

/// What a stopped container must have before it may start policed: the
/// network it must be on, its MAC labelled and configured alike, and no
/// `CAP_NET_RAW`. `true`: it must be recreated.
pub(crate) fn must_recreate(
    expected_network: Option<&str>,
    networks: &[String],
    labelled_mac: Option<&str>,
    configured_mac: Option<&str>,
    raw_dropped: bool,
) -> bool {
    let wrong_network = expected_network.is_some_and(|n| networks != [n.to_string()]);
    labelled_mac.is_none() || labelled_mac != configured_mac || !raw_dropped || wrong_network
}

/// The engine host's facts from [`PROBE`]'s output (`dns=`, `addr=`,
/// `alias=` lines) and the networks' own: the tree's subnets (allowed), the
/// gateway (a host alias), other trees' subnets (blocked) and the daemon's
/// ports.
pub(crate) fn context_from(
    probe: &str,
    gateways: &[IpAddr],
    tree: &[Net],
    other_trees: &[Net],
    daemon_ports: &[u16],
) -> NetworkContext {
    let ips = |key: &str| -> Vec<IpAddr> {
        let mut out: Vec<IpAddr> = Vec::new();
        for ip in probe.lines().filter_map(|l| {
            l.strip_prefix(&format!("{key}="))
                .and_then(|v| v.split('/').next())
                .and_then(|v| v.trim().parse::<IpAddr>().ok())
        }) {
            if !out.contains(&ip) {
                out.push(ip);
            }
        }
        out
    };
    let addrs = ips("addr");
    let mut aliases: Vec<IpAddr> = gateways.to_vec();
    aliases.extend(ips("alias"));
    let on = |net: &str| {
        let n = Net::parse(net).expect("a valid network");
        addrs.iter().any(|a| n.contains(*a))
    };
    if on("192.168.65.0/24") {
        aliases.extend(
            DESKTOP_ALIASES
                .iter()
                .filter_map(|a| a.parse::<IpAddr>().ok()),
        );
    }
    if on("192.168.5.0/24") {
        aliases.extend(LIMA_ALIASES.iter().filter_map(|a| a.parse::<IpAddr>().ok()));
    }
    let mut host_aliases: Vec<IpAddr> = Vec::new();
    for a in aliases {
        if !a.is_loopback() && !host_aliases.contains(&a) {
            host_aliases.push(a);
        }
    }
    // What a guest may ask ([`resolver::select_from_env`]). A resolver may
    // be an address of the engine host itself (Colima's VM is its own
    // resolver): it is opened on port 53 only, as it always was, before the
    // host's closed addresses ([`crate::network`]).
    let resolvers = resolver::select_from_env(&ips("dns"), false);
    NetworkContext {
        // Written into the guest's resolv.conf and allowed on port 53:
        // the same list ([`resolver`]).
        resolvers,
        host_aliases,
        host_addrs: addrs.into_iter().filter(|i| !i.is_loopback()).collect(),
        tree: tree.to_vec(),
        other_trees: other_trees.to_vec(),
        daemon_ports: daemon_ports.to_vec(),
    }
}

/// Whether `policy` blocks any destination (an allow list alone does not).
pub(crate) fn policy_blocks(policy: &EgressPolicy) -> bool {
    policy.parse().is_ok_and(|r| r.blocks_anything())
}

/// The MAC address container `i` was created with ([`LABEL_MAC`]).
pub(crate) fn labelled_mac(i: &bollard::models::ContainerInspectResponse) -> Option<String> {
    i.config
        .as_ref()
        .and_then(|c| c.labels.as_ref())
        .and_then(|l| l.get(LABEL_MAC))
        .and_then(|m| egress::normalize_mac(m))
}

/// The part of [`PROBE`] that reports the host end of container process
/// `$pid`'s `eth0` (`veth=`, or `veth_err=`, when `$pid` is not 0).
macro_rules! port_probe {
    () => {
        r#"if [ "$pid" != 0 ]; then
  if eth=$(LC_ALL=C nsenter -t "$pid" -n ip -o link show dev eth0 2>&1); then
    idx=$(printf '%s\n' "$eth" | sed -n 's/^[0-9]*: eth0@if\([0-9]*\):.*/\1/p')
    [ -n "$idx" ] && ip -o link | sed -n "s/^$idx: \([^:@]*\)[@:].*/veth=\1/p"
  else
    printf 'veth_err=%s\n' "$(printf '%s' "$eth" | tr '\r\n' '  ')"
  fi
fi
"#
    };
}

/// The part of [`PROBE`] that reports the engine host's resolvers (`dns=`).
macro_rules! dns_probe {
    () => {
        r#"for f in /etc/resolv.conf /run/systemd/resolve/resolv.conf; do
  [ -r "$f" ] && sed -n 's/^nameserver[[:space:]]*\([0-9a-fA-F:.]*\).*/dns=\1/p' "$f"
done
"#
    };
}

/// The engine-host script that reports the bridge's MAC address (`gw=`, or
/// `gw_missing=1` / `gw_err=` when `ip` cannot read it), the host end of
/// container process `$2`'s `eth0` (`veth=`, or `veth_err=`, when `$2` is not
/// 0), and whether nft is there (`nft=missing`).
const PROBE: &str = concat!(
    r#"br="$1"; pid="$2"
if [ -n "$br" ]; then
  if link=$(LC_ALL=C ip -o link show dev "$br" 2>&1); then
    printf '%s\n' "$link" | sed -n 's/.*link\/ether \([0-9a-fA-F:]*\).*/gw=\1/p'
  else
    case "$link" in
      *"does not exist"*|*"can't find device"*) echo gw_missing=1 ;;
    esac
    printf 'gw_err=%s\n' "$(printf '%s' "$link" | tr '\r\n' '  ')"
  fi
fi
"#,
    port_probe!(),
    r#"command -v nft >/dev/null 2>&1 || echo nft=missing
"#,
    dns_probe!(),
    r#"ip -o addr show 2>/dev/null | awk '{print "addr=" $4}'
for h in host.docker.internal gateway.docker.internal host.lima.internal; do
  getent hosts "$h" 2>/dev/null | awk '{print "alias=" $1}'
done
"#
);

/// [`PROBE`]'s `veth=` (or `veth_err=`) alone, for container process `$1`:
/// what a start's second police pass needs once the container runs
/// ([`HostFacts`]).
const PORT_PROBE: &str = concat!(
    r#"pid="$1"
"#,
    port_probe!()
);

/// [`PROBE`]'s `dns=` alone: the engine host's resolvers.
const DNS_PROBE: &str = dns_probe!();

/// What a police pass read of the engine host with [`PROBE`] (no container
/// process: no `veth=` or `veth_err=`, and only once the bridge's MAC is
/// present), so the pass that follows it in the same start reads only the
/// container's bridge port ([`PORT_PROBE`]).
#[derive(Clone, Debug)]
pub(crate) struct HostFacts {
    bridge: String,
    probe: String,
}

impl HostFacts {
    /// `probe` (a [`PROBE`] output for `bridge`) without its `veth=` or
    /// `veth_err=` lines.
    fn of(bridge: &str, probe: &str) -> Self {
        let probe = probe
            .lines()
            .filter(|l| !l.starts_with("veth=") && !l.starts_with("veth_err="))
            .map(|l| format!("{l}\n"))
            .collect();
        HostFacts {
            bridge: bridge.to_string(),
            probe,
        }
    }

    /// The [`PROBE`] output for the same bridge with `port` ([`PORT_PROBE`]'s output) in it.
    fn with_port(&self, port: &str) -> String {
        format!("{}{port}", self.probe)
    }
}

/// The engine-host script that reports what the host's nftables supports
/// (`bridgefam=`, `fib=`), then `caps=done`. Each needs an nft round trip
/// that adds and removes a table, about 80 ms together through the helper,
/// and the answers cannot change while the engine runs, so [`EngineCaps`]
/// keeps them instead of asking on every create, probe and delete.
const CAPS_PROBE: &str = r#"if nft add table bridge cua_probe_br 2>/dev/null; then nft delete table bridge cua_probe_br 2>/dev/null; echo bridgefam=ok; else echo bridgefam=missing; fi
if nft -f - 2>/dev/null <<'EOT'
add table inet cua_probe_fib
add chain inet cua_probe_fib c
add rule inet cua_probe_fib c fib daddr type local counter
EOT
then echo fib=ok; else echo fib=missing; fi
nft delete table inet cua_probe_fib 2>/dev/null
echo caps=done
"#;

/// How long [`EngineCaps`] is trusted: a kernel's nftables families do not
/// change under a running engine, but an engine can be replaced.
const CAPS_TTL: std::time::Duration = std::time::Duration::from_secs(600);

/// What the engine host's nftables supports ([`CAPS_PROBE`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EngineCaps {
    /// The `bridge` family (rules on the bridge port).
    pub bridge_family: bool,
    /// `fib daddr type local` (rules for the host's own addresses).
    pub fib: bool,
}

impl EngineCaps {
    /// Parsed from [`CAPS_PROBE`]'s output; `None` unless it ran to the end.
    pub(crate) fn parse(out: &str) -> Option<Self> {
        out.lines().any(|l| l == "caps=done").then(|| Self {
            bridge_family: !out.lines().any(|l| l == "bridgefam=missing"),
            fib: !out.lines().any(|l| l == "fib=missing"),
        })
    }

    /// When it cannot be told, the rules are written as before.
    pub(crate) const UNKNOWN: Self = Self {
        bridge_family: true,
        fib: true,
    };
}

/// Where on the engine host each container's `resolv.conf` is kept.
const RESOLV_DIR: &str = "/var/lib/cua/resolv";

/// The guest path the file is mounted at.
pub(crate) const RESOLV_TARGET: &str = "/etc/resolv.conf";

/// The engine-host script that writes `$1` as container `$2`'s resolv.conf
/// (in place, so a mounted file follows).
const WRITE_RESOLV: &str = r#"mkdir -p /var/lib/cua/resolv && printf '%s' "$1" > "/var/lib/cua/resolv/$2.conf" && chmod 644 "/var/lib/cua/resolv/$2.conf""#;

/// The engine-host script that removes container `$1`'s resolv.conf.
const REMOVE_RESOLV: &str = r#"rm -f "/var/lib/cua/resolv/$1.conf""#;

/// The bind that mounts the resolv.conf file identified by `key` (engine host path).
pub(crate) fn resolv_bind(key: &str) -> String {
    format!("{RESOLV_DIR}/{key}.conf:{RESOLV_TARGET}")
}

/// A per-attempt resolv.conf key for a fresh create so a racing loser cannot
/// overwrite a winner's bind-mounted `/etc/resolv.conf` before HTTP 409.
pub(crate) fn resolv_key_for_fresh(name: &str, create_id: Option<&str>) -> String {
    let suffix = create_id
        .filter(|id| !id.is_empty() && id.len() <= 64 && file_name_ok(id))
        .map(str::to_string)
        .unwrap_or_else(host::unique_suffix);
    format!("{name}.{suffix}")
}

/// Extracts the resolv.conf file key (under [`RESOLV_DIR`]) from `binds`, if any.
pub(crate) fn resolv_bind_key(binds: Option<&Vec<String>>) -> Option<String> {
    let prefix = format!("{RESOLV_DIR}/");
    let suffix = format!(".conf:{RESOLV_TARGET}");
    binds?.iter().find_map(|b| {
        let key = b.strip_prefix(&prefix)?.strip_suffix(&suffix)?;
        file_name_ok(key).then(|| key.to_string())
    })
}

/// Whether `binds` mount a resolv.conf of ours.
#[cfg(test)]
pub(crate) fn has_resolv_bind(binds: Option<&Vec<String>>) -> bool {
    binds.is_some_and(|b| {
        b.iter()
            .any(|b| b.starts_with(RESOLV_DIR) && b.ends_with(&format!(":{RESOLV_TARGET}")))
    })
}

/// Removes a freshly written resolv.conf file if the container create fails or
/// is dropped before returning to the caller.
pub(crate) struct ResolvGuard {
    helper: super::snapshot::Helper,
    key: Option<String>,
}

impl ResolvGuard {
    pub(crate) fn new(helper: super::snapshot::Helper, key: String, owned: bool) -> Self {
        Self {
            helper,
            key: owned.then_some(key),
        }
    }

    pub(crate) fn disarm(&mut self) -> Option<String> {
        self.key.take()
    }

    pub(crate) async fn cleanup_now(&mut self) {
        if let Some(key) = self.key.take() {
            remove_resolv_with_helper(&self.helper, &key).await;
        }
    }
}

impl Drop for ResolvGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            let helper = self.helper.clone();
            crate::cleanup::spawn(async move {
                remove_resolv_with_helper(&helper, &key).await;
            });
        }
    }
}

async fn remove_resolv_with_helper(helper: &super::snapshot::Helper, key: &str) {
    if !file_name_ok(key) {
        return;
    }
    if let Err(e) = host_sh(helper, REMOVE_RESOLV, &[key]).await {
        tracing::debug!(resolv = key, error = %e, "could not remove a container's resolv.conf");
    }
}

/// Whether `name` is safe as a file name on the engine host.
fn file_name_ok(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// The servers a guest of `settings` is given from `ctx`: none without a
/// network.
pub(crate) fn guest_servers(
    settings: Option<&NetworkSettings>,
    ctx: &NetworkContext,
) -> Vec<IpAddr> {
    match settings {
        Some(s) if s.preset == NetworkPreset::None => Vec::new(),
        _ => ctx.resolvers.clone(),
    }
}

/// Timeout for a single read-only libpod network-inspect request.
const LIBPOD_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on a single libpod network-inspect HTTP response (bytes).
const LIBPOD_MAX_BYTES: u64 = 1024 * 1024;

/// Resolves the Linux bridge device of `net` from a Docker-compatible
/// `GET /networks/{name}` response and (for Podman) the optional
/// `network_interface` returned by `/libpod/networks/{id}/json`.
///
/// Precedence:
/// 1. `Options["com.docker.network.bridge.name"]` (Docker populates this on
///    `bridge` and on networks created with the option).
/// 2. `network_interface` from Podman's libpod inspect (authoritative on
///    Podman, including pre-existing `podman1` bridges and the default
///    `podman0` bridge, because Podman's compat inspect omits `bridge.name`).
/// 3. `Labels["ai.cua.bridge"]` written by [`tree_network_request`] alongside
///    `com.docker.network.bridge.name` (covers Podman transports where
///    `/libpod/` cannot be queried).
/// 4. On non-Podman engines, Docker's `br-<first 12 chars of Id>` convention.
///    Podman (netavark) does not use `br-<id>`, so we never fabricate it there.
pub(crate) fn bridge_device_from_inspect(
    net: &str,
    inspect: &bollard::models::NetworkInspect,
    network_interface: Option<&str>,
    is_podman: bool,
    libpod_err: Option<&str>,
) -> Result<String> {
    if inspect.driver.as_deref() != Some("bridge") {
        return Err(VmmError::Unsupported {
            backend: "container",
            op: "an egress policy on a network other than a bridge (the policy is enforced \
                 on the container's bridge port)",
        });
    }
    let non_empty = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    let dev = inspect
        .options
        .as_ref()
        .and_then(|o| o.get(OPT_BRIDGE_NAME))
        .and_then(|s| non_empty(s))
        .or_else(|| network_interface.and_then(non_empty))
        .or_else(|| {
            inspect
                .labels
                .as_ref()
                .and_then(|l| l.get(LABEL_BRIDGE))
                .and_then(|s| non_empty(s))
        })
        .or_else(|| {
            (!is_podman)
                .then(|| {
                    inspect
                        .id
                        .as_deref()
                        .filter(|id| id.len() >= 12 && id.is_ascii())
                        .map(|id| format!("br-{}", &id[..12]))
                })
                .flatten()
        })
        .ok_or_else(|| {
            if is_podman {
                let extra = libpod_err
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(": {s}"))
                    .unwrap_or_default();
                VmmError::Engine(format!(
                    "network {net}: Podman did not report a bridge interface name \
                     (neither {OPT_BRIDGE_NAME} nor libpod network_interface is available){extra}"
                ))
            } else {
                VmmError::Engine(format!("network {net} has no bridge device"))
            }
        })?;
    if !egress::valid_ifname(&dev) {
        return Err(VmmError::Engine(format!(
            "network {net}: unexpected bridge name {dev:?}"
        )));
    }
    Ok(dev)
}

/// Extracts the bridge's MAC address from [`PROBE`]'s output.
///
/// When `lazy_bridge_ok` is true (a stopped container on Podman, where netavark
/// creates the bridge interface only when the first container starts) and the
/// probe specifically reported `gw_missing=1`, returns `Ok(None)` so the
/// caller can load fail-closed rules before start and bind the real MAC once
/// the container runs. Every other failure returns a non-empty diagnostic.
pub(crate) fn bridge_mac_from_probe(
    bridge: &str,
    stdout: &str,
    stderr: &str,
    exit_code: i64,
    lazy_bridge_ok: bool,
) -> Result<Option<String>> {
    let field = |k: &str| {
        stdout
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{k}=")).map(str::trim))
            .filter(|v| !v.is_empty())
    };
    if let Some(mac) = field("gw").and_then(egress::normalize_mac) {
        return Ok(Some(mac));
    }
    if lazy_bridge_ok && field("gw_missing") == Some("1") {
        return Ok(None);
    }
    let detail = field("gw_err")
        .map(str::to_string)
        .or_else(|| {
            let s = stderr.trim();
            (!s.is_empty()).then(|| s.to_string())
        })
        .unwrap_or_else(|| {
            if exit_code != 0 {
                format!("probe exited with status {exit_code}")
            } else {
                format!("interface {bridge:?} reported no Ethernet (link/ether) address")
            }
        });
    Err(VmmError::Engine(format!(
        "could not read the MAC address of bridge {bridge} on the engine's host: {detail}"
    )))
}

fn percent_encode_segment(s: &str) -> std::result::Result<String, String> {
    if s.is_empty() || s == "." || s == ".." {
        return Err(format!("invalid network identifier {s:?}"));
    }
    if s.bytes()
        .any(|b| b < 0x20 || b == 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%'))
    {
        return Err(format!("invalid network identifier {s:?}"));
    }
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    Ok(out)
}

fn has_forbidden_http_char(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_whitespace() || c.is_ascii_control() || matches!(c, '?' | '#'))
}

fn parse_libpod_network_interface(raw: &[u8]) -> std::result::Result<Option<String>, String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "incomplete HTTP response from libpod endpoint".to_string())?;
    let (headers, body) = (&raw[..split], &raw[split + 4..]);
    let header_str = std::str::from_utf8(headers)
        .map_err(|_| "invalid HTTP headers from libpod endpoint".to_string())?;
    let status_line = header_str
        .lines()
        .next()
        .unwrap_or_default()
        .trim_end_matches('\r');
    let mut parts = status_line.split_whitespace();
    let proto = parts.next().unwrap_or_default();
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .filter(|_| proto == "HTTP/1.0" || proto == "HTTP/1.1")
        .ok_or_else(|| format!("unexpected HTTP status line from libpod: {status_line:?}"))?;
    if status != 200 {
        return Err(format!("libpod network inspect returned HTTP {status}"));
    }
    if header_str.lines().skip(1).any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        })
    }) {
        return Err("libpod endpoint returned chunked response to HTTP/1.0".to_string());
    }
    let doc: serde_json::Value = serde_json::from_slice(body)
        .map_err(|e| format!("invalid JSON from libpod network inspect: {e}"))?;
    Ok(doc
        .get("network_interface")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string))
}

async fn read_http_response<S>(mut stream: S, request: &str) -> std::result::Result<Vec<u8>, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    stream
        .take(LIBPOD_MAX_BYTES + 1)
        .read_to_end(&mut buf)
        .await
        .map_err(|e| e.to_string())?;
    if buf.len() > LIBPOD_MAX_BYTES as usize {
        return Err(format!(
            "libpod HTTP response exceeded {LIBPOD_MAX_BYTES} bytes"
        ));
    }
    Ok(buf)
}

/// Reads `network_interface` from Podman's `/v<ver>/libpod/networks/<id>/json`
/// endpoint over the engine socket. Uses `HTTP/1.0` with `Connection: close` so
/// Go's `net/http` replies without chunked transfer encoding and closes the
/// connection after the body without requiring a client write-side half-close
/// (which Go treats as a disconnect and uses to cancel the request context).
async fn libpod_network_interface(
    uri: &str,
    api_version: &str,
    net_id_or_name: &str,
) -> std::result::Result<Option<String>, String> {
    if api_version.is_empty() || !api_version.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return Err(format!("invalid libpod API version {api_version:?}"));
    }
    let encoded = percent_encode_segment(net_id_or_name)?;
    let fut = async {
        let raw = if let Some(path) = uri
            .strip_prefix("unix://")
            .or_else(|| uri.starts_with('/').then_some(uri))
        {
            #[cfg(unix)]
            {
                let req = format!(
                    "GET /v{api_version}/libpod/networks/{encoded}/json HTTP/1.0\r\n\
                     Host: d\r\n\
                     Accept: application/json\r\n\
                     Connection: close\r\n\r\n"
                );
                let stream = tokio::net::UnixStream::connect(path)
                    .await
                    .map_err(|e| e.to_string())?;
                read_http_response(stream, &req).await?
            }
            #[cfg(not(unix))]
            {
                let _ = path;
                return Err("unix sockets are not supported on this platform".to_string());
            }
        } else if let Some(rest) = uri
            .strip_prefix("tcp://")
            .or_else(|| uri.strip_prefix("http://"))
        {
            let (authority, base_path) = match rest.find('/') {
                Some(i) => (&rest[..i], rest[i..].trim_end_matches('/')),
                None => (rest, ""),
            };
            if authority.is_empty()
                || has_forbidden_http_char(authority)
                || authority.bytes().any(|b| matches!(b, b'@' | b'\\'))
            {
                return Err(format!("invalid endpoint authority in {uri:?}"));
            }
            if has_forbidden_http_char(base_path)
                || base_path.bytes().any(|b| matches!(b, b'\\' | b'%'))
                || base_path.split('/').any(|seg| seg == "..")
            {
                return Err(format!("invalid endpoint path in {uri:?}"));
            }
            let req = format!(
                "GET {base_path}/v{api_version}/libpod/networks/{encoded}/json HTTP/1.0\r\n\
                 Host: {authority}\r\n\
                 Accept: application/json\r\n\
                 Connection: close\r\n\r\n"
            );
            let stream = tokio::net::TcpStream::connect(authority)
                .await
                .map_err(|e| e.to_string())?;
            read_http_response(stream, &req).await?
        } else {
            return Err(format!(
                "cannot query libpod API over endpoint transport {uri:?}"
            ));
        };
        parse_libpod_network_interface(&raw)
    };
    tokio::time::timeout(LIBPOD_TIMEOUT, fut)
        .await
        .map_err(|_| "libpod network inspect timed out".to_string())?
}

fn libpod_lookup_targets<'a>(net: &'a str, n: &'a bollard::models::NetworkInspect) -> Vec<&'a str> {
    let mut targets = Vec::with_capacity(3);
    for candidate in [n.id.as_deref(), n.name.as_deref(), Some(net)] {
        if let Some(t) = candidate.map(str::trim).filter(|s| !s.is_empty())
            && !targets.contains(&t)
        {
            targets.push(t);
        }
    }
    targets
}

/// The engine-host script that feeds `$1` to `nft -f -`.
const APPLY: &str = r#"printf '%s' "$1" | nft -f -"#;

/// Runs `script` with `args` as root in the engine host's own network
/// namespace (the helper's chroot, then `nsenter` into pid 1's).
async fn host_sh(
    helper: &super::snapshot::Helper,
    script: &str,
    args: &[&str],
) -> Result<super::snapshot::HelperOut> {
    helper.ensure().await?;
    let mut argv = vec!["nsenter", "-t", "1", "-n", "--", "sh", "-c", script, "sh"];
    argv.extend_from_slice(args);
    helper.run(&argv, HELPER_TIMEOUT).await
}

/// Writes `text` with nft on the engine host.
async fn host_apply(helper: &super::snapshot::Helper, text: &str) -> Result<()> {
    let out = host_sh(helper, APPLY, &[text]).await?;
    if out.code != 0 {
        return Err(VmmError::Engine(format!(
            "the engine's host refused the egress rules: {}",
            out.stderr.trim()
        )));
    }
    Ok(())
}

/// Removes tables from an engine host, also after the operation that needs it
/// was cancelled.
#[derive(Clone)]
pub(crate) struct TableRemover {
    helper: super::snapshot::Helper,
    bridge_family: bool,
}

impl TableRemover {
    /// Removes nft tables of container `name` (best effort).
    pub(crate) async fn remove(&self, name: &str, tables: &[String]) {
        if tables.is_empty() {
            return;
        }
        let text: String = tables
            .iter()
            .map(|t| egress::engine_remove_for(t, self.bridge_family))
            .collect();
        if let Err(e) = host_apply(&self.helper, &text).await {
            tracing::warn!(container = name, error = %e, "could not remove a container's egress rules");
        }
    }
}

impl ContainerRuntime {
    /// [`host_sh`] on this engine's host.
    async fn engine_sh(&self, script: &str, args: &[&str]) -> Result<super::snapshot::HelperOut> {
        host_sh(&self.helper(), script, args).await
    }

    pub(crate) async fn table_remover(&self) -> TableRemover {
        TableRemover {
            helper: self.helper(),
            bridge_family: self.engine_bridge_family().await,
        }
    }

    /// The `/etc/resolv.conf` mount for a container about to be created
    /// (`None` under the old open default, which keeps Docker's own), with
    /// the servers it names. The file is keyed by `key` (per-attempt for fresh
    /// creates) and written on the engine host before the container exists, so
    /// Docker never makes a directory of the path.
    pub(crate) async fn prepare_resolv_for(
        &self,
        key: &str,
        net: Option<&NetworkSettings>,
    ) -> Result<Option<(String, Vec<IpAddr>)>> {
        if !secure() {
            return Ok(None);
        }
        if !file_name_ok(key) {
            return Err(VmmError::invalid(format!("bad container name {key:?}")));
        }
        let ctx = self.dns_context().await?;
        let servers = guest_servers(net, &ctx);
        self.write_resolv_file(key, &servers).await?;
        Ok(Some((resolv_bind(key), servers)))
    }

    /// What the engine host says about its resolvers ([`DNS_PROBE`]: only
    /// `dns=` lines of [`PROBE`] reach a context's resolvers).
    async fn dns_context(&self) -> Result<NetworkContext> {
        let out = self.engine_sh(DNS_PROBE, &[]).await?;
        Ok(context_from(&out.stdout, &[], &[], &[], &[]))
    }

    async fn write_resolv_file(&self, name: &str, servers: &[IpAddr]) -> Result<()> {
        let text = resolver::resolv_conf(servers);
        let out = self.engine_sh(WRITE_RESOLV, &[&text, name]).await?;
        if out.code != 0 {
            return Err(VmmError::Engine(format!(
                "could not write the resolv.conf of {name} on the engine's host: {}",
                out.stderr.trim()
            )));
        }
        Ok(())
    }

    /// Gives container `name` (`i`, running or about to be) `servers` to
    /// ask: its mounted file is rewritten, and a container made before
    /// there was one gets its `/etc/resolv.conf` written through an exec
    /// (best effort, once it runs).
    async fn set_guest_dns(
        &self,
        name: &str,
        id: &str,
        i: &bollard::models::ContainerInspectResponse,
        servers: &[IpAddr],
    ) -> Result<()> {
        if let Some(key) = resolv_bind_key(i.host_config.as_ref().and_then(|h| h.binds.as_ref())) {
            return self.write_resolv_file(&key, servers).await;
        }
        let running = matches!(Self::status_from(i), crate::Status::Running);
        if !running || !file_name_ok(name) {
            return Ok(());
        }
        use crate::exec::{ExecRequest, GuestExec};
        let text = resolver::resolv_conf(servers);
        let req = ExecRequest::sh(format!("cat > {RESOLV_TARGET}"))
            .stdin(text.into_bytes())
            .timeout(HELPER_TIMEOUT);
        let req = ExecRequest {
            user: Some("0".into()),
            ..req
        };
        if let Err(e) = self.exec_handle(id).exec(req).await {
            tracing::warn!(container = name, error = %e, "could not write the resolv.conf of a container made before Cua mounted one");
        }
        Ok(())
    }

    /// The bridge device of Docker/Podman network `net` (`docker0` or
    /// `podman0` for `bridge`).
    async fn bridge_device(&self, net: &str) -> Result<String> {
        let n = self
            .docker
            .inspect_network(net, None)
            .await
            .map_err(engine_err)?;
        self.resolve_bridge_device(net, &n).await
    }

    async fn resolve_bridge_device(
        &self,
        net: &str,
        n: &bollard::models::NetworkInspect,
    ) -> Result<String> {
        if n.driver.as_deref() != Some("bridge") {
            return bridge_device_from_inspect(net, n, None, false, None);
        }
        let has_option = n
            .options
            .as_ref()
            .and_then(|o| o.get(OPT_BRIDGE_NAME))
            .is_some_and(|s| !s.trim().is_empty());
        let (is_podman, network_interface, libpod_err) = if has_option {
            (false, None, None)
        } else if let Some(ver) = self.podman_api_version().await {
            let mut iface = None;
            let mut err = None;
            for target in libpod_lookup_targets(net, n) {
                match libpod_network_interface(&self.endpoint.uri, ver, target).await {
                    Ok(found) => {
                        iface = found;
                        err = None;
                        break;
                    }
                    Err(e) => {
                        let retryable =
                            e.contains("HTTP 404") || e.starts_with("invalid network identifier");
                        tracing::debug!(
                            network = net,
                            target,
                            error = %e,
                            "libpod network inspect failed"
                        );
                        err = Some(e);
                        if !retryable {
                            break;
                        }
                    }
                }
            }
            (true, iface, err)
        } else {
            (false, None, None)
        };
        bridge_device_from_inspect(
            net,
            n,
            network_interface.as_deref(),
            is_podman,
            libpod_err.as_deref(),
        )
    }

    /// Read-only doctor check: when the default `bridge` network exists,
    /// confirms its host bridge interface can be resolved (for example via
    /// Podman's libpod API). Returns `Some(reason)` on failure.
    pub(crate) async fn bridge_diagnostic(&self) -> Option<String> {
        let Ok(n) = self.docker.inspect_network(DEFAULT_NETWORK, None).await else {
            return None;
        };
        if n.driver.as_deref() != Some("bridge") {
            return None;
        }
        self.resolve_bridge_device(DEFAULT_NETWORK, &n)
            .await
            .err()
            .map(|e| e.to_string())
    }

    fn host_route_subnets(&self) -> Vec<Net> {
        #[cfg(target_os = "linux")]
        {
            let local_socket =
                self.endpoint.uri.starts_with("unix://") || self.endpoint.uri.starts_with('/');
            if self.endpoint.kind == super::EngineKind::NativeLinux && local_socket {
                return std::fs::read_to_string("/proc/net/route")
                    .map(|s| parse_proc_net_route(&s))
                    .unwrap_or_default();
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = self;
        Vec::new()
    }

    /// The Docker network of `tree` (for container `name`), created when
    /// missing (a bridge with inter-container traffic on: the tree's members
    /// reach each other directly).
    pub(crate) async fn ensure_tree_network_for(&self, name: &str, tree: &str) -> Result<String> {
        let home_tag = super::home_tag();
        let net = tree_network(&home_tag, tree);
        let total = total_tree_subnets(TREE_SUBNET_POOLS, TREE_SUBNET_PREFIX);
        let plan = TreeSubnetPlan {
            pools: TREE_SUBNET_POOLS,
            prefix: TREE_SUBNET_PREFIX,
            start_index: tree_subnet_start_index(&net, total),
            max_attempts: TREE_SUBNET_MAX_ATTEMPTS,
        };
        self.ensure_tree_network_with_plan(name, tree, &home_tag, plan)
            .await
    }

    async fn ensure_tree_network_with_plan(
        &self,
        name: &str,
        tree: &str,
        home_tag: &str,
        plan: TreeSubnetPlan<'_>,
    ) -> Result<String> {
        let net = tree_network(home_tag, tree);
        if self.docker.inspect_network(&net, None).await.is_ok() {
            return Ok(net);
        }
        // A new tree takes an address pool: give back those of trees nobody is on first.
        let freed = self.prune_empty_tree_networks().await;
        if freed > 0 {
            tracing::info!(freed, "removed tree networks no container was on");
        }
        let total_slots = total_tree_subnets(plan.pools, plan.prefix);
        if total_slots == 0 {
            return Err(VmmError::Engine(format!(
                "could not create the network of {name}'s tree ({net}): \
                 no candidate tree subnets configured"
            )));
        }
        let host_routes = self.host_route_subnets();
        let mut rejected: Vec<Net> = Vec::new();
        let mut cursor = plan.start_index % total_slots;
        let max_attempts = plan.max_attempts.max(1);
        for attempt in 0..max_attempts {
            let listed = self.docker.list_networks(None).await.map_err(|e| {
                VmmError::Engine(format!(
                    "could not list networks for {name}'s tree ({net}): {e}"
                ))
            })?;
            let mut used = collect_network_subnets(&listed);
            used.extend_from_slice(&host_routes);
            used.extend_from_slice(&rejected);
            let Some((idx, subnet, lease)) =
                claim_tree_subnet(&self.endpoint.uri, &used, plan.pools, plan.prefix, cursor)
            else {
                return Err(VmmError::Engine(format!(
                    "could not create the network of {name}'s tree ({net}): \
                     all {total_slots} candidate tree subnets are in use"
                )));
            };
            let req = tree_network_request(&net, tree, home_tag, subnet);
            match self.docker.create_network(req).await {
                Ok(_) => {
                    note_made(&net);
                    drop(lease);
                    return Ok(net);
                }
                Err(e) => {
                    drop(lease);
                    // Another start made this same tree network first.
                    if self.docker.inspect_network(&net, None).await.is_ok() {
                        note_made(&net);
                        return Ok(net);
                    }
                    if is_subnet_overlap_error(&e) && attempt + 1 < max_attempts {
                        tracing::debug!(
                            network = %net,
                            subnet = %subnet.cidr(),
                            attempt = attempt + 1,
                            error = %e,
                            "tree network subnet overlapped; retrying with another subnet"
                        );
                        rejected.push(subnet);
                        cursor = (idx + TREE_SUBNET_RETRY_STRIDE) % total_slots;
                        continue;
                    }
                    return Err(VmmError::Engine(format!(
                        "could not create the network of {name}'s tree ({net}): {e}"
                    )));
                }
            }
        }
        unreachable!("loop always returns on or before the last attempt")
    }

    /// Removes every tree network of this home that no container is on. A container can be removed on paths that never
    /// reach [`Self::unpolice`] (a warm-pool member, a failed start, a delete after a crash), and each tree holds an address
    /// pool of the engine's few: 26 leaked ones made the next "create two child Spaces" fail with "all predefined address
    /// pools have been fully subnetted". Run before a new tree network is made.
    pub(crate) async fn prune_empty_tree_networks(&self) -> usize {
        let filters = [(
            "label".to_string(),
            vec![format!("ai.cua.home={}", super::home_tag())],
        )]
        .into_iter()
        .collect();
        let listed = self
            .docker
            .list_networks(Some(bollard::query_parameters::ListNetworksOptions {
                filters: Some(filters),
            }))
            .await
            .unwrap_or_default();
        let mut removed = 0;
        for name in listed.into_iter().filter_map(|n| n.name) {
            if !name.starts_with(TREE_NETWORK_PREFIX) {
                continue;
            }
            let Ok(n) = self.docker.inspect_network(&name, None).await else {
                continue;
            };
            // A network this process just made for a start in flight has no container yet: leave it.
            if recently_made(&name) {
                continue;
            }
            // Unknown (the engine did not answer) counts as in use: a kept network costs an address pool, a removed one
            // costs a Space its start.
            let endpoints = n.containers.as_ref().map_or(0, |c| c.len());
            let Some(attached) = self.containers_attached(&name, n.id.as_deref()).await else {
                continue;
            };
            if !network_unused(endpoints, attached) {
                continue;
            }
            if self.docker.remove_network(&name).await.is_ok() {
                removed += 1;
            }
        }
        removed
    }

    /// Removes the Docker network of tree `tree` once no container is on
    /// it (its last member was deleted).
    pub(crate) async fn drop_tree_network_if_empty(&self, tree: &str) {
        let net = tree_network(&super::home_tag(), tree);
        let Ok(n) = self.docker.inspect_network(&net, None).await else {
            return;
        };
        let endpoints = n.containers.as_ref().map_or(0, |c| c.len());
        let Some(attached) = self.containers_attached(&net, n.id.as_deref()).await else {
            return;
        };
        if network_unused(endpoints, attached)
            && let Err(e) = self.docker.remove_network(&net).await
        {
            tracing::debug!(network = %net, error = %e, "could not remove an empty tree network");
        }
    }

    /// How many containers, stopped ones included, are attached to network `net`; `None` when the engine does not answer.
    /// The network's own endpoint list is empty for a stopped container, so it cannot answer this.
    async fn containers_attached(&self, net: &str, id: Option<&str>) -> Option<usize> {
        let filters = [("network".to_string(), vec![id.unwrap_or(net).to_string()])]
            .into_iter()
            .collect();
        self.docker
            .list_containers(Some(bollard::query_parameters::ListContainersOptions {
                all: true,
                filters: Some(filters),
                ..Default::default()
            }))
            .await
            .ok()
            .map(|rows| rows.len())
    }

    /// Reattaches stopped container `name` when a tree network it was on no longer exists. Best effort: a container that
    /// cannot be repaired here still gets the error its start gives.
    async fn repair_missing_tree_network(&self, name: &str, id: &str) {
        let Ok(Some(i)) = self.inspect(id).await else {
            return;
        };
        if Self::status_from(&i) == crate::Status::Running {
            return;
        }
        let on_missing = futures::future::join_all(
            i.network_settings
                .and_then(|n| n.networks)
                .unwrap_or_default()
                .into_keys()
                .filter(|n| n.starts_with(TREE_NETWORK_PREFIX))
                .map(|n| async move { self.docker.inspect_network(&n, None).await.is_err() }),
        )
        .await
        .into_iter()
        .any(|gone| gone);
        if on_missing && let Err(e) = self.reattach_tree_network(name, id).await {
            tracing::warn!(container = name, error = %e, "could not put a Space back on its tree network");
        }
    }

    /// Puts stopped container `name` back on its tree's network after that network was removed under it: makes the
    /// network when missing, clears the container's stale endpoint, and attaches it again with its own MAC and alias.
    /// The network is looked up by `name`; the engine is only told the verified container `id`.
    async fn reattach_tree_network(&self, name: &str, id: &str) -> Result<()> {
        // Its own MAC, which its label and its rules name.
        let mac = match self.inspect(id).await?.as_ref().and_then(labelled_mac) {
            Some(mac) => mac,
            None => egress::new_engine_mac()?,
        };
        let cfg = self
            .mac_config(name, &tree_of(name)?, &mac)
            .await?
            .ok_or_else(|| VmmError::Engine(format!("{name} has no network to return to")))?;
        let (net, endpoint) = cfg
            .endpoints_config
            .and_then(|m| m.into_iter().next())
            .ok_or_else(|| VmmError::Engine(format!("{name} has no network to return to")))?;
        // Force: the container still names the old network by id, which the engine no longer has.
        let _ = self
            .docker
            .disconnect_network(
                &net,
                bollard::models::NetworkDisconnectRequest {
                    container: id.to_string(),
                    force: Some(true),
                },
            )
            .await;
        self.docker
            .connect_network(
                &net,
                bollard::models::NetworkConnectRequest {
                    container: id.to_string(),
                    endpoint_config: Some(endpoint),
                },
            )
            .await
            .map_err(engine_err)
    }

    /// The `NetworkingConfig` that puts container `name` of tree `tree` on the
    /// network it belongs on with MAC `mac`: its tree's network under the
    /// secure default (an error when it can't be made: never an open
    /// container), else the engine's default bridge (`None` when the engine
    /// has none: such an engine refuses policies). It reads no record kept
    /// for `name`, so a fresh create persists nothing before it won the name.
    pub(crate) async fn mac_config(
        &self,
        name: &str,
        tree: &str,
        mac: &str,
    ) -> Result<Option<bollard::models::NetworkingConfig>> {
        let net = if secure() {
            self.ensure_tree_network_for(name, tree).await?
        } else {
            let Ok(n) = self.docker.inspect_network(DEFAULT_NETWORK, None).await else {
                return Ok(None);
            };
            if n.driver.as_deref() != Some("bridge") {
                return Ok(None);
            }
            DEFAULT_NETWORK.to_string()
        };
        // On its tree's network, its tree reaches it by name too:
        // `<space>.<tree>` (crate::tree::member_name).
        let aliases = secure().then(|| vec![tree_alias(name, tree)]);
        let endpoint = bollard::models::EndpointSettings {
            mac_address: Some(mac.to_string()),
            aliases,
            ..Default::default()
        };
        Ok(Some(bollard::models::NetworkingConfig {
            endpoints_config: Some([(net, endpoint)].into_iter().collect()),
        }))
    }

    /// The subnets and gateways of Docker network `net`.
    async fn subnets(&self, net: &str) -> (Vec<Net>, Vec<IpAddr>) {
        let Ok(n) = self.docker.inspect_network(net, None).await else {
            return (vec![], vec![]);
        };
        let configs = n.ipam.and_then(|i| i.config).unwrap_or_default();
        let nets = configs
            .iter()
            .filter_map(|c| c.subnet.as_deref())
            .filter_map(|s| Net::parse(s).ok())
            .collect();
        let gws = configs
            .iter()
            .filter_map(|c| c.gateway.as_deref())
            .filter_map(|g| g.parse().ok())
            .collect();
        (nets, gws)
    }

    /// The subnets of every other tree's network on this engine, and of its
    /// default bridge: Spaces there are blocked.
    async fn other_tree_subnets(&self, own: &str) -> Vec<Net> {
        let filters = [("label".to_string(), vec![LABEL_TREE.to_string()])]
            .into_iter()
            .collect();
        let mut names: Vec<String> = self
            .docker
            .list_networks(Some(bollard::query_parameters::ListNetworksOptions {
                filters: Some(filters),
            }))
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|n| n.name)
            .filter(|n| n != own)
            .collect();
        if own != DEFAULT_NETWORK {
            names.push(DEFAULT_NETWORK.to_string());
        }
        let mut out = Vec::new();
        for n in names {
            out.extend(self.subnets(&n).await.0);
        }
        out
    }

    /// Where container `i`'s rules go: its network, MAC and address, its
    /// bridge port when it runs (`running`), the bridge and its MAC.
    async fn engine_target(
        &self,
        i: &bollard::models::ContainerInspectResponse,
        running: bool,
        known: Option<&HostFacts>,
    ) -> Result<(EngineTarget, NetworkContext, Option<HostFacts>)> {
        let name = i
            .name
            .as_deref()
            .unwrap_or_default()
            .trim_start_matches('/')
            .to_string();
        let mode = i
            .host_config
            .as_ref()
            .and_then(|h| h.network_mode.clone())
            .unwrap_or_default();
        let nets = i
            .network_settings
            .as_ref()
            .and_then(|n| n.networks.clone())
            .unwrap_or_default();
        let unsupported = |op: &'static str| VmmError::Unsupported {
            backend: "container",
            op,
        };
        if mode == "host" || mode == "none" || mode.starts_with("container:") {
            return Err(unsupported(
                "an egress policy on a container without a network of its own (host, none or \
                 another container's)",
            ));
        }
        if nets.len() != 1 {
            return Err(unsupported(
                "an egress policy on a container on several networks (the policy is enforced \
                 on its one bridge port)",
            ));
        }
        let (net, ep) = nets.into_iter().next().expect("one network");
        let label_mac = labelled_mac(i);
        let mac = rules_mac(ep.mac_address.as_deref(), label_mac.as_deref(), running).ok_or_else(
            || {
                VmmError::other(format!(
                    "container {name} has no MAC address on {net} yet; start it once, or \
                     recreate it"
                ))
            },
        )?;
        let bridge = self.bridge_device(&net).await?;
        let pid = if running {
            i.state.as_ref().and_then(|s| s.pid).unwrap_or(0)
        } else {
            0
        };
        let out = match known.filter(|k| k.bridge == bridge) {
            // The same start's earlier pass read the host: only the port is new.
            Some(k) => {
                let mut port = if pid != 0 {
                    self.engine_sh(PORT_PROBE, &[&pid.to_string()]).await?
                } else {
                    super::snapshot::HelperOut {
                        code: 0,
                        stdout: String::new(),
                        stderr: String::new(),
                    }
                };
                port.stdout = k.with_port(&port.stdout);
                port
            }
            None => self.engine_sh(PROBE, &[&bridge, &pid.to_string()]).await?,
        };
        let field = |k: &str| {
            out.stdout
                .lines()
                .find_map(|l| l.strip_prefix(&format!("{k}=")).map(str::to_string))
        };
        if field("nft").as_deref() == Some("missing") {
            return Err(VmmError::missing(
                "nft (nftables) on the container engine's host",
                "install nftables where the engine runs (Ubuntu: sudo apt-get install nftables); \
                 egress policies are enforced there",
            ));
        }
        let EngineCaps { bridge_family, fib } = self.engine_caps().await;
        let host_addrs: Vec<std::net::IpAddr> = out
            .stdout
            .lines()
            .filter_map(|l| l.strip_prefix("addr="))
            .filter_map(|a| a.split('/').next()?.parse().ok())
            .collect();
        // Podman (netavark) creates the kernel bridge lazily when the first
        // container starts on the network and removes it when the last stops.
        // Only check `is_podman()` on that miss so healthy Docker starts add no
        // extra RPC.
        let lazy_bridge_ok = !running
            && field("gw")
                .as_deref()
                .and_then(egress::normalize_mac)
                .is_none()
            && field("gw_missing").as_deref() == Some("1")
            && self.is_podman().await;
        let gateway_mac =
            bridge_mac_from_probe(&bridge, &out.stdout, &out.stderr, out.code, lazy_bridge_ok)?;
        // On Podman (netavark), a lazy bridge does not exist until the
        // container starts (`gateway_mac` is `None`), so skip caching so the
        // post-start pass runs a full probe for the new bridge's MAC and host
        // addresses.
        let facts = gateway_mac
            .is_some()
            .then(|| HostFacts::of(&bridge, &out.stdout));
        let port = if running {
            let veth = field("veth")
                .filter(|v| egress::valid_ifname(v))
                .ok_or_else(|| {
                    let detail = field("veth_err")
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            let s = out.stderr.trim();
                            (!s.is_empty()).then(|| s.to_string())
                        })
                        .unwrap_or_else(|| "no matching host veth found for eth0".to_string());
                    VmmError::Engine(format!(
                        "could not find the bridge port of container {name} on the engine's \
                         host: {detail}"
                    ))
                })?;
            Some(BridgePort {
                veth,
                ipv4: ep
                    .ip_address
                    .as_deref()
                    .and_then(|a| a.parse::<Ipv4Addr>().ok()),
            })
        } else {
            None
        };
        let tree_net = net.starts_with(TREE_NETWORK_PREFIX);
        let ctx = if secure() {
            let (subnets, gateways) = self.subnets(&net).await;
            context_from(
                &out.stdout,
                &gateways,
                // The tree's own bridge: its members. The default bridge is
                // shared, so it has none.
                if tree_net { &subnets } else { &[] },
                &self.other_tree_subnets(&net).await,
                &crate::network::daemon_ports(),
            )
        } else {
            NetworkContext::default()
        };
        Ok((
            EngineTarget {
                table: egress::engine_table(&mac),
                bridge,
                gateway_mac,
                mac,
                port,
                isolate_l2: !tree_net,
                bridge_family,
                fib,
                host_addrs,
            },
            ctx,
            facts,
        ))
    }

    /// Whether the engine host's kernel has the nftables `bridge` family
    /// (true when it cannot be told: the rules are then written as before).
    async fn engine_bridge_family(&self) -> bool {
        self.engine_caps().await.bridge_family
    }

    /// What the engine host's nftables supports: asked once per
    /// [`CAPS_TTL`], not on every create (an answer that did not come back
    /// whole is not kept).
    pub(crate) async fn engine_caps(&self) -> EngineCaps {
        let mut held = self.engine_caps.lock().await;
        if let Some((at, caps)) = *held
            && at.elapsed() < CAPS_TTL
        {
            return caps;
        }
        match self.engine_sh(CAPS_PROBE, &[]).await {
            Ok(o) => match EngineCaps::parse(&o.stdout) {
                Some(caps) => {
                    *held = Some((std::time::Instant::now(), caps));
                    caps
                }
                None => EngineCaps::UNKNOWN,
            },
            Err(_) => EngineCaps::UNKNOWN,
        }
    }

    /// Writes `text` with nft on the engine host.
    async fn engine_apply(&self, text: &str) -> Result<()> {
        host_apply(&self.helper(), text).await
    }

    /// Writes `policy` for container `name` (`id`) on the engine host (keyed by
    /// its MAC; bound to its bridge port as well when it runs) and keeps it.
    pub(crate) async fn police(&self, name: &str, id: &str, policy: &EgressPolicy) -> Result<()> {
        self.police_with(name, id, policy, None, &mut Record::Named)
            .await
            .map(|_| ())
    }

    /// [`Self::police`]; with `known` (what the pass just before it in the
    /// same start read), the engine host is not probed again on the same bridge
    /// and a mounted resolv.conf, written by that pass, is not rewritten. It
    /// returns `Some` with what it read of the host once the bridge's MAC is
    /// available, for such a following pass. The settings come from `record`,
    /// the table it names is replaced, and what was written is kept there.
    async fn police_with(
        &self,
        name: &str,
        id: &str,
        policy: &EgressPolicy,
        known: Option<&HostFacts>,
        record: &mut Record<'_>,
    ) -> Result<Option<HostFacts>> {
        let legacy = egress::check(crate::BackendKind::Container, policy)?;
        let i = self
            .inspect(id)
            .await?
            .ok_or_else(|| VmmError::NotFound(name.into()))?;
        let previous_kept = record.get(name)?;
        let previous = previous_kept.as_ref().and_then(|k| k.table.clone());
        let network = settings_from(previous_kept.as_ref());
        if network.is_none() && !legacy.blocks_anything() {
            // Nothing to filter: remove what was there.
            if let Some(t) = &previous {
                let family = self.engine_bridge_family().await;
                self.engine_apply(&egress::engine_remove_for(t, family))
                    .await?;
            }
            let k = Kept {
                policy: policy.clone(),
                table: None,
                ..previous_kept.unwrap_or_default()
            };
            return record.put(name, k).map(|_| None);
        }
        let running = matches!(
            Self::status_from(&i),
            crate::Status::Running | crate::Status::Paused
        );
        let (target, ctx, facts) = self.engine_target(&i, running, known).await?;
        // The earlier pass wrote a mounted file; a container with none gets
        // its resolv.conf written through an exec, which needs it running.
        let written = known.is_some_and(|k| k.bridge == target.bridge)
            && resolv_bind_key(i.host_config.as_ref().and_then(|h| h.binds.as_ref())).is_some();
        if secure() && !written {
            let servers = guest_servers(network.as_ref(), &ctx);
            self.set_guest_dns(name, id, &i, &servers).await?;
        }
        let rules = match &network {
            Some(s) => crate::network::compile_mode(s, &ctx, Mode::Secure)?,
            None => legacy,
        };
        if !target.bridge_family {
            if !rules.user_rules_in_tree().is_empty() {
                return Err(VmmError::Engine(egress::NO_BRIDGE_FAMILY.into()));
            }
            tracing::warn!(container = name, "{}", egress::BRIDGE_FAMILY_LIMITS);
        }
        let mut text = String::new();
        if let Some(t) = previous.as_ref().filter(|t| **t != target.table) {
            text.push_str(&egress::engine_remove_for(t, target.bridge_family));
        }
        text.push_str(&egress::engine_ruleset(&target, &rules));
        if let Err(e) = self.engine_apply(&text).await {
            // A deny inside the tree needs the kernel's bridge conntrack:
            // say so plainly when that is what the host lacks.
            if !rules.user_rules_in_tree().is_empty()
                && self
                    .engine_apply(egress::BRIDGE_CONNTRACK_PROBE)
                    .await
                    .is_err()
            {
                return Err(VmmError::Engine(egress::NO_BRIDGE_CONNTRACK.into()));
            }
            return Err(e);
        }
        record.put(
            name,
            Kept {
                policy: policy.clone(),
                // The label's, which its removal will name.
                mac: labelled_mac(&i).or(Some(target.mac)),
                table: Some(target.table),
                network: network.or(previous_kept.as_ref().and_then(|k| k.network.clone())),
                tree: previous_kept.and_then(|k| k.tree),
                // The `inet` chain's drops, then the bridge's tree chain's.
                drop_labels: egress::drop_labels(&rules)
                    .into_iter()
                    .chain(egress::tree_drop_labels(&rules))
                    .collect(),
            },
        )?;
        Ok(facts)
    }

    /// What container `name` tried to reach and its rules refused: the
    /// counters of its drop rules on the engine host (by rule, so the
    /// destination is the rule's network).
    pub(crate) async fn blocked(&self, name: &str) -> Result<Vec<egress::NetworkEvent>> {
        let Some(k) = kept(name)? else {
            return Ok(vec![]);
        };
        let Some(table) = k.table else {
            return Ok(vec![]);
        };
        let out = self
            .engine_sh(r#"nft -j list chain inet "$1" verdict"#, &[&table])
            .await?;
        if out.code != 0 {
            // No table (yet): nothing counted.
            return Ok(vec![]);
        }
        let mut counts = egress::nft_drop_counters(&out.stdout);
        // Its denies of members of its own tree, on the bridge (when it has
        // any): their counters follow, as their labels do.
        if k.drop_labels.len() > counts.len() {
            let tree = self
                .engine_sh(r#"nft -j list chain bridge "$1" tree"#, &[&table])
                .await?;
            if tree.code == 0 {
                counts.extend(egress::nft_drop_counters(&tree.stdout));
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Ok(egress::merge_events(egress::stamp_counted(
            name,
            egress::drop_events(&k.drop_labels, &counts),
            now,
        )))
    }

    /// Removes the rules of the container created with MAC `mac` from the
    /// engine host and forgets the policy kept for `name` (the container is
    /// gone), unless a new container has the name, and so the record, by now.
    /// Its resolv.conf is removed only when a file key is given
    /// (`resolv_key`): the removal goes through the helper, which must not be
    /// started for a file that was never written.
    pub(crate) async fn unpolice(&self, name: &str, mac: Option<&str>, resolv_key: Option<&str>) {
        // One that cannot be read goes with its container, like none.
        let read = kept(name);
        let unknown = read.is_err();
        let record = read.ok().flatten();
        let ours = record.as_ref().is_none_or(|k| k.belongs_to(mac));
        let mut tables: Vec<String> = Vec::new();
        if ours {
            tables.extend(record.as_ref().and_then(|k| k.table.clone()));
        }
        // Under the secure default every container has rules, also one whose
        // record does not say so (or cannot be read).
        if secure() || !ours || unknown {
            tables.extend(mac.map(egress::engine_table));
        }
        tables.dedup();
        if !tables.is_empty() {
            self.table_remover().await.remove(name, &tables).await;
        }
        if let Some(key) = resolv_key {
            remove_resolv_with_helper(&self.helper(), key).await;
        }
        if !ours {
            return;
        }
        let tree = tree_of_from(name, record.as_ref());
        egress::forget_counted(name);
        forget_unchanged(name, record.as_ref());
        // Its tree's network goes with the tree's last member.
        if let Ok(tree) = tree {
            self.drop_tree_network_if_empty(&tree).await;
        }
    }

    /// Whether stopped container `i` must be recreated before it may start
    /// under the policy kept for it: it lacks its own MAC or still has
    /// `CAP_NET_RAW`.
    pub(crate) fn needs_recreate(
        &self,
        name: &str,
        i: &bollard::models::ContainerInspectResponse,
    ) -> Result<bool> {
        if !blocks(name)? {
            return Ok(false);
        }
        let labelled = labelled_mac(i);
        let running = matches!(
            Self::status_from(i),
            crate::Status::Running | crate::Status::Paused
        );
        let configured = rules_mac(
            i.network_settings
                .as_ref()
                .and_then(|n| n.networks.as_ref())
                .and_then(|n| n.values().next())
                .and_then(|e| e.mac_address.as_deref()),
            labelled.as_deref(),
            running,
        );
        let raw_dropped = i
            .host_config
            .as_ref()
            .and_then(|h| h.cap_drop.as_ref())
            .is_some_and(|c| c.iter().any(|x| x.trim_start_matches("CAP_") == "NET_RAW"));
        let networks: Vec<String> = i
            .network_settings
            .as_ref()
            .and_then(|n| n.networks.as_ref())
            .map(|n| n.keys().cloned().collect())
            .unwrap_or_default();
        // Under the secure default it must be on its tree's network.
        let expected = match secure() {
            true => Some(tree_network(&super::home_tag(), &tree_of(name)?)),
            false => None,
        };
        Ok(must_recreate(
            expected.as_deref(),
            &networks,
            labelled.as_deref(),
            configured.as_deref(),
            raw_dropped,
        ))
    }

    /// Starts container `name` under the policy kept for it. The policy is
    /// kept by `name`; every engine call goes to `id`, the container the
    /// caller verified or created, never to whatever holds the name now. The rules are
    /// written (keyed by its MAC) before it starts and bound to its bridge
    /// port once it runs. A container whose rules cannot be written does
    /// not start, and one whose port cannot be bound is killed.
    pub(crate) async fn start_policed(&self, name: &str, id: &str) -> Result<()> {
        self.start_with(name, id, Record::Named).await
    }

    /// [`Self::start_policed`] for container `id` that is to replace the one of
    /// sandbox `name`: its record is `held` in memory. The record on disk and the
    /// rules on the engine host stay the other container's, which something may
    /// start at any time until it is replaced ([`take_over`]).
    pub(crate) async fn start_replacement(
        &self,
        name: &str,
        id: &str,
        held: &mut Option<Kept>,
    ) -> Result<()> {
        self.start_with(name, id, Record::Held(held)).await
    }

    async fn start_with(&self, name: &str, id: &str, mut record: Record<'_>) -> Result<()> {
        let policy = enforced(record.get(name)?.as_ref());
        // A Space stopped while its tree network was removed (#9621) must get one back before anything looks at it.
        if secure() {
            self.repair_missing_tree_network(name, id).await;
        }
        let mut known = match &policy {
            Some(p) => self.police_with(name, id, p, None, &mut record).await?,
            None => None,
        };
        if let Err(e) = self.docker.start_container(id, None).await {
            // A Space stopped while its network was removed (#9621): put it back on a network and start it again,
            // rather than leaving it unstartable.
            if !is_missing_network(&e.to_string()) {
                return Err(engine_err(e));
            }
            tracing::warn!(
                container = name,
                "its network is gone; attaching it to a new one"
            );
            self.reattach_tree_network(name, id).await?;
            // The network was recreated (possibly keeping the same pinned
            // bridge name with a new MAC), so re-probe on the pass below.
            known = None;
            self.docker
                .start_container(id, None)
                .await
                .map_err(engine_err)?;
        }
        // Bound to its port now that it runs, from what the pass above read
        // of the engine host a moment ago.
        if let Some(p) = &policy
            && let Err(e) = self
                .police_with(name, id, p, known.as_ref(), &mut record)
                .await
        {
            let _ = self
                .docker
                .kill_container(id, None::<bollard::query_parameters::KillContainerOptions>)
                .await;
            return Err(e);
        }
        self.fix_gvisor_dns(name, id).await;
        Ok(())
    }

    /// Gives a gVisor container a resolver that answers.
    ///
    /// On a user-defined network (every tree's, under the secure default)
    /// Docker points the container at its embedded resolver, 127.0.0.11, which
    /// gVisor's network stack cannot reach: every lookup by name is refused,
    /// so nothing in the Space can `git clone` or install. The engine host's
    /// own resolvers are reachable (the egress rules allow them on port 53),
    /// so the container's resolv.conf is rewritten to name them. Best effort:
    /// a container that keeps the embedded resolver is as it was before.
    async fn fix_gvisor_dns(&self, name: &str, id: &str) {
        let Some(hc) = self
            .docker
            .inspect_container(id, None)
            .await
            .ok()
            .and_then(|i| i.host_config)
        else {
            return;
        };
        // Cua's own resolv.conf is mounted: it never names the embedded resolver.
        if hc.runtime.as_deref() != Some("runsc") || resolv_bind_key(hc.binds.as_ref()).is_some() {
            return;
        }
        let Ok(current) = self.exec_capture(id, &["cat", "/etc/resolv.conf"]).await else {
            return;
        };
        if !uses_embedded_resolver(&current) {
            return;
        }
        let Ok(probe) = self.engine_sh(DNS_PROBE, &[]).await else {
            return;
        };
        let resolvers: Vec<IpAddr> = probe
            .stdout
            .lines()
            .filter_map(|l| l.strip_prefix("dns=").and_then(|v| v.trim().parse().ok()))
            .filter(|ip: &IpAddr| !ip.is_loopback())
            .collect();
        let Some(text) = resolv_conf_for(&resolvers) else {
            tracing::warn!(
                container = name,
                "no engine resolver to give a gVisor container"
            );
            return;
        };
        let write = format!(
            "printf '%s' '{}' > /etc/resolv.conf",
            text.replace('\'', "")
        );
        if let Err(e) = self
            .exec_capture_as(id, &["sh", "-c", &write], Some("0"))
            .await
        {
            tracing::warn!(
                container = name,
                "could not set the container's resolver: {e}"
            );
        }
    }
}

/// Whether a resolv.conf names only Docker's embedded resolver.
pub(crate) fn uses_embedded_resolver(resolv_conf: &str) -> bool {
    let names: Vec<&str> = resolv_conf
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .map(str::trim)
        .collect();
    !names.is_empty() && names.iter().all(|n| *n == "127.0.0.11")
}

/// The resolv.conf that names `resolvers` (none: nothing to write).
pub(crate) fn resolv_conf_for(resolvers: &[IpAddr]) -> Option<String> {
    if resolvers.is_empty() {
        return None;
    }
    let mut out = String::new();
    for r in resolvers.iter().take(3) {
        out.push_str(&format!("nameserver {r}\n"));
    }
    out.push_str("options ndots:0\n");
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gvisor_container_is_given_the_engine_hosts_resolvers() {
        let embedded = "# Generated by Docker\nnameserver 127.0.0.11\noptions ndots:0\n";
        assert!(uses_embedded_resolver(embedded));
        assert!(!uses_embedded_resolver("nameserver 192.168.5.1\n"));
        assert!(!uses_embedded_resolver(
            "nameserver 127.0.0.11\nnameserver 1.1.1.1\n"
        ));
        assert!(!uses_embedded_resolver(""));
        let ips: Vec<IpAddr> = vec!["192.168.5.1".parse().unwrap(), "1.1.1.1".parse().unwrap()];
        assert_eq!(
            resolv_conf_for(&ips).as_deref(),
            Some("nameserver 192.168.5.1\nnameserver 1.1.1.1\noptions ndots:0\n")
        );
        assert!(resolv_conf_for(&[]).is_none());
    }

    #[test]
    fn the_probe_and_apply_scripts_take_their_arguments_positionally() {
        // Nothing of the caller's is pasted into the scripts: names and
        // the ruleset arrive as $1/$2.
        assert!(PROBE.contains(r#"br="$1"; pid="$2""#));
        assert!(APPLY.contains(r#""$1""#));
    }

    #[test]
    fn a_fork_apart_leaves_its_sources_tree() {
        let child = Kept {
            policy: EgressPolicy::default(),
            mac: Some("02:00:00:00:00:01".into()),
            table: Some("t".into()),
            network: Some(NetworkSettings::default()),
            tree: Some("local:root".into()),
            drop_labels: vec![("a".into(), "b".into())],
        };
        let same = child.clone().copied(false);
        assert_eq!(tree_of_from("fork", Some(&same)).unwrap(), "local:root");
        let apart = child.copied(true);
        assert_eq!(apart.tree, None);
        assert_eq!(
            tree_of_from("fork", Some(&apart)).unwrap(),
            tree_of_from("fork", None).unwrap()
        );
        assert!(apart.network.is_some(), "the network settings stay");
        assert!(apart.table.is_none());
        assert!(apart.mac.is_none(), "the copy is another container");
    }

    #[test]
    fn one_network_per_tree() {
        assert_eq!(tree_alias("worker_1", "local:Swarm"), "worker-1.swarm");
        assert_eq!(
            tree_alias("swarm", "swarm"),
            "swarm.swarm",
            "a top-level Space"
        );
        let a = tree_network("home1", "local:root");
        assert_eq!(a, tree_network("home1", "local:root"));
        assert!(a.starts_with(TREE_NETWORK_PREFIX));
        assert_eq!(a.len(), TREE_NETWORK_PREFIX.len() + 12);
        assert_ne!(a, tree_network("home1", "local:other"));
        assert_ne!(a, tree_network("home2", "local:root"), "per cua home");
    }

    #[test]
    fn a_container_off_its_tree_network_is_recreated() {
        let net = "cua-t-0123456789ab".to_string();
        let mac = Some("02:aa:bb:cc:dd:ee");
        // Right network, MAC and capabilities: kept.
        assert!(!must_recreate(
            Some(&net),
            std::slice::from_ref(&net),
            mac,
            mac,
            true
        ));
        // On the default bridge (made before the secure default): recreated.
        assert!(must_recreate(
            Some(&net),
            &["bridge".into()],
            mac,
            mac,
            true
        ));
        // Still has NET_RAW, or its MAC differs, or has none: recreated.
        assert!(must_recreate(
            Some(&net),
            std::slice::from_ref(&net),
            mac,
            mac,
            false
        ));
        assert!(must_recreate(
            Some(&net),
            std::slice::from_ref(&net),
            mac,
            Some("02:00:00:00:00:01"),
            true
        ));
        assert!(must_recreate(None, &["bridge".into()], None, None, true));
        // The old default: any network will do.
        assert!(!must_recreate(None, &["bridge".into()], mac, mac, true));
    }

    #[test]
    fn a_stopped_container_is_keyed_by_its_labelled_mac() {
        let label = Some("02:AA:BB:CC:DD:EE");
        // Running: only what the endpoint reports counts.
        assert_eq!(
            rules_mac(Some("02:aa:bb:cc:dd:ee"), label, true).as_deref(),
            Some("02:aa:bb:cc:dd:ee")
        );
        assert_eq!(rules_mac(None, label, true), None);
        assert_eq!(rules_mac(Some(""), label, true), None);
        // Stopped, on an engine that reports no MAC for it (Docker 29): the
        // label pinned at creation stands in, so it can start again.
        assert_eq!(
            rules_mac(Some(""), label, false).as_deref(),
            Some("02:aa:bb:cc:dd:ee")
        );
        assert_eq!(
            rules_mac(None, label, false).as_deref(),
            Some("02:aa:bb:cc:dd:ee")
        );
        // Nothing labelled: nothing to key by (recreate it).
        assert_eq!(rules_mac(None, None, false), None);
        // The label alone never makes a stopped container look recreated.
        let mac = rules_mac(None, label, false);
        assert!(!must_recreate(
            None,
            &["bridge".into()],
            Some("02:aa:bb:cc:dd:ee"),
            mac.as_deref(),
            true
        ));
    }

    #[test]
    fn the_engine_hosts_facts_become_the_context() {
        let probe = "gw=0a:de:71:61:ef:e1\nveth=veth1\n\
                     dns=127.0.0.53\ndns=10.0.0.2\ndns=10.0.0.2\n\
                     addr=127.0.0.1/8\naddr=10.0.1.5/24\naddr=172.18.0.1/16\naddr=fe80::1/64\n\
                     alias=172.17.0.1\n";
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let tree = [Net::parse("172.18.0.0/16").unwrap()];
        let others = [Net::parse("172.17.0.0/16").unwrap()];
        let c = context_from(probe, &[ip("172.18.0.1")], &tree, &others, &[4100]);
        assert_eq!(
            c.resolvers,
            [ip("10.0.0.2")],
            "loopback resolvers are the engine's own"
        );
        assert_eq!(c.host_aliases, [ip("172.18.0.1"), ip("172.17.0.1")]);
        assert_eq!(
            c.host_addrs,
            [ip("10.0.1.5"), ip("172.18.0.1"), ip("fe80::1")]
        );
        assert_eq!(c.tree, tree);
        assert_eq!(c.other_trees, others);
        assert_eq!(c.daemon_ports, [4100]);
        // Docker Desktop's and Lima's host aliases, when the engine is there.
        let c = context_from("addr=192.168.65.3/24\n", &[], &[], &[], &[]);
        assert!(c.host_aliases.contains(&ip("192.168.65.254")));
        let c = context_from("addr=192.168.5.15/24\n", &[], &[], &[], &[]);
        assert!(c.host_aliases.contains(&ip("192.168.5.2")));
        let c = context_from("addr=10.0.1.5/24\n", &[], &[], &[], &[]);
        assert!(c.host_aliases.is_empty());
        // Compiled: the gateway and the engine's addresses are closed, the
        // tree is open, other trees and the resolver as they should be.
        let c = context_from(probe, &[ip("172.18.0.1")], &tree, &others, &[4100]);
        let r = crate::network::compile_mode(
            &NetworkSettings::internet(),
            &c,
            crate::network::Mode::Secure,
        )
        .unwrap();
        assert!(!r.allows(ip("172.18.0.1")));
        assert!(!r.allows(ip("10.0.1.5")));
        assert!(r.allows(ip("172.18.0.7")));
        assert!(!r.allows(ip("172.17.0.4")));
        assert!(r.allows_port(ip("10.0.0.2"), crate::egress::Proto::Udp, 53));
        assert!(!r.allows_port(ip("10.0.0.2"), crate::egress::Proto::Tcp, 22));
        assert!(r.rules.iter().any(|r| r.host_local && !r.accept));
    }

    /// The two nft capability checks cost about 80 ms through the helper and
    /// were run on every create, probe and delete; they now live in their own
    /// script, kept per engine, and the per-call probe no longer carries them.
    #[test]
    fn the_capability_checks_are_their_own_cached_script() {
        for gone in ["bridgefam", "cua_probe_fib", "fib daddr"] {
            assert!(
                !PROBE.contains(gone),
                "{gone} is still in the per-call probe"
            );
        }
        assert!(
            PROBE.contains("nft=missing"),
            "nft being there is still told per call"
        );
        assert!(CAPS_PROBE.contains("bridgefam=ok") && CAPS_PROBE.contains("fib=ok"));
        assert_eq!(
            EngineCaps::parse("bridgefam=ok\nfib=ok\ncaps=done\n"),
            Some(EngineCaps {
                bridge_family: true,
                fib: true
            })
        );
        assert_eq!(
            EngineCaps::parse("bridgefam=missing\nfib=ok\ncaps=done\n"),
            Some(EngineCaps {
                bridge_family: false,
                fib: true
            })
        );
        assert_eq!(
            EngineCaps::parse("bridgefam=ok\nfib=missing\ncaps=done\n"),
            Some(EngineCaps {
                bridge_family: true,
                fib: false
            })
        );
        // An answer that did not run to the end is not kept (and not believed).
        assert_eq!(EngineCaps::parse("bridgefam=missing\n"), None);
        assert_eq!(EngineCaps::parse(""), None);
    }

    #[test]
    fn a_starts_second_pass_reads_only_the_port_and_keeps_the_host_facts() {
        // PORT_PROBE and DNS_PROBE are PROBE's own lines, not copies.
        assert!(PROBE.contains(port_probe!()));
        assert!(PROBE.contains(DNS_PROBE));
        assert!(PORT_PROBE.starts_with(r#"pid="$1""#));
        assert!(!PORT_PROBE.contains("getent") && !PORT_PROBE.contains("nft"));
        // The first pass (no process yet) and the second (with its port)
        // read the same host as one full PROBE of the running container.
        let first = "gw=02:42:ac:11:00:01\ndns=10.1.0.2\naddr=10.1.0.4/24\n";
        let facts = HostFacts::of("br-1", first);
        let full = format!("{first}veth=veth9\n");
        let merged = facts.with_port("veth=veth9\n");
        let sorted = |s: &str| {
            let mut v: Vec<&str> = s.lines().collect();
            v.sort();
            v.join("\n")
        };
        assert_eq!(sorted(&merged), sorted(&full));
        assert_eq!(
            context_from(&merged, &[], &[], &[], &[]),
            context_from(&full, &[], &[], &[], &[])
        );
        // A stale port or port error never survives into the next pass's facts.
        let with_port_err = format!("{first}veth=veth9\nveth_err=nsenter failed\n");
        let cleaned = HostFacts::of("br-1", &with_port_err).probe;
        assert!(!cleaned.contains("veth="));
        assert!(!cleaned.contains("veth_err="));
    }

    #[cfg(unix)]
    #[test]
    fn port_probe_reports_veth_and_captures_nsenter_errors() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let nsenter = dir.path().join("nsenter");
        let ip = dir.path().join("ip");
        let write_bin = |p: &std::path::Path, body: &str| {
            std::fs::write(p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let path = format!("{}:/usr/bin:/bin", dir.path().display());
        let run = |pid: &str| {
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", PORT_PROBE, "sh", pid])
                .env("PATH", &path)
                .env("LC_ALL", "fr_FR.UTF-8")
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            assert!(out.stderr.is_empty(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).into_owned()
        };

        // pid=0 performs no lookup.
        write_bin(&nsenter, "echo unexpected >&2; exit 9");
        assert_eq!(run("0"), "");

        // Non-zero pid maps eth0@if<idx> to veth=<name>.
        write_bin(
            &nsenter,
            r#"[ "$2" = "42" ] && printf '2: eth0@if9: <BROADCAST,UP> mtu 1500\n'"#,
        );
        write_bin(&ip, r#"printf '9: vethabc@if2: <BROADCAST,UP> mtu 1500\n'"#);
        assert_eq!(run("42"), "veth=vethabc\n");

        // nsenter failure is captured under LC_ALL=C as veth_err=.
        write_bin(&nsenter, r#"echo "locale=$LC_ALL" >&2; exit 1"#);
        assert_eq!(run("42"), "veth_err=locale=C\n");
    }

    #[test]
    fn the_dns_probe_gives_the_resolvers_the_full_probe_gives() {
        let full = "gw=02:42:ac:11:00:01\nnft=missing\ndns=10.1.0.2\ndns=127.0.0.53\naddr=10.1.0.4/24\nalias=192.168.65.254\n";
        let dns: String = full
            .lines()
            .filter(|l| l.starts_with("dns="))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(
            context_from(&dns, &[], &[], &[], &[]).resolvers,
            context_from(full, &[], &[], &[], &[]).resolvers
        );
    }

    #[test]
    fn a_guest_is_given_exactly_the_servers_the_rules_allow_on_port_53() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let tree = [Net::parse("172.18.0.0/16").unwrap()];
        // The engine host's resolver is a local stub (Lima, systemd-resolved
        // without upstream, dnsmasq): the guest cannot reach it, so it is
        // given the public ones, and those are what is allowed.
        let c = context_from(
            "dns=127.0.0.53\naddr=10.0.1.5/24\n",
            &[ip("172.18.0.1")],
            &tree,
            &[],
            &[4100],
        );
        assert_eq!(c.resolvers, [ip("1.1.1.1"), ip("8.8.8.8")]);
        let r = crate::network::compile_mode(
            &NetworkSettings::internet(),
            &c,
            crate::network::Mode::Secure,
        )
        .unwrap();
        for s in &c.resolvers {
            assert!(r.allows_port(*s, crate::egress::Proto::Udp, 53));
            assert!(r.allows_port(*s, crate::egress::Proto::Tcp, 53));
        }
        // The engine host's other addresses and the bridge's gateway stay
        // closed on port 53 as on every other port.
        assert!(!r.allows_port(ip("10.0.1.5"), crate::egress::Proto::Udp, 53));
        assert!(!r.allows_port(ip("172.18.0.1"), crate::egress::Proto::Udp, 53));
        // A host that is its own resolver (Colima's VM, dnsmasq on its LAN
        // address): the guest asks it on port 53 and nothing else of it.
        let c = context_from("dns=10.0.1.5\naddr=10.0.1.5/24\n", &[], &tree, &[], &[]);
        assert_eq!(c.resolvers, [ip("10.0.1.5")]);
        let r = crate::network::compile_mode(
            &NetworkSettings::internet(),
            &c,
            crate::network::Mode::Secure,
        )
        .unwrap();
        assert!(r.allows_port(ip("10.0.1.5"), crate::egress::Proto::Udp, 53));
        assert!(!r.allows_port(ip("10.0.1.5"), crate::egress::Proto::Tcp, 22));
        assert!(!r.allows_port(ip("10.0.1.5"), crate::egress::Proto::Tcp, 4100));
        // A corporate resolver on the local network is allowed on 53 only.
        let c = context_from("dns=10.20.0.53\n", &[], &tree, &[], &[]);
        let r = crate::network::compile_mode(
            &NetworkSettings::internet(),
            &c,
            crate::network::Mode::Secure,
        )
        .unwrap();
        assert!(r.allows_port(ip("10.20.0.53"), crate::egress::Proto::Udp, 53));
        assert!(!r.allows_port(ip("10.20.0.53"), crate::egress::Proto::Tcp, 22));
        assert!(!r.allows_port(ip("10.20.0.54"), crate::egress::Proto::Udp, 53));
    }

    #[test]
    fn a_space_without_network_has_no_server_and_no_dns_rule() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let c = context_from("dns=10.0.0.2\n", &[], &[], &[], &[]);
        let none = NetworkSettings {
            preset: NetworkPreset::None,
            ..NetworkSettings::internet()
        };
        assert!(guest_servers(Some(&none), &c).is_empty());
        assert_eq!(
            guest_servers(Some(&NetworkSettings::internet()), &c),
            [ip("10.0.0.2")]
        );
        assert_eq!(guest_servers(None, &c), [ip("10.0.0.2")]);
        let r = crate::network::compile_mode(&none, &c, crate::network::Mode::Secure).unwrap();
        assert!(!r.allows_port(ip("10.0.0.2"), crate::egress::Proto::Udp, 53));
        assert!(!r.allows(ip("1.1.1.1")));
    }

    #[test]
    fn the_resolv_conf_mount_is_recognised_and_its_name_is_safe() {
        assert_eq!(
            resolv_bind("web"),
            "/var/lib/cua/resolv/web.conf:/etc/resolv.conf"
        );
        assert!(has_resolv_bind(Some(&vec![
            "/a:/b".into(),
            resolv_bind("web")
        ])));
        assert_eq!(
            resolv_bind_key(Some(&vec!["/a:/b".into(), resolv_bind("web")])),
            Some("web".into())
        );
        let scoped = resolv_key_for_fresh("web", Some("cid-123"));
        assert_eq!(scoped, "web.cid-123");
        assert_eq!(
            resolv_bind_key(Some(&vec![resolv_bind(&scoped)])),
            Some("web.cid-123".into())
        );
        assert_eq!(
            resolv_bind_key(Some(&vec!["/a:/etc/resolv.conf".into()])),
            None
        );
        assert!(!has_resolv_bind(Some(&vec!["/a:/etc/resolv.conf".into()])));
        assert!(!has_resolv_bind(None));
        assert!(file_name_ok("cua-sb_1.x"));
        for bad in ["", ".hidden", "a/b", "a b", "..", "a;rm"] {
            assert!(!file_name_ok(bad), "{bad:?}");
        }
        // Nothing of the caller's is pasted into the scripts.
        assert!(WRITE_RESOLV.contains(r#""$1""#) && WRITE_RESOLV.contains(r#"$2.conf"#));
        assert!(REMOVE_RESOLV.contains(r#"$1.conf"#));
    }

    #[test]
    fn a_network_with_a_stopped_container_is_not_unused() {
        // Zero endpoints, one stopped container attached: the shape of #9621.
        assert!(!network_unused(0, 1));
        assert!(!network_unused(1, 1));
        assert!(!network_unused(1, 0));
        assert!(network_unused(0, 0));
    }

    #[test]
    fn a_missing_network_error_is_recognised() {
        assert!(is_missing_network(
            "404: network cua-t-0123456789ab not found"
        ));
        assert!(is_missing_network(
            "Docker responded with status code 404: network 6f2c not found"
        ));
        assert!(!is_missing_network("404: No such container: x"));
        assert!(!is_missing_network("500: network is unreachable"));
    }

    #[test]
    fn a_record_belongs_to_one_container() {
        let k = |mac: Option<&str>| Kept {
            mac: mac.map(str::to_string),
            ..Default::default()
        };
        assert!(k(Some("a")).belongs_to(Some("a")));
        assert!(!k(Some("a")).belongs_to(Some("b")));
        // From before records or containers named a MAC.
        assert!(k(None).belongs_to(Some("b")));
        assert!(k(Some("a")).belongs_to(None));
    }

    #[test]
    fn a_checkpoint_never_shares_a_containers_record() {
        crate::host::temp_home();
        let policy = |deny: &str| Kept {
            policy: EgressPolicy {
                deny: vec![deny.into()],
                ..Default::default()
            },
            ..Default::default()
        };
        let (box_, other) = ("ckpt-ns-box", "ckpt-ns-other");
        keep(box_, &policy("10.0.0.0/8")).unwrap();
        keep(other, &policy("192.0.2.0/24")).unwrap();
        // A checkpoint of `other` named as the running container `box`.
        keep_for_checkpoint(other, box_).unwrap();
        assert_eq!(kept(box_).unwrap(), Some(policy("10.0.0.0/8")));
        assert_eq!(
            kept_for_checkpoint(box_).unwrap(),
            Some(policy("192.0.2.0/24"))
        );
        forget_checkpoint(box_);
        assert_eq!(kept(box_).unwrap(), Some(policy("10.0.0.0/8")));
        // One made without a policy does not keep an older one's.
        keep_for_checkpoint(other, "ckpt-ns-c").unwrap();
        keep_for_checkpoint("ckpt-ns-unknown", "ckpt-ns-c").unwrap();
        assert_eq!(
            kept_for_checkpoint("ckpt-ns-c").unwrap(),
            Some(Kept::default())
        );
        // A checkpoint from before they were kept apart.
        assert_eq!(
            kept_for_checkpoint(other).unwrap(),
            Some(policy("192.0.2.0/24"))
        );
        forget(box_);
        forget(other);
        forget_checkpoint("ckpt-ns-c");
    }

    #[test]
    fn a_claimed_member_takes_its_record_along() {
        crate::host::temp_home();
        let member = Kept {
            mac: Some("02:00:00:00:00:09".into()),
            table: Some("cua_egress_member".into()),
            drop_labels: vec![("default:lan".into(), "10.0.0.0/8".into())],
            ..Default::default()
        };
        keep("cua-pool-rec", &member).unwrap();
        rename_claimed("cua-pool-rec", "claimed-rec").unwrap();
        assert_eq!(kept("cua-pool-rec").unwrap(), None);
        assert_eq!(
            kept("claimed-rec").unwrap(),
            Some(Kept {
                tree: Some("cua-pool-rec".into()),
                ..member
            })
        );
        forget("claimed-rec");
    }

    #[test]
    fn policy_blocks_only_with_a_deny_entry() {
        let p = |a: &[&str], d: &[&str]| EgressPolicy {
            allow: a.iter().map(|s| s.to_string()).collect(),
            deny: d.iter().map(|s| s.to_string()).collect(),
        };
        assert!(policy_blocks(&p(&[], &["all"])));
        assert!(policy_blocks(&p(&["1.1.1.1"], &["10.0.0.0/8"])));
        assert!(!policy_blocks(&p(&["1.1.1.1"], &[])));
        assert!(!policy_blocks(&p(&[], &[])));
        assert!(!policy_blocks(&p(&[], &["example.com"])));
    }

    fn inspect_with(
        driver: Option<&str>,
        id: Option<&str>,
        options: &[(&str, &str)],
        labels: &[(&str, &str)],
    ) -> bollard::models::NetworkInspect {
        bollard::models::NetworkInspect {
            driver: driver.map(str::to_string),
            id: id.map(str::to_string),
            options: (!options.is_empty()).then(|| {
                options
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect()
            }),
            labels: (!labels.is_empty()).then(|| {
                labels
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn bridge_device_resolution_handles_docker_and_podman() {
        let id = "407b12611c49abcdef0123456789abcdef0123456789abcdef0123456789abcd";

        // Docker default without explicit bridge name falls back to br-<12>.
        let docker = inspect_with(Some("bridge"), Some(id), &[], &[]);
        assert_eq!(
            bridge_device_from_inspect("cua-t-111111111111", &docker, None, false, None).unwrap(),
            "br-407b12611c49"
        );

        // Explicit com.docker.network.bridge.name takes precedence over everything.
        let explicit = inspect_with(
            Some("bridge"),
            Some(id),
            &[(OPT_BRIDGE_NAME, "docker0")],
            &[(LABEL_BRIDGE, "br-ignored")],
        );
        assert_eq!(
            bridge_device_from_inspect("bridge", &explicit, Some("podman0"), true, None).unwrap(),
            "docker0"
        );

        // Podman libpod network_interface (e.g. podman1) overrides label and Id.
        let podman_existing = inspect_with(Some("bridge"), Some(id), &[], &[]);
        assert_eq!(
            bridge_device_from_inspect(
                "cua-t-111111111111",
                &podman_existing,
                Some("podman1"),
                true,
                None,
            )
            .unwrap(),
            "podman1"
        );
        let podman_labelled = inspect_with(
            Some("bridge"),
            Some(id),
            &[],
            &[(LABEL_BRIDGE, "br-111111111111")],
        );
        assert_eq!(
            bridge_device_from_inspect(
                "cua-t-111111111111",
                &podman_labelled,
                Some("podman1"),
                true,
                None,
            )
            .unwrap(),
            "podman1"
        );

        // Podman falls back to ai.cua.bridge label when libpod cannot be queried.
        assert_eq!(
            bridge_device_from_inspect(
                "cua-t-111111111111",
                &podman_labelled,
                None,
                true,
                Some("cannot query libpod API"),
            )
            .unwrap(),
            "br-111111111111"
        );

        // Podman without option, network_interface, or label never fabricates br-<id>.
        let err = bridge_device_from_inspect(
            "cua-t-111111111111",
            &podman_existing,
            None,
            true,
            Some("libpod network inspect returned HTTP 404"),
        )
        .unwrap_err()
        .to_string();
        assert!(!err.contains("br-407b12611c49"), "{err}");
        assert!(err.contains("HTTP 404"), "{err}");

        // Blank bridge option is ignored; invalid/overlong names are rejected.
        let blank = inspect_with(Some("bridge"), Some(id), &[(OPT_BRIDGE_NAME, "   ")], &[]);
        assert_eq!(
            bridge_device_from_inspect("cua-t-111111111111", &blank, None, false, None).unwrap(),
            "br-407b12611c49"
        );
        let too_long = inspect_with(
            Some("bridge"),
            Some(id),
            &[(OPT_BRIDGE_NAME, "sixteen-chars-xx")],
            &[],
        );
        assert!(bridge_device_from_inspect("net", &too_long, None, false, None).is_err());
        let overlay = inspect_with(Some("overlay"), Some(id), &[], &[]);
        assert!(matches!(
            bridge_device_from_inspect("net", &overlay, None, false, None),
            Err(VmmError::Unsupported { .. })
        ));
    }

    #[test]
    fn tree_network_request_pins_bridge_name_within_ifname_limit() {
        let net = tree_network("home1", "local:root");
        let bridge = tree_bridge_name(&net).expect("tree bridge name");
        assert!(bridge.starts_with("br-"), "{bridge}");
        assert_eq!(bridge.len(), MAX_IFNAME_LEN, "{bridge}");
        assert!(egress::valid_ifname(&bridge), "{bridge}");

        let subnet = Net::V4(Ipv4Addr::new(172, 20, 4, 0), TREE_SUBNET_PREFIX);
        let req = tree_network_request(&net, "local:root", "home1", subnet);
        let opts = req.options.expect("options");
        let labels = req.labels.expect("labels");
        let ipam = req.ipam.expect("ipam");
        assert_eq!(ipam.driver, None);
        let cfg = ipam.config.expect("ipam config");
        assert_eq!(cfg.len(), 1);
        assert_eq!(cfg[0].subnet.as_deref(), Some("172.20.4.0/24"));
        assert_eq!(opts.get(OPT_BRIDGE_NAME), Some(&bridge));
        assert_eq!(
            opts.get("com.docker.network.bridge.enable_icc")
                .map(String::as_str),
            Some("true")
        );
        assert_eq!(labels.get(LABEL_BRIDGE), Some(&bridge));
        assert_eq!(
            labels.get(LABEL_TREE).map(String::as_str),
            Some("local:root")
        );

        // Overlong suffixes are truncated to Linux's 15-byte IFNAMSIZ - 1 limit.
        let long = tree_bridge_name("cua-t-0123456789abcdef").unwrap();
        assert_eq!(long, "br-0123456789ab");
        assert!(long.len() <= MAX_IFNAME_LEN);
        assert_eq!(tree_bridge_name("bridge"), None);
        assert_eq!(tree_bridge_name("cua-t-"), None);
    }

    #[test]
    fn bridge_mac_from_probe_reports_diagnostics_and_handles_lazy_bridges() {
        assert_eq!(
            bridge_mac_from_probe("podman1", "gw=DE:AD:BE:EF:00:01\n", "", 0, false)
                .unwrap()
                .as_deref(),
            Some("de:ad:be:ef:00:01")
        );

        // Lazy bridge (Podman before first start): allowed only when missing.
        let missing = "gw_missing=1\ngw_err=Device \"br-0123456789ab\" does not exist.\n";
        assert_eq!(
            bridge_mac_from_probe("br-0123456789ab", missing, "", 0, true).unwrap(),
            None
        );

        // On Docker (or a running Podman container), missing bridge preserves the reason.
        let err = bridge_mac_from_probe("br-0123456789ab", missing, "", 0, false)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Device \"br-0123456789ab\" does not exist."),
            "{err}"
        );

        // Non-ENOENT errors (e.g. missing `ip` or permission denied) are never deferred.
        let perm = "gw_err=RTNETLINK answers: Operation not permitted\n";
        let err = bridge_mac_from_probe("br-0123456789ab", perm, "", 0, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Operation not permitted"), "{err}");

        // Falls back to stderr, exit code, or an explicit message (never empty after ':').
        let err = bridge_mac_from_probe("br-x", "", "nsenter: failed\n", 1, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("nsenter: failed"), "{err}");

        let err = bridge_mac_from_probe("br-x", "", "", 127, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("127"), "{err}");

        let err = bridge_mac_from_probe("br-x", "gw_err=\n", "", 0, false)
            .unwrap_err()
            .to_string();
        assert!(!err.trim_end().ends_with(':'), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn probe_script_captures_ip_errors_instead_of_discarding_them() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let ip = dir.path().join("ip");
        let write_ip = |body: &str| {
            std::fs::write(&ip, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&ip, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let path = format!("{}:/usr/bin:/bin", dir.path().display());
        let run = |br: &str| {
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", PROBE, "sh", br, "0"])
                .env("PATH", &path)
                .output()
                .unwrap();
            (
                out.status.code().unwrap_or(-1) as i64,
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };

        // iproute2 missing device.
        write_ip(r#"echo 'Device "'"$5"'" does not exist.' >&2; exit 1"#);
        let (code, stdout, stderr) = run("br-407b12611c49");
        assert_eq!(
            bridge_mac_from_probe("br-407b12611c49", &stdout, &stderr, code, true).unwrap(),
            None
        );
        let err = bridge_mac_from_probe("br-407b12611c49", &stdout, &stderr, code, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");

        // BusyBox missing device.
        write_ip(r#"echo "ip: can't find device '$5'" >&2; exit 1"#);
        let (code, stdout, stderr) = run("podman1");
        assert_eq!(
            bridge_mac_from_probe("podman1", &stdout, &stderr, code, true).unwrap(),
            None
        );

        // Existing link.
        write_ip(
            r#"printf '7: %s: <BROADCAST,MULTICAST,UP> mtu 1500\\    link/ether 0a:1b:2c:3d:4e:5f brd ff:ff:ff:ff:ff:ff\n' "$5""#,
        );
        let (code, stdout, stderr) = run("podman1");
        assert_eq!(
            bridge_mac_from_probe("podman1", &stdout, &stderr, code, false)
                .unwrap()
                .as_deref(),
            Some("0a:1b:2c:3d:4e:5f")
        );

        // Permission error is surfaced and not treated as missing.
        write_ip(r#"echo 'RTNETLINK answers: Permission denied' >&2; exit 2"#);
        let (code, stdout, stderr) = run("podman1");
        let err = bridge_mac_from_probe("podman1", &stdout, &stderr, code, true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("Permission denied"), "{err}");

        // The nsenter eth0 probe also runs under LC_ALL=C.
        let nsenter = dir.path().join("nsenter");
        std::fs::write(&nsenter, "#!/bin/sh\necho \"locale=$LC_ALL\" >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&nsenter, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", PROBE, "sh", "", "42"])
            .env("PATH", &path)
            .env("LC_ALL", "fr_FR.UTF-8")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("veth_err=locale=C"), "{stdout}");
    }

    #[cfg(unix)]
    async fn read_http_headers<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(
                n > 0,
                "EOF before end of HTTP headers: {:?}",
                String::from_utf8_lossy(&buf)
            );
            buf.extend_from_slice(&chunk[..n]);
        }
        String::from_utf8(buf).unwrap()
    }

    #[cfg(unix)]
    async fn assert_write_half_open<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) {
        use tokio::io::AsyncReadExt;
        let mut probe = [0u8; 1];
        let res = tokio::time::timeout(Duration::from_millis(25), stream.read(&mut probe)).await;
        assert!(
            res.is_err(),
            "client closed write half or sent extra data before response: {res:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_http_response_keeps_write_half_open_and_enforces_limit() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("no-half-close.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let request = "GET /test HTTP/1.0\r\nHost: d\r\nConnection: close\r\n\r\n";
        let expected_req = request.to_string();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_http_headers(&mut s).await;
            assert_eq!(req, expected_req);
            assert!(req.ends_with("\r\n\r\n"));
            assert_write_half_open(&mut s).await;
            s.write_all(b"HTTP/1.0 200 OK\r\n\r\nok").await.unwrap();
        });
        let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let resp = read_http_response(stream, request).await.unwrap();
        assert_eq!(resp, b"HTTP/1.0 200 OK\r\n\r\nok");
        server.await.unwrap();

        // Exactly LIBPOD_MAX_BYTES succeeds.
        let (client, mut srv) = tokio::io::duplex(64 * 1024);
        let exact = vec![b'x'; LIBPOD_MAX_BYTES as usize];
        let exact_server = tokio::spawn(async move {
            let _ = read_http_headers(&mut srv).await;
            srv.write_all(&exact).await.unwrap();
        });
        let got = read_http_response(client, request).await.unwrap();
        assert_eq!(got.len(), LIBPOD_MAX_BYTES as usize);
        exact_server.await.unwrap();

        // LIBPOD_MAX_BYTES + 1 returns an explicit overflow error instead of truncating.
        let (client, mut srv) = tokio::io::duplex(64 * 1024);
        let over = vec![b'x'; LIBPOD_MAX_BYTES as usize + 1];
        let over_server = tokio::spawn(async move {
            let _ = read_http_headers(&mut srv).await;
            let _ = srv.write_all(&over).await;
        });
        let err = read_http_response(client, request).await.unwrap_err();
        assert!(err.contains("exceeded"), "{err}");
        over_server.await.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn libpod_network_interface_reads_unix_and_tcp_endpoints() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("podman.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let req = read_http_headers(&mut s).await;
            assert!(
                req.starts_with("GET /v6.2.1/libpod/networks/407b12611c49/json HTTP/1.0\r\n"),
                "{req:?}"
            );
            assert!(req.contains("Connection: close\r\n"), "{req:?}");
            assert!(req.ends_with("\r\n\r\n"), "{req:?}");
            assert_write_half_open(&mut s).await;
            s.write_all(
                b"HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n\
                  {\"name\":\"cua-t-1\",\"network_interface\":\"podman1\"}",
            )
            .await
            .unwrap();
        });
        let uri = format!("unix://{}", sock.display());
        assert_eq!(
            libpod_network_interface(&uri, "6.2.1", "407b12611c49")
                .await
                .unwrap()
                .as_deref(),
            Some("podman1")
        );
        server.await.unwrap();

        // TCP 404 returns a descriptive error.
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let tcp_server = tokio::spawn(async move {
            let (mut s, _) = tcp.accept().await.unwrap();
            let req = read_http_headers(&mut s).await;
            assert!(
                req.starts_with("GET /v6.2.1/libpod/networks/missing/json HTTP/1.0\r\n"),
                "{req:?}"
            );
            assert!(req.contains("Connection: close\r\n"), "{req:?}");
            assert_write_half_open(&mut s).await;
            s.write_all(b"HTTP/1.0 404 Not Found\r\n\r\nnot found")
                .await
                .unwrap();
        });
        let err = libpod_network_interface(&format!("tcp://{addr}"), "6.2.1", "missing")
            .await
            .unwrap_err();
        assert!(err.contains("HTTP 404"), "{err}");
        tcp_server.await.unwrap();

        // HTTP endpoint with a valid base_path strips the trailing slash and succeeds.
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http.local_addr().unwrap();
        let http_server = tokio::spawn(async move {
            let (mut s, _) = http.accept().await.unwrap();
            let req = read_http_headers(&mut s).await;
            assert!(
                req.starts_with("GET /proxy/v6.2.1/libpod/networks/my.net/json HTTP/1.0\r\n"),
                "{req:?}"
            );
            assert!(req.contains(&format!("Host: {http_addr}\r\n")), "{req:?}");
            assert!(req.contains("Connection: close\r\n"), "{req:?}");
            assert_write_half_open(&mut s).await;
            s.write_all(b"HTTP/1.0 200 OK\r\n\r\n{\"network_interface\":\"podman2\"}")
                .await
                .unwrap();
        });
        assert_eq!(
            libpod_network_interface(&format!("http://{http_addr}/proxy/"), "6.2.1", "my.net")
                .await
                .unwrap()
                .as_deref(),
            Some("podman2")
        );
        http_server.await.unwrap();

        // Unsupported transport and chunked responses fail cleanly.
        assert!(
            libpod_network_interface("npipe:////./pipe/podman", "6.2.1", "abc")
                .await
                .is_err()
        );
        assert!(
            parse_libpod_network_interface(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn libpod_rejects_injected_authority_base_path_and_segments() {
        for bad_uri in [
            "http:///prefix",
            "http://127.0.0.1:1\r\nX-Injected: 1",
            "http://127.0.0.1:1\nX-Injected: 1",
            "http://127.0.0.1:1 extra",
            "http://127.0.0.1:1\textra",
            "http://127.0.0.1:1\x00",
            "http://127.0.0.1:1\x7f",
            "http://127.0.0.1:1?q=1",
            "http://127.0.0.1:1#frag",
            "http://user@127.0.0.1:1",
            "http://user:pass@127.0.0.1:1/api",
            "http://127.0.0.1:1\\evil",
            "tcp://127.0.0.1:1/a\r\nb",
            "http://127.0.0.1:1/a b",
            "http://127.0.0.1:1/a\x1fb",
            "http://127.0.0.1:1/a\x7fb",
            "http://127.0.0.1:1/a?b=c",
            "http://127.0.0.1:1/a#frag",
            "http://127.0.0.1:1/..",
            "http://127.0.0.1:1/a/../b",
            "http://127.0.0.1:1/a/..",
            "http://127.0.0.1:1/a\\b",
            "http://127.0.0.1:1/a%2Fb",
        ] {
            let err = libpod_network_interface(bad_uri, "6.2.1", "net")
                .await
                .unwrap_err();
            assert!(
                err.contains("invalid endpoint"),
                "expected validation error for {bad_uri:?}, got {err:?}"
            );
        }

        for bad_seg in [
            "", ".", "..", "a/b", "../x", "..%2F", "a\\b", "a?b=1", "a#frag", "a%20b", "a\rb",
            "a\nb", "a\0b", "a\tb", "a\x1fb", "a\x7fb",
        ] {
            assert!(
                percent_encode_segment(bad_seg).is_err(),
                "expected rejection for {bad_seg:?}"
            );
        }
        assert_eq!(
            percent_encode_segment("cua-t-111111111111").unwrap(),
            "cua-t-111111111111"
        );
        assert_eq!(percent_encode_segment("my.net_1").unwrap(), "my.net_1");
        assert_eq!(percent_encode_segment("a..b").unwrap(), "a..b");
        assert_eq!(percent_encode_segment("my net").unwrap(), "my%20net");
        assert_eq!(percent_encode_segment("ns:net").unwrap(), "ns%3Anet");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_bridge_device_falls_back_from_id_to_name_to_net() {
        use tokio::io::AsyncWriteExt;

        let mut inspect = inspect_with(Some("bridge"), Some("id-1"), &[], &[]);
        inspect.name = Some("podman".into());
        assert_eq!(
            libpod_lookup_targets("bridge", &inspect),
            vec!["id-1", "podman", "bridge"]
        );
        let mut no_id = inspect_with(Some("bridge"), Some("  "), &[], &[]);
        no_id.name = Some("podman".into());
        assert_eq!(
            libpod_lookup_targets("bridge", &no_id),
            vec!["podman", "bridge"]
        );
        let dup = bollard::models::NetworkInspect {
            id: Some("same".into()),
            name: Some("same".into()),
            ..Default::default()
        };
        assert_eq!(libpod_lookup_targets("same", &dup), vec!["same"]);

        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("podman.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut s, _) = listener.accept().await.unwrap();
                let req = read_http_headers(&mut s).await;
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                seen.push(path.clone());
                if path == "/v6.2.1/libpod/networks/id-1/json" {
                    s.write_all(b"HTTP/1.0 404 Not Found\r\n\r\n")
                        .await
                        .unwrap();
                } else {
                    s.write_all(b"HTTP/1.0 200 OK\r\n\r\n{\"network_interface\":\"podman0\"}")
                        .await
                        .unwrap();
                }
            }
            seen
        });

        let uri = format!("unix://{}", sock.display());
        let docker =
            bollard::Docker::connect_with_socket(&uri, 10, bollard::API_DEFAULT_VERSION).unwrap();
        let podman_version = tokio::sync::OnceCell::new();
        let _ = podman_version.set(Some("6.2.1".to_string()));
        let rt = ContainerRuntime {
            docker,
            endpoint: crate::container::EngineEndpoint {
                kind: crate::container::EngineKind::Podman,
                uri,
                source: "test".into(),
            },
            cfg: crate::container::ContainerConfig::default(),
            oci_runtime: tokio::sync::Mutex::new(None),
            engine_cpus: tokio::sync::Mutex::new(None),
            snap: tokio::sync::OnceCell::new(),
            runsc_files: tokio::sync::OnceCell::new(),
            podman_version,
            engine_caps: tokio::sync::Mutex::new(None),
            claimed_creates: std::sync::Mutex::new(std::collections::HashMap::new()),
        };
        assert_eq!(
            rt.resolve_bridge_device("bridge", &inspect).await.unwrap(),
            "podman0"
        );
        assert_eq!(
            server.await.unwrap(),
            vec![
                "/v6.2.1/libpod/networks/id-1/json",
                "/v6.2.1/libpod/networks/podman/json",
            ]
        );
    }

    #[test]
    fn tree_subnet_pools_are_compact_disjoint_rfc1918_and_avoid_reserved() {
        assert_eq!(
            total_tree_subnets(TREE_SUBNET_POOLS, TREE_SUBNET_PREFIX),
            5376
        );
        let rfc1918_10 = Net::parse("10.0.0.0/8").unwrap();
        let rfc1918_172 = Net::parse("172.16.0.0/12").unwrap();
        let pool_nets: Vec<Net> = TREE_SUBNET_POOLS
            .iter()
            .map(|&(base, prefix)| {
                let parsed = Net::parse(&format!("{base}/{prefix}")).unwrap();
                assert_eq!(
                    parsed,
                    Net::V4(base, prefix),
                    "pool {base}/{prefix} must be aligned"
                );
                assert!(
                    rfc1918_10.covers(&parsed) || rfc1918_172.covers(&parsed),
                    "pool {parsed:?} must stay inside RFC 1918"
                );
                parsed
            })
            .collect();
        for (i, a) in pool_nets.iter().enumerate() {
            for b in &pool_nets[i + 1..] {
                assert!(!a.overlaps(b), "pools {a:?} and {b:?} overlap");
            }
        }
        let excluded: Vec<Net> = [
            "172.16.0.0/16",
            "172.17.0.0/16",
            "172.31.0.0/16",
            "10.0.2.0/24",
            "10.88.0.0/16",
            "10.230.0.0/24",
            "10.232.0.0/24",
            "192.168.0.0/16",
        ]
        .into_iter()
        .chain(crate::network::DEFAULT_DENY_RESERVED)
        .map(|s| Net::parse(s).unwrap())
        .chain(crate::network::metadata_nets())
        .collect();
        for pool in &pool_nets {
            for bad in &excluded {
                assert!(
                    !pool.overlaps(bad),
                    "pool {} overlaps excluded {}",
                    pool.cidr(),
                    bad.cidr()
                );
            }
        }
    }

    #[test]
    fn select_tree_subnet_avoids_overlaps_wraps_and_reports_exhaustion() {
        let pools = &[(Ipv4Addr::new(172, 20, 0, 0), 22)]; // 4 /24s: .0, .1, .2, .3
        assert_eq!(total_tree_subnets(pools, 24), 4);
        assert_eq!(
            select_tree_subnet_index(&[], pools, 24, 0),
            Some((0, Net::parse("172.20.0.0/24").unwrap()))
        );
        // Larger existing (/23) skips .0 and .1; smaller existing (/28 and /32) skips .2.
        let used = [
            Net::parse("172.20.0.0/23").unwrap(),
            Net::parse("172.20.2.16/28").unwrap(),
        ];
        assert_eq!(
            select_tree_subnet_index(&used, pools, 24, 0),
            Some((3, Net::parse("172.20.3.0/24").unwrap()))
        );
        // Wrap-around from a non-zero start index finds an earlier free slot.
        let only_zero_free = [
            Net::parse("172.20.1.0/24").unwrap(),
            Net::parse("172.20.2.128/25").unwrap(),
            Net::parse("172.20.3.9/32").unwrap(),
        ];
        assert_eq!(
            select_tree_subnet_index(&only_zero_free, pools, 24, 2),
            Some((0, Net::parse("172.20.0.0/24").unwrap()))
        );
        // Exhaustion via a covering CIDR or individual CIDRs returns None.
        assert_eq!(
            select_tree_subnet_index(&[Net::parse("172.20.0.0/16").unwrap()], pools, 24, 0),
            None
        );
        let all_used = [
            Net::parse("172.20.0.0/24").unwrap(),
            Net::parse("172.20.1.0/24").unwrap(),
            Net::parse("172.20.2.0/24").unwrap(),
            Net::parse("172.20.3.0/24").unwrap(),
        ];
        assert_eq!(select_tree_subnet_index(&all_used, pools, 24, 1), None);
        assert_eq!(select_tree_subnet_index(&[], &[], 24, 0), None);
    }

    #[test]
    fn collect_network_subnets_ignores_ipv6_and_malformed_cidrs() {
        let mk = |configs: Vec<bollard::models::IpamConfig>| bollard::models::Network {
            ipam: Some(bollard::models::Ipam {
                config: Some(configs),
                ..Default::default()
            }),
            ..Default::default()
        };
        let networks = vec![
            bollard::models::Network::default(),
            mk(vec![
                bollard::models::IpamConfig {
                    subnet: Some("172.20.1.5/24".into()),
                    ip_range: Some("172.20.1.128/25".into()),
                    ..Default::default()
                },
                bollard::models::IpamConfig {
                    subnet: Some("fd00:1234::/64".into()),
                    ..Default::default()
                },
                bollard::models::IpamConfig {
                    subnet: Some("172.20.2.1".into()),
                    ..Default::default()
                },
                bollard::models::IpamConfig {
                    subnet: Some("all".into()),
                    ..Default::default()
                },
                bollard::models::IpamConfig {
                    subnet: Some("0.0.0.0/0".into()),
                    ..Default::default()
                },
                bollard::models::IpamConfig {
                    subnet: Some("172.20.3.0/33".into()),
                    ..Default::default()
                },
                bollard::models::IpamConfig {
                    subnet: Some("not-a-cidr".into()),
                    ip_range: Some("".into()),
                    ..Default::default()
                },
            ]),
        ];
        let got = collect_network_subnets(&networks);
        assert_eq!(
            got,
            vec![
                Net::parse("172.20.1.0/24").unwrap(),
                Net::parse("172.20.1.128/25").unwrap(),
            ]
        );
    }

    #[test]
    fn parse_proc_net_route_extracts_active_non_default_ipv4_routes() {
        let hex = |octets: [u8; 4]| format!("{:08X}", u32::from_ne_bytes(octets));
        let table = format!(
            "Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT\n\
             eth0\t{zero}\t{gw}\t0003\t0\t0\t100\t{zero}\t0\t0\t0\n\
             tun0\t{zero}\t{zero}\t0001\t0\t0\t0\t{m1}\t0\t0\t0\n\
             tun0\t{hi}\t{zero}\t0001\t0\t0\t0\t{m1}\t0\t0\t0\n\
             wg0\t{zero}\t{gw}\t0003\t0\t0\t0\t{m1}\t0\t0\t0\n\
             wg0\t{hi}\t{gw}\t0003\t0\t0\t0\t{m1}\t0\t0\t0\n\
             tun0\t{net172_7}\t{zero}\t0001\t0\t0\t0\t{m7}\t0\t0\t0\n\
             eth0\t{net172_21}\t{gw}\t0003\t0\t0\t0\t{m16}\t0\t0\t0\n\
             eth0\t{net172}\t{zero}\t0001\t0\t0\t0\t{m16}\t0\t0\t0\n\
             br0\t{net172_21}\t{zero}\t0001\t0\t0\t0\t{m24}\t0\t0\t0\n\
             eth1\t{net10}\t{zero}\t0000\t0\t0\t0\t{m24}\t0\t0\t0\n\
             wg0\t{net10b}\t{zero}\t0001\t0\t0\t0\t{m24}\t0\t0\t0\n\
             bad0\t{net10b}\t{zero}\t0001\t0\t0\t0\t{badm}\t0\t0\t0\n\
             short\t0000\n",
            zero = hex([0, 0, 0, 0]),
            hi = hex([128, 0, 0, 0]),
            gw = hex([10, 0, 0, 1]),
            m1 = hex([128, 0, 0, 0]),
            m7 = hex([254, 0, 0, 0]),
            net172_7 = hex([172, 0, 0, 0]),
            net172 = hex([172, 20, 0, 0]),
            net172_21 = hex([172, 21, 0, 0]),
            m16 = hex([255, 255, 0, 0]),
            net10 = hex([10, 1, 0, 0]),
            net10b = hex([10, 2, 0, 0]),
            m24 = hex([255, 255, 255, 0]),
            badm = hex([255, 0, 255, 0]),
        );
        let routes = parse_proc_net_route(&table);
        assert_eq!(
            routes,
            vec![
                Net::parse("172.20.0.0/16").unwrap(),
                Net::parse("172.21.0.0/24").unwrap(),
                Net::parse("10.2.0.0/24").unwrap(),
            ]
        );
        // Split-default and RTF_GATEWAY routes (including 172.21.0.0/16) do not
        // block allocation, while on-link 172.20.0.0/16 and 172.21.0.0/24 still
        // exclude slots 0..=256.
        assert_eq!(
            select_tree_subnet_index(&routes, TREE_SUBNET_POOLS, TREE_SUBNET_PREFIX, 0),
            Some((257, Net::parse("172.21.1.0/24").unwrap()))
        );
    }

    #[test]
    fn is_subnet_overlap_response_classifies_docker_and_podman_errors() {
        for (code, msg) in [
            (403, "Pool overlaps with other one on this address space"),
            (400, "Pool overlaps with other one on this address space"),
            (409, "Pool overlaps with other one on this address space"),
            (500, "networks have overlapping IPv4"),
            (
                500,
                "subnet 172.20.0.0/24 is already used on the host or by another config",
            ),
            (403, "network conflicts with non-docker network"),
        ] {
            assert!(is_subnet_overlap_response(code, msg), "{code}: {msg}");
        }
        for (code, msg) in [
            (409, "network with name cua-t-0123456789ab already exists"),
            (403, "permission denied"),
            (500, "driver not found"),
            (404, "Pool overlaps with other one on this address space"),
            (400, "invalid subnet"),
        ] {
            assert!(!is_subnet_overlap_response(code, msg), "{code}: {msg}");
        }
    }

    #[cfg(unix)]
    async fn read_http_request<S: tokio::io::AsyncRead + Unpin>(
        stream: &mut S,
    ) -> (String, String, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 512];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(
                n > 0,
                "EOF reading HTTP request: {:?}",
                String::from_utf8_lossy(&buf)
            );
            buf.extend_from_slice(&chunk[..n]);
        };
        let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut first = header_text
            .lines()
            .next()
            .unwrap_or_default()
            .split_whitespace();
        let method = first.next().unwrap_or_default().to_string();
        let path = first.next().unwrap_or_default().to_string();
        let content_len = header_text
            .lines()
            .skip(1)
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut body = buf[header_end + 4..].to_vec();
        while body.len() < content_len {
            let n = stream.read(&mut chunk).await.unwrap();
            assert!(n > 0, "EOF reading HTTP body");
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(content_len);
        (method, path, body)
    }

    #[cfg(unix)]
    async fn write_json_response<S: tokio::io::AsyncWrite + Unpin>(
        stream: &mut S,
        status: u16,
        reason: &str,
        body: &str,
    ) {
        use tokio::io::AsyncWriteExt;
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
    }

    #[cfg(unix)]
    fn mock_runtime_for_socket(sock: &std::path::Path) -> ContainerRuntime {
        let uri = format!("unix://{}", sock.display());
        let docker =
            bollard::Docker::connect_with_socket(&uri, 10, bollard::API_DEFAULT_VERSION).unwrap();
        ContainerRuntime {
            docker,
            endpoint: crate::container::EngineEndpoint {
                kind: crate::container::EngineKind::Unknown,
                uri,
                source: "test".into(),
            },
            cfg: crate::container::ContainerConfig::default(),
            oci_runtime: tokio::sync::Mutex::new(None),
            engine_cpus: tokio::sync::Mutex::new(None),
            snap: tokio::sync::OnceCell::new(),
            runsc_files: tokio::sync::OnceCell::new(),
            podman_version: tokio::sync::OnceCell::new(),
            engine_caps: tokio::sync::Mutex::new(None),
            claimed_creates: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_tree_network_retries_overlap_and_handles_bounds_and_concurrency() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Retries distinct subnets on 403/400 overlap responses until creation succeeds.
        {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("retry.sock");
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let attempts = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let attempts_srv = attempts.clone();
            let server = tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let (method, path, body) = read_http_request(&mut s).await;
                    if method == "GET" && path.contains("filters=") {
                        write_json_response(&mut s, 200, "OK", "[]").await;
                    } else if method == "GET" && path.ends_with("/networks") {
                        let existing = r#"[{"Name":"bridge","IPAM":{"Config":[{"Subnet":"172.17.0.0/16"}]}},{"Name":"other","IPAM":{"Config":[{"Subnet":"172.20.0.0/24"}]}}]"#;
                        write_json_response(&mut s, 200, "OK", existing).await;
                    } else if method == "GET" && path.contains("/networks/cua-t-") {
                        write_json_response(&mut s, 404, "Not Found", r#"{"message":"not found"}"#)
                            .await;
                    } else if method == "POST" && path.ends_with("/networks/create") {
                        let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let subnet = doc["IPAM"]["Config"][0]["Subnet"]
                            .as_str()
                            .expect("explicit IPAM subnet")
                            .to_string();
                        let count = {
                            let mut seen = attempts_srv.lock().unwrap();
                            seen.push(subnet);
                            seen.len()
                        };
                        match count {
                            1 => {
                                write_json_response(
                                    &mut s,
                                    403,
                                    "Forbidden",
                                    r#"{"message":"Pool overlaps with other one on this address space"}"#,
                                )
                                .await;
                            }
                            2 => {
                                write_json_response(
                                    &mut s,
                                    400,
                                    "Bad Request",
                                    r#"{"message":"Pool overlaps with other one on this address space"}"#,
                                )
                                .await;
                            }
                            _ => {
                                write_json_response(
                                    &mut s,
                                    201,
                                    "Created",
                                    r#"{"Id":"net-ok","Warning":""}"#,
                                )
                                .await;
                                break;
                            }
                        }
                    } else {
                        panic!("unexpected request {method} {path}");
                    }
                }
            });

            let rt = mock_runtime_for_socket(&sock);
            let plan = TreeSubnetPlan {
                pools: TREE_SUBNET_POOLS,
                prefix: TREE_SUBNET_PREFIX,
                start_index: 0,
                max_attempts: 4,
            };
            let net = rt
                .ensure_tree_network_with_plan("sb1", "tree-retry", "home-test", plan)
                .await
                .unwrap();
            assert_eq!(net, tree_network("home-test", "tree-retry"));
            server.await.unwrap();
            let seen = attempts.lock().unwrap().clone();
            assert_eq!(seen.len(), 3, "{seen:?}");
            assert!(!seen.contains(&"172.20.0.0/24".to_string()), "{seen:?}");
            let unique: std::collections::HashSet<&str> = seen.iter().map(String::as_str).collect();
            assert_eq!(
                unique.len(),
                3,
                "each retry must pick a fresh subnet: {seen:?}"
            );
            // Jumping by 257 moves the second attempt out of 172.20.0.0/16.
            assert!(seen[0].starts_with("172.20."), "{seen:?}");
            assert!(seen[1].starts_with("172.21."), "{seen:?}");
        }

        // 2. Non-overlap errors fail fast without retrying, and bounded overlap retries stop.
        {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("bounds.sock");
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let posts = Arc::new(AtomicUsize::new(0));
            let posts_srv = posts.clone();
            let server = tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let (method, path, _) = read_http_request(&mut s).await;
                    if method == "GET" && path.contains("/networks/cua-t-") {
                        write_json_response(&mut s, 404, "Not Found", r#"{"message":"not found"}"#)
                            .await;
                    } else if method == "GET" {
                        write_json_response(&mut s, 200, "OK", "[]").await;
                    } else if method == "POST" && path.ends_with("/networks/create") {
                        let n = posts_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        if n == 1 {
                            write_json_response(
                                &mut s,
                                403,
                                "Forbidden",
                                r#"{"message":"permission denied"}"#,
                            )
                            .await;
                        } else {
                            write_json_response(
                                &mut s,
                                403,
                                "Forbidden",
                                r#"{"message":"Pool overlaps with other one on this address space"}"#,
                            )
                            .await;
                        }
                    }
                }
            });

            let rt = mock_runtime_for_socket(&sock);
            let err = rt
                .ensure_tree_network_with_plan(
                    "sb1",
                    "tree-denied",
                    "home-test",
                    TreeSubnetPlan {
                        pools: TREE_SUBNET_POOLS,
                        prefix: 24,
                        start_index: 0,
                        max_attempts: 4,
                    },
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("permission denied"), "{err}");
            assert_eq!(posts.load(Ordering::SeqCst), 1);

            let err = rt
                .ensure_tree_network_with_plan(
                    "sb1",
                    "tree-overlap-cap",
                    "home-test",
                    TreeSubnetPlan {
                        pools: &[(Ipv4Addr::new(172, 20, 0, 0), 22)],
                        prefix: 24,
                        start_index: 0,
                        max_attempts: 3,
                    },
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("Pool overlaps"), "{err}");
            assert_eq!(posts.load(Ordering::SeqCst), 4);
            server.abort();
        }

        // 3. Exhausted pool reports an explicit error without calling POST /networks/create.
        {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("full.sock");
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let posts = Arc::new(AtomicUsize::new(0));
            let posts_srv = posts.clone();
            let server = tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let (method, path, _) = read_http_request(&mut s).await;
                    if method == "GET" && path.contains("filters=") {
                        write_json_response(&mut s, 200, "OK", "[]").await;
                    } else if method == "GET" && path.ends_with("/networks") {
                        let full = r#"[{"Name":"a","IPAM":{"Config":[{"Subnet":"172.20.0.0/24"}]}},{"Name":"b","IPAM":{"Config":[{"Subnet":"172.20.1.0/24"}]}}]"#;
                        write_json_response(&mut s, 200, "OK", full).await;
                    } else if method == "GET" && path.contains("/networks/cua-t-") {
                        write_json_response(&mut s, 404, "Not Found", r#"{"message":"not found"}"#)
                            .await;
                    } else if method == "POST" {
                        posts_srv.fetch_add(1, Ordering::SeqCst);
                        write_json_response(&mut s, 500, "Error", r#"{"message":"unexpected"}"#)
                            .await;
                    }
                }
            });

            let rt = mock_runtime_for_socket(&sock);
            let err = rt
                .ensure_tree_network_with_plan(
                    "sb1",
                    "tree-full",
                    "home-test",
                    TreeSubnetPlan {
                        pools: &[(Ipv4Addr::new(172, 20, 0, 0), 23)],
                        prefix: 24,
                        start_index: 0,
                        max_attempts: 4,
                    },
                )
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("all 2 candidate tree subnets are in use"),
                "{err}"
            );
            assert_eq!(posts.load(Ordering::SeqCst), 0);
            server.abort();
        }

        // 4. Two concurrent in-process callers with the same start_index lease distinct subnets.
        {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("concurrent.sock");
            let listener = Arc::new(tokio::net::UnixListener::bind(&sock).unwrap());
            let barrier = Arc::new(tokio::sync::Barrier::new(2));
            let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let l_srv = listener.clone();
            let b_srv = barrier.clone();
            let s_srv = seen.clone();
            let server = tokio::spawn(async move {
                while let Ok((mut s, _)) = l_srv.accept().await {
                    let b = b_srv.clone();
                    let seen = s_srv.clone();
                    tokio::spawn(async move {
                        let (method, path, body) = read_http_request(&mut s).await;
                        if method == "GET" && path.contains("/networks/cua-t-") {
                            write_json_response(
                                &mut s,
                                404,
                                "Not Found",
                                r#"{"message":"not found"}"#,
                            )
                            .await;
                        } else if method == "GET" {
                            write_json_response(&mut s, 200, "OK", "[]").await;
                        } else if method == "POST" && path.ends_with("/networks/create") {
                            let doc: serde_json::Value = serde_json::from_slice(&body).unwrap();
                            let subnet = doc["IPAM"]["Config"][0]["Subnet"]
                                .as_str()
                                .unwrap()
                                .to_string();
                            seen.lock().unwrap().push(subnet);
                            b.wait().await;
                            write_json_response(
                                &mut s,
                                201,
                                "Created",
                                r#"{"Id":"net-ok","Warning":""}"#,
                            )
                            .await;
                        }
                    });
                }
            });

            let rt = Arc::new(mock_runtime_for_socket(&sock));
            const POOL: &[(Ipv4Addr, u8)] = &[(Ipv4Addr::new(172, 20, 0, 0), 23)];
            let (r1, r2) = tokio::join!(
                rt.ensure_tree_network_with_plan(
                    "a",
                    "tree-a",
                    "home-test",
                    TreeSubnetPlan {
                        pools: POOL,
                        prefix: 24,
                        start_index: 0,
                        max_attempts: 2,
                    },
                ),
                rt.ensure_tree_network_with_plan(
                    "b",
                    "tree-b",
                    "home-test",
                    TreeSubnetPlan {
                        pools: POOL,
                        prefix: 24,
                        start_index: 0,
                        max_attempts: 2,
                    },
                ),
            );
            r1.unwrap();
            r2.unwrap();
            let mut got = seen.lock().unwrap().clone();
            got.sort();
            assert_eq!(got, vec!["172.20.0.0/24", "172.20.1.0/24"]);
            server.abort();
        }

        // 5. If a concurrent creator wins on the same tree network name, return Ok on first try.
        {
            let dir = tempfile::tempdir().unwrap();
            let sock = dir.path().join("same-net.sock");
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let inspects = Arc::new(AtomicUsize::new(0));
            let posts = Arc::new(AtomicUsize::new(0));
            let i_srv = inspects.clone();
            let p_srv = posts.clone();
            let expected = tree_network("home-test", "tree-race");
            let expected_srv = expected.clone();
            let server = tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let (method, path, _) = read_http_request(&mut s).await;
                    if method == "GET" && path.contains("/networks/cua-t-") {
                        let n = i_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        if n == 1 {
                            write_json_response(
                                &mut s,
                                404,
                                "Not Found",
                                r#"{"message":"not found"}"#,
                            )
                            .await;
                        } else {
                            let body = format!(r#"{{"Name":"{expected_srv}","Id":"net-winner"}}"#);
                            write_json_response(&mut s, 200, "OK", &body).await;
                            break;
                        }
                    } else if method == "GET" {
                        write_json_response(&mut s, 200, "OK", "[]").await;
                    } else if method == "POST" && path.ends_with("/networks/create") {
                        p_srv.fetch_add(1, Ordering::SeqCst);
                        write_json_response(
                            &mut s,
                            409,
                            "Conflict",
                            r#"{"message":"network already exists"}"#,
                        )
                        .await;
                    }
                }
            });

            let rt = mock_runtime_for_socket(&sock);
            let got = rt
                .ensure_tree_network_with_plan(
                    "sb1",
                    "tree-race",
                    "home-test",
                    TreeSubnetPlan {
                        pools: TREE_SUBNET_POOLS,
                        prefix: 24,
                        start_index: 0,
                        max_attempts: 4,
                    },
                )
                .await
                .unwrap();
            assert_eq!(got, expected);
            assert_eq!(posts.load(Ordering::SeqCst), 1);
            assert!(recently_made(&expected));
            server.await.unwrap();
        }
    }
}
