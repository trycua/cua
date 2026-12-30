//! Where local sandboxes keep their disks, and how much room is left there:
//! the volume under Lume's VM storage (macOS VMs), under the cua home
//! (QEMU instances and the containerDisk cache), and the container engine's
//! data disk (Colima's VM disk, Docker Desktop's `Docker.raw`, OrbStack's
//! data directory, or `/var/lib/docker`).
//!
//! Read-only: nothing is started or installed. Free space goes through
//! [`crate::disk::space`], so `CUA_DISK_FAKE_AVAILABLE` and
//! [`crate::disk::set_probe`] apply here too.

use std::path::{Path, PathBuf};
#[cfg(feature = "container")]
use std::time::Duration;

use serde::{Deserialize, Serialize};

use cua_home::channel::CuaChannel;

#[cfg(feature = "container")]
use crate::container::engine::{self, EngineKind};
use crate::host;

/// Space on the volume that holds something.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    /// Bytes available to this user.
    pub available: u64,
    /// Volume size in bytes.
    pub total: u64,
    /// What a person calls it: `Macintosh HD`, `Colima`, `Docker Desktop`.
    pub name: String,
}

/// The volume holding `path` (which may not exist yet), named the way the
/// Finder names it.
pub fn host_volume(path: &Path) -> Option<Volume> {
    let s = crate::disk::space(path).ok()?;
    Some(Volume {
        available: s.available,
        total: s.total,
        name: volume_name(path),
    })
}

/// The variable Lume reads its home and VM directory from. Spaces Local
/// follows it and sets it for the Lume it starts ([`crate::lume::LumeCmd`]).
/// Stable ignores it: the Lume it runs (the pinned 0.6.0, and any before
/// the one that honours it) keeps VMs where its `config.yaml` says, so
/// Spaces must look there too.
pub const LUME_HOME_VAR: &str = "LUME_HOME";

/// `$LUME_HOME`, when set and not blank.
pub fn lume_home_env() -> Option<String> {
    std::env::var(LUME_HOME_VAR)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

/// Lume's default VM storage directory for this process's channel: where a
/// macOS Space's clone is written.
///
/// * Stable (unchanged): the default location in
///   `~/.config/lume/config.yaml`, else `~/.lume`;
/// * Local: `$LUME_HOME` when set, else `~/.lume-local`
///   ([`CuaChannel::lume_dir`]); never Stable's `~/.config/lume/config.yaml`.
pub fn lume_dir() -> PathBuf {
    lume_dir_for(CuaChannel::current())
}

/// [`lume_dir`] for `channel`.
pub fn lume_dir_for(channel: CuaChannel) -> PathBuf {
    let home = host::home_dir();
    let yaml = std::fs::read_to_string(home.join(".config/lume/config.yaml")).ok();
    lume_dir_with(channel, &home, lume_home_env().as_deref(), yaml.as_deref())
}

/// [`lume_dir`] for `channel`, with its inputs given (`$LUME_HOME`, and the
/// text of Lume's `config.yaml` when there is one).
pub fn lume_dir_with(
    channel: CuaChannel,
    home: &Path,
    lume_home: Option<&str>,
    config_yaml: Option<&str>,
) -> PathBuf {
    if channel.is_local() {
        return default_lume_dir(channel, home, lume_home);
    }
    config_yaml
        .and_then(lume_default_location)
        .map(|p| expand_home(&p, home))
        .unwrap_or_else(|| default_lume_dir(channel, home, None))
}

/// The VM directory `channel`'s Lume uses before its `config.yaml` is
/// consulted: for Local `lume_home` (a leading `~` is `home`), else
/// `~/.lume-local`; for Stable always `~/.lume`, whatever `lume_home` says
/// ([`LUME_HOME_VAR`]). The names come from [`CuaChannel::lume_dir`].
pub fn default_lume_dir(channel: CuaChannel, home: &Path, lume_home: Option<&str>) -> PathBuf {
    if channel.is_local()
        && let Some(h) = lume_home.map(str::trim).filter(|h| !h.is_empty())
    {
        return expand_home(h, home);
    }
    let dir = channel.lume_dir();
    match dir.file_name() {
        Some(name) => home.join(name),
        None => dir,
    }
}

/// The cua home: QEMU instances (`vmm/qemu`) and the containerDisk cache
/// (`images`) live under it.
pub fn qemu_dir() -> PathBuf {
    host::cua_home()
}

pub(crate) fn expand_home(p: &str, home: &Path) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if p == "~" => home.to_path_buf(),
        None => PathBuf::from(p),
    }
}

