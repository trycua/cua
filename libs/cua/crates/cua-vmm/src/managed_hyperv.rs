//! The built-in Linux runtime on Windows as a Hyper-V virtual machine: the
//! second engine next to [`super::wsl`], for PCs and servers where Hyper-V is
//! already on and WSL 2 is not (Windows Server has no WSL 2), and for anyone
//! who sets `runtime.windows_backend = "hyperv"`.
//!
//! # How it works
//!
//! It is the Mac's runtime ([`super`]: Colima on Virtualization.framework)
//! moved to Hyper-V, with the same disk.
//!
//! * **The disk.** `ghcr.io/trycua/runtime-gvisor` (the same pinned layer the
//!   Mac downloads: Ubuntu 24.04 with Docker and gVisor's `runsc` baked in). Its
//!   amd64 build carries a small initramfs with the Hyper-V storage driver
//!   (`libs/images/runtime-gvisor/build.sh`): the Colima base image has none and
//!   its kernel finds the root disk only through built-in virtio drivers, so on
//!   Hyper-V's synthetic SCSI controller (a module, `hv_storvsc`) it panics with
//!   "Cannot open root device". (A generation 1 machine does not help: the
//!   kernel's `ata_piix` ignores emulated IDE disks under Hyper-V on purpose.) It unpacks to a raw disk; cua writes it as a fixed VHD
//!   (the raw bytes plus the 512-byte footer, [`vhd_fixed_footer`]) and
//!   `Convert-VHD` turns that into a dynamic VHDX, which Hyper-V boots as a
//!   generation 2 (UEFI) machine. No `qemu-img` is involved, and the VHDX is
//!   not a sparse file (Hyper-V refuses those).
//! * **The first boot** is configured by a cloud-init seed cua writes itself
//!   ([`crate::cloudinit::Seed`]): the `cua` user with this home's own SSH
//!   key, Docker's `daemon.json` (gVisor the default runtime, as on the Mac;
//!   bridge networks away from the subnets Hyper-V and WSL pick), an SSH host
//!   key made for this VM, and a small
//!   service that pings the switch's gateway at every boot so the host learns
//!   the VM's address.
//! * **The network** is Hyper-V's Default Switch (NAT and DHCP, no setup). The
//!   VM's MAC is fixed ([`mac`]); the host finds its address from the VM's
//!   integration reports when it has them, else from the neighbor table by
//!   that MAC. Windows Server has no Default Switch: every Cua install on the
//!   machine then shares one switch and NAT ([`OWN_SWITCH`]), each VM at an address
//!   it leased there ([`LEASE`]), and the last VM to leave takes them away when an
//!   administrator removes it ([`RELEASE`]).
//! * **A pipe, not a TCP port.** As for WSL, Windows reaches the engine at the
//!   named pipe `\\.\pipe\cua-engine-<tag>`; every connection runs
//!   `ssh cua@<vm> docker system dial-stdio` with this home's key
//!   ([`ssh_args`]). Docker is never published on a TCP port.
//! * **Only this VM is talked to.** Other machines share the Default Switch and
//!   could take the VM's address, so `ssh` accepts one host key: the one cua made
//!   and gave the VM in its seed ([`known_hosts_in`]). The key reaches the VM
//!   through its DVD drive, never over the network. Without a pinned key nothing
//!   connects; [`set_up`] then gives the VM a new one, and its disk stays.
//! * **Lifecycle.** Created on the first Linux Space that needs it, started on
//!   demand, powered off when no Linux Space runs ([`stop`]); [`remove`]
//!   deletes the VM, its disk and the key.
//! * **Permission.** Hyper-V is managed by administrators and the
//!   `Hyper-V Administrators` group. [`probe`] says plainly when this account
//!   is in neither, and when the feature is off.
//!
//! Differences from the WSL engine: a VM of its own (the Spaces share nothing
//! with the user's other WSL distributions), memory and processors set by cua
//! rather than `.wslconfig`, and gVisor isolation as on the Mac.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

#[cfg(feature = "lume")]
use super::setup::Next;
use super::setup::{Record, State};
use super::wsl;
use crate::error::{Result, VmmError};
use crate::host;

/// The VM's name is this prefix and the home's tag ([`vm_name`]).
pub const VM_PREFIX: &str = "cua-runtime-";

/// Hyper-V's built-in NAT switch (Windows 10 and 11 have it, Windows Server does not).
pub const SWITCH: &str = "Default Switch";

/// Without a Default Switch the VMs of every Cua install on this PC share this
/// switch and its NAT (making them takes an administrator once). The subnet is away
/// from Docker's pools ([`wsl::BRIDGE_CIDR`], [`wsl::ADDRESS_POOL`]) and the Default
/// Switch's.
pub const OWN_SWITCH: &str = "cua-runtime";
pub const OWN_PREFIX: &str = "10.232.0.0/24";
pub const OWN_GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 232, 0, 1);

/// The address every VM on [`OWN_SWITCH`] had before addresses were leased. A VM
/// without a lease has it, so no new VM gets it.
const LEGACY_GUEST: Ipv4Addr = Ipv4Addr::new(10, 232, 0, 2);

/// The Linux user cua logs in as (SSH key only, passwordless sudo).
pub const GUEST_USER: &str = "cua";

/// The VM's disk can grow to this many GiB (a dynamic VHDX: it takes what
/// the images and Spaces use).
pub const DISK_GIB: u64 = 60;

/// Bumped when a setup change must reach machines that are there. Their disk
/// stays: they get the machine settings and the cloud-init seed again
/// ([`set_up`]), so whatever a new version adds to the guest goes in
/// [`guest_user_data`].
///
/// 2: the VM's SSH host key comes from the seed and is pinned here.
pub const SETUP_VERSION: u32 = 2;

/// Which engine the Windows runtime uses.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Backend {
    /// WSL 2 when it works, else Hyper-V when it does, and whichever this
    /// home already set up.
    #[default]
    Auto,
    /// Only WSL 2.
    Wsl,
    /// Only Hyper-V.
    Hyperv,
}

impl Backend {
    /// `auto`, `wsl` or `hyperv`.
    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Self::Auto),
            "wsl" | "wsl2" | "wsl 2" => Some(Self::Wsl),
            "hyperv" | "hyper-v" => Some(Self::Hyperv),
            _ => None,
        }
    }

    /// The setting's word.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Wsl => "wsl",
            Self::Hyperv => "hyperv",
        }
    }

    /// The setting now (the environment, else the config file, else auto).
    pub fn current() -> Self {
        crate::kinds::windows_backend_word()
            .and_then(|w| Self::parse(&w))
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Names and paths
// ---------------------------------------------------------------------------

/// This home's VM.
pub fn vm_name() -> String {
    format!("{VM_PREFIX}{}", wsl::tag())
}

/// The VM's fixed MAC (Hyper-V's `00-15-5D` prefix and the home's tag), 12 hex
/// digits: it is how the host finds the VM's address.
pub fn mac() -> String {
    format!("00155D{}", wsl::tag()[..6].to_ascii_uppercase())
}

/// `<runtime root>/hyperv`: the VM's disk, seed and key.
pub fn dir() -> PathBuf {
    super::root().join("hyperv")
}

/// The VM's disk.
fn disk_in(dir: &Path) -> PathBuf {
    dir.join("disk.vhdx")
}

/// The raw disk the VM's is converted from.
#[cfg(feature = "lume")]
fn fixed_in(dir: &Path) -> PathBuf {
    dir.join("disk-fixed.vhd")
}

/// The cloud-init seed the VM boots with.
fn seed_in(dir: &Path) -> PathBuf {
    dir.join("seed.iso")
}

/// The private key cua logs into the VM with (this user's: no one else can read it).
pub fn key_path() -> PathBuf {
    key_in(&dir())
}

fn key_in(dir: &Path) -> PathBuf {
    dir.join("ssh").join("id_ed25519")
}

/// The one host key `ssh` accepts for the VM, under its name ([`vm_name`]): its
/// address changes, and is not what identifies it.
fn known_hosts_in(dir: &Path) -> PathBuf {
    dir.join("ssh").join("known_hosts")
}

fn record_in(dir: &Path) -> Record {
    Record::new(dir, &vm_name(), disk_in(dir), SETUP_VERSION)
}

/// How far this home's setup got.
pub fn state() -> State {
    record_in(&dir()).state()
}

/// The switch this home's VM is on (written by setup).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Network {
    /// Hyper-V's [`SWITCH`].
    Default,
    /// [`OWN_SWITCH`], at the leased address; `None` when an older cua set it up,
    /// at [`LEGACY_GUEST`] and without a lease.
    Own(Option<Ipv4Addr>),
}

/// What setup wrote about the VM's switch; `None` when it did not.
fn network_in(dir: &Path) -> Option<Network> {
    let text = std::fs::read_to_string(dir.join("network")).ok()?;
    let mut words = text.split_whitespace();
    match words.next()? {
        "own" => Some(Network::Own(words.next().and_then(guest_address))),
        "default" => Some(Network::Default),
        _ => None,
    }
}

#[cfg(feature = "lume")]
fn write_network(dir: &Path, network: Network) -> Result<()> {
    let text = match network {
        Network::Default => "default\n".to_string(),
        Network::Own(None) => "own\n".to_string(),
        Network::Own(Some(address)) => format!("own {address}\n"),
    };
    Ok(host::write_durable(&dir.join("network"), text.as_bytes())?)
}

/// `word` as an address a VM on [`OWN_SWITCH`] can have.
fn guest_address(word: &str) -> Option<Ipv4Addr> {
    let address: Ipv4Addr = word.trim().parse().ok()?;
    let [a, b, c, host] = address.octets();
    let [x, y, z, gateway] = OWN_GATEWAY.octets();
    ([a, b, c] == [x, y, z] && host > gateway && host < 255).then_some(address)
}

/// The fixed address of the VM in `dir`; `None` on the Default Switch, which gives
/// it one.
fn own_address(dir: &Path) -> Option<Ipv4Addr> {
    match network_in(dir)? {
        Network::Own(address) => Some(address.unwrap_or(LEGACY_GUEST)),
        Network::Default => None,
    }
}

/// The addresses to ask for on [`OWN_SWITCH`], best first: the one the VM has, then
/// every one but [`LEGACY_GUEST`], from a place that depends on the home's `tag`.
#[cfg(feature = "lume")]
fn address_candidates(has: Option<Ipv4Addr>, tag: &str) -> Vec<Ipv4Addr> {
    let [a, b, c, legacy] = LEGACY_GUEST.octets();
    let hosts: Vec<u8> = (legacy + 1..255).collect();
    let start = u32::from_str_radix(tag, 16).unwrap_or(0) as usize % hosts.len();
    has.into_iter()
        .chain(
            hosts[start..]
                .iter()
                .chain(&hosts[..start])
                .map(|host| Ipv4Addr::new(a, b, c, *host))
                .filter(|address| Some(*address) != has),
        )
        .collect()
}

/// The VM's network configuration when it has addresses of its own: a static
/// address on the NIC with [`mac`].
pub fn network_config(address: Ipv4Addr, dns: &[String]) -> String {
    let m = mac();
    let colons = m
        .as_bytes()
        .chunks(2)
        .map(|c| String::from_utf8_lossy(c).to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(":");
    let servers = dns.join(", ");
    format!(
        "version: 2\nethernets:\n  cua0:\n    match:\n      macaddress: \"{colons}\"\n    set-name: cua0\n    addresses: [{address}/24]\n    routes:\n      - to: default\n        via: {OWN_GATEWAY}\n    nameservers:\n      addresses: [{servers}]\n"
    )
}

/// The name servers the VM uses: the host's own (so a network that only lets its
/// own DNS through works), then public ones, at most four. The runtime image has no
/// systemd-resolved, so `/etc/resolv.conf` is written from this list.
pub fn dns_servers(host: &[String]) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for s in host
        .iter()
        .map(|s| s.trim().to_string())
        .chain(["1.1.1.1".to_string(), "8.8.8.8".to_string()])
    {
        let usable = s
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified())
            && s != OWN_GATEWAY.to_string();
        if usable && !v.contains(&s) {
            v.push(s);
        }
    }
    v.truncate(4);
    v
}

/// The host's IPv4 name servers (what Windows uses now).
#[cfg(feature = "lume")]
async fn host_dns(shell: &dyn PowerShell) -> Vec<String> {
    let out = shell
        .run(HOST_DNS, &json!({}), 60)
        .await
        .unwrap_or_default();
    out.lines().map(|l| l.trim().to_string()).collect()
}

// ---------------------------------------------------------------------------
// The disk: raw bytes as a fixed VHD
// ---------------------------------------------------------------------------

/// The CHS geometry the VHD specification derives from a size.
pub fn vhd_geometry(size: u64) -> (u16, u8, u8) {
    let sectors = (size / 512).min(65535 * 16 * 255);
    let (spt, heads, cth);
    if sectors >= 65535 * 16 * 63 {
        spt = 255u64;
        heads = 16u64;
        cth = sectors / spt;
    } else {
        let mut s = 17u64;
        let mut c = sectors / s;
        let mut h = c.div_ceil(1024).max(4);
        if c >= h * 1024 || h > 16 {
            s = 31;
            h = 16;
            c = sectors / s;
        }
        if c >= h * 1024 {
            s = 63;
            h = 16;
            c = sectors / s;
        }
        spt = s;
        heads = h;
        cth = c;
    }
    ((cth / heads) as u16, heads as u8, spt as u8)
}

