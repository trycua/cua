//! The Linux half of the init (see the crate docs).

use std::ffi::CString;
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use cua_microvm_init::children::{Children, deadline, exit_code};
use cua_microvm_init::{
    BootConfig, Exec, ExecFrame, Identity, MAX_AUTH, MAX_REQUEST, PORT, Reply, Request, TOKEN_FILE,
    group_lookup, has_symlink_parent, is_host_peer, kernel_gateway, merge_env, passwd_lookup,
    read_line, resolve_xattr_path, split_user, table_listens,
};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// The workload's pid (0 until booted).
static WORKLOAD: AtomicI32 = AtomicI32::new(0);
/// The workload's environment, also the base of `exec` requests.
static ENV: OnceLock<Mutex<Vec<(String, String)>>> = OnceLock::new();

/// How long a client has to send (each part of) its request.
const REQUEST_TIME: Duration = Duration::from_secs(30);

fn children() -> &'static Children {
    static CHILDREN: OnceLock<Children> = OnceLock::new();
    CHILDREN.get_or_init(Children::default)
}

fn env_store() -> &'static Mutex<Vec<(String, String)>> {
    ENV.get_or_init(|| Mutex::new(Vec::new()))
}

fn log(msg: impl AsRef<str>) {
    // Not `eprintln!`: it panics when the console cannot be written, and a
    // panic of PID 1's main thread is a kernel panic.
    let _ = writeln!(std::io::stderr(), "cua-init: {}", msg.as_ref());
}

fn cstr(s: &str) -> CString {
    CString::new(s).unwrap_or_default()
}