/// The path of Lume's `defaultLocationName` in its `config.yaml`.
pub fn lume_default_location(yaml: &str) -> Option<String> {
    // A double-quoted scalar is read with its escapes (`\\`, `\"`: what
    // `builtin::config_yaml` writes, and what Lume's parser reads); a
    // single-quoted one with `''` for a quote; anything else as it is.
    let unquote = |v: &str| {
        let v = v.trim();
        if v.len() >= 2
            && v.starts_with('"')
            && v.ends_with('"')
            && let Ok(s) = serde_json::from_str::<String>(v)
        {
            return s;
        }
        if v.len() >= 2 && v.starts_with('\'') && v.ends_with('\'') {
            return v[1..v.len() - 1].replace("''", "'");
        }
        v.trim_matches('"').trim_matches('\'').to_string()
    };
    let default = yaml
        .lines()
        .find_map(|l| l.trim().strip_prefix("defaultLocationName:"))
        .map(unquote)?;
    let mut name: Option<String> = None;
    for line in yaml.lines() {
        let t = line.trim().trim_start_matches("- ").trim();
        if let Some(n) = t.strip_prefix("name:") {
            name = Some(unquote(n));
        } else if let Some(p) = t.strip_prefix("path:")
            && name.as_deref() == Some(default.as_str())
        {
            return Some(unquote(p));
        }
    }
    None
}

/// The container engine's data disk, when its free space can be read:
/// Colima (`df` in its VM, bounded by the host volume under its sparse
/// disk), Docker Desktop (the volume its `Docker.raw` grows on), OrbStack
/// (its data directory's volume) and dockerd on Linux (`/var/lib/docker`).
/// `None` for anything else.
#[cfg(feature = "container")]
pub async fn container_volume() -> Option<Volume> {
    let ep = engine::discover()?;
    let home = host::home_dir();
    match ep.kind {
        EngineKind::Colima { profile } => {
            let colima = crate::container::gvisor::colima_home();
            let host_vol = host_volume(&colima);
            let bin = host::which("colima")?;
            let out = tokio::time::timeout(
                Duration::from_secs(8),
                host::run(
                    &bin,
                    &[
                        "ssh",
                        "--profile",
                        &profile,
                        "--",
                        "df",
                        "-P",
                        "-B1",
                        "/var/lib/docker",
                    ],
                ),
            )
            .await
            .ok()?
            .ok()?;
            let (available, total) = parse_df(&out)?;
            let vm = Volume {
                available,
                total,
                name: "Colima".into(),
            };
            Some(tighter(vm, host_vol))
        }
        // Docker Desktop's disk limit is in its settings, under
        // `~/Library/Group Containers/group.com.docker`, which macOS guards:
        // reading it asks "would like to access data from other apps" and
        // blocks until someone answers (no timeout can stop a blocked read).
        // `Docker.raw` grows on this Mac's own volume, so that is the room.
        EngineKind::DockerDesktop => host_volume(&home),
        EngineKind::OrbStack => host_volume(&home.join(".orbstack")),
        EngineKind::NativeLinux => host_volume(Path::new("/var/lib/docker")),
        _ => None,
    }
}

/// Without the `container` feature there is no engine to ask.
#[cfg(not(feature = "container"))]
pub async fn container_volume() -> Option<Volume> {
    None
}

/// The engine's own disk, unless the host volume under it has less room.
#[cfg(any(feature = "container", test))]
fn tighter(engine: Volume, host: Option<Volume>) -> Volume {
    match host {
        Some(h) if h.available < engine.available => h,
        _ => engine,
    }
}

/// `(available, total)` from `df -P -B1 <path>`.
pub fn parse_df(out: &str) -> Option<(u64, u64)> {
    let line = out.lines().filter(|l| !l.trim().is_empty()).nth(1)?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() < 4 {
        return None;
    }
    Some((cols[3].parse().ok()?, cols[1].parse().ok()?))
}

/// The name of the volume holding `path`: the volume label on macOS (the
/// data volume answers with the startup disk's name, `Macintosh HD`), else
/// the mount point.
pub fn volume_name(path: &Path) -> String {
    let mut p = path.to_path_buf();
    while !p.exists() && p.pop() {}
    if p.as_os_str().is_empty() {
        p = PathBuf::from("/");
    }
    platform::volume_name(&p).unwrap_or_else(|| fallback_volume_name(&p))
}