/// The 512-byte footer that makes `size` bytes of raw disk a fixed VHD:
/// `Convert-VHD` reads that and writes a VHDX. `timestamp` counts seconds since
/// 2000-01-01.
pub fn vhd_fixed_footer(size: u64, id: [u8; 16], timestamp: u32) -> [u8; 512] {
    let mut f = [0u8; 512];
    f[0..8].copy_from_slice(b"conectix");
    f[8..12].copy_from_slice(&2u32.to_be_bytes()); // features: reserved bit
    f[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // file format version
    f[16..24].copy_from_slice(&u64::MAX.to_be_bytes()); // data offset: fixed disk
    f[24..28].copy_from_slice(&timestamp.to_be_bytes());
    f[28..32].copy_from_slice(b"cua ");
    f[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    f[36..40].copy_from_slice(b"Wi2k");
    f[40..48].copy_from_slice(&size.to_be_bytes()); // original size
    f[48..56].copy_from_slice(&size.to_be_bytes()); // current size
    let (cylinders, heads, sectors) = vhd_geometry(size);
    f[56..58].copy_from_slice(&cylinders.to_be_bytes());
    f[58] = heads;
    f[59] = sectors;
    f[60..64].copy_from_slice(&2u32.to_be_bytes()); // disk type: fixed
    f[68..84].copy_from_slice(&id);
    let sum: u32 = f.iter().map(|b| *b as u32).fold(0u32, u32::wrapping_add);
    f[64..68].copy_from_slice(&(!sum).to_be_bytes());
    f
}

/// Unpacks the gzipped raw disk at `gz` into `out` with its VHD footer; `done`
/// hears the compressed bytes read so far. Returns the virtual size.
#[cfg(feature = "lume")]
pub fn gz_to_fixed_vhd(gz: &Path, out: &Path, done: &dyn Fn(u64)) -> Result<u64> {
    use std::io::{BufReader, BufWriter, Read, Write};
    struct Counting<'a, R> {
        inner: R,
        read: u64,
        done: &'a dyn Fn(u64),
    }
    impl<R: Read> Read for Counting<'_, R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.read += n as u64;
            (self.done)(self.read);
            Ok(n)
        }
    }
    let file = std::fs::File::open(gz)?;
    let counting = Counting {
        inner: BufReader::new(file),
        read: 0,
        done,
    };
    let mut decoder = flate2::read::GzDecoder::new(counting);
    let mut w = BufWriter::with_capacity(1 << 20, std::fs::File::create(out)?);
    let mut size = std::io::copy(&mut decoder, &mut w)?;
    // A raw disk is whole sectors; pad in case it is not.
    if size % 512 != 0 {
        let pad = 512 - size % 512;
        w.write_all(&vec![0u8; pad as usize])?;
        size += pad;
    }
    let id = disk_id(gz, size);
    let since_2000 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().saturating_sub(946_684_800) as u32)
        .unwrap_or(0);
    w.write_all(&vhd_fixed_footer(size, id, since_2000))?;
    w.flush()?;
    Ok(size)
}

/// 16 stable bytes for a disk's unique id.
#[cfg(feature = "lume")]
fn disk_id(gz: &Path, size: u64) -> [u8; 16] {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(format!("{}:{size}:{}", gz.display(), wsl::tag()).as_bytes());
    let mut id = [0u8; 16];
    id.copy_from_slice(&d[..16]);
    id
}

// ---------------------------------------------------------------------------
// What the VM boots with
// ---------------------------------------------------------------------------

/// Docker's `daemon.json` in the VM: gVisor the default runtime as in the
/// Mac's profile ([`super::profile_yaml`]), and bridge networks away from the
/// subnets Hyper-V's Default Switch and WSL pick.
pub fn daemon_json() -> String {
    serde_json::json!({
        "bip": wsl::BRIDGE_CIDR,
        "default-address-pools": [{"base": wsl::ADDRESS_POOL, "size": 24}],
        "default-runtime": "runsc",
        "runtimes": {
            "runsc": {"path": "/usr/local/bin/runsc", "runtimeArgs": ["--allow-suid", "--overlay2=none", "--host-uds=create"]},
            "cua-runsc": {"path": "/usr/local/lib/cua/cua-runsc", "runtimeArgs": ["--allow-suid"]}
        },
        "log-driver": "local",
        "log-opts": {"max-size": "20m", "max-file": "3"}
    })
    .to_string()
}

/// A small program, run at every boot, that pings the switch's gateway until it
/// answers: the host's neighbor table then has the VM's address.
const ANNOUNCE: &str = "#!/bin/sh\nfor i in $(seq 1 60); do\n  g=$(ip route | awk '/default/ {print $3; exit}')\n  if [ -n \"$g\" ] && ping -c1 -W1 \"$g\" >/dev/null 2>&1; then exit 0; fi\n  sleep 2\ndone\nexit 0\n";

const ANNOUNCE_UNIT: &str = "[Unit]\nDescription=Tell the host this VM's address\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nType=oneshot\nExecStart=/usr/local/bin/cua-announce\n\n[Install]\nWantedBy=multi-user.target\n";

/// The VM's SSH host key.
pub struct HostKey {
    /// In OpenSSH's PEM format.
    pub private: String,
    /// `ssh-ed25519 <base64>`, without a comment.
    pub public: String,
}

/// The type and key of an Ed25519 public key line, without its comment; `None`
/// when it is anything else.
fn ed25519_public(line: &str) -> Option<String> {
    use base64::Engine as _;
    let mut words = line.split_whitespace();
    let (kind, key) = (words.next()?, words.next()?);
    let blob = base64::engine::general_purpose::STANDARD.decode(key).ok()?;
    // RFC 8709: the string "ssh-ed25519", then the 32-byte key as a string.
    let head = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";
    (kind == "ssh-ed25519" && blob.len() == head.len() + 32 && blob.starts_with(head))
        .then(|| format!("{kind} {key}"))
}

/// Makes a host key. Its private half is only kept in the seed.
#[cfg(feature = "lume")]
async fn new_host_key(dir: &Path) -> Result<HostKey> {
    let ssh = dir.join("ssh");
    std::fs::create_dir_all(&ssh)?;
    let tmp = tempfile::Builder::new()
        .prefix("host-key-")
        .tempdir_in(&ssh)?;
    let path = crate::cloudinit::ensure_ssh_key(&tmp.path().join("key")).await?;
    let private = std::fs::read_to_string(&path)?;
    let public = std::fs::read_to_string(path.with_extension("pub"))?;
    let public = ed25519_public(&public)
        .ok_or_else(|| VmmError::other("ssh-keygen did not make an Ed25519 host key"))?;
    tmp.close()?;
    Ok(HostKey { private, public })
}

/// The `known_hosts` line that pins `public` to this home's VM.
fn known_hosts_line(public: &str) -> String {
    format!("{} {public}\n", vm_name())
}

/// The `known_hosts` file in `dir`, when it pins exactly one key to this home's VM.
fn pinned_in(dir: &Path) -> Result<PathBuf> {
    let path = known_hosts_in(dir);
    let pins = std::fs::read_to_string(&path).is_ok_and(|text| {
        text.strip_prefix(&format!("{} ", vm_name()))
            .and_then(ed25519_public)
            .is_some_and(|public| text == known_hosts_line(&public))
    });
    if pins {
        return Ok(path);
    }
    Err(VmmError::other(format!(
        "Cua has no SSH host key for the built-in Linux runtime's Hyper-V virtual machine {} \
         ({}), so it does not connect to it. Create or start a Linux Space: Cua then restarts the \
         virtual machine with a new key and keeps its disk and Spaces",
        vm_name(),
        path.display()
    )))
}

/// The VM's cloud-config: the `cua` user with `public_key`, the SSH host key
/// `host_key` (cloud-init deletes every other one), Docker's configuration and
/// the address announcement.
pub fn guest_user_data(public_key: &str, host_key: &HostKey, dns: &[String]) -> String {
    let resolv: String = dns.iter().map(|d| format!("nameserver {d}\\n")).collect();
    let indent = |s: &str| {
        s.lines()
            .map(|l| format!("      {l}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "#cloud-config\n\
         users:\n\
         \x20 - default\n\
         \x20 - name: {GUEST_USER}\n\
         \x20   groups: [docker]\n\
         \x20   sudo: ALL=(ALL) NOPASSWD:ALL\n\
         \x20   shell: /bin/bash\n\
         \x20   lock_passwd: true\n\
         \x20   ssh_authorized_keys:\n\
         \x20     - {key}\n\
         ssh_pwauth: false\n\
         disable_root: true\n\
         ssh_deletekeys: true\n\
         ssh_keys:\n\
         \x20 ed25519_private: |\n\
         {host_private}\n\
         \x20 ed25519_public: {host_public}\n\
         manage_etc_hosts: localhost\n\
         bootcmd:\n\
         \x20 - |\n\
         \x20   rm -f /etc/resolv.conf\n\
         \x20   printf '{resolv}' > /etc/resolv.conf\n\
         write_files:\n\
         \x20 - path: /etc/docker/daemon.json\n\
         \x20   permissions: '0644'\n\
         \x20   content: |\n\
         {daemon}\n\
         \x20 - path: /usr/local/bin/cua-announce\n\
         \x20   permissions: '0755'\n\
         \x20   content: |\n\
         {announce}\n\
         \x20 - path: /etc/systemd/system/cua-announce.service\n\
         \x20   permissions: '0644'\n\
         \x20   content: |\n\
         {unit}\n\
         runcmd:\n\
         \x20 - [systemctl, daemon-reload]\n\
         \x20 - [systemctl, enable, --now, cua-announce.service]\n\
         \x20 - [systemctl, restart, docker]\n",
        key = public_key.trim(),
        host_private = indent(host_key.private.trim()),
        host_public = host_key.public,
        daemon = indent(&daemon_json()),
        announce = indent(ANNOUNCE),
        unit = indent(ANNOUNCE_UNIT),
    )
}

/// `path` as the value of an `ssh -o` option that takes a list of files: quoted
/// (spaces separate files) and with `/` (a backslash can escape).
fn ssh_file_option(path: &Path) -> String {
    let path = path.display().to_string();
    format!("\"{}\"", path.replace('\\', "/"))
}

/// The arguments of the `ssh` that runs `remote` in the VM at `ip` with `key`.
/// Only the host key `known_hosts` has for [`vm_name`] is accepted, whatever the
/// address; the user's and the system's ssh settings are not read, so they cannot
/// add another way to trust a host.
pub fn ssh_args(ip: &str, key: &Path, known_hosts: &Path, remote: &str) -> Vec<String> {
    let known_hosts = ssh_file_option(known_hosts);
    let mut v: Vec<String> = ["-F", "none", "-i", &key.display().to_string()]
        .map(String::from)
        .to_vec();
    for option in [
        "IdentitiesOnly=yes",
        "BatchMode=yes",
        "StrictHostKeyChecking=yes",
        &format!("UserKnownHostsFile={known_hosts}"),
        &format!("GlobalKnownHostsFile={known_hosts}"),
        &format!("HostKeyAlias={}", vm_name()),
        "HostKeyAlgorithms=ssh-ed25519",
        "CheckHostIP=no",
        "UpdateHostKeys=no",
        "VerifyHostKeyDNS=no",
        "LogLevel=ERROR",
        "ConnectTimeout=10",
        "ServerAliveInterval=20",
    ] {
        v.push("-o".into());
        v.push(option.into());
    }
    v.push("-T".into());
    v.push(format!("{GUEST_USER}@{ip}"));
    v.push(remote.to_string());
    v
}

/// What the pipe's clients run in the VM: Docker's socket on stdin and stdout.
pub const DIAL_COMMAND: &str = "docker system dial-stdio";

/// The arguments of the `ssh` that carries one TCP connection to `127.0.0.1:port`
/// in the VM (`-W`: its stdin and stdout are the connection).
pub fn ssh_forward_args(ip: &str, key: &Path, known_hosts: &Path, port: u16) -> Vec<String> {
    let mut v = ssh_args(ip, key, known_hosts, "");
    // ssh_args ends with the destination and the (empty) command: replace both.
    v.truncate(v.len() - 2);
    v.push("-W".into());
    v.push(format!("127.0.0.1:{port}"));
    v.push(format!("{GUEST_USER}@{ip}"));
    v
}

/// Run in the VM (as one long-lived `ssh`): every second, the ports Docker publishes
/// there (each is held by a `docker-proxy` on the VM's loopback), as one line of numbers.
pub const PORTS_SCRIPT: &str = "while true; do sudo ss -ltnHp 2>/dev/null | awk '/docker-proxy/ {n = split($4, a, \":\"); print a[n]}' | sort -un | tr '\\n' ' '; echo; sleep 1; done";

/// The ports on one line of [`PORTS_SCRIPT`]'s output.
pub fn parse_ports(line: &str) -> Vec<u16> {
    let mut v: Vec<u16> = line
        .split_whitespace()
        .filter_map(|w| w.parse::<u16>().ok())
        .filter(|p| *p >= 1024)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

// ---------------------------------------------------------------------------
// What is there
// ---------------------------------------------------------------------------

/// What `doctor` and `ensure` find out about Hyper-V.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    /// Hyper-V is on and this account may manage it. `vm` is this home's VM
    /// state (`Off`, `Running`, `Saved`) when it exists.
    Available { vm: Option<String> },
    /// What to turn on or fix.
    Unavailable(String),
}

/// Hyper-V is not on.
pub const NOT_ENABLED: &str = "Hyper-V is not turned on. Cua Spaces can run Linux in a Hyper-V \
    virtual machine on Windows Pro, Enterprise, Education and Server: turn on the Hyper-V feature \
    (an administrator runs `Enable-WindowsOptionalFeature -Online -FeatureName Microsoft-Hyper-V \
    -All` on Windows, or `Install-WindowsFeature Hyper-V -IncludeManagementTools` on Windows \
    Server) and restart, or use WSL 2";

/// This account may not manage Hyper-V.
pub const NOT_PERMITTED: &str = "This account cannot manage Hyper-V. Add it to the Hyper-V \
    Administrators group (an administrator runs `net localgroup \"Hyper-V Administrators\" \
    <user> /add`), then sign out and in again";

/// Windows Server (no Default Switch) and this session is not elevated.
pub const NO_SWITCH_NOT_ADMIN: &str = "This PC has no Hyper-V Default Switch (Windows Server), so \
    the Linux runtime's virtual machine needs a private network that only an administrator can \
    make: run Cua from an elevated (administrator) PowerShell once to set it up";

#[derive(Deserialize, Default)]
struct Facts {
    #[serde(default)]
    role: bool,
    #[serde(default)]
    vmms: String,
    #[serde(default)]
    can: bool,
    #[serde(default)]
    vm: String,
    #[serde(default)]
    admin: bool,
    #[serde(default)]
    switch: bool,
}

/// Prints the facts [`classify_probe`] reads, as JSON.
const PROBE: Script = &[
    r#"
$ErrorActionPreference = 'SilentlyContinue'
$role = [bool](Get-Service -Name vmms) -and [bool](Get-Module -ListAvailable -Name Hyper-V)
$svc = (Get-Service -Name vmms).Status
$can = $false
$vm = ''
$switch = $false
"#,
    IS_ADMIN,
    r#"
if ($role) {
  try { Get-VM -ErrorAction Stop | Out-Null; $can = $true } catch { }
  if ($can) { $v = Get-VM -Name $cua.name -ErrorAction SilentlyContinue; if ($v) { $vm = $v.State.ToString() } }
  if ($can) { $switch = [bool](Get-VMSwitch -Name $cua.switch -ErrorAction SilentlyContinue) }
}
[pscustomobject]@{ role = $role; vmms = "$svc"; can = $can; vm = $vm; admin = $admin; switch = $switch } | ConvertTo-Json -Compress
"#,
];

/// What the facts mean.
pub fn classify_probe(json: &str) -> Probe {
    let Some(start) = json.find('{') else {
        return Probe::Unavailable(NOT_ENABLED.into());
    };
    let f: Facts = serde_json::from_str(&json[start..]).unwrap_or_default();
    if !f.role {
        return Probe::Unavailable(NOT_ENABLED.into());
    }
    if !f.vmms.eq_ignore_ascii_case("running") {
        return Probe::Unavailable(
            "The Hyper-V Virtual Machine Management service is not running: restart this PC \
             if Hyper-V was just turned on"
                .into(),
        );
    }
    if !f.can {
        return Probe::Unavailable(NOT_PERMITTED.into());
    }
    // No Default Switch (Windows Server): the VM's private network is made once,
    // which takes an administrator; a VM that already has it needs none.
    if !f.switch && !f.admin && f.vm.is_empty() && own_address(&dir()).is_none() {
        return Probe::Unavailable(NO_SWITCH_NOT_ADMIN.into());
    }
    Probe::Available {
        vm: (!f.vm.is_empty()).then_some(f.vm),
    }
}

/// Asks Windows (read-only, no elevation).
pub async fn probe() -> Probe {
    if !cfg!(windows) {
        return Probe::Unavailable("Hyper-V runs on Windows".into());
    }
    let args = json!({ "name": vm_name(), "switch": SWITCH });
    match ps(PROBE, &args, 60).await {
        Ok(out) => classify_probe(&out),
        Err(e) => Probe::Unavailable(format!("could not ask Windows about Hyper-V: {e}")),
    }
}

// ---------------------------------------------------------------------------
// PowerShell
// ---------------------------------------------------------------------------

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The parts of a PowerShell script, run as one. They are constants: a value the
/// script needs (a path, a name, an address) is in its arguments, never in its text,
/// so nothing in a value can be read as PowerShell.
pub type Script = &'static [&'static str];

/// Runs PowerShell scripts (a fake in tests).
#[async_trait]
pub trait PowerShell: Send + Sync {
    /// [`ps`].
    async fn run(&self, script: Script, args: &Value, secs: u64) -> Result<String>;
}

/// The real Windows PowerShell.
pub struct WindowsPowerShell;

#[async_trait]
impl PowerShell for WindowsPowerShell {
    async fn run(&self, script: Script, args: &Value, secs: u64) -> Result<String> {
        ps(script, args, secs).await
    }
}

/// Runs `script` in Windows PowerShell, with `args` as `$cua` in it, and returns what
/// it printed. A script that throws (or exits non-zero) is an error carrying its
/// message.
pub async fn ps(script: Script, args: &Value, secs: u64) -> Result<String> {
    run_powershell("powershell.exe", script, args, secs).await
}

/// Before every script: `$cua` is the JSON on stdin.
const PROLOGUE: &str = r#"
$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'
try {
$cua = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([Console]::In.ReadToEnd())) | ConvertFrom-Json
"#;

const EPILOGUE: &str = r#"
} catch { [Console]::Error.WriteLine($_.Exception.Message); exit 1 }
"#;