fn mount(
    src: &str,
    target: &str,
    fstype: &str,
    flags: libc::c_ulong,
    data: &str,
) -> std::io::Result<()> {
    let (s, t, f, d) = (cstr(src), cstr(target), cstr(fstype), cstr(data));
    let rc = unsafe {
        libc::mount(
            s.as_ptr(),
            t.as_ptr(),
            if fstype.is_empty() {
                std::ptr::null()
            } else {
                f.as_ptr()
            },
            flags,
            if data.is_empty() {
                std::ptr::null()
            } else {
                d.as_ptr().cast()
            },
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        let e = std::io::Error::last_os_error();
        Err(std::io::Error::new(
            e.kind(),
            format!("mount {target} ({fstype}): {e}"),
        ))
    }
}

fn mkdir(p: &str) {
    let _ = std::fs::create_dir_all(p);
}

/// Mounts the image under an overlay and switches root into it.
fn switch_root() -> std::io::Result<()> {
    for d in ["/dev", "/proc", "/sys", "/base", "/rw", "/newroot"] {
        mkdir(d);
    }
    // The kernel mounts nothing for an initramfs.
    let _ = mount("devtmpfs", "/dev", "devtmpfs", libc::MS_NOSUID, "mode=0755");
    mount(
        "proc",
        "/proc",
        "proc",
        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
        "",
    )?;
    mount(
        "sysfs",
        "/sys",
        "sysfs",
        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
        "",
    )?;
    // The image is an ext4 on virtio-pmem mapped with DAX (every VM reads
    // the host's page cache) and the scratch disk the only block device;
    // or a squashfs on the first block device and the scratch disk second.
    let scratch = if Path::new("/dev/pmem0").exists() {
        mount(
            "/dev/pmem0",
            "/base",
            "ext4",
            libc::MS_RDONLY,
            "dax=always,noload",
        )
        .or_else(|_| mount("/dev/pmem0", "/base", "ext4", libc::MS_RDONLY, "noload"))?;
        "/dev/vda"
    } else {
        if mount("/dev/vda", "/base", "squashfs", libc::MS_RDONLY, "").is_err() {
            mount("/dev/vda", "/base", "ext4", libc::MS_RDONLY, "")?;
        }
        "/dev/vdb"
    };
    mount(scratch, "/rw", "ext4", libc::MS_NOATIME, "")?;
    grow_scratch(scratch, "/rw");
    mkdir("/rw/upper");
    mkdir("/rw/work");
    mount(
        "overlay",
        "/newroot",
        "overlay",
        0,
        "lowerdir=/base,upperdir=/rw/upper,workdir=/rw/work",
    )?;
    for (old, new) in [
        ("/dev", "/newroot/dev"),
        ("/proc", "/newroot/proc"),
        ("/sys", "/newroot/sys"),
    ] {
        mkdir(new);
        mount(old, new, "", libc::MS_MOVE, "")?;
    }
    apply_xattrs("/newroot");
    std::env::set_current_dir("/newroot")?;
    mount(".", "/", "", libc::MS_MOVE, "")?;
    let dot = cstr(".");
    if unsafe { libc::chroot(dot.as_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    std::env::set_current_dir("/")?;
    Ok(())
}

/// Sets the extended attributes [`cua_microvm_init::XATTRS_FILE`] lists
/// (in the merged root at `root`, so the files are copied up into the
/// scratch disk once), then removes the list.
fn apply_xattrs(root: &str) {
    use base64::Engine as _;
    let list = format!("{root}/{}", cua_microvm_init::XATTRS_FILE);
    let Ok(raw) = std::fs::read(&list) else {
        return;
    };
    let entries: Vec<cua_microvm_init::Xattr> = match serde_json::from_slice(&raw) {
        Ok(e) => e,
        Err(e) => return log(format!("{list}: {e}")),
    };
    let root_path = Path::new(root);
    for x in &entries {
        let Some(resolved) = resolve_xattr_path(root, &x.path) else {
            log(format!("xattr {} on {:?}: rejected path", x.name, x.path));
            continue;
        };
        if has_symlink_parent(root_path, &resolved) {
            log(format!(
                "xattr {} on {:?}: rejected symlink parent",
                x.name, x.path
            ));
            continue;
        }
        let (Ok(value), Ok(path), Ok(name)) = (
            B64.decode(&x.value),
            CString::new(resolved.as_os_str().as_encoded_bytes()),
            CString::new(x.name.as_str()),
        ) else {
            continue;
        };
        let rc = unsafe {
            libc::lsetxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        if rc != 0 {
            log(format!(
                "xattr {} on /{}: {}",
                x.name,
                x.path,
                std::io::Error::last_os_error()
            ));
        }
    }
    let _ = std::fs::remove_file(&list);
}

/// Grows the scratch filesystem mounted at `mnt` to fill its device
/// `dev` (online, `EXT4_IOC_RESIZE_FS`): a host that cannot make an ext4
/// of the asked size (macOS) attaches a small formatted one in a larger,
/// sparse file. Nothing to do when it already fills the device. The
/// filesystem grows in the background.
fn grow_scratch(dev: &str, mnt: &str) {
    let size = || -> std::io::Result<(u64, u64, u64)> {
        let mut f = File::open(dev)?;
        let mut bytes: u64 = 0;
        // BLKGETSIZE64 = _IOR(0x12, 114, size_t)
        const BLKGETSIZE64: libc::c_ulong = 0x8008_1272;
        if unsafe { libc::ioctl(f.as_raw_fd(), BLKGETSIZE64 as _, &mut bytes) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut sb = vec![0u8; 2048];
        f.read_exact(&mut sb)?;
        let (blocks, block) = cua_microvm_init::ext4_size(&sb[1024..])
            .ok_or_else(|| std::io::Error::other("no ext4 superblock"))?;
        Ok((blocks, block, bytes))
    };
    let (blocks, block, bytes) = match size() {
        Ok(s) => s,
        Err(e) => return log(format!("scratch size: {e}")),
    };
    let Some(mut to) = cua_microvm_init::ext4_grow_to(blocks, block, bytes) else {
        return;
    };
    let Ok(dir) = File::open(mnt) else { return };
    // In the background (it takes a few hundred ms): the directory stays
    // open across the switch of root, and the filesystem is usable while
    // it grows.
    std::thread::spawn(move || {
        // EXT4_IOC_RESIZE_FS = _IOW('f', 16, __u64)
        const EXT4_IOC_RESIZE_FS: libc::c_ulong = 0x4008_6610;
        if unsafe { libc::ioctl(dir.as_raw_fd(), EXT4_IOC_RESIZE_FS as _, &mut to) } != 0 {
            log(format!(
                "growing the scratch disk to {} GiB: {}",
                bytes >> 30,
                std::io::Error::last_os_error()
            ));
        }
    });
}

/// The mounts a Linux userland expects, and `/dev`'s symlinks.
fn mount_basics() {
    mkdir("/dev/pts");
    mkdir("/dev/shm");
    mkdir("/run");
    let _ = mount(
        "devpts",
        "/dev/pts",
        "devpts",
        libc::MS_NOSUID | libc::MS_NOEXEC,
        "newinstance,ptmxmode=0666,mode=0620,gid=5",
    );
    let _ = mount(
        "shm",
        "/dev/shm",
        "tmpfs",
        libc::MS_NOSUID | libc::MS_NODEV,
        "mode=1777",
    );
    let _ = mount(
        "run",
        "/run",
        "tmpfs",
        libc::MS_NOSUID | libc::MS_NODEV,
        "mode=0755",
    );
    mkdir("/dev/mqueue");
    let _ = mount(
        "mqueue",
        "/dev/mqueue",
        "mqueue",
        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
        "",
    );
    let _ = mount(
        "cgroup2",
        "/sys/fs/cgroup",
        "cgroup2",
        libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
        "",
    );
    let _ = std::fs::remove_file("/dev/ptmx");
    let _ = std::os::unix::fs::symlink("pts/ptmx", "/dev/ptmx");
    for (link, target) in [
        ("/dev/fd", "/proc/self/fd"),
        ("/dev/stdin", "/proc/self/fd/0"),
        ("/dev/stdout", "/proc/self/fd/1"),
        ("/dev/stderr", "/proc/self/fd/2"),
    ] {
        let _ = std::os::unix::fs::symlink(target, link);
    }
    if !Path::new("/tmp").exists() {
        mkdir("/tmp");
    }
    let _ = std::fs::set_permissions("/tmp", std::os::unix::fs::PermissionsExt::from_mode(0o1777));
}

/// `lo` up (the kernel's `ip=` parameter brings up `eth0`).
fn loopback_up() {
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return;
        }
        let mut req: libc::ifreq = std::mem::zeroed();
        for (i, b) in b"lo\0".iter().enumerate() {
            req.ifr_name[i] = *b as libc::c_char;
        }
        if libc::ioctl(fd, libc::SIOCGIFFLAGS as _, &mut req) == 0 {
            req.ifr_ifru.ifru_flags |= (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
            libc::ioctl(fd, libc::SIOCSIFFLAGS as _, &req);
        }
        libc::close(fd);
    }
}

fn write_etc(hostname: &str) {
    let hosts = format!(
        "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n127.0.1.1\t{hostname}\n"
    );
    replace_file("/etc/hosts", hosts.as_bytes(), 0o644);
    replace_file("/etc/hostname", format!("{hostname}\n").as_bytes(), 0o644);
}

/// Writes `path` (replacing a symlink, which images often have for
/// `/etc/resolv.conf`).
fn replace_file(path: &str, data: &[u8], mode: u32) {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        let _ = std::fs::remove_file(path);
    }
    if let Some(dir) = Path::new(path).parent() {
        mkdir(&dir.to_string_lossy());
    }
    if std::fs::write(path, data).is_ok() {
        let _ = std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode));
    }
}

fn set_hostname(name: &str) {
    let name = name.trim();
    if name.is_empty() {
        return;
    }
    unsafe {
        libc::sethostname(name.as_ptr().cast(), name.len());
    }
    write_etc(name);
}

fn apply_identity(id: &Identity) -> Result<(), String> {
    // One at a time: two would write the same files.
    static APPLYING: Mutex<()> = Mutex::new(());
    let _one = APPLYING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(n) = &id.unix_nanos {
        let tv = libc::timeval {
            tv_sec: (*n / 1_000_000_000) as _,
            tv_usec: ((*n % 1_000_000_000) / 1000) as _,
        };
        unsafe {
            libc::settimeofday(&tv, std::ptr::null());
        }
    }
    if let Some(hex) = &id.entropy {
        let bytes: Vec<u8> = (0..hex.len() / 2)
            .filter_map(|i| u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok())
            .collect();
        // The machine id is world-readable: a host that sends none (an
        // older one) has it taken from its own 16 bytes, and only the rest
        // is credited to the pool as secret.
        let (pool, id_bytes) = if id.machine_id.is_some() {
            (&bytes[..], &[][..])
        } else if bytes.len() >= 32 {
            bytes.split_at(bytes.len() - 16)
        } else {
            (&bytes[..], &bytes[..bytes.len().min(16)])
        };
        add_entropy(pool);
        if id_bytes.len() == 16 {
            let derived: String = id_bytes.iter().map(|b| format!("{b:02x}")).collect();
            set_machine_id(&derived);
        }
    }
    // A copy of a VM must not keep its machine id.
    if let Some(m) = &id.machine_id {
        set_machine_id(m);
    }
    if let Some(h) = &id.hostname {
        set_hostname(h);
    }
    if let Some(token) = &id.token {
        write_token(token, id.token_group.as_deref().unwrap_or("cua"))?;
    }
    if !id.env.is_empty() {
        let mut env = env_store().lock().unwrap_or_else(|e| e.into_inner());
        merge_env(&mut env, &id.env);
    }
    Ok(())
}

/// Writes the machine id (`/etc/machine-id`, created when the image has
/// none, and D-Bus's own copy when the image keeps one). Programs already
/// running keep the id they read at start.
fn set_machine_id(id: &str) {
    let id = id.trim();
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let line = format!("{}\n", id.to_ascii_lowercase());
    replace_file("/etc/machine-id", line.as_bytes(), 0o444);
    let dbus = "/var/lib/dbus/machine-id";
    if std::fs::symlink_metadata(dbus).is_ok_and(|m| m.file_type().is_file()) {
        replace_file(dbus, line.as_bytes(), 0o444);
    }
}

/// Mixes `bytes` into the kernel's pool and credits them
/// (`RNDADDENTROPY`; they come from the host's CSPRNG), then reseeds the
/// CRNG at once (`RNDRESEEDCRNG`): crediting alone leaves a restored
/// guest's CRNG on its snapshot's state until the next scheduled reseed
/// (up to a minute), unless the kernel saw a VMGenID change.
fn add_entropy(bytes: &[u8]) {
    #[repr(C)]
    struct RandPoolInfo {
        entropy_count: libc::c_int,
        buf_size: libc::c_int,
        buf: [u8; 64],
    }
    let n = bytes.len().min(64);
    let mut info = RandPoolInfo {
        entropy_count: (n * 8) as libc::c_int,
        buf_size: n as libc::c_int,
        buf: [0; 64],
    };
    info.buf[..n].copy_from_slice(&bytes[..n]);
    // _IOW('R', 0x03, int[2])
    const RNDADDENTROPY: libc::c_ulong = 0x4008_5203;
    // _IO('R', 0x07)
    const RNDRESEEDCRNG: libc::c_ulong = 0x5207;
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open("/dev/random") {
        unsafe {
            if libc::ioctl(f.as_raw_fd(), RNDADDENTROPY as _, &info) != 0 {
                log(format!(
                    "RNDADDENTROPY: {}",
                    std::io::Error::last_os_error()
                ));
            }
            if libc::ioctl(f.as_raw_fd(), RNDRESEEDCRNG as _) != 0 {
                log(format!(
                    "RNDRESEEDCRNG: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
    }
}

/// The token file, as `ensure-env-token.sh` writes it: `/run/cua` 0750 and
/// the file 0640, both root:`group`.
fn write_token(token: &str, group: &str) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let gid = std::fs::read_to_string("/etc/group")
        .ok()
        .and_then(|g| group_lookup(&g, group))
        .unwrap_or(0);
    let dir = Path::new(TOKEN_FILE)
        .parent()
        .unwrap_or(Path::new("/run/cua"));
    // cua-spacesd watches this directory and wakes on any event in it: the
    // only one a rotation makes is the final rename (the file is written
    // next door, and the directory is fixed only when it is not right
    // already), so the new token is read the moment it is in place.
    let meta = std::fs::metadata(dir).ok();
    if meta.is_none() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    if meta.as_ref().is_none_or(|m| m.uid() != 0 || m.gid() != gid) {
        chown(dir, 0, gid);
    }
    if meta
        .as_ref()
        .is_none_or(|m| m.permissions().mode() & 0o7777 != 0o750)
    {
        let _ = std::fs::set_permissions(dir, PermissionsExt::from_mode(0o750));
    }
    // A private directory on the same filesystem (/run), so the rename is
    // atomic.
    let stage = dir.parent().unwrap_or(Path::new("/run")).join(".cua-init");
    std::fs::create_dir_all(&stage).map_err(|e| format!("{}: {e}", stage.display()))?;
    let _ = std::fs::set_permissions(&stage, PermissionsExt::from_mode(0o700));
    let tmp = stage.join("env-token");
    let body = if token.trim().is_empty() {
        String::new()
    } else {
        format!("{}\n", token.trim())
    };
    std::fs::write(&tmp, body).map_err(|e| format!("token: {e}"))?;
    chown(&tmp, 0, gid);
    let _ = std::fs::set_permissions(&tmp, PermissionsExt::from_mode(0o640));
    std::fs::rename(&tmp, TOKEN_FILE).map_err(|e| format!("token: {e}"))?;
    Ok(())
}

fn chown(p: &Path, uid: u32, gid: u32) {
    if let Ok(c) = CString::new(p.as_os_str().as_encoded_bytes()) {
        unsafe {
            libc::chown(c.as_ptr(), uid, gid);
        }
    }
}

/// Applies `user[:group]` (names from the image's `/etc/passwd`) to `cmd`.
fn apply_user(cmd: &mut Command, spec: Option<&str>) -> Result<Option<String>, String> {
    let Some(spec) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let (user, group) = split_user(spec);
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let (uid, mut gid, home) =
        passwd_lookup(&passwd, user).ok_or_else(|| format!("unknown user {user:?}"))?;
    if let Some(g) = group {
        let groups = std::fs::read_to_string("/etc/group").unwrap_or_default();
        gid = group_lookup(&groups, g).ok_or_else(|| format!("unknown group {g:?}"))?;
    }
    cmd.gid(gid).uid(uid);
    Ok(Some(home))
}

fn boot(cfg: &BootConfig) -> Result<(), String> {
    // One at a time: two must not both find no workload and start one.
    static BOOTING: Mutex<()> = Mutex::new(());
    let _one = BOOTING.lock().unwrap_or_else(|e| e.into_inner());
    if WORKLOAD.load(Ordering::SeqCst) != 0 {
        return Err("the workload is already running".into());
    }
    if let Some(id) = &cfg.identity {
        apply_identity(id)?;
    }
    let (prog, args) = cfg
        .argv
        .split_first()
        .ok_or_else(|| "the image has no command (ENTRYPOINT/CMD)".to_string())?;
    {
        let mut env = env_store().lock().unwrap_or_else(|e| e.into_inner());
        *env = cfg.exec_env();
    }
    // Await-token-file mode: an empty token file from the start, so
    // cua-spacesd follows this file (not the token-sync copy) and sees the
    // token the moment the host sends it.
    let awaits = cfg
        .env
        .iter()
        .any(|(k, v)| k == "CUA_ENV_AWAIT_TOKEN_FILE" && v == "1");
    if awaits && !Path::new(TOKEN_FILE).exists() {
        write_token("", "cua")?;
    }
    let mut cmd = Command::new(prog);
    cmd.args(args).env_clear().envs(cfg.env.iter().cloned());
    if !cfg.env.iter().any(|(k, _)| k == "PATH") {
        cmd.env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        );
    }
    let home = apply_user(&mut cmd, cfg.user.as_deref())?;
    if !cfg.env.iter().any(|(k, _)| k == "HOME") {
        cmd.env("HOME", home.as_deref().unwrap_or("/root"));
    }
    if let Some(h) = std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|h| h.trim().to_string())
    {
        cmd.env("HOSTNAME", h);
    }
    cmd.current_dir(
        cfg.workdir
            .as_deref()
            .filter(|w| !w.is_empty())
            .unwrap_or("/"),
    );
    // The reaper owns the exit status, and must know the workload when it
    // reaps it, however soon it exits.
    let child = children()
        .spawn(cmd.stdin(Stdio::null()), |pid| {
            WORKLOAD.store(pid, Ordering::SeqCst);
        })
        .map_err(|e| format!("start {prog}: {e}"))?;
    // Not its arguments: they can hold secrets, and the console is a log.
    log(format!("started {prog} (pid {})", child.pid));
    Ok(())
}

fn send(w: &Mutex<File>, line: &impl serde::Serialize) {
    let mut s = serde_json::to_vec(line).unwrap_or_default();
    s.push(b'\n');
    let mut f = w.lock().unwrap_or_else(|e| e.into_inner());
    let _ = f.write_all(&s);
}

/// Runs [`Request::Exec`]. The connection closes with the last frame, even
/// when something the command left running still holds its output.
fn exec(req: &Exec, w: &Mutex<File>) {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(&req.script).env_clear();
    {
        let env = env_store().lock().unwrap_or_else(|e| e.into_inner());
        cmd.envs(env.iter().cloned());
    }
    cmd.envs(req.env.iter().cloned());
    match apply_user(&mut cmd, req.user.as_deref()) {
        Ok(Some(home)) => {
            cmd.env("HOME", home);
        }
        Ok(None) => {}
        Err(e) => return send(w, &ExecFrame::Error(e)),
    }
    let stdin = match &req.stdin {
        Some(b) => match B64.decode(b) {
            Ok(v) => Some(v),
            Err(e) => return send(w, &ExecFrame::Error(format!("stdin: {e}"))),
        },
        None => None,
    };
    cmd.current_dir("/");
    let to = match w.lock().unwrap_or_else(|e| e.into_inner()).try_clone() {
        Ok(f) => f,
        Err(e) => return send(w, &ExecFrame::Error(e.to_string())),
    };
    let timeout = req.timeout_ms.map(Duration::from_millis);
    cua_microvm_init::exec::run(children(), &mut cmd, stdin, timeout, to);
}

fn listening(port: u16) -> bool {
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .any(|t| table_listens(&t, port))
}

/// Stops everything and powers off (Firecracker exits on a guest reboot).
fn power_off(grace: Duration) -> ! {
    let pid = WORKLOAD.load(Ordering::SeqCst);
    if pid > 0 {
        children().signal(pid, libc::SIGTERM);
        let _ = children().wait(pid, deadline(grace));
    }
    unsafe {
        libc::kill(-1, libc::SIGTERM);
    }
    std::thread::sleep(Duration::from_millis(200));
    unsafe {
        libc::kill(-1, libc::SIGKILL);
        libc::sync();
        // Firecracker and Virtualization.framework end the VM on a reboot; QEMU under
        // WHPX hangs on one ("Unexpected VP exit code 4") and ends on an ACPI power-off.
        libc::reboot(if link().tcp_port.is_some() {
            libc::RB_POWER_OFF
        } else {
            libc::RB_AUTOBOOT
        });
    }
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

/// What the kernel command line says about the host link (`cua.agent=tcp:PORT`,
/// `cua.key=HEX`, `cua.dns=ADDR`, `ip=`): a VM without vsock (QEMU on Windows)
/// reaches the init over a TCP port its user-mode network forwards to the
/// host's loopback, and each connection starts with the key.
struct Link {
    tcp_port: Option<u16>,
    /// Where the connections the host forwards come from.
    gateway: Option<Ipv4Addr>,
    key: Option<String>,
    dns: Option<String>,
}

fn link() -> &'static Link {
    static LINK: std::sync::OnceLock<Link> = std::sync::OnceLock::new();
    LINK.get_or_init(|| {
        let cmdline = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
        let get = |k: &str| {
            cmdline
                .split_whitespace()
                .find_map(|w| w.strip_prefix(k).map(str::to_string))
        };
        Link {
            tcp_port: get("cua.agent=tcp:").and_then(|p| p.parse().ok()),
            gateway: kernel_gateway(&cmdline),
            key: get("cua.key="),
            dns: get("cua.dns="),
        }
    })
}

/// Bounds how long a read of `f` waits (`None`: no bound).
fn read_timeout(f: &File, limit: Option<Duration>) {
    let time = libc::timeval {
        tv_sec: limit.map_or(0, |l| l.as_secs()) as _,
        tv_usec: 0,
    };
    // SAFETY: `time` is a timeval of the size given.
    unsafe {
        libc::setsockopt(
            f.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&time as *const libc::timeval).cast(),
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
}

fn handle(conn: OwnedFd) {
    let file = File::from(conn);
    // A client that sends nothing must not hold a thread forever.
    read_timeout(&file, Some(REQUEST_TIME));
    let Ok(reader) = file.try_clone() else { return };
    let w = Arc::new(Mutex::new(file));
    let mut reader = BufReader::new(reader);
    if let Some(key) = &link().key {
        // A TCP link is on the host's loopback: only a client that knows the
        // key (given on the kernel command line) may speak to the init.
        match read_line(&mut reader, MAX_AUTH) {
            Ok(Some(line)) if line.trim() == format!("AUTH {key}") => {}
            _ => return,
        }
    }
    let line = match read_line(&mut reader, MAX_REQUEST) {
        Ok(Some(line)) => line,
        Ok(None) => return,
        Err(e) => return send(&w, &Reply::err(format!("bad request: {e}"))),
    };
    read_timeout(reader.get_ref(), None);
    let req: Request = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => return send(&w, &Reply::err(format!("bad request: {e}"))),
    };
    match req {
        Request::Ping => send(
            &w,
            &Reply {
                version: Some(cua_microvm_init::VERSION.into()),
                booted: Some(WORKLOAD.load(Ordering::SeqCst) != 0),
                ..Reply::ok()
            },
        ),
        Request::Boot(cfg) => send(
            &w,
            &match boot(&cfg) {
                Ok(()) => Reply::ok(),
                Err(e) => Reply::err(e),
            },
        ),
        Request::Identity(id) => send(
            &w,
            &match apply_identity(&id) {
                Ok(()) => Reply::ok(),
                Err(e) => Reply::err(e),
            },
        ),
        Request::Listening { port } => send(
            &w,
            &Reply {
                listening: Some(listening(port)),
                ..Reply::ok()
            },
        ),
        Request::Exec(e) => exec(&e, &w),
        Request::Sync => {
            unsafe { libc::sync() };
            send(&w, &Reply::ok());
        }
        Request::Shutdown { grace_secs } => {
            send(&w, &Reply::ok());
            power_off(Duration::from_secs(grace_secs));
        }
        Request::Forward { port } => forward(port, reader, &w),
    }
}

/// [`Request::Forward`]: connects to the guest's `127.0.0.1:port`, answers,
/// then copies bytes both ways until either side closes. Bytes the client
/// sent after its request line (already in `reader`'s buffer) go first.
fn forward(port: u16, mut reader: BufReader<File>, w: &Arc<Mutex<File>>) {
    use std::net::{Shutdown, TcpStream};
    let tcp = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(t) => t,
        Err(e) => return send(w, &Reply::err(format!("127.0.0.1:{port}: {e}"))),
    };
    let _ = tcp.set_nodelay(true);
    send(w, &Reply::ok());
    let (Ok(mut to_guest), Ok(mut from_guest)) = (tcp.try_clone(), tcp.try_clone()) else {
        return;
    };
    let pending = reader.buffer().to_vec();
    let up = std::thread::spawn(move || {
        if to_guest.write_all(&pending).is_ok() {
            let _ = std::io::copy(reader.get_mut(), &mut to_guest);
        }
        let _ = to_guest.shutdown(Shutdown::Write);
    });
    let out = {
        let f = w.lock().unwrap_or_else(|e| e.into_inner());
        f.try_clone()
    };
    if let Ok(mut out) = out {
        let _ = std::io::copy(&mut from_guest, &mut out);
        // Half-close toward the host: vsock stream sockets support it.
        unsafe {
            libc::shutdown(out.as_raw_fd(), libc::SHUT_WR);
        }
    }
    let _ = up.join();
    let _ = tcp.shutdown(Shutdown::Both);
}

fn vsock_listener() -> std::io::Result<OwnedFd> {
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_vm = std::mem::zeroed();
        addr.svm_family = libc::AF_VSOCK as libc::sa_family_t;
        addr.svm_port = PORT;
        addr.svm_cid = libc::VMADDR_CID_ANY;
        if libc::bind(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_vm).cast(),
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        ) != 0
            || libc::listen(fd.as_raw_fd(), 64) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(fd)
    }
}

