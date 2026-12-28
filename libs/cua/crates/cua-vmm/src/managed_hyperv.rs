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
//!   that MAC.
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

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;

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

/// Without a Default Switch the VM gets a switch, NAT and addresses of its own
/// (this takes an administrator once). The subnet is away from Docker's pools
/// ([`wsl::BRIDGE_CIDR`], [`wsl::ADDRESS_POOL`]) and the Default Switch's.
pub const OWN_SWITCH: &str = "cua-runtime";
pub const OWN_PREFIX: &str = "10.232.0.0/24";
pub const OWN_GATEWAY: &str = "10.232.0.1";
pub const OWN_GUEST: &str = "10.232.0.2";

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

/// Whether this home's VM is on a switch of its own (written by setup).
pub fn own_network() -> bool {
    network_in(&dir()).unwrap_or(false)
}

/// What setup wrote about the VM's switch; `None` when it did not.
fn network_in(dir: &Path) -> Option<bool> {
    let word = std::fs::read_to_string(dir.join("network")).ok()?;
    match word.trim() {
        "own" => Some(true),
        "default" => Some(false),
        _ => None,
    }
}

/// The VM's network configuration when it has addresses of its own: a static
/// address on the NIC with [`mac`].
pub fn network_config(dns: &[String]) -> String {
    let m = mac();
    let colons = m
        .as_bytes()
        .chunks(2)
        .map(|c| String::from_utf8_lossy(c).to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(":");
    let servers = dns.join(", ");
    format!(
        "version: 2\nethernets:\n  cua0:\n    match:\n      macaddress: \"{colons}\"\n    set-name: cua0\n    addresses: [{OWN_GUEST}/24]\n    routes:\n      - to: default\n        via: {OWN_GATEWAY}\n    nameservers:\n      addresses: [{servers}]\n"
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
            && s != OWN_GATEWAY;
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
        .run(
            "Get-DnsClientServerAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue | \
         ForEach-Object { $_.ServerAddresses } | Where-Object { $_ } | Select-Object -Unique | \
         ForEach-Object { $_ }",
            60,
        )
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

/// The PowerShell that prints the facts [`classify_probe`] reads, as JSON.
pub fn probe_script() -> String {
    format!(
        "$ErrorActionPreference = 'SilentlyContinue'\n\
         $role = [bool](Get-Service -Name vmms) -and [bool](Get-Module -ListAvailable -Name Hyper-V)\n\
         $svc = (Get-Service -Name vmms).Status\n\
         $can = $false\n\
         $vm = ''\n\
         $switch = $false\n\
         $admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)\n\
         if ($role) {{\n\
           try {{ Get-VM -ErrorAction Stop | Out-Null; $can = $true }} catch {{ }}\n\
           if ($can) {{ $v = Get-VM -Name '{name}' -ErrorAction SilentlyContinue; if ($v) {{ $vm = $v.State.ToString() }} }}\n\
           if ($can) {{ $switch = [bool](Get-VMSwitch -Name '{default_switch}' -ErrorAction SilentlyContinue) }}\n\
         }}\n\
         [pscustomobject]@{{ role = $role; vmms = \"$svc\"; can = $can; vm = $vm; admin = $admin; switch = $switch }} | ConvertTo-Json -Compress\n",
        default_switch = SWITCH,
        name = vm_name()
    )
}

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
    if !f.switch && !f.admin && f.vm.is_empty() && !own_network() {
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
    match ps(&probe_script(), 60).await {
        Ok(out) => classify_probe(&out),
        Err(e) => Probe::Unavailable(format!("could not ask Windows about Hyper-V: {e}")),
    }
}

// ---------------------------------------------------------------------------
// PowerShell
// ---------------------------------------------------------------------------

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Runs PowerShell scripts (a fake in tests).
#[async_trait]
pub trait PowerShell: Send + Sync {
    /// [`ps`].
    async fn run(&self, script: &str, secs: u64) -> Result<String>;
}

/// The real Windows PowerShell.
pub struct WindowsPowerShell;

#[async_trait]
impl PowerShell for WindowsPowerShell {
    async fn run(&self, script: &str, secs: u64) -> Result<String> {
        ps(script, secs).await
    }
}

/// Runs `script` in Windows PowerShell and returns what it printed. A script
/// that throws (or exits non-zero) is an error carrying its message.
pub async fn ps(script: &str, secs: u64) -> Result<String> {
    use base64::Engine as _;
    let wrapped = format!(
        "$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'\n\
         try {{\n{script}\n}} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}\n"
    );
    let utf16: Vec<u8> = wrapped
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
    let mut c = tokio::process::Command::new("powershell.exe");
    c.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
        &encoded,
    ])
    .stdin(std::process::Stdio::null())
    .kill_on_drop(true);
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    let out = tokio::time::timeout(std::time::Duration::from_secs(secs), c.output())
        .await
        .map_err(|_| VmmError::other(format!("PowerShell did not finish in {secs} s")))?
        .map_err(|e| VmmError::other(format!("starting powershell.exe: {e}")))?;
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

/// Single-quotes `s` for PowerShell.
pub fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Memory for the VM in bytes and its processors.
fn vm_size() -> (u64, u32) {
    let (cpus, gib) = super::vm_size();
    (u64::from(gib) << 30, cpus)
}

/// The PowerShell that makes the VM from the fixed VHD at `fixed`: converts it
/// to the dynamic VHDX, makes a generation 2 machine on the Default Switch
/// with the seed in its DVD drive. It throws when there is a VM of this name or
/// a disk already: those may have Spaces on them.
pub fn create_script(dir: &Path, fixed: &Path, memory: u64, cpus: u32, own: bool) -> String {
    format!(
        "$name = {name}\n\
         if ({find}) {{ throw \"the virtual machine $name is there already and is kept\" }}\n\
         if (Test-Path -LiteralPath {vhdx}) {{ throw 'the disk is there already and is kept' }}\n\
         {network}\
         Convert-VHD -Path {fixed} -DestinationPath {vhdx} -VHDType Dynamic\n\
         Resize-VHD -Path {vhdx} -SizeBytes {disk}GB\n\
         New-VM -Name $name -Generation 2 -MemoryStartupBytes {memory} -VHDPath {vhdx} -SwitchName {switch} | Out-Null\n\
         {settings}",
        name = q(&vm_name()),
        find = FIND_VM,
        network = network_script(own),
        vhdx = q(&disk_in(dir).display().to_string()),
        fixed = q(&fixed.display().to_string()),
        disk = DISK_GIB,
        switch = q(switch(own)),
        settings = settings_script(dir, memory, cpus),
    )
}

/// The VM `$name`, or nothing. Unlike `Get-VM -Name`, whose "not found" cannot
/// be told from other errors, it throws when Hyper-V does not answer.
const FIND_VM: &str = "Get-VM | Where-Object { $_.Name -eq $name }";

/// The PowerShell that gives the VM that is there, turned off, this version's
/// settings and seed. Its disk is not named.
#[cfg(feature = "lume")]
fn upgrade_script(dir: &Path, memory: u64, cpus: u32, own: bool) -> String {
    format!(
        "$name = {name}\n\
         {network}\
         Connect-VMNetworkAdapter -VMName $name -SwitchName {switch}\n\
         {settings}",
        name = q(&vm_name()),
        network = network_script(own),
        switch = q(switch(own)),
        settings = settings_script(dir, memory, cpus),
    )
}

/// The PowerShell that shuts the VM down (through its integration services;
/// turned off when it does not answer them).
fn shut_down_script() -> String {
    format!(
        "$name = {name}\n\
         $v = {FIND_VM}\n\
         if ($v.State -eq 'Saved') {{ Start-VM -Name $name }}\n\
         if ($v.State -eq 'Paused') {{ Resume-VM -Name $name }}\n\
         if ($v.State -ne 'Off') {{\n\
           try {{ Stop-VM -Name $name -Force }} catch {{ Stop-VM -Name $name -TurnOff -Force }}\n\
         }}\n",
        name = q(&vm_name()),
    )
}

/// The PowerShell that deletes the VM (Hyper-V leaves its disk file).
fn delete_script() -> String {
    format!(
        "$name = {name}\n\
         $v = {FIND_VM}\n\
         if ($v) {{\n\
           if ($v.State -ne 'Off') {{ Stop-VM -Name $name -TurnOff -Force }}\n\
           Remove-VM -Name $name -Force\n\
         }}\n",
        name = q(&vm_name()),
    )
}

fn switch(own: bool) -> &'static str {
    if own { OWN_SWITCH } else { SWITCH }
}

/// Everything about the VM besides its disk and switch. Safe to run again.
fn settings_script(dir: &Path, memory: u64, cpus: u32) -> String {
    format!(
        "Set-VM -Name $name -ProcessorCount {cpus} -CheckpointType Disabled -StaticMemory -MemoryStartupBytes {memory}\n\
         Set-VMFirmware -VMName $name -EnableSecureBoot On -SecureBootTemplate MicrosoftUEFICertificateAuthority\n\
         Set-VMNetworkAdapter -VMName $name -StaticMacAddress {mac}\n\
         if (Get-VMDvdDrive -VMName $name) {{ Set-VMDvdDrive -VMName $name -Path {seed} }} else {{ Add-VMDvdDrive -VMName $name -Path {seed} }}\n\
         $dvd = Get-VMDvdDrive -VMName $name\n\
         $disk = Get-VMHardDiskDrive -VMName $name\n\
         Set-VMFirmware -VMName $name -BootOrder $disk, $dvd\n",
        mac = q(&mac()),
        seed = q(&seed_in(dir).display().to_string()),
    )
}

/// Makes the VM's own switch, address and NAT where they are missing; nothing
/// on the Default Switch.
fn network_script(own: bool) -> String {
    if !own {
        return String::new();
    }
    format!(
        "if (-not (Get-VMSwitch -Name {sw} -ErrorAction SilentlyContinue)) {{ New-VMSwitch -SwitchName {sw} -SwitchType Internal | Out-Null }}\n\
         $nic = 'vEthernet ({raw})'\n\
         if (-not (Get-NetIPAddress -InterfaceAlias $nic -IPAddress {gw} -ErrorAction SilentlyContinue)) {{ New-NetIPAddress -InterfaceAlias $nic -IPAddress {gw} -PrefixLength 24 | Out-Null }}\n\
         if (-not (Get-NetNat -Name {sw} -ErrorAction SilentlyContinue)) {{ New-NetNat -Name {sw} -InternalIPInterfaceAddressPrefix {prefix} | Out-Null }}\n",
        sw = q(OWN_SWITCH),
        raw = OWN_SWITCH,
        gw = OWN_GATEWAY,
        prefix = OWN_PREFIX
    )
}

/// The PowerShell that prints the VM's IPv4 address (nothing while it has
/// none): the integration services' report, else the neighbor table by MAC.
pub fn ip_script() -> String {
    format!(
        "$name = {name}\n\
         $ip = (Get-VMNetworkAdapter -VMName $name).IPAddresses | Where-Object {{ $_ -match '^\\d+\\.\\d+\\.\\d+\\.\\d+$' }} | Select-Object -First 1\n\
         if (-not $ip) {{\n\
           $m = '{mac}' -replace '(..)(?!$)', '$1-'\n\
           $ip = (Get-NetNeighbor -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object {{ $_.LinkLayerAddress -eq $m -and $_.State -ne 'Unreachable' }} | Select-Object -First 1).IPAddress\n\
         }}\n\
         if ($ip) {{ $ip }}\n",
        name = q(&vm_name()),
        mac = mac()
    )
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
    let s = shell
        .run(
            &format!(
                "$name = {}\n$v = {FIND_VM}\nif ($v) {{ $v.State.ToString() }}",
                q(&vm_name())
            ),
            60,
        )
        .await?;
    Ok((!s.is_empty()).then_some(s))
}

/// Brings this home's VM in `dir` to [`SETUP_VERSION`]: nothing when it is, the
/// machine settings and the seed again when it is older or its marker is missing
/// or no host key is pinned (its disk stays), a new VM from the raw disk `fixed`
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
    match record.next(there.is_some()) {
        Next::Start if pinned_in(dir).is_ok() => return Ok(None),
        Next::Start | Next::Upgrade => {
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
    wsl::stop_serving();
    stop_forwarder();
    // Stop-VM waits up to five minutes for the guest.
    shell.run(&shut_down_script(), 600).await?;
    let (id, own) = write_seed(shell, dir).await?;
    let (memory, cpus) = vm_size();
    shell
        .run(&upgrade_script(dir, memory, cpus, own), 300)
        .await?;
    Ok(id)
}

/// Deletes what a first setup that did not finish left: its VM, its disk and its
/// record.
#[cfg(feature = "lume")]
async fn discard_unfinished(shell: &dyn PowerShell, dir: &Path) -> Result<()> {
    let record = record_in(dir);
    record.check_unfinished()?;
    shell.run(&delete_script(), 120).await?;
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
/// host key), which switch it is on, and last the pin of that host key; the seed's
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
        Some(own) => own,
        None => !shell
            .run(
                &format!(
                    "[bool](Get-VMSwitch -Name {} -ErrorAction SilentlyContinue)",
                    q(SWITCH)
                ),
                60,
            )
            .await?
            .eq_ignore_ascii_case("true"),
    };
    let dns = dns_servers(&host_dns(shell).await);
    let host_key = new_host_key(dir).await?;
    let user_data = guest_user_data(&public, &host_key, &dns);
    let mut seed = crate::cloudinit::Seed::raw("cua-runtime", &user_data);
    if own {
        seed.network_config = Some(network_config(&dns));
    }
    let digest = Sha256::new()
        .chain_update(&seed.user_data)
        .chain_update(seed.network_config.as_deref().unwrap_or_default())
        .finalize();
    let digest: String = digest.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let id = format!("cua-runtime-{digest}");
    seed.meta_data = format!("instance-id: {id}\nlocal-hostname: cua-runtime\n");
    seed.write_iso(&seed_in(dir))?;
    std::fs::write(dir.join("network"), if own { "own\n" } else { "default\n" })?;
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
        let (memory, cpus) = vm_size();
        shell
            .run(&create_script(dir, fixed, memory, cpus, own), 900)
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
            ps(&format!("Start-VM -Name {}", q(&vm_name())), 120)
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
    if own_network() {
        return Ok(OWN_GUEST.to_string());
    }
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        if let Ok(ip) = ps(&ip_script(), 60).await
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
        let ip = cached_ip().unwrap_or_default();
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
    wsl::serve_pipe_with(dial())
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
    *slot = Some(rt.spawn(forward_loop()));
}

/// Stops forwarding (the VM is stopping).
pub fn stop_forwarder() {
    if let Some(h) = FORWARDER.lock().unwrap_or_else(|e| e.into_inner()).take() {
        h.abort();
    }
}

/// Watches the VM's published ports and keeps a listener on this PC's loopback for
/// each; ends when aborted. Reconnects when the watching `ssh` ends.
async fn forward_loop() {
    use tokio::io::{AsyncBufReadExt as _, BufReader};
    let mut listeners: std::collections::HashMap<u16, tokio::task::JoinHandle<()>> =
        std::collections::HashMap::new();
    loop {
        if let Some(ip) = cached_ip()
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
                    listeners.retain(|p, h| {
                        let keep = want.contains(p) && !h.is_finished();
                        if !keep {
                            h.abort();
                        }
                        keep
                    });
                    for p in want {
                        if let std::collections::hash_map::Entry::Vacant(e) = listeners.entry(p)
                            && let Some(ip) = cached_ip()
                        {
                            e.insert(tokio::spawn(listen(p, ip)));
                        }
                    }
                }
            }
        }
        for (_, h) in listeners.drain() {
            h.abort();
        }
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
    wsl::stop_serving();
    stop_forwarder();
    if vm_state().await?.as_deref() != Some("Running") {
        return Ok(());
    }
    let Some(ip) = cached_ip().filter(|_| pinned_in(&dir()).is_ok()) else {
        // Stop-VM waits up to five minutes for the guest.
        return ps(&shut_down_script(), 600).await.map(drop);
    };
    let _ = ssh_run(&ip, "sudo systemctl poweroff", 20).await;
    let name = q(&vm_name());
    ps(
        &format!(
            "$name = {name}\n\
             for ($i = 0; $i -lt 30; $i++) {{ if ((Get-VM -Name $name).State -eq 'Off') {{ break }}; Start-Sleep -Seconds 2 }}\n\
             if ((Get-VM -Name $name).State -ne 'Off') {{ Stop-VM -Name $name -TurnOff -Force }}"
        ),
        120,
    )
    .await
    .map(drop)
}