/// What to call a volume the platform cannot name: the drive on Windows
/// (`C:`), else the machine, in the person's words ("this Mac" was shown on
/// a Windows PC).
fn fallback_volume_name(path: &Path) -> String {
    if cfg!(windows) {
        if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
            let drive = prefix.as_os_str().to_string_lossy();
            // `\?\C:` (extended) or `C:`: keep the drive letter.
            if let Some(i) = drive.find(':') {
                return drive[i - 1..=i].to_string();
            }
        }
        return "this PC".into();
    }
    if cfg!(target_os = "macos") {
        "this Mac".into()
    } else {
        "this computer".into()
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn mount_point(path: &Path) -> Option<String> {
        let c = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c` is NUL-terminated; `st` is plain data statfs fills.
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
            return None;
        }
        // SAFETY: statfs NUL-terminates f_mntonname.
        let m = unsafe { CStr::from_ptr(st.f_mntonname.as_ptr()) };
        Some(m.to_string_lossy().into_owned())
    }

    fn label(mount: &str) -> Option<String> {
        #[repr(C)]
        struct Buf {
            length: u32,
            name: libc::attrreference_t,
            data: [u8; 1024],
        }
        let c = CString::new(mount).ok()?;
        let mut list = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: 0,
            volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_NAME,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        // SAFETY: zeroed plain data.
        let mut buf: Buf = unsafe { std::mem::zeroed() };
        // SAFETY: `list` and `buf` are valid for the call; the size passed is
        // the buffer's.
        let r = unsafe {
            libc::getattrlist(
                c.as_ptr(),
                (&mut list as *mut libc::attrlist).cast(),
                (&mut buf as *mut Buf).cast(),
                std::mem::size_of::<Buf>(),
                0,
            )
        };
        if r != 0 {
            return None;
        }
        let base = std::ptr::addr_of!(buf.name) as usize;
        let start = base + buf.name.attr_dataoffset as usize;
        let len = buf.name.attr_length as usize;
        let end = std::ptr::addr_of!(buf) as usize + std::mem::size_of::<Buf>();
        if len == 0 || start + len > end {
            return None;
        }
        // SAFETY: bounds checked against the buffer above.
        let bytes = unsafe { std::slice::from_raw_parts(start as *const u8, len) };
        let s = CStr::from_bytes_until_nul(bytes)
            .ok()?
            .to_string_lossy()
            .into_owned();
        (!s.is_empty()).then_some(s)
    }

    pub fn volume_name(path: &Path) -> Option<String> {
        let mount = mount_point(path)?;
        // The data volume is firmlinked under the startup disk: people
        // know it by the startup disk's name.
        let mount = if mount == "/System/Volumes/Data" {
            "/".to_string()
        } else {
            mount
        };
        label(&mount).or(Some(mount))
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use std::path::Path;

    pub fn volume_name(path: &Path) -> Option<String> {
        // The longest mount point that holds `path` (/proc/self/mounts).
        let mounts = std::fs::read_to_string("/proc/self/mounts").ok()?;
        let p = std::fs::canonicalize(path).ok()?;
        mounts
            .lines()
            .filter_map(|l| l.split_whitespace().nth(1))
            .filter(|m| p.starts_with(m))
            .max_by_key(|m| m.len())
            .map(str::to_string)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unnamed_volume_is_called_by_the_hosts_own_words() {
        let name = fallback_volume_name(Path::new(if cfg!(windows) {
            r"C:\Users\a"
        } else {
            "/home/a"
        }));
        if cfg!(windows) {
            assert_eq!(name, "C:");
        } else if cfg!(target_os = "macos") {
            assert_eq!(name, "this Mac");
        } else {
            assert_eq!(name, "this computer");
        }
    }

    #[test]
    fn stable_keeps_lume_s_own_vm_directory_rules() {
        let home = Path::new("/Users/a");
        let ext = "defaultLocationName: \"ext\"\nvmLocations:\n  - name: \"ext\"\n    path: \"/Volumes/X/lume\"\n";
        assert_eq!(
            lume_dir_with(CuaChannel::Stable, home, None, None),
            PathBuf::from("/Users/a/.lume")
        );
        assert_eq!(
            lume_dir_with(CuaChannel::Stable, home, None, Some(ext)),
            PathBuf::from("/Volumes/X/lume")
        );
        // A blank LUME_HOME says nothing.
        assert_eq!(
            lume_dir_with(CuaChannel::Stable, home, Some("  "), Some(ext)),
            PathBuf::from("/Volumes/X/lume")
        );
    }

    #[test]
    fn local_keeps_its_vms_apart_from_stable_s() {
        let home = Path::new("/Users/a");
        // Stable's config.yaml is not Local's to read.
        let ext = "defaultLocationName: \"ext\"\nvmLocations:\n  - name: \"ext\"\n    path: \"/Volumes/X/lume\"\n";
        assert_eq!(
            lume_dir_with(CuaChannel::Local, home, None, Some(ext)),
            PathBuf::from("/Users/a/.lume-local")
        );
        assert_eq!(
            lume_dir_with(CuaChannel::Local, home, None, None),
            PathBuf::from("/Users/a/.lume-local")
        );
        // The names come from the channel.
        assert_eq!(
            CuaChannel::Local.lume_dir().file_name(),
            Some(std::ffi::OsStr::new(".lume-local"))
        );
        assert_ne!(
            lume_dir_with(CuaChannel::Local, home, None, None),
            lume_dir_with(CuaChannel::Stable, home, None, None)
        );
    }

    #[test]
    fn lume_home_moves_local_s_directory_and_never_stable_s() {
        let home = Path::new("/Users/a");
        let cfg = Some(
            "defaultLocationName: \"h\"\nvmLocations:\n  - name: \"h\"\n    path: \"/Volumes/X/lume\"\n",
        );
        // Local follows it.
        assert_eq!(
            lume_dir_with(CuaChannel::Local, home, Some("/Volumes/X/vms"), cfg),
            PathBuf::from("/Volumes/X/vms")
        );
        assert_eq!(
            lume_dir_with(CuaChannel::Local, home, Some("~/vms"), None),
            PathBuf::from("/Users/a/vms")
        );
        // Stable does not: the pinned Lume keeps VMs where its config says,
        // so that is where Spaces must look.
        assert_eq!(
            lume_dir_with(CuaChannel::Stable, home, Some("/Volumes/X/vms"), cfg),
            PathBuf::from("/Volumes/X/lume")
        );
        assert_eq!(
            lume_dir_with(CuaChannel::Stable, home, Some("/Volumes/X/vms"), None),
            PathBuf::from("/Users/a/.lume")
        );
        assert_eq!(
            default_lume_dir(CuaChannel::Stable, home, Some("/Volumes/X/vms")),
            PathBuf::from("/Users/a/.lume")
        );
    }

    #[test]
    fn lume_default_location_follows_the_config() {
        let yaml = r#"
defaultLocationName: "ext"
cacheDirectory: "~/.lume/cache"
vmLocations:
  - name: "home"
    path: "~/.lume"
  - name: "ext"
    path: "/Volumes/Fast/lume"
"#;
        assert_eq!(
            lume_default_location(yaml).as_deref(),
            Some("/Volumes/Fast/lume")
        );
        let home = "defaultLocationName: home\nvmLocations:\n  - name: home\n    path: ~/.lume\n";
        assert_eq!(lume_default_location(home).as_deref(), Some("~/.lume"));
        assert_eq!(
            expand_home("~/.lume", Path::new("/Users/a")),
            PathBuf::from("/Users/a/.lume")
        );
        assert_eq!(lume_default_location("cachingEnabled: false"), None);
    }

    #[test]
    fn df_parses() {
        let df = "Filesystem       1-blocks        Used   Available Capacity Mounted on\n\
                  /dev/vdb1  105089261568 57034448896 42668208128      58% /mnt/lima-colima\n";
        assert_eq!(parse_df(df), Some((42668208128, 105089261568)));
        assert_eq!(parse_df("Filesystem\n"), None);
    }

    #[test]
    fn the_tighter_volume_wins() {
        let v = |a: u64, n: &str| Volume {
            available: a,
            total: 100,
            name: n.into(),
        };
        assert_eq!(
            tighter(v(40, "Colima"), Some(v(90, "Macintosh HD"))).name,
            "Colima"
        );
        assert_eq!(
            tighter(v(40, "Colima"), Some(v(10, "Macintosh HD"))).name,
            "Macintosh HD"
        );
        assert_eq!(tighter(v(40, "Colima"), None).name, "Colima");
    }

    #[test]
    fn the_home_volume_has_a_name() {
        let v = host_volume(&host::home_dir()).expect("home volume");
        assert!(v.total >= v.available);
        assert!(!v.name.is_empty());
    }
}