/// The agent over TCP (`cua.agent=tcp:PORT`), for a guest with no vsock. Only
/// with a key: without one, any process that reaches the port would be root.
fn tcp_listener(port: u16) -> std::io::Result<OwnedFd> {
    if link().key.as_ref().is_none_or(|k| k.is_empty()) {
        return Err(std::io::Error::other(
            "cua.agent=tcp needs cua.key; not listening",
        ));
    }
    if link().gateway.is_none() {
        return Err(std::io::Error::other(
            "cua.agent=tcp needs a gateway in ip=; not listening",
        ));
    }
    let l = std::net::TcpListener::bind(("0.0.0.0", port))?;
    Ok(OwnedFd::from(l))
}

/// Accepts one connection from the host. On vsock that is its peer address;
/// a guest process (which vsock's loopback lets connect too) would otherwise
/// have the init run anything as root. On TCP it is the gateway's address: the
/// key alone does not tell the host from a guest process, because every process
/// can read the kernel command line.
fn accept(listener: &OwnedFd) -> std::io::Result<Option<OwnedFd>> {
    // SAFETY: `peer` is large enough for either address family, `len` says so.
    unsafe {
        let mut peer: libc::sockaddr_storage = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        let fd = libc::accept4(
            listener.as_raw_fd(),
            (&mut peer as *mut libc::sockaddr_storage).cast(),
            &mut len,
            libc::SOCK_CLOEXEC,
        );
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let conn = OwnedFd::from_raw_fd(fd);
        if libc::c_int::from(peer.ss_family) == libc::AF_VSOCK {
            let cid =
                (*(&peer as *const libc::sockaddr_storage).cast::<libc::sockaddr_vm>()).svm_cid;
            if cid != libc::VMADDR_CID_HOST {
                log(format!("refused a connection from vsock cid {cid}"));
                return Ok(None);
            }
        } else {
            let from = (libc::c_int::from(peer.ss_family) == libc::AF_INET).then(|| {
                let v4 = &*(&peer as *const libc::sockaddr_storage).cast::<libc::sockaddr_in>();
                Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr))
            });
            if !is_host_peer(link().gateway, from) {
                log(format!("refused a connection from {from:?}"));
                return Ok(None);
            }
        }
        Ok(Some(conn))
    }
}