/// `script` as `-EncodedCommand` takes it: UTF-16 in Base64.
fn encoded_command(script: &[&str]) -> String {
    use base64::Engine as _;
    let source = format!("{PROLOGUE}{}{EPILOGUE}", script.concat());
    let utf16: Vec<u8> = source.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}

/// `args` as the script reads them from stdin: JSON in Base64, because Windows
/// PowerShell decodes stdin with the console's code page.
fn stdin_payload(args: &Value) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(args.to_string())
}

async fn run_powershell(program: &str, script: &[&str], args: &Value, secs: u64) -> Result<String> {
    use tokio::io::AsyncWriteExt as _;
    let mut c = tokio::process::Command::new(program);
    c.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        &encoded_command(script),
    ])
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    let run = async {
        let mut child = c.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            // One that ended before it read this says why itself.
            let _ = stdin.write_all(stdin_payload(args).as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
        child.wait_with_output().await
    };
    let out = tokio::time::timeout(std::time::Duration::from_secs(secs), run)
        .await
        .map_err(|_| VmmError::other(format!("PowerShell did not finish in {secs} s")))?
        .map_err(|e| VmmError::other(format!("starting {program}: {e}")))?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let line = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no message");
        Err(VmmError::other(line.trim().to_string()))
    }
}

/// Memory for the VM in bytes and its processors.
fn vm_size() -> (u64, u32) {
    let (cpus, gib) = super::vm_size();
    (u64::from(gib) << 30, cpus)
}

/// Sets `$v` to the VM, or nothing. Unlike `Get-VM -Name`, whose "not found" cannot
/// be told from other errors, it throws when Hyper-V does not answer.
const FIND_VM: &str = r#"
$v = Get-VM | Where-Object { $_.Name -eq $cua.name }
"#;

/// Sets `$admin`: whether this process is elevated.
const IS_ADMIN: &str = r#"
$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
"#;