/// Deletes the VM and its disk, seed and key. Nothing else is touched.
pub async fn remove() -> Result<()> {
    wsl::stop_serving();
    stop_forwarder();
    if dir().exists() {
        // Without its cmdlets (the feature was turned off) there is no VM to
        // delete. Any other failure keeps the disk the VM still uses.
        ps(
            &format!(
                "if (Get-Command Get-VM -ErrorAction SilentlyContinue) {{\n{}}}",
                delete_script()
            ),
            120,
        )
        .await?;
    }
    if own_network() {
        let _ = ps(
            &format!(
                "Remove-NetNat -Name {sw} -Confirm:$false -ErrorAction SilentlyContinue\n\
                 Remove-VMSwitch -Name {sw} -Force -ErrorAction SilentlyContinue",
                sw = q(OWN_SWITCH)
            ),
            120,
        )
        .await;
    }
    match std::fs::remove_dir_all(dir()) {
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
        let c = network_config(&["172.31.0.2".to_string(), "1.1.1.1".to_string()]);
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&c).expect("valid YAML");
        let nic = &doc["ethernets"]["cua0"];
        assert_eq!(nic["addresses"][0].as_str(), Some("10.232.0.2/24"));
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
    fn scripts_quote_their_paths_and_name_the_machine() {
        assert_eq!(q("it's"), "'it''s'");
        let dir = Path::new("C:\\cua");
        let s = create_script(dir, Path::new("C:\\a b\\d.vhd"), 4 << 30, 4, false);
        assert!(s.contains("Convert-VHD -Path 'C:\\a b\\d.vhd'"));
        assert!(s.contains("-Generation 2"));
        assert!(s.contains("MicrosoftUEFICertificateAuthority"));
        assert!(s.contains(&format!("-StaticMacAddress '{}'", mac())));
        assert!(s.contains(&vm_name()));
        assert!(!s.contains("New-NetNat"));
        let own = create_script(dir, Path::new("C:\\d.vhd"), 4 << 30, 4, true);
        assert!(own.contains("New-VMSwitch -SwitchName 'cua-runtime' -SwitchType Internal"));
        assert!(own.contains(
            "New-NetNat -Name 'cua-runtime' -InternalIPInterfaceAddressPrefix 10.232.0.0/24"
        ));
        assert!(own.contains("-SwitchName 'cua-runtime'"));
        assert!(probe_script().contains(&vm_name()));
    }

    /// A Hyper-V that keeps one VM, as the real one does; it records the scripts.
    #[cfg(feature = "lume")]
    #[derive(Default)]
    struct Machine {
        dir: PathBuf,
        scripts: std::sync::Mutex<Vec<String>>,
        vm: std::sync::Mutex<Option<&'static str>>,
        /// Scripts with this text fail.
        fails: Option<&'static str>,
        /// The setup record as it was when the VM was made.
        at_create: std::sync::Mutex<Option<State>>,
    }

    #[cfg(feature = "lume")]
    #[async_trait]
    impl PowerShell for Machine {
        async fn run(&self, script: &str, _secs: u64) -> Result<String> {
            self.scripts.lock().unwrap().push(script.to_string());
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
            if creates {
                *vm = Some("Off");
            } else if script.contains("Remove-VM ") {
                *vm = None;
            } else if script.contains("Stop-VM") {
                *vm = Some("Off");
            } else if script.contains("State.ToString()") {
                return Ok(vm.unwrap_or_default().to_string());
            } else if script.contains("Get-VMSwitch") {
                return Ok("True".into());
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
        m.fails = Some("$v = Get-VM | Where-Object { $_.Name -eq $name }\nif ($v) {\n");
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

    #[test]
    fn making_a_vm_stops_at_one_that_is_there() {
        let s = create_script(
            Path::new("C:\\cua"),
            Path::new("C:\\d.vhd"),
            4 << 30,
            4,
            true,
        );
        let at = |word: &str| s.find(word).unwrap_or_else(|| panic!("{word}: {s}"));
        assert!(at("is there already and is kept") < at("New-VMSwitch"));
        assert!(at("Test-Path -LiteralPath") < at("Convert-VHD"));
        for word in ["Remove-VM", "Remove-Item", "Stop-VM"] {
            assert!(!s.contains(word), "{s}");
        }
    }
}