fn serve(listener: OwnedFd) {
    loop {
        match accept(&listener) {
            Ok(Some(conn)) => {
                // Not `thread::spawn`: it panics when there is no thread to
                // be had, and no connection would be accepted again.
                let thread = std::thread::Builder::new().spawn(move || handle(conn));
                if let Err(e) = thread {
                    log(format!("no thread for a connection: {e}"));
                }
            }
            Ok(None) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => {
                log(format!("accept: {e}"));
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Shuts down on SIGINT (Ctrl-Alt-Del, which Firecracker's SendCtrlAltDel
/// sends PID 1 instead of rebooting at once) and SIGTERM. They are blocked
/// here, before any other thread starts, and taken by a thread of their own:
/// none is lost, and the reaper keeps reaping while the workload stops.
fn install_signals() {
    // SAFETY: plain libc calls on a set initialised here.
    let stop = unsafe {
        libc::reboot(libc::LINUX_REBOOT_CMD_CAD_OFF);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        let mut stop: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut stop);
        libc::sigaddset(&mut stop, libc::SIGINT);
        libc::sigaddset(&mut stop, libc::SIGTERM);
        libc::pthread_sigmask(libc::SIG_BLOCK, &stop, std::ptr::null_mut());
        stop
    };
    let thread = std::thread::Builder::new().spawn(move || {
        let mut signal = 0;
        // SAFETY: both point to live values.
        while unsafe { libc::sigwait(&stop, &mut signal) } != 0 {}
        log("shutdown requested");
        power_off(Duration::from_secs(10));
    });
    if let Err(e) = thread {
        log(format!("no thread for signals: {e}"));
    }
}

/// Reaps every child (PID 1 inherits orphans), hands statuses to waiters,
/// and powers off when the workload exits.
fn reap_forever() -> ! {
    loop {
        match children().reap() {
            Ok((pid, status)) if pid == WORKLOAD.load(Ordering::SeqCst) => {
                log(format!("workload exited ({})", exit_code(status)));
                WORKLOAD.store(-1, Ordering::SeqCst);
                power_off(Duration::from_secs(5));
            }
            Ok(_) => {}
            // No children yet (before the workload), or a signal.
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

pub fn main() {
    if std::process::id() != 1 {
        eprintln!("cua-microvm-init must run as PID 1 of a microVM");
        std::process::exit(2);
    }
    install_signals();
    if let Err(e) = switch_root() {
        log(format!("cannot mount the image: {e}"));
        std::thread::sleep(Duration::from_secs(1));
        unsafe { libc::reboot(libc::RB_AUTOBOOT) };
    }
    mount_basics();
    loopback_up();
    unsafe {
        let lim = libc::rlimit {
            rlim_cur: 1 << 20,
            rlim_max: 1 << 20,
        };
        libc::setrlimit(libc::RLIMIT_NOFILE, &lim);
    }
    replace_file(
        "/etc/resolv.conf",
        format!(
            "nameserver {}\n",
            link().dns.as_deref().unwrap_or(cua_microvm_init::DNS_IP)
        )
        .as_bytes(),
        0o644,
    );
    set_hostname("localhost");
    let listener = match link().tcp_port {
        Some(p) => tcp_listener(p),
        None => vsock_listener(),
    };
    match listener {
        Ok(l) => {
            std::thread::spawn(move || serve(l));
        }
        Err(e) => log(format!("host link: {e}")),
    }
    log("ready");
    reap_forever();
}