/// The host's IPv4 name servers.
#[cfg(feature = "lume")]
const HOST_DNS: Script = &[r#"
Get-DnsClientServerAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
  ForEach-Object { $_.ServerAddresses } | Where-Object { $_ } | Select-Object -Unique
"#];

#[cfg(feature = "lume")]
const HAS_SWITCH: Script = &[r#"
[bool](Get-VMSwitch -Name $cua.switch -ErrorAction SilentlyContinue)
"#];

/// The VM's state, or nothing when there is no VM.
const STATE: Script = &[FIND_VM, "if ($v) { $v.State.ToString() }\n"];

/// Makes the VM from the fixed VHD: converts it to the dynamic VHDX, makes a
/// generation 2 machine on its switch with the seed in its DVD drive. It throws when
/// there is a VM of this name or a disk already: those may have Spaces on them.
#[cfg(feature = "lume")]
const CREATE: Script = &[
    FIND_VM,
    r#"
if ($v) { throw "the virtual machine $($cua.name) is there already and is kept" }
if (Test-Path -LiteralPath $cua.disk) { throw 'the disk is there already and is kept' }
Convert-VHD -Path $cua.fixed -DestinationPath $cua.disk -VHDType Dynamic
Resize-VHD -Path $cua.disk -SizeBytes $cua.disk_bytes
New-VM -Name $cua.name -Generation 2 -MemoryStartupBytes $cua.memory -VHDPath $cua.disk -SwitchName $cua.switch | Out-Null
"#,
    SETTINGS,
];

/// Gives the VM that is there, turned off, this version's settings and seed. Its
/// disk is not named.
#[cfg(feature = "lume")]
const UPGRADE: Script = &[
    r#"
Connect-VMNetworkAdapter -VMName $cua.name -SwitchName $cua.switch
"#,
    SETTINGS,
];

/// Everything about the VM besides its disk and switch. Safe to run again.
#[cfg(feature = "lume")]
const SETTINGS: &str = r#"
Set-VM -Name $cua.name -ProcessorCount $cua.cpus -CheckpointType Disabled -StaticMemory -MemoryStartupBytes $cua.memory
Set-VMFirmware -VMName $cua.name -EnableSecureBoot On -SecureBootTemplate MicrosoftUEFICertificateAuthority
Set-VMNetworkAdapter -VMName $cua.name -StaticMacAddress $cua.mac
if (Get-VMDvdDrive -VMName $cua.name) { Set-VMDvdDrive -VMName $cua.name -Path $cua.seed } else { Add-VMDvdDrive -VMName $cua.name -Path $cua.seed }
$dvd = Get-VMDvdDrive -VMName $cua.name
$drive = Get-VMHardDiskDrive -VMName $cua.name
Set-VMFirmware -VMName $cua.name -BootOrder $drive, $dvd
"#;

/// What [`CREATE`] and [`UPGRADE`] read.
#[cfg(feature = "lume")]
fn machine_args(dir: &Path, own: bool) -> Value {
    let (memory, cpus) = vm_size();
    json!({
        "name": vm_name(),
        "switch": if own { OWN_SWITCH } else { SWITCH },
        "mac": mac(),
        "disk": disk_in(dir).display().to_string(),
        "disk_bytes": DISK_GIB << 30,
        "seed": seed_in(dir).display().to_string(),
        "memory": memory,
        "cpus": cpus,
    })
}

#[cfg(feature = "lume")]
const START: Script = &["Start-VM -Name $cua.name\n"];

/// Shuts the VM down through its integration services; turns it off when it does not
/// answer them.
const SHUT_DOWN: Script = &[
    FIND_VM,
    r#"
if ($v.State -eq 'Saved') { Start-VM -Name $cua.name }
if ($v.State -eq 'Paused') { Resume-VM -Name $cua.name }
if ($v.State -ne 'Off') {
  try { Stop-VM -Name $cua.name -Force } catch { Stop-VM -Name $cua.name -TurnOff -Force }
}
"#,
];

/// Waits a minute for a guest that is powering off, then turns the VM off.
const WAIT_OFF: Script = &[r#"
for ($i = 0; $i -lt 30; $i++) { if ((Get-VM -Name $cua.name).State -eq 'Off') { break }; Start-Sleep -Seconds 2 }
if ((Get-VM -Name $cua.name).State -ne 'Off') { Stop-VM -Name $cua.name -TurnOff -Force }
"#];

/// Deletes the VM (Hyper-V leaves its disk file). Without Hyper-V's cmdlets (the
/// feature was turned off) there is none.
const DELETE: Script = &[
    "if (Get-Command Get-VM -ErrorAction SilentlyContinue) {\n",
    FIND_VM,
    r#"
  if ($v) {
    if ($v.State -ne 'Off') { Stop-VM -Name $cua.name -TurnOff -Force }
    Remove-VM -Name $cua.name -Force
  }
}
"#,
];

/// Prints the VM's IPv4 address (nothing while it has none): the integration
/// services' report, else the neighbor table by MAC.
const FIND_ADDRESS: Script = &[r#"
$ip = (Get-VMNetworkAdapter -VMName $cua.name).IPAddresses | Where-Object { $_ -match '^\d+\.\d+\.\d+\.\d+$' } | Select-Object -First 1
if (-not $ip) {
  $m = $cua.mac -replace '(..)(?!$)', '$1-'
  $ip = (Get-NetNeighbor -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object { $_.LinkLayerAddress -eq $m -and $_.State -ne 'Unreachable' } | Select-Object -First 1).IPAddress
}
if ($ip) { $ip }
"#];

// ---------------------------------------------------------------------------
// The switch every Cua install on this PC shares
// ---------------------------------------------------------------------------

/// Sets `$mutex`, one for the whole PC: any account that may manage Hyper-V can take
/// it.
const NETWORK_MUTEX: &str = r#"
$access = New-Object Security.AccessControl.MutexSecurity
foreach ($sid in 'S-1-5-32-544', 'S-1-5-32-578', [Security.Principal.WindowsIdentity]::GetCurrent().User.Value) {
  $account = New-Object Security.Principal.SecurityIdentifier $sid
  $access.AddAccessRule((New-Object Security.AccessControl.MutexAccessRule $account, 'FullControl', 'Allow'))
}
$made = $false
$mutex = [Threading.Mutex]::new($false, 'Global\cua-runtime-network', [ref]$made, $access)
"#;

/// Until [`UNLOCK`], no other install reads or changes the switch.
const LOCK: &str = r#"
$held = $false
try {
  try { $held = $mutex.WaitOne(120000) } catch {
    # Its last holder ended without releasing it: it is held now.
    if ($_.Exception.GetBaseException() -isnot [Threading.AbandonedMutexException]) { throw }
    $held = $true
  }
  if (-not $held) { throw 'another Cua is still changing the Hyper-V network' }
"#;

const UNLOCK: &str = r#"
} finally {
  if ($held) { $mutex.ReleaseMutex() }
  $mutex.Dispose()
}
"#;

/// Reads the switch and the leases on it. A lease is the text
/// `cua-lease <vm> <address> <unix time>;` in the switch's notes: every account that
/// manages Hyper-V sees it there, and it goes when the switch does. One whose VM is
/// not there counts for a day (its setup may be running), then it is dropped.
///
/// Sets `$switch`, `$rest` (the notes without the leases), `$others` (the other VMs'
/// leases), `$mine` (this VM's) and `$attached` (the other VMs on the switch).
const READ_LEASES: &str = r#"
  $switch = Get-VMSwitch | Where-Object { $_.Name -eq $cua.switch } | Select-Object -First 1
  $vms = @(Get-VM)
  $names = @($vms | ForEach-Object { $_.Name })
  $now = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
  $pattern = 'cua-lease (\S+) (\d+\.\d+\.\d+\.\d+) (\d{1,12});\s*'
  $notes = "$($switch.Notes)"
  $rest = ($notes -replace $pattern, '').Trim()
  $leases = @([regex]::Matches($notes, $pattern) | ForEach-Object {
    [pscustomobject]@{ name = $_.Groups[1].Value; address = $_.Groups[2].Value; since = [long]$_.Groups[3].Value }
  } | Where-Object { ($names -contains $_.name) -or (($now - $_.since) -lt 86400) })
  $others = @($leases | Where-Object { $_.name -ne $cua.name })
  $mine = @($leases | Where-Object { $_.name -eq $cua.name })
  $attached = @($vms | Where-Object { $_.Name -ne $cua.name } | Get-VMNetworkAdapter | Where-Object { $_.SwitchName -eq $cua.switch } | ForEach-Object { $_.VMName })
"#;

/// Leases an address on the switch to this VM and prints it: the one it has, else the
/// first free candidate. Makes the switch, its address and its NAT where they are
/// missing, which takes an administrator; they are there for everyone after that.
#[cfg(feature = "lume")]
const LEASE: Script = &[
    IS_ADMIN,
    NETWORK_MUTEX,
    LOCK,
    READ_LEASES,
    r#"
  if (-not $switch -and -not $admin) { throw $cua.needs_admin }
  if (-not $switch) { New-VMSwitch -SwitchName $cua.switch -SwitchType Internal | Out-Null }
  if ($admin) {
    $nic = "vEthernet ($($cua.switch))"
    if (-not (Get-NetIPAddress -InterfaceAlias $nic -IPAddress $cua.gateway -ErrorAction SilentlyContinue)) { New-NetIPAddress -InterfaceAlias $nic -IPAddress $cua.gateway -PrefixLength 24 | Out-Null }
    if (-not (Get-NetNat -Name $cua.switch -ErrorAction SilentlyContinue)) { New-NetNat -Name $cua.switch -InternalIPInterfaceAddressPrefix $cua.prefix | Out-Null }
  }
  $taken = @($others | ForEach-Object { $_.address })
  $leased = @($others | ForEach-Object { $_.name })
  if ($attached | Where-Object { $leased -notcontains $_ }) { $taken += $cua.legacy }
  $address = @($mine | ForEach-Object { $_.address }) + @($cua.candidates) | Where-Object { $taken -notcontains $_ } | Select-Object -First 1
  if (-not $address) { throw "every address of the Hyper-V switch $($cua.switch) is in use" }
  $lines = @($others | ForEach-Object { "cua-lease $($_.name) $($_.address) $($_.since);" }) + "cua-lease $($cua.name) $address $now;"
  Set-VMSwitch -Name $cua.switch -Notes ((@($rest) + $lines) -join ' ').Trim()
  $address
"#,
    UNLOCK,
];

/// Gives this VM's address back, and deletes the switch and its NAT when no other VM
/// is on it and no other install has a lease. Only an administrator deletes them:
/// deleting the NAT takes one, and so would making both again for the next install.
/// Only for a VM that was on it.
const RELEASE: Script = &[
    IS_ADMIN,
    NETWORK_MUTEX,
    LOCK,
    READ_LEASES,
    r#"
  if ($switch) {
    if ($others -or $attached -or -not $admin) {
      $lines = @($others | ForEach-Object { "cua-lease $($_.name) $($_.address) $($_.since);" })
      Set-VMSwitch -Name $cua.switch -Notes ((@($rest) + $lines) -join ' ').Trim()
    } else {
      Get-NetNat | Where-Object { $_.Name -eq $cua.switch } | Remove-NetNat -Confirm:$false
      Remove-VMSwitch -Name $cua.switch -Force
    }
  }
"#,
    UNLOCK,
];

/// This VM's address on [`OWN_SWITCH`], which no other VM there has.
#[cfg(feature = "lume")]
async fn lease_address(shell: &dyn PowerShell, dir: &Path) -> Result<Ipv4Addr> {
    let args = json!({
        "name": vm_name(),
        "switch": OWN_SWITCH,
        "gateway": OWN_GATEWAY,
        "prefix": OWN_PREFIX,
        "legacy": LEGACY_GUEST,
        "candidates": address_candidates(own_address(dir), &wsl::tag()),
        "needs_admin": NO_SWITCH_NOT_ADMIN,
    });
    let said = shell.run(LEASE, &args, 300).await?;
    guest_address(&said).ok_or_else(|| {
        VmmError::other(format!(
            "the Hyper-V switch {OWN_SWITCH} gave the virtual machine no address: {said}"
        ))
    })
}

/// Whether the VM can keep its address: one an older cua set up has [`LEGACY_GUEST`],
/// as another install's VM may.
#[cfg(feature = "lume")]
async fn keeps_address(shell: &dyn PowerShell, dir: &Path) -> Result<bool> {
    if network_in(dir) != Some(Network::Own(None)) {
        return Ok(true);
    }
    let address = lease_address(shell, dir).await?;
    if address != LEGACY_GUEST {
        return Ok(false);
    }
    write_network(dir, Network::Own(Some(address)))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// Setting up, starting, stopping
// ---------------------------------------------------------------------------

static IP: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn cached_ip() -> Option<String> {
    IP.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn remember_ip(ip: &str) {
    *IP.lock().unwrap_or_else(|e| e.into_inner()) = Some(ip.to_string());
}

/// Where the VM is now, as far as this process knows. A fixed address is read from
/// its record: another process may have changed it.
fn current_ip() -> Option<String> {
    own_address(&dir())
        .map(|address| address.to_string())
        .or_else(cached_ip)
}

/// Stops serving the VM's engine from this process and forgets where the VM is.
pub fn disconnect() {
    wsl::stop_serving();
    stop_forwarder();
    *IP.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The `ssh` program Windows ships (an optional feature on some editions).
fn ssh_bin() -> Result<PathBuf> {
    host::which("ssh").ok_or_else(|| {
        VmmError::missing(
            "OpenSSH client",
            "turn on the Windows feature OpenSSH Client (Settings, Optional features), which the \
             Hyper-V runtime uses to reach Docker in its VM",
        )
    })
}

/// `ssh` with the arguments `args` makes from the login key and the pinned host
/// key; an error when no host key is pinned.
fn ssh_with(args: impl FnOnce(&Path, &Path) -> Vec<String>) -> Result<tokio::process::Command> {
    let known_hosts = pinned_in(&dir())?;
    let mut c = tokio::process::Command::new(ssh_bin()?);
    c.args(args(&key_path(), &known_hosts));
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    Ok(c)
}

fn ssh_command(ip: &str, remote: &str) -> Result<tokio::process::Command> {
    ssh_with(|key, known_hosts| ssh_args(ip, key, known_hosts, remote))
}

/// What `ssh` said when it failed, and what to do when the host key was not the
/// pinned one.
fn ssh_failure(ip: &str, stderr: &str, known_hosts: &Path) -> VmmError {
    let said = stderr.trim();
    if !said.contains("Host key verification failed") {
        return VmmError::other(said);
    }
    VmmError::other(format!(
        "the machine at {ip} does not have the SSH host key of the Hyper-V virtual machine {}, so \
         Cua did not connect: another machine on the network may be using its address. If the \
         virtual machine itself lost its key, delete {} and create or start a Linux Space: Cua \
         then restarts the virtual machine with a new key and keeps its disk and Spaces",
        vm_name(),
        known_hosts.display()
    ))
}

/// Runs `remote` in the VM; stdout when it succeeded.
async fn ssh_run(ip: &str, remote: &str, secs: u64) -> Result<String> {
    let mut c = ssh_command(ip, remote)?;
    c.stdin(std::process::Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(std::time::Duration::from_secs(secs), c.output())
        .await
        .map_err(|_| VmmError::other(format!("`{remote}` in the VM did not finish in {secs} s")))?
        .map_err(|e| VmmError::other(format!("starting ssh: {e}")))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let said = String::from_utf8_lossy(&out.stderr);
        Err(ssh_failure(ip, &said, &known_hosts_in(&dir())))
    }
}

/// The VM's state (`Off`, `Running`, ...); `None` when Hyper-V says it does not
/// exist.
pub async fn vm_state() -> Result<Option<String>> {
    vm_state_in(&WindowsPowerShell).await
}

async fn vm_state_in(shell: &dyn PowerShell) -> Result<Option<String>> {
    let s = shell.run(STATE, &json!({ "name": vm_name() }), 60).await?;
    Ok((!s.is_empty()).then_some(s))
}

/// Brings this home's VM in `dir` to [`SETUP_VERSION`]: nothing when it is, the
/// machine settings and the seed again when it is older or its marker is missing
/// or no host key is pinned or another VM may have its address (its disk stays), a new VM from the raw disk `fixed`
/// gets when there is none.
///
/// An upgrade is only done when the guest applied the seed at its next boot:
/// `Some` is the seed's id, for [`start_engine`] to wait for.
#[cfg(feature = "lume")]
pub async fn set_up<F, Fut>(
    shell: &dyn PowerShell,
    dir: &Path,
    fixed: F,
    step: &(dyn Fn(&str, f64) + Send + Sync),
) -> Result<Option<String>>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<PathBuf>>,
{
    let record = record_in(dir);
    let there = vm_state_in(shell).await.map_err(|e| {
        VmmError::other(format!(
            "the built-in Linux runtime cannot be set up: Hyper-V did not list its virtual \
             machines: {e}"
        ))
    })?;
    let mut next = record.next(there.is_some());
    if next == Next::Start && (pinned_in(dir).is_err() || !keeps_address(shell, dir).await?) {
        next = Next::Upgrade;
    }
    match next {
        Next::Start => return Ok(None),
        Next::Upgrade => {
            step("upgrading the virtual machine", 0.7);
            return upgrade(shell, dir).await.map(Some).map_err(|e| {
                VmmError::other(format!(
                    "upgrading the Hyper-V virtual machine: {e} (its disk and the Spaces on it \
                     are kept)"
                ))
            });
        }
        Next::Orphaned => return Err(orphaned(&record)),
        Next::Discard => discard_unfinished(shell, dir).await?,
        Next::Create => {}
    }
    provision(shell, dir, &fixed().await?, step).await?;
    tracing::info!("built-in Linux runtime (Hyper-V) is set up");
    Ok(None)
}

#[cfg(feature = "lume")]
fn orphaned(record: &Record) -> VmmError {
    record.orphaned(&format!(
        "Make a generation 2 virtual machine named {} from it in Hyper-V Manager to use it again",
        vm_name()
    ))
}

#[cfg(feature = "lume")]
async fn upgrade(shell: &dyn PowerShell, dir: &Path) -> Result<String> {
    disconnect();
    // Stop-VM waits up to five minutes for the guest.
    let name = json!({ "name": vm_name() });
    shell.run(SHUT_DOWN, &name, 600).await?;
    let (id, own) = write_seed(shell, dir).await?;
    shell.run(UPGRADE, &machine_args(dir, own), 300).await?;
    Ok(id)
}

/// Deletes what a first setup that did not finish left: its VM, its disk and its
/// record.
#[cfg(feature = "lume")]
async fn discard_unfinished(shell: &dyn PowerShell, dir: &Path) -> Result<()> {
    let record = record_in(dir);
    record.check_unfinished()?;
    let name = json!({ "name": vm_name() });
    shell.run(DELETE, &name, 120).await?;
    record.discard_files(&[fixed_in(dir)])
}

/// The disk a new VM is made from: the Mac's, downloaded once, as a fixed VHD in
/// `dir`.
#[cfg(feature = "lume")]
pub async fn fixed_disk(dir: &Path, step: &(dyn Fn(&str, f64) + Send + Sync)) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    crate::disk::ensure_space(
        dir,
        super::disk_pin().size + (14 << 30),
        "set up the built-in Linux runtime",
    )?;
    step("downloading the Linux runtime", 0.05);
    let mut dl = super::Downloads::new(super::disk_pin().size);
    let gz = super::ensure_disk(&mut dl).await?;

    step("preparing the disk", 0.45);
    let fixed = fixed_in(dir);
    let out = fixed.clone();
    tokio::task::spawn_blocking(move || gz_to_fixed_vhd(&gz, &out, &|_| {}))
        .await
        .map_err(|e| VmmError::other(format!("preparing the disk: {e}")))??;
    Ok(fixed)
}

/// Writes the VM's seed (with this home's key, made when there is none, and a new
/// host key), which switch it is on and at which address, and last the pin of that host key; the seed's
/// id and whether the switch is cua's own. The VM is off or not made yet.
///
/// The id is a digest of the contents: cloud-init applies a seed once per id, so
/// a VM that is there applies a changed one at its next boot.
#[cfg(feature = "lume")]
async fn write_seed(shell: &dyn PowerShell, dir: &Path) -> Result<(String, bool)> {
    use sha2::{Digest, Sha256};
    let key = crate::cloudinit::ensure_ssh_key(&key_in(dir)).await?;
    let public = std::fs::read_to_string(format!("{}.pub", key.display()))?;
    let own = match network_in(dir) {
        Some(network) => network != Network::Default,
        None => !shell
            .run(HAS_SWITCH, &json!({ "switch": SWITCH }), 60)
            .await?
            .eq_ignore_ascii_case("true"),
    };
    let address = if own {
        Some(lease_address(shell, dir).await?)
    } else {
        None
    };
    let dns = dns_servers(&host_dns(shell).await);
    let host_key = new_host_key(dir).await?;
    let user_data = guest_user_data(&public, &host_key, &dns);
    let mut seed = crate::cloudinit::Seed::raw("cua-runtime", &user_data);
    seed.network_config = address.map(|address| network_config(address, &dns));
    let digest = Sha256::new()
        .chain_update(&seed.user_data)
        .chain_update(seed.network_config.as_deref().unwrap_or_default())
        .finalize();
    let digest: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let id = format!("cua-runtime-{digest}");
    seed.meta_data = format!("instance-id: {id}\nlocal-hostname: cua-runtime\n");
    // The old pin is not this seed's: a setup cut off here is done again.
    match std::fs::remove_file(known_hosts_in(dir)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    seed.write_iso(&seed_in(dir))?;
    let network = address.map_or(Network::Default, |address| Network::Own(Some(address)));
    write_network(dir, network)?;
    let pin = known_hosts_line(&host_key.public);
    host::write_private(&known_hosts_in(dir), pin.as_bytes())?;
    Ok((id, own))
}

/// Makes this home's VM from the raw disk `fixed`, with its key and seed. Refused
/// when it has a disk. A failure removes what this call created; what cannot be
/// removed now stays recorded as unfinished for the next try.
#[cfg(feature = "lume")]
async fn provision(
    shell: &dyn PowerShell,
    dir: &Path,
    fixed: &Path,
    step: &(dyn Fn(&str, f64) + Send + Sync),
) -> Result<()> {
    let record = record_in(dir);
    if vm_state_in(shell).await?.is_some() {
        return Err(VmmError::other(format!(
            "the virtual machine {} is there already and is kept",
            vm_name()
        )));
    }
    if record.has_disk() {
        return Err(orphaned(&record));
    }
    step("setting up the virtual machine", 0.7);
    record.begin()?;
    let made = async {
        let (_, own) = write_seed(shell, dir).await?;
        let mut args = machine_args(dir, own);
        args["fixed"] = fixed.display().to_string().into();
        shell
            .run(CREATE, &args, 900)
            .await
            .map_err(|e| VmmError::other(format!("making the Hyper-V virtual machine: {e}")))?;
        record.complete()
    }
    .await;
    let _ = std::fs::remove_file(fixed);
    if made.is_err()
        && let Err(e) = discard_unfinished(shell, dir).await
    {
        tracing::warn!("cleaning up the built-in Linux runtime's setup: {e}");
    }
    made
}

/// Starts the VM when it is not running, waits until Docker answers in it and
/// serves the engine's pipe. After an upgrade, `seed` is what [`set_up`]
/// returned: the guest applies it first, and then the upgrade is recorded.
#[cfg(feature = "lume")]
pub async fn start_engine(
    seed: Option<&str>,
    step: &(dyn Fn(&str, f64) + Send + Sync),
) -> Result<()> {
    match vm_state().await?.as_deref() {
        Some("Running") => {}
        Some(_) => {
            step("starting the virtual machine", 0.75);
            ps(START, &json!({ "name": vm_name() }), 120)
                .await
                .map_err(|e| VmmError::other(format!("starting the Hyper-V VM: {e}")))?;
        }
        None => {
            return Err(VmmError::other(
                "the built-in Linux runtime's Hyper-V virtual machine is gone",
            ));
        }
    }
    step("waiting for its address", 0.8);
    let ip = wait_ip(180).await?;
    remember_ip(&ip);
    if let Some(id) = seed {
        step("upgrading the Linux runtime", 0.85);
        wait_in_vm(&ip, &applied_command(id), "The upgrade did not finish", 300).await?;
    }
    step("starting Docker", 0.9);
    let docker = "docker info --format '{{.ServerVersion}}'";
    wait_in_vm(&ip, docker, "Docker did not answer", 240).await?;
    if seed.is_some() {
        record_in(&dir()).complete()?;
        tracing::info!("built-in Linux runtime (Hyper-V) is upgraded");
    }
    serve_pipe()
}

async fn wait_ip(secs: u64) -> Result<String> {
    if let Some(address) = own_address(&dir()) {
        return Ok(address.to_string());
    }
    let args = json!({ "name": vm_name(), "mac": mac() });
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        if let Ok(ip) = ps(FIND_ADDRESS, &args, 60).await
            && !ip.is_empty()
        {
            return Ok(ip.lines().next().unwrap_or_default().trim().to_string());
        }
        if tokio::time::Instant::now() > deadline {
            return Err(VmmError::other(format!(
                "the Hyper-V virtual machine has no address after {secs} s: its network (the \
                 Default Switch) may be down"
            )));
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

/// Run in the VM: prints a word once cloud-init finished applying the seed `id`.
#[cfg(feature = "lume")]
fn applied_command(id: &str) -> String {
    format!(
        "sudo grep -qx {id} /var/lib/cloud/data/instance-id && \
         sudo test -e /var/lib/cloud/instance/boot-finished && echo applied"
    )
}

/// Runs `remote` in the VM until it prints something; `failure` is what it means
/// when it has not after `secs`.
#[cfg(feature = "lume")]
async fn wait_in_vm(ip: &str, remote: &str, failure: &str, secs: u64) -> Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
    let mut last = String::new();
    loop {
        match ssh_run(ip, remote, 30).await {
            Ok(v) if !v.is_empty() => return Ok(()),
            Ok(_) => {}
            Err(e) => last = e.to_string(),
        }
        if tokio::time::Instant::now() > deadline {
            return Err(VmmError::other(format!(
                "{failure} in the Hyper-V virtual machine after {secs} s{}",
                if last.is_empty() {
                    String::new()
                } else {
                    format!(" ({last})")
                }
            )));
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

/// The command each pipe client runs: `ssh` into the VM at its current address.
fn dial() -> wsl::Dial {
    Arc::new(|| {
        let ip = current_ip().unwrap_or_default();
        ssh_command(&ip, DIAL_COMMAND).unwrap_or_else(|e| {
            tracing::warn!("the built-in Linux runtime (Hyper-V): {e}");
            // Without a destination it connects nowhere and exits.
            tokio::process::Command::new("ssh")
        })
    })
}

/// Serves the engine's pipe from this process: every client is an `ssh` that
/// runs `docker system dial-stdio` in the VM. Also starts the port forwarder.
/// Refused while no host key is pinned: every client would fail.
pub fn serve_pipe() -> Result<()> {
    pinned_in(&dir())?;
    start_forwarder();
    wsl::serve_pipe_with(Backend::Hyperv, dial())
}

// ---------------------------------------------------------------------------
// Published ports
// ---------------------------------------------------------------------------

/// A container's published port is bound on the VM's loopback. The VM has an
/// address of its own (WSL's localhost forwarding and the Mac's Lima forwarder do
/// not exist here), so cua opens each of those ports on this PC's loopback under the
/// same number and carries every connection into the VM over `ssh -W`. The container
/// layer picks host port numbers this PC has free for this engine
/// (`forwards_ports_by_number`).
static FORWARDER: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

/// Starts the forwarder in this process when it is not running (a no-op without a
/// tokio runtime).
pub fn start_forwarder() {
    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let mut slot = FORWARDER.lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_some_and(|h| !h.is_finished()) {
        return;
    }
    *slot = Some(rt.spawn(async {
        tokio::select! {
            () = forward_loop() => {}
            () = super::superseded(Backend::Hyperv) => {}
        }
    }));
}

/// Stops forwarding (the VM is stopping).
pub fn stop_forwarder() {
    if let Some(h) = FORWARDER.lock().unwrap_or_else(|e| e.into_inner()).take() {
        h.abort();
    }
}

/// A listener on this PC, closed when this is dropped.
struct Listener(tokio::task::JoinHandle<()>);

impl Drop for Listener {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Watches the VM's published ports and keeps a listener on this PC's loopback for
/// each, all closed when it is aborted. Reconnects when the watching `ssh` ends.
async fn forward_loop() {
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    let mut listeners: std::collections::HashMap<u16, Listener> = std::collections::HashMap::new();
    loop {
        if let Some(ip) = current_ip()
            && let Ok(mut c) = ssh_command(&ip, PORTS_SCRIPT)
        {
            c.stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            if let Ok(mut child) = c.spawn()
                && let Some(out) = child.stdout.take()
            {
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let want = parse_ports(&line);
                    listeners.retain(|p, l| want.contains(p) && !l.0.is_finished());
                    for p in want {
                        if let std::collections::hash_map::Entry::Vacant(e) = listeners.entry(p)
                            && let Some(ip) = current_ip()
                        {
                            e.insert(Listener(tokio::spawn(listen(p, ip))));
                        }
                    }
                }
            }
        }
        listeners.clear();
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

/// This PC's `127.0.0.1:port`, every connection carried to the same port in the VM.
async fn listen(port: u16, ip: String) {
    let Ok(l) = tokio::net::TcpListener::bind(("127.0.0.1", port)).await else {
        // Something else here holds the number: its owner is who the client reaches.
        return;
    };
    loop {
        let Ok((conn, _)) = l.accept().await else {
            return;
        };
        let ip = ip.clone();
        tokio::spawn(async move {
            match ssh_with(|key, known_hosts| ssh_forward_args(&ip, key, known_hosts, port)) {
                Ok(c) => wsl::bridge_with(conn, c).await,
                Err(e) => tracing::warn!("forwarding port {port} to the Hyper-V VM: {e}"),
            }
        });
    }
}

/// A daemon that restarted finds the VM still running and serves the pipe
/// again; never blocks the caller.
pub fn reattach() {
    #[cfg(windows)]
    {
        use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
        static BUSY: AtomicBool = AtomicBool::new(false);
        static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        if !state().exists() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(15)) {
                return;
            }
            if BUSY.swap(true, SeqCst) {
                return;
            }
            *last = Some(std::time::Instant::now());
        }
        rt.spawn(async {
            let look = tokio::time::timeout(std::time::Duration::from_secs(20), async {
                if vm_state().await.ok().flatten().as_deref() == Some("Running")
                    && let Ok(ip) = wait_ip(10).await
                {
                    remember_ip(&ip);
                    if let Err(e) = serve_pipe() {
                        tracing::warn!("the built-in Linux runtime (Hyper-V): {e}");
                    }
                }
            })
            .await;
            let _ = look;
            BUSY.store(false, SeqCst);
        });
    }
}

/// Powers the VM off (its Spaces stop with it): the guest shuts down
/// cleanly first, then Hyper-V turns it off if it has not in a minute. A VM cua
/// cannot log in to is shut down through Hyper-V alone.
pub async fn stop() -> Result<()> {
    let ip = current_ip().filter(|_| pinned_in(&dir()).is_ok());
    disconnect();
    if vm_state().await?.as_deref() != Some("Running") {
        return Ok(());
    }
    let name = json!({ "name": vm_name() });
    let Some(ip) = ip else {
        // Stop-VM waits up to five minutes for the guest.
        return ps(SHUT_DOWN, &name, 600).await.map(drop);
    };
    let _ = ssh_run(&ip, "sudo systemctl poweroff", 20).await;
    ps(WAIT_OFF, &name, 120).await.map(drop)
}

/// Deletes the VM and its disk, seed and key, and gives its address back. Nothing
/// else is touched: the shared switch goes only as [`RELEASE`] says.
pub async fn remove() -> Result<()> {
    disconnect();
    remove_in(&WindowsPowerShell, &dir()).await
}

async fn remove_in(shell: &dyn PowerShell, dir: &Path) -> Result<()> {
    if dir.exists() {
        // A failure keeps the disk the VM still uses.
        let name = json!({ "name": vm_name() });
        shell.run(DELETE, &name, 120).await?;
    }
    if let Some(address) = own_address(dir) {
        let args = json!({ "name": vm_name(), "switch": OWN_SWITCH });
        if let Err(e) = shell.run(RELEASE, &args, 180).await {
            // Without its VM the lease ends by itself.
            tracing::warn!("giving back {address} on the Hyper-V switch {OWN_SWITCH}: {e}");
        }
    }
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_reads_its_words() {
        assert_eq!(Backend::parse("hyperv"), Some(Backend::Hyperv));
        assert_eq!(Backend::parse(" Hyper-V "), Some(Backend::Hyperv));
        assert_eq!(Backend::parse("WSL2"), Some(Backend::Wsl));
        assert_eq!(Backend::parse(""), Some(Backend::Auto));
        assert_eq!(Backend::parse("vmware"), None);
        assert_eq!(Backend::Hyperv.as_str(), "hyperv");
    }

    #[test]
    fn a_fixed_vhd_footer_is_what_hyper_v_reads() {
        let size = 3 * 1024 * 1024 * 1024u64 + 512 * 7;
        let f = vhd_fixed_footer(size, [7; 16], 123_456);
        assert_eq!(&f[0..8], b"conectix");
        assert_eq!(u64::from_be_bytes(f[16..24].try_into().unwrap()), u64::MAX);
        assert_eq!(u64::from_be_bytes(f[40..48].try_into().unwrap()), size);
        assert_eq!(u64::from_be_bytes(f[48..56].try_into().unwrap()), size);
        assert_eq!(u32::from_be_bytes(f[60..64].try_into().unwrap()), 2);
        assert_eq!(&f[68..84], &[7u8; 16]);
        // The checksum is the one's complement of the sum of every other byte.
        let mut g = f;
        g[64..68].fill(0);
        let sum: u32 = g.iter().map(|b| *b as u32).fold(0u32, u32::wrapping_add);
        assert_eq!(u32::from_be_bytes(f[64..68].try_into().unwrap()), !sum);
    }

    #[test]
    fn the_geometry_follows_the_vhd_specification() {
        // The specification's own largest disk.
        assert_eq!(vhd_geometry(65535 * 16 * 255 * 512), (65535, 16, 255));
        // A 3.5 GiB disk: 17 sectors a track is too few cylinders, so 63.
        let (c, h, s) = vhd_geometry(3_758_096_384);
        assert_eq!((h, s), (16, 63));
        assert_eq!(c as u64, 3_758_096_384 / 512 / 63 / 16);
    }

    #[test]
    fn the_vm_has_a_fixed_hyper_v_mac() {
        let m = mac();
        assert_eq!(m.len(), 12);
        assert!(m.starts_with("00155D"));
        assert!(m.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(vm_name().starts_with(VM_PREFIX));
    }

    #[test]
    fn docker_in_the_vm_runs_gvisor_away_from_the_switch_subnets() {
        let v: serde_json::Value = serde_json::from_str(&daemon_json()).unwrap();
        assert_eq!(v["default-runtime"], "runsc");
        assert_eq!(v["runtimes"]["runsc"]["path"], "/usr/local/bin/runsc");
        // A container Space's files survive stop and start; the memory
        // checkpoint wrapper keeps gVisor's overlay.
        assert_eq!(
            v["runtimes"]["runsc"]["runtimeArgs"],
            serde_json::json!(["--allow-suid", "--overlay2=none", "--host-uds=create"])
        );
        assert_eq!(
            v["runtimes"]["cua-runsc"]["runtimeArgs"],
            serde_json::json!(["--allow-suid"])
        );
        assert_eq!(v["bip"], wsl::BRIDGE_CIDR);
        assert_eq!(v["default-address-pools"][0]["base"], wsl::ADDRESS_POOL);
    }

    const HOST_PUBLIC: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";

    fn host_key() -> HostKey {
        HostKey {
            private: "-----BEGIN OPENSSH PRIVATE KEY-----\nb3Bl\nbnNz\n-----END OPENSSH PRIVATE KEY-----\n".into(),
            public: HOST_PUBLIC.into(),
        }
    }

    /// The value of the `ssh -o` option `name`, which is there once.
    fn option<'a>(args: &'a [String], name: &str) -> &'a str {
        let values: Vec<&str> = args
            .windows(2)
            .filter(|w| w[0] == "-o")
            .filter_map(|w| w[1].strip_prefix(name)?.strip_prefix('='))
            .collect();
        assert_eq!(values.len(), 1, "{name}: {args:?}");
        values[0]
    }

    #[test]
    fn every_ssh_into_the_vm_accepts_only_its_pinned_host_key() {
        let key = Path::new("C:\\k\\id");
        let hosts = Path::new("C:\\my homes\\cua\\known_hosts");
        for a in [
            ssh_args("172.19.167.122", key, hosts, DIAL_COMMAND),
            ssh_args("172.19.167.122", key, hosts, PORTS_SCRIPT),
            ssh_forward_args("172.19.167.122", key, hosts, 40123),
        ] {
            assert_eq!(option(&a, "StrictHostKeyChecking"), "yes");
            let file = "\"C:/my homes/cua/known_hosts\"";
            assert_eq!(option(&a, "UserKnownHostsFile"), file);
            assert_eq!(option(&a, "GlobalKnownHostsFile"), file);
            assert_eq!(option(&a, "HostKeyAlias"), vm_name());
            assert_eq!(option(&a, "HostKeyAlgorithms"), "ssh-ed25519");
            assert_eq!(option(&a, "VerifyHostKeyDNS"), "no");
            assert_eq!(a[..2], ["-F", "none"]);
            let all = a.join(" ");
            for word in [
                "StrictHostKeyChecking=no",
                "accept-new",
                "KnownHostsFile=/dev/null",
                "KnownHostsFile=NUL",
            ] {
                assert!(!all.contains(word), "{word}: {all}");
            }
        }
    }

    #[test]
    fn only_one_well_formed_key_for_this_vm_is_a_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let file = known_hosts_in(tmp.path());
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let e = pinned_in(tmp.path()).unwrap_err().to_string();
        assert!(e.contains("does not connect"), "{e}");
        assert!(e.contains("keeps its disk and Spaces"), "{e}");
        let good = known_hosts_line(HOST_PUBLIC);
        for bad in [
            String::new(),
            format!("* {HOST_PUBLIC}\n"),
            format!("@cert-authority {good}"),
            format!("{} ssh-ed25519 AAAA\n", vm_name()),
            format!("{good}{good}"),
            format!("{good}* {HOST_PUBLIC}\n"),
        ] {
            std::fs::write(&file, &bad).unwrap();
            assert!(pinned_in(tmp.path()).is_err(), "{bad:?}");
        }
        std::fs::write(&file, good).unwrap();
        assert_eq!(pinned_in(tmp.path()).unwrap(), file);
    }

    #[test]
    fn a_machine_with_another_host_key_is_explained() {
        let hosts = Path::new("known_hosts");
        let e = ssh_failure("10.0.0.9", "Host key verification failed.\r\n", hosts).to_string();
        assert!(
            e.contains("10.0.0.9") && e.contains("did not connect"),
            "{e}"
        );
        assert!(e.contains("delete known_hosts"), "{e}");
        let e = ssh_failure("10.0.0.9", "Connection refused\n", hosts).to_string();
        assert!(e.ends_with("Connection refused"), "{e}");
    }

    #[test]
    fn the_cloud_config_logs_cua_in_with_the_homes_key() {
        let c = guest_user_data(
            "ssh-ed25519 AAAAC3Nza cua-vmm\n",
            &host_key(),
            &["172.31.0.2".to_string(), "1.1.1.1".to_string()],
        );
        assert!(c.starts_with("#cloud-config\n"));
        assert!(c.contains("- ssh-ed25519 AAAAC3Nza cua-vmm\n"));
        assert!(c.contains("name: cua\n"));
        assert!(c.contains("ssh_pwauth: false"));
        assert!(c.contains("/etc/docker/daemon.json"));
        assert!(c.contains("cua-announce.service"));
        // The image has no systemd-resolved: resolv.conf is written at every boot.
        assert!(c.contains("manage_etc_hosts: localhost"));
        assert!(
            c.contains("printf 'nameserver 172.31.0.2\\nnameserver 1.1.1.1\\n' > /etc/resolv.conf")
        );
        // The files' bodies are indented under their keys: the document parses.
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&c).expect("valid YAML");
        // The VM's only host key is the one cua made.
        assert_eq!(doc["ssh_deletekeys"].as_bool(), Some(true));
        let keys = doc["ssh_keys"].as_mapping().unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys["ed25519_private"].as_str(), Some(&*host_key().private));
        assert_eq!(keys["ed25519_public"].as_str(), Some(HOST_PUBLIC));
        let files = doc["write_files"].as_sequence().unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0]["content"].as_str().unwrap().trim(), daemon_json());
        assert!(
            files[1]["content"]
                .as_str()
                .unwrap()
                .starts_with("#!/bin/sh")
        );
    }

    #[test]
    fn the_pipes_clients_ssh_in_with_the_key_and_no_tty() {
        let hosts = Path::new("C:\\k\\known_hosts");
        let a = ssh_args(
            "172.19.167.122",
            Path::new("C:\\k\\id"),
            hosts,
            DIAL_COMMAND,
        );
        assert_eq!(a[2], "-i");
        assert_eq!(a[3], "C:\\k\\id");
        assert!(a.contains(&"BatchMode=yes".to_string()));
        assert!(a.contains(&"-T".to_string()));
        assert_eq!(a[a.len() - 2], "cua@172.19.167.122");
        assert_eq!(a[a.len() - 1], "docker system dial-stdio");
    }

    #[test]
    fn what_hyper_v_says_becomes_what_to_do() {
        let on = r#"{"role":true,"vmms":"Running","can":true,"vm":"Off"}"#;
        assert_eq!(
            classify_probe(on),
            Probe::Available {
                vm: Some("Off".into())
            }
        );
        assert_eq!(
            classify_probe(r#"{"role":true,"vmms":"Running","can":true,"vm":"","switch":true}"#),
            Probe::Available { vm: None }
        );
        // Windows Server (no Default Switch): an administrator sets the private network up.
        assert_eq!(
            classify_probe(
                r#"{"role":true,"vmms":"Running","can":true,"vm":"","switch":false,"admin":false}"#
            ),
            Probe::Unavailable(NO_SWITCH_NOT_ADMIN.into())
        );
        assert_eq!(
            classify_probe(
                r#"{"role":true,"vmms":"Running","can":true,"vm":"","switch":false,"admin":true}"#
            ),
            Probe::Available { vm: None }
        );
        assert_eq!(
            classify_probe(r#"{"role":false,"vmms":"","can":false,"vm":""}"#),
            Probe::Unavailable(NOT_ENABLED.into())
        );
        assert_eq!(
            classify_probe(r#"{"role":true,"vmms":"Running","can":false,"vm":""}"#),
            Probe::Unavailable(NOT_PERMITTED.into())
        );
        assert!(matches!(
            classify_probe(r#"{"role":true,"vmms":"Stopped","can":false,"vm":""}"#),
            Probe::Unavailable(m) if m.contains("restart this PC")
        ));
        // Noise before the JSON (a banner) and garbage are both fine.
        assert!(matches!(
            classify_probe(&format!("banner\n{on}")),
            Probe::Available { .. }
        ));
        assert_eq!(
            classify_probe("nothing"),
            Probe::Unavailable(NOT_ENABLED.into())
        );
    }

    #[test]
    fn the_forwarder_carries_published_ports_through_ssh() {
        assert_eq!(
            parse_ports("32768 8080 80 32768 notaport\n"),
            vec![8080, 32768]
        );
        assert_eq!(parse_ports(""), Vec::<u16>::new());
        let hosts = Path::new("C:\\k\\known_hosts");
        let a = ssh_forward_args("10.232.0.2", Path::new("C:\\k\\id"), hosts, 40123);
        assert_eq!(a[a.len() - 3], "-W");
        assert_eq!(a[a.len() - 2], "127.0.0.1:40123");
        assert_eq!(a[a.len() - 1], "cua@10.232.0.2");
        assert!(a.contains(&"-T".to_string()));
    }

    #[test]
    fn the_vm_resolves_names_through_the_hosts_servers_then_public_ones() {
        let host = [
            "172.31.0.2",
            "127.0.0.1",
            "169.254.1.1",
            "10.232.0.1",
            "172.31.0.2",
            "bogus",
        ]
        .map(String::from);
        assert_eq!(
            dns_servers(&host),
            vec!["172.31.0.2".to_string(), "1.1.1.1".into(), "8.8.8.8".into()]
        );
        assert_eq!(
            dns_servers(&[]),
            vec!["1.1.1.1".to_string(), "8.8.8.8".into()]
        );
    }

    #[test]
    fn a_vm_with_its_own_network_gets_a_static_address_on_its_mac() {
        let c = network_config(
            Ipv4Addr::new(10, 232, 0, 77),
            &["172.31.0.2".to_string(), "1.1.1.1".to_string()],
        );
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&c).expect("valid YAML");
        let nic = &doc["ethernets"]["cua0"];
        assert_eq!(nic["addresses"][0].as_str(), Some("10.232.0.77/24"));
        assert_eq!(
            nic["nameservers"]["addresses"][0].as_str(),
            Some("172.31.0.2")
        );
        assert_eq!(nic["routes"][0]["via"].as_str(), Some("10.232.0.1"));
        let m = nic["match"]["macaddress"].as_str().unwrap();
        assert_eq!(m.len(), 17);
        assert!(m.starts_with("00:15:5d:"));
        assert_eq!(m.replace(':', "").to_ascii_uppercase(), mac());
    }

    #[test]
    fn the_network_record_is_read_back_and_an_older_one_has_no_lease() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!((network_in(dir), own_address(dir)), (None, None));
        let leased = Ipv4Addr::new(10, 232, 0, 77);
        for (text, network, address) in [
            ("default\n", Network::Default, None),
            ("own\n", Network::Own(None), Some(LEGACY_GUEST)),
            (
                "own 10.232.0.77\n",
                Network::Own(Some(leased)),
                Some(leased),
            ),
            // Not an address of the switch: leased again.
            ("own 10.9.0.77\n", Network::Own(None), Some(LEGACY_GUEST)),
        ] {
            std::fs::write(dir.join("network"), text).unwrap();
            assert_eq!(network_in(dir), Some(network), "{text}");
            assert_eq!(own_address(dir), address, "{text}");
        }
        for bad in ["10.232.0.0", "10.232.0.1", "10.232.0.255", "x", ""] {
            assert_eq!(guest_address(bad), None, "{bad}");
        }
    }

    #[cfg(feature = "lume")]
    #[test]
    fn every_address_is_a_candidate_and_homes_start_apart() {
        let new = address_candidates(None, "00000005");
        assert_eq!(new.len(), 252);
        assert_eq!(new[0], Ipv4Addr::new(10, 232, 0, 8));
        let all: std::collections::HashSet<_> = new.iter().collect();
        assert_eq!(all.len(), 252);
        // Never the one VMs without a lease have, unless this VM has it.
        assert!(!all.contains(&LEGACY_GUEST) && !all.contains(&OWN_GATEWAY));
        assert!(new.iter().all(|a| guest_address(&a.to_string()).is_some()));
        assert_ne!(address_candidates(None, "00000006")[0], new[0]);
        let old = address_candidates(Some(LEGACY_GUEST), "00000005");
        assert_eq!((old[0], old.len()), (LEGACY_GUEST, 253));
        let has = address_candidates(Some(new[9]), "00000005");
        assert_eq!((has[0], has.len()), (new[9], 252));
    }

    /// The PowerShell to test with: Windows' own, elsewhere `pwsh` when it is there.
    fn test_shell() -> Option<String> {
        if cfg!(windows) {
            return Some("powershell.exe".into());
        }
        let shell = host::which("pwsh").map(|p| p.display().to_string());
        if shell.is_none() {
            eprintln!("no PowerShell here: not run");
        }
        shell
    }

    /// Names PowerShell would end a quoted string at, or run a part of.
    const HOSTILE: [&str; 4] = [
        "C:\\Users\\O\u{2019}Brien\\cua",
        "C:\\a\u{2018}b\u{201A}c\u{201B}d'e\\$(throw 'ran')`n",
        "x\u{2019}; throw 'ran'; \u{2018}",
        "\u{201C}\u{65E5}\u{672C}\u{201D} \"; throw 'ran' #",
    ];

    #[test]
    fn values_reach_powershell_as_ascii_and_come_back_whole() {
        use base64::Engine as _;
        for value in HOSTILE {
            let args = json!({ "path": value });
            let sent = stdin_payload(&args);
            assert!(sent.is_ascii());
            let json = base64::engine::general_purpose::STANDARD
                .decode(sent)
                .unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&json).unwrap(), args);
        }
    }

    #[cfg(feature = "lume")]
    #[test]
    fn every_script_is_ascii_and_fits_a_windows_command_line() {
        for script in [
            PROBE,
            HOST_DNS,
            HAS_SWITCH,
            STATE,
            CREATE,
            UPGRADE,
            START,
            SHUT_DOWN,
            WAIT_OFF,
            DELETE,
            FIND_ADDRESS,
            LEASE,
            RELEASE,
        ] {
            let text = script.concat();
            assert!(text.is_ascii(), "{text}");
            // CreateProcess takes 32,767 characters.
            assert!(encoded_command(script).len() < 30_000, "{text}");
        }
    }

    #[tokio::test]
    async fn a_dropped_listener_gives_its_port_back() {
        let port = crate::host::free_port().unwrap();
        let listener = Listener(tokio::spawn(listen(port, "10.232.0.77".into())));
        let connects = move || async move {
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
        };
        let wait_for = |open: bool| async move {
            for _ in 0..200 {
                if connects().await == open {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            false
        };
        assert!(wait_for(true).await);
        drop(listener);
        assert!(wait_for(false).await);
    }

    #[tokio::test]
    async fn powershell_never_runs_a_part_of_a_value() {
        let Some(shell) = test_shell() else { return };
        const UNITS: Script =
            &["([char[]]$cua.path | ForEach-Object { [int]$_ }) -join ' '\n$cua.big + 1\n"];
        for value in HOSTILE {
            let args = json!({ "path": value, "big": 64u64 << 30 });
            let said = run_powershell(&shell, UNITS, &args, 120).await.unwrap();
            let units: Vec<String> = value.encode_utf16().map(|u| u.to_string()).collect();
            let (path, big) = said.split_once('\n').unwrap();
            assert_eq!(path.trim(), units.join(" "));
            assert_eq!(big.trim(), ((64u64 << 30) + 1).to_string());
        }
        const FAILS: Script = &["throw \"no $($cua.what)\""];
        let e = run_powershell(&shell, FAILS, &json!({ "what": "way" }), 120).await;
        assert!(e.unwrap_err().to_string().ends_with("no way"));
    }

    /// Hyper-V's and Windows' network cmdlets over `$cua.pc`: the switch's notes (null
    /// without a switch), its address and NAT, and every VM with the switch it is on.
    #[cfg(feature = "lume")]
    const FAKE_CMDLETS: &str = r#"
$pc = $cua.pc
function Get-VM { $pc.vms | ForEach-Object { [pscustomobject]@{ Name = $_.name } } }
function Get-VMNetworkAdapter {
  param([Parameter(ValueFromPipeline = $true)]$VM)
  process { foreach ($v in $pc.vms) { if ($v.name -eq $VM.Name) { [pscustomobject]@{ VMName = $v.name; SwitchName = $v.switch } } } }
}
function Get-VMSwitch { if ($null -ne $pc.notes) { [pscustomobject]@{ Name = 'cua-runtime'; Notes = $pc.notes } }; [pscustomobject]@{ Name = 'other'; Notes = 'x' } }
function New-VMSwitch { param($SwitchName, $SwitchType) if ($null -ne $pc.notes) { throw 'a second switch' }; $pc.notes = '' }
function Set-VMSwitch { param($Name, $Notes) if ($null -eq $pc.notes) { throw 'no switch' }; $pc.notes = $Notes }
function Remove-VMSwitch { param($Name, [switch]$Force) $pc.notes = $null; $pc.address = $false }
function Get-NetIPAddress { [CmdletBinding()] param($InterfaceAlias, $IPAddress) if ($pc.address) { $IPAddress } }
function New-NetIPAddress { param($InterfaceAlias, $IPAddress, $PrefixLength) if ($InterfaceAlias -ne 'vEthernet (cua-runtime)') { throw $InterfaceAlias }; $pc.address = $true }
function Get-NetNat { [CmdletBinding()] param($Name) if ($pc.nat) { [pscustomobject]@{ Name = 'cua-runtime' } } }
function New-NetNat { param($Name, $InternalIPInterfaceAddressPrefix) $pc.nat = $true }
function Remove-NetNat { [CmdletBinding(SupportsShouldProcess = $true)] param([Parameter(ValueFromPipeline = $true)]$Nat) process { $pc.nat = $false } }
"#;

    /// A PC two Cua installs share.
    #[cfg(feature = "lume")]
    struct Server {
        shell: String,
        pc: Value,
        admin: bool,
    }

    #[cfg(feature = "lume")]
    impl Server {
        fn new() -> Option<Self> {
            Some(Self {
                shell: test_shell()?,
                pc: json!({ "notes": null, "address": false, "nat": false, "vms": [] }),
                admin: true,
            })
        }

        fn network(&self) -> (bool, bool, bool) {
            (
                !self.pc["notes"].is_null(),
                self.pc["address"] == true,
                self.pc["nat"] == true,
            )
        }

        fn notes(&self) -> &str {
            self.pc["notes"].as_str().unwrap()
        }

        fn add_vm(&mut self, name: &str, switch: &str) {
            let vms = self.pc["vms"].as_array_mut().unwrap();
            vms.push(json!({ "name": name, "switch": switch }));
        }

        fn remove_vm(&mut self, name: &str) {
            let vms = self.pc["vms"].as_array_mut().unwrap();
            vms.retain(|vm| vm["name"] != name);
        }

        /// Runs the real script on the cmdlets above; what it printed.
        async fn run(&mut self, script: Script, mut args: Value) -> Result<String> {
            args["pc"] = self.pc.clone();
            args["admin"] = self.admin.into();
            let mut parts = vec![FAKE_CMDLETS];
            parts.extend(script.iter().map(|part| match *part {
                IS_ADMIN => "$admin = $cua.admin\n",
                // Only Windows has mutexes with an access list.
                NETWORK_MUTEX if !cfg!(windows) => {
                    "$mutex = [Threading.Mutex]::new($false, 'cua-runtime-test')\n"
                }
                part => part,
            }));
            parts.push("'pc:' + ($pc | ConvertTo-Json -Compress -Depth 5)\n");
            let said = run_powershell(&self.shell, &parts, &args, 120).await?;
            let (said, pc) = said.split_once("pc:").unwrap();
            self.pc = serde_json::from_str(pc).unwrap();
            Ok(said.trim().to_string())
        }

        async fn lease(&mut self, name: &str, has: Option<Ipv4Addr>, tag: &str) -> Result<String> {
            let args = json!({
                "name": name,
                "switch": OWN_SWITCH,
                "gateway": OWN_GATEWAY,
                "prefix": OWN_PREFIX,
                "legacy": LEGACY_GUEST,
                "candidates": address_candidates(has, tag),
                "needs_admin": NO_SWITCH_NOT_ADMIN,
            });
            self.run(LEASE, args).await
        }

        async fn release(&mut self, name: &str) {
            let args = json!({ "name": name, "switch": OWN_SWITCH });
            assert_eq!(self.run(RELEASE, args).await.unwrap(), "");
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn two_installs_share_the_switch_until_the_last_one_leaves() {
        let Some(mut pc) = Server::new() else { return };
        // The same first choice: the second takes the next one.
        assert_eq!(
            pc.lease("cua-runtime-a", None, "0").await.unwrap(),
            "10.232.0.3"
        );
        assert_eq!(pc.network(), (true, true, true));
        // Its setup still runs (no VM yet) and its address is taken.
        assert_eq!(
            pc.lease("cua-runtime-b", None, "0").await.unwrap(),
            "10.232.0.4"
        );
        pc.add_vm("cua-runtime-a", OWN_SWITCH);
        // Asking again changes nothing.
        assert_eq!(
            pc.lease("cua-runtime-a", None, "9").await.unwrap(),
            "10.232.0.3"
        );
        assert_eq!(pc.notes().matches("cua-lease").count(), 2);
        // The first leaves while the second is only a lease, then comes back.
        pc.remove_vm("cua-runtime-a");
        pc.release("cua-runtime-a").await;
        assert_eq!(pc.network(), (true, true, true));
        assert!(!pc.notes().contains("cua-runtime-a "), "{}", pc.notes());
        assert_eq!(
            pc.lease("cua-runtime-a", None, "1").await.unwrap(),
            "10.232.0.5"
        );
        pc.add_vm("cua-runtime-a", OWN_SWITCH);
        pc.release("cua-runtime-b").await;
        assert_eq!(pc.network(), (true, true, true));
        pc.remove_vm("cua-runtime-a");
        // A VM elsewhere does not hold the switch.
        pc.add_vm("cua-runtime-c", SWITCH);
        pc.release("cua-runtime-a").await;
        assert_eq!(pc.network(), (false, false, false));
        pc.release("cua-runtime-a").await;
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn the_last_vm_leaves_the_switch_when_no_administrator_removes_it() {
        let Some(mut pc) = Server::new() else { return };
        pc.lease("cua-runtime-a", None, "0").await.unwrap();
        pc.add_vm("cua-runtime-a", OWN_SWITCH);
        pc.admin = false;
        pc.remove_vm("cua-runtime-a");
        pc.release("cua-runtime-a").await;
        assert_eq!(pc.notes(), "");
        assert_eq!(pc.network(), (true, true, true));
        // The next install needs no administrator, and gets the address.
        assert_eq!(
            pc.lease("cua-runtime-b", None, "0").await.unwrap(),
            "10.232.0.3"
        );
        // An administrator takes the network away with the last lease.
        pc.admin = true;
        pc.release("cua-runtime-b").await;
        assert_eq!(pc.network(), (false, false, false));
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn vms_without_a_lease_keep_the_switch_and_their_address() {
        let Some(mut pc) = Server::new() else { return };
        pc.pc = json!({ "notes": "my notes", "address": true, "nat": true, "vms": [] });
        pc.add_vm("cua-runtime-a", OWN_SWITCH);
        pc.add_vm("cua-runtime-b", OWN_SWITCH);
        let has = Some(LEGACY_GUEST);
        // Both have the old address: the first to be upgraded moves, the other stays.
        assert_eq!(
            pc.lease("cua-runtime-a", has, "0").await.unwrap(),
            "10.232.0.3"
        );
        pc.release("cua-runtime-a").await;
        assert_eq!(pc.notes(), "my notes");
        assert_eq!(
            pc.lease("cua-runtime-a", has, "0").await.unwrap(),
            "10.232.0.3"
        );
        assert_eq!(
            pc.lease("cua-runtime-b", has, "0").await.unwrap(),
            "10.232.0.2"
        );
        assert!(
            pc.notes().starts_with("my notes cua-lease "),
            "{}",
            pc.notes()
        );
        assert_eq!(pc.network(), (true, true, true));
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn an_abandoned_lease_ends_and_only_an_administrator_makes_the_switch() {
        let Some(mut pc) = Server::new() else { return };
        pc.admin = false;
        let e = pc.lease("cua-runtime-a", None, "0").await.unwrap_err();
        assert!(e.to_string().contains("elevated"), "{e}");
        // The switch is there: no administrator is needed, nothing is made.
        let lease = "cua-lease cua-runtime-z 10.232.0.3 1000;";
        pc.pc["notes"] = lease.into();
        assert_eq!(
            pc.lease("cua-runtime-a", None, "0").await.unwrap(),
            "10.232.0.3"
        );
        assert_eq!(pc.network(), (true, false, false));
        assert!(!pc.notes().contains("cua-runtime-z"));
        // As old, but its VM is there.
        pc.pc["notes"] = lease.into();
        pc.add_vm("cua-runtime-z", SWITCH);
        assert_eq!(
            pc.lease("cua-runtime-a", None, "0").await.unwrap(),
            "10.232.0.4"
        );
        // No address is left.
        pc.pc["notes"] = (3..255)
            .map(|i| format!("cua-lease z{i} 10.232.0.{i} 99999999999;"))
            .collect::<String>()
            .into();
        let e = pc.lease("cua-runtime-a", None, "0").await.unwrap_err();
        assert!(e.to_string().contains("is in use"), "{e}");
    }

    /// A Hyper-V that keeps one VM, as the real one does; it records the scripts.
    #[cfg(feature = "lume")]
    #[derive(Default)]
    struct Machine {
        dir: PathBuf,
        scripts: std::sync::Mutex<Vec<String>>,
        args: std::sync::Mutex<Vec<Value>>,
        /// No Default Switch; the address the shared one leases.
        leases: Option<&'static str>,
        vm: std::sync::Mutex<Option<&'static str>>,
        /// Scripts with this text fail.
        fails: Option<&'static str>,
        /// The setup record as it was when the VM was made.
        at_create: std::sync::Mutex<Option<State>>,
    }

    #[cfg(feature = "lume")]
    #[async_trait]
    impl PowerShell for Machine {
        async fn run(&self, script: Script, args: &Value, _secs: u64) -> Result<String> {
            let script = script.concat();
            self.scripts.lock().unwrap().push(script.clone());
            self.args.lock().unwrap().push(args.clone());
            let creates = script.contains("Convert-VHD");
            if creates {
                *self.at_create.lock().unwrap() = Some(record_in(&self.dir).state());
                assert!(!disk_in(&self.dir).exists(), "a VM made over a disk");
                std::fs::write(disk_in(&self.dir), "new")?;
            }
            if self.fails.is_some_and(|f| script.contains(f)) {
                return Err(VmmError::other("Hyper-V said no"));
            }
            let mut vm = self.vm.lock().unwrap();
            if script.contains("cua-lease") {
                return Ok(self.leases.unwrap_or_default().to_string());
            } else if creates {
                *vm = Some("Off");
            } else if script.contains("Remove-VM ") {
                *vm = None;
            } else if script.contains("Stop-VM") {
                *vm = Some("Off");
            } else if script.contains("State.ToString()") {
                return Ok(vm.unwrap_or_default().to_string());
            } else if script.contains("Get-VMSwitch") {
                return Ok(if self.leases.is_some() {
                    "False"
                } else {
                    "True"
                }
                .into());
            }
            Ok(String::new())
        }
    }

    #[cfg(feature = "lume")]
    impl Machine {
        /// An empty home with a login key.
        fn new(dir: &Path) -> Self {
            let key = key_in(dir);
            std::fs::create_dir_all(key.parent().unwrap()).unwrap();
            std::fs::write(&key, "private").unwrap();
            std::fs::write(key.with_extension("pub"), "ssh-ed25519 AAAA cua-vmm").unwrap();
            Self {
                dir: dir.to_path_buf(),
                ..Self::default()
            }
        }

        /// With this home's VM and Spaces on its disk.
        fn with_spaces(dir: &Path) -> Self {
            let m = Self::new(dir);
            std::fs::write(disk_in(dir), "spaces").unwrap();
            *m.vm.lock().unwrap() = Some("Running");
            m
        }

        async fn set_up(&self) -> Result<Option<String>> {
            let fixed = fixed_in(&self.dir);
            let get = || async {
                std::fs::write(&fixed, "raw")?;
                Ok(fixed.clone())
            };
            set_up(self, &self.dir, get, &|_, _| {}).await
        }

        /// No VM was made or deleted, and the disk is as it was.
        fn assert_disk_kept(&self) {
            let disk = std::fs::read_to_string(disk_in(&self.dir)).unwrap();
            assert_eq!(disk, "spaces");
            for s in self.scripts.lock().unwrap().iter() {
                for word in ["Remove-VM ", "Remove-Item", "Convert-VHD", "New-VM "] {
                    assert!(!s.contains(word), "{s}");
                }
            }
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn an_older_or_unmarked_vm_is_upgraded_with_its_disk() {
        use super::super::setup::{IN_PROGRESS, MARKER};
        for marker in [None, Some(""), Some("junk"), Some("0"), Some("1")] {
            let tmp = tempfile::tempdir().unwrap();
            let m = Machine::with_spaces(tmp.path());
            if let Some(v) = marker {
                std::fs::write(tmp.path().join(MARKER), v).unwrap();
                // Left over from the first setup: the marker counts.
                std::fs::write(tmp.path().join(IN_PROGRESS), vm_name()).unwrap();
            }
            let before = record_in(tmp.path()).state();
            let id = m.set_up().await.unwrap().expect("a seed to wait for");
            assert!(applied_command(&id).contains(&id));
            m.assert_disk_kept();
            let seed = std::fs::read(seed_in(tmp.path())).unwrap();
            let line = format!("instance-id: {id}\n");
            assert!(seed.windows(line.len()).any(|w| w == line.as_bytes()));
            // The settings change on a VM that is off, after its seed is written.
            let scripts = m.scripts.lock().unwrap().clone();
            let at = |word: &str| scripts.iter().position(|s| s.contains(word)).unwrap();
            assert!(at("Stop-VM") < at("Set-VMDvdDrive"));
            assert_seed_has_the_pinned_key(tmp.path());
            // Not recorded before the guest applied it: a cut-off upgrade runs again.
            assert_eq!(record_in(tmp.path()).state(), before);
            record_in(tmp.path()).complete().unwrap();
            assert_eq!(m.set_up().await.unwrap(), None);
        }
    }

    /// The seed's host key is the pinned one, and its private half is nowhere else.
    #[cfg(feature = "lume")]
    fn assert_seed_has_the_pinned_key(dir: &Path) -> String {
        let hosts = std::fs::read_to_string(pinned_in(dir).unwrap()).unwrap();
        let public = hosts.strip_prefix(&format!("{} ", vm_name())).unwrap();
        let iso = std::fs::read(seed_in(dir)).unwrap();
        let iso = String::from_utf8_lossy(&iso);
        assert!(
            iso.contains(&format!("  ed25519_public: {public}")),
            "{hosts}"
        );
        let (_, private) = iso.split_once("  ed25519_private: |\n").unwrap();
        assert!(private.starts_with("      -----BEGIN OPENSSH PRIVATE KEY-----\n"));
        let mut files: Vec<_> = std::fs::read_dir(dir.join("ssh"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        assert_eq!(files, ["id_ed25519", "id_ed25519.pub", "known_hosts"]);
        #[cfg(unix)]
        for f in [known_hosts_in(dir), seed_in(dir)] {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(f.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        hosts
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn every_vm_gets_a_host_key_of_its_own() {
        let mut pins = Vec::new();
        for _ in 0..2 {
            let tmp = tempfile::tempdir().unwrap();
            let m = Machine::new(tmp.path());
            assert_eq!(m.set_up().await.unwrap(), None);
            pins.push(assert_seed_has_the_pinned_key(tmp.path()));
        }
        assert_ne!(pins[0], pins[1]);
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_set_up_vm_without_a_pin_gets_a_new_key_and_keeps_its_disk() {
        for damaged in [None, Some("* ssh-ed25519 AAAA\n")] {
            let tmp = tempfile::tempdir().unwrap();
            let m = Machine::with_spaces(tmp.path());
            record_in(tmp.path()).complete().unwrap();
            if let Some(text) = damaged {
                std::fs::write(known_hosts_in(tmp.path()), text).unwrap();
            }
            let first = m.set_up().await.unwrap().expect("a seed to wait for");
            let pin = assert_seed_has_the_pinned_key(tmp.path());
            assert_eq!(m.set_up().await.unwrap(), None);
            // Deleting the pin (what the error says to do) gives it another one.
            std::fs::remove_file(known_hosts_in(tmp.path())).unwrap();
            let second = m.set_up().await.unwrap().expect("a seed to wait for");
            assert_ne!(first, second);
            assert_ne!(pin, assert_seed_has_the_pinned_key(tmp.path()));
            m.assert_disk_kept();
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_failed_upgrade_keeps_the_vm_and_its_disk() {
        for step in ["Stop-VM", "Set-VMFirmware"] {
            let tmp = tempfile::tempdir().unwrap();
            let mut m = Machine::with_spaces(tmp.path());
            m.fails = Some(step);
            let e = m.set_up().await.unwrap_err().to_string();
            assert!(e.contains("are kept"), "{e}");
            m.assert_disk_kept();
            assert_eq!(record_in(tmp.path()).state(), State::Unmarked);
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn an_unfinished_first_setup_starts_over() {
        for vm in [None, Some("Off")] {
            let tmp = tempfile::tempdir().unwrap();
            let m = Machine::with_spaces(tmp.path());
            *m.vm.lock().unwrap() = vm;
            std::fs::write(tmp.path().join(super::super::setup::IN_PROGRESS), vm_name()).unwrap();
            assert_eq!(m.set_up().await.unwrap(), None);
            assert_eq!(*m.at_create.lock().unwrap(), Some(State::Unfinished));
            let disk = std::fs::read_to_string(disk_in(tmp.path())).unwrap();
            assert_eq!(disk, "new");
            let state = record_in(tmp.path()).state();
            assert_eq!(state, State::Complete(Some(SETUP_VERSION)));
            assert!(!fixed_in(tmp.path()).exists());
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_failed_first_setup_cleans_up_or_stays_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let mut m = Machine::new(tmp.path());
        m.fails = Some("Convert-VHD");
        assert!(m.set_up().await.is_err());
        assert_eq!(record_in(tmp.path()).state(), State::Empty);
        // The script that deletes the VM fails.
        let tmp = tempfile::tempdir().unwrap();
        let mut m = Machine::new(tmp.path());
        m.fails = Some("Remove-VM ");
        std::fs::write(tmp.path().join(super::super::setup::IN_PROGRESS), vm_name()).unwrap();
        std::fs::write(disk_in(tmp.path()), "half").unwrap();
        assert!(m.set_up().await.is_err());
        assert_eq!(record_in(tmp.path()).state(), State::Unfinished);
        assert!(disk_in(tmp.path()).exists());
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn nothing_is_touched_while_hyper_v_does_not_answer() {
        use super::super::setup::{IN_PROGRESS, MARKER};
        for file in [None, Some(MARKER), Some(IN_PROGRESS)] {
            let tmp = tempfile::tempdir().unwrap();
            let mut m = Machine::with_spaces(tmp.path());
            m.fails = Some("State.ToString()");
            if let Some(f) = file {
                std::fs::write(tmp.path().join(f), vm_name()).unwrap();
            }
            assert!(m.set_up().await.is_err());
            let fixed = fixed_in(tmp.path());
            let direct = provision(&m, tmp.path(), &fixed, &|_, _| {}).await;
            assert!(direct.is_err());
            m.assert_disk_kept();
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_disk_without_a_vm_is_never_overwritten() {
        for marker in [None, Some("0"), Some("1")] {
            let tmp = tempfile::tempdir().unwrap();
            let m = Machine::with_spaces(tmp.path());
            *m.vm.lock().unwrap() = None;
            if let Some(v) = marker {
                std::fs::write(tmp.path().join(super::super::setup::MARKER), v).unwrap();
            }
            let e = m.set_up().await.unwrap_err().to_string();
            assert!(e.contains("does not overwrite"), "{e}");
            let fixed = fixed_in(tmp.path());
            let direct = provision(&m, tmp.path(), &fixed, &|_, _| {}).await;
            assert!(direct.is_err());
            m.assert_disk_kept();
        }
    }

    #[cfg(feature = "lume")]
    #[test]
    fn making_a_vm_stops_at_one_that_is_there() {
        let s = CREATE.concat();
        let at = |word: &str| s.find(word).unwrap_or_else(|| panic!("{word}: {s}"));
        assert!(at("is there already and is kept") < at("Convert-VHD"));
        assert!(at("Test-Path -LiteralPath") < at("Convert-VHD"));
        for word in ["Remove-VM", "Remove-Item", "Stop-VM", "New-VMSwitch"] {
            assert!(!s.contains(word), "{s}");
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn no_path_is_ever_in_a_script() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("O\u{2019}Brien \u{2018}x\u{201A}\u{201B}");
        let mut m = Machine::new(&dir);
        m.leases = Some("10.232.0.77");
        assert_eq!(m.set_up().await.unwrap(), None);
        std::fs::remove_file(known_hosts_in(&dir)).unwrap();
        assert!(m.set_up().await.unwrap().is_some());
        remove_in(&m, &dir).await.unwrap();
        let scripts = m.scripts.lock().unwrap();
        for word in ["New-VM ", "Connect-VMNetworkAdapter", "Remove-VM "] {
            assert!(scripts.iter().any(|s| s.contains(word)), "{word}");
        }
        for s in scripts.iter() {
            assert!(s.is_ascii() && !s.contains("Brien"), "{s}");
            assert!(!s.contains(&vm_name()) && !s.contains(&mac()), "{s}");
        }
        let args = m.args.lock().unwrap();
        let made = args.iter().find(|a| !a["fixed"].is_null()).unwrap();
        assert_eq!(made["fixed"], *fixed_in(&dir).display().to_string());
        assert_eq!(made["disk"], *disk_in(&dir).display().to_string());
        assert_eq!(made["seed"], *seed_in(&dir).display().to_string());
        assert_eq!(made["switch"], OWN_SWITCH);
        assert_eq!(made["disk_bytes"], 60u64 << 30);
        assert_eq!(made["name"], *vm_name());
        assert_eq!(made["mac"], *mac());
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_vm_boots_with_the_address_it_leased_and_gives_it_back() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("hyperv");
        let mut m = Machine::new(&dir);
        m.leases = Some("10.232.0.77");
        assert_eq!(m.set_up().await.unwrap(), None);
        let leased = Ipv4Addr::new(10, 232, 0, 77);
        assert_eq!(network_in(&dir), Some(Network::Own(Some(leased))));
        let seed = String::from_utf8_lossy(&std::fs::read(seed_in(&dir)).unwrap()).into_owned();
        assert!(seed.contains("addresses: [10.232.0.77/24]"));
        // Set up: nothing is asked for again.
        let before = m.scripts.lock().unwrap().len();
        assert_eq!(m.set_up().await.unwrap(), None);
        assert_eq!(m.scripts.lock().unwrap().len(), before + 1);
        // A network that cannot be changed now does not keep the runtime.
        m.fails = Some("Remove-NetNat");
        remove_in(&m, &dir).await.unwrap();
        assert!(!dir.exists());
        let scripts = m.scripts.lock().unwrap();
        let last = scripts.iter().rev().take(2).collect::<Vec<_>>();
        assert!(last[0].contains("Remove-VMSwitch") && last[1].contains("Remove-VM "));
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_vm_on_the_default_switch_never_touches_the_shared_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("hyperv");
        let m = Machine::new(&dir);
        assert_eq!(m.set_up().await.unwrap(), None);
        assert_eq!(network_in(&dir), Some(Network::Default));
        remove_in(&m, &dir).await.unwrap();
        for s in m.scripts.lock().unwrap().iter() {
            assert!(!s.contains("cua-lease"), "{s}");
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn an_older_vm_moves_only_when_another_has_its_address() {
        for (leases, moves) in [("10.232.0.2", false), ("10.232.0.9", true)] {
            let tmp = tempfile::tempdir().unwrap();
            let mut m = Machine::with_spaces(tmp.path());
            m.leases = Some(leases);
            record_in(tmp.path()).complete().unwrap();
            let pin = known_hosts_line(HOST_PUBLIC);
            std::fs::write(known_hosts_in(tmp.path()), pin).unwrap();
            std::fs::write(tmp.path().join("network"), "own\n").unwrap();
            assert_eq!(m.set_up().await.unwrap().is_some(), moves, "{leases}");
            let stopped = m
                .scripts
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.contains("Stop-VM"));
            assert_eq!(stopped, moves);
            assert_eq!(own_address(tmp.path()).unwrap().to_string(), leases);
            m.assert_disk_kept();
            assert_eq!(m.set_up().await.unwrap(), None);
        }
    }

    #[cfg(feature = "lume")]
    #[tokio::test]
    async fn a_seed_that_was_not_finished_has_no_pin() {
        let tmp = tempfile::tempdir().unwrap();
        let m = Machine::with_spaces(tmp.path());
        let pin = known_hosts_line(HOST_PUBLIC);
        std::fs::write(known_hosts_in(tmp.path()), pin).unwrap();
        // The seed cannot be written.
        std::fs::create_dir(seed_in(tmp.path())).unwrap();
        assert!(m.set_up().await.is_err());
        assert!(pinned_in(tmp.path()).is_err());
        m.assert_disk_kept();
    }
}
