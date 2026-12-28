//! The install on a Windows PC: QEMU with KVM inside WSL2.
//!
//! Hardware acceleration only, and never software emulation. WSL2 with
//! `/dev/kvm` (nested virtualization, on by default on Windows 11) gives KVM:
//! 15 to 40 minutes. QEMU for Windows under WHPX hangs in OVMF's flash on
//! current QEMU builds, and software emulation takes hours, so the build does
//! not use either. What dogfooding showed has to be done:
//!
//! * stage everything QEMU opens on the WSL ext4 disk, not `/mnt/c` (9p stalls
//!   the firmware and the installer) and copy the finished disk back;
//! * boot the install media first (a blank disk first leaves OVMF in the EFI
//!   shell) and press Enter every half second from power-on for a minute;
//! * give the guest's cua-spacesd a program firewall rule (done in the guest's
//!   setup script) so Windows does not prompt.
//!
//! QEMU's control channel (QMP) can run commands and read files as the user, so
//! it is never a socket. This process is on the Windows side and QEMU is in the
//! WSL VM, which AF_UNIX does not cross, and a TCP port there answers the guest
//! (at `10.0.2.2`) and, with mirrored or bridged WSL networking, the LAN. QMP
//! is therefore QEMU's own stdin and stdout, carried by the `wsl.exe` that
//! started it: only this process holds the other ends ([`qemu_command`]).
//!
//! [`probe`] answers what is missing and [`setup_steps`] says how to fix each
//! piece: the ones cua can do alone (QEMU, OVMF and swtpm inside an existing
//! distribution) it does; the ones that need an administrator or a reboot
//! (turning WSL on) it explains.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};

use super::build::{InstallPlan, Installer};
use super::table::WindowsArch;
use crate::dockerfile::shell_quote;
use crate::error::{ImageError, Result};

/// A program running in WSL with its stdin and stdout piped to this process.
/// Dropping it closes both and ends the `wsl.exe` that carries them.
pub struct WslProcess {
    pub stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub stdout: Box<dyn AsyncRead + Send + Unpin>,
    /// The `wsl.exe` (killed on drop).
    pub child: Option<tokio::process::Child>,
}

impl WslProcess {
    /// Starts `cmd` with its stdin and stdout piped.
    fn spawn(cmd: &mut tokio::process::Command) -> Result<Self> {
        use std::process::Stdio;
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(ImageError::Build {
                step: "wsl".into(),
                detail: "the process has no stdin or stdout".into(),
            });
        };
        Ok(Self {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            child: Some(child),
        })
    }
}

/// Runs a shell script inside the default WSL distribution.
#[async_trait]
pub trait Wsl: Send + Sync {
    /// Whether `wsl.exe` exists at all.
    fn available(&self) -> bool;
    /// `(exit code, stdout)` of `sh -c script`.
    async fn sh(&self, script: &str, timeout: Duration) -> Result<(i32, String)>;
    /// Starts `sh -c script` with its stdin and stdout piped to this process.
    fn spawn(&self, script: &str) -> Result<WslProcess>;
}

/// The real `wsl.exe`.
pub struct WslExe;

#[async_trait]
impl Wsl for WslExe {
    fn available(&self) -> bool {
        cua_vmm::host::which("wsl").is_some()
    }

    async fn sh(&self, script: &str, timeout: Duration) -> Result<(i32, String)> {
        let run = cua_vmm::host::no_window_async(&mut tokio::process::Command::new("wsl.exe"))
            .args(["-e", "sh", "-c", script])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(timeout, run)
            .await
            .map_err(|_| ImageError::Build {
                step: "wsl".into(),
                detail: format!("timed out after {timeout:?}: {script}"),
            })??;
        Ok((
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
        ))
    }

    fn spawn(&self, script: &str) -> Result<WslProcess> {
        WslProcess::spawn(
            cua_vmm::host::no_window_async(&mut tokio::process::Command::new("wsl.exe"))
                .args(["-e", "sh", "-c", script]),
        )
    }
}

/// What this Windows PC has for a hardware-accelerated Windows build.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WslStatus {
    /// `wsl.exe` is there and a distribution answers.
    pub wsl: bool,
    /// `/dev/kvm` opens for reading and writing inside it.
    pub kvm: bool,
    pub qemu: bool,
    pub qemu_img: bool,
    pub ovmf: bool,
}

impl WslStatus {
    pub fn ready(&self) -> bool {
        self.wsl && self.kvm && self.qemu && self.qemu_img && self.ovmf
    }
}

/// Probes the PC.
pub async fn probe(wsl: &dyn Wsl) -> WslStatus {
    if !wsl.available() {
        return WslStatus::default();
    }
    let script = "echo wsl; test -r /dev/kvm -a -w /dev/kvm && echo kvm; \
        command -v qemu-system-x86_64 >/dev/null && echo qemu; \
        command -v qemu-img >/dev/null && echo qemu-img; \
        test -r /usr/share/OVMF/OVMF_CODE_4M.fd -o -r /usr/share/OVMF/OVMF_CODE.fd && echo ovmf";
    match wsl.sh(script, Duration::from_secs(60)).await {
        Ok((_, out)) => {
            let has = |w: &str| out.lines().any(|l| l.trim() == w);
            WslStatus {
                wsl: has("wsl"),
                kvm: has("kvm"),
                qemu: has("qemu"),
                qemu_img: has("qemu-img"),
                ovmf: has("ovmf"),
            }
        }
        Err(_) => WslStatus::default(),
    }
}

/// One thing to fix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Setup {
    /// cua runs this inside WSL itself.
    Auto {
        what: &'static str,
        script: &'static str,
    },
    /// The person has to do it (administrator rights, a reboot, the firmware).
    Guide {
        what: &'static str,
        how: &'static str,
    },
}

/// The apt line cua runs in WSL for QEMU, OVMF, swtpm and the disk tools.
pub const INSTALL_QEMU_IN_WSL: &str = "apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends qemu-system-x86 qemu-utils ovmf swtpm";

/// What to do about each missing piece, in order.
pub fn setup_steps(s: &WslStatus) -> Vec<Setup> {
    if !s.wsl {
        return vec![Setup::Guide {
            what: "turn on WSL2 with an Ubuntu distribution",
            how: "run `wsl --install -d Ubuntu` in an administrator terminal, restart when it asks, open Ubuntu once to finish its setup, then try again",
        }];
    }
    let mut v = Vec::new();
    if !s.kvm {
        v.push(Setup::Guide {
            what: "give WSL2 hardware virtualization (/dev/kvm)",
            how: "turn on virtualization in the PC's firmware settings, make sure `nestedVirtualization=true` is not disabled in %UserProfile%\\.wslconfig, run `wsl --update` and `wsl --shutdown`, then try again. cua never falls back to software emulation: it takes hours",
        });
    }
    if !(s.qemu && s.qemu_img && s.ovmf) {
        v.push(Setup::Auto {
            what: "install QEMU, OVMF and swtpm inside WSL",
            script: INSTALL_QEMU_IN_WSL,
        });
    }
    v
}

/// `C:\Users\me\x` as `/mnt/c/Users/me/x`.
pub fn to_wsl_path(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    let s = s.strip_prefix("//?/").unwrap_or(&s).to_string();
    match s.as_bytes() {
        [d, b':', b'/', ..] if d.is_ascii_alphabetic() => {
            format!("/mnt/{}{}", (*d as char).to_ascii_lowercase(), &s[2..])
        }
        _ => s,
    }
}

const STAGE_ROOT: &str = "\"${HOME:?}/cua-build\"";
const STAGE_FILES: &[&str] = &[
    "windows.iso",
    "unattend.iso",
    "virtio-win.iso",
    "disk.qcow2",
    "efivars.fd",
];
const OVMF_VARS: &str = "/usr/share/OVMF/OVMF_VARS_4M.fd";

/// Validates `name` as a single safe ASCII directory component under
/// `"${HOME:?}/cua-build"`.
fn validate_stage_name(name: &str) -> Result<&str> {
    let bytes = name.as_bytes();
    if bytes.is_empty()
        || matches!(bytes[0], b'.' | b'-')
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ImageError::Build {
            step: "windows".into(),
            detail: format!(
                "invalid Windows build stage name {name:?}: must be non-empty ASCII [A-Za-z0-9._-] not starting with '.' or '-'"
            ),
        });
    }
    Ok(name)
}

/// A validated staging directory on the WSL ext4 disk, rendered as a single
/// double-quoted POSIX shell word under `"${HOME:?}/cua-build"`.
struct StageDir {
    name: String,
}

impl StageDir {
    fn new(name: &str) -> Result<Self> {
        Ok(Self {
            name: validate_stage_name(name)?.to_string(),
        })
    }

    fn dir(&self) -> String {
        format!("\"${{HOME:?}}/cua-build/{}\"", self.name)
    }

    fn file(&self, file: &str) -> String {
        format!("\"${{HOME:?}}/cua-build/{}/{file}\"", self.name)
    }

    /// POSIX shell checks (under `set -e`) that refuse symlinks at the staging
    /// root, the staging directory, or any known file inside it.
    fn reject_symlinks(&self) -> String {
        let dir = self.dir();
        let files = STAGE_FILES.join(" ");
        let entry = self.file("$f");
        format!(
            "[ ! -L {STAGE_ROOT} ]; [ ! -L {dir} ]; for f in {files}; do [ ! -L {entry} ]; done"
        )
    }
}

/// Puts everything QEMU opens in `stage`, which only this user can enter.
fn stage_script(plan: &InstallPlan, stage: &StageDir) -> String {
    let from = |p: &Path| shell_quote(&to_wsl_path(p));
    let dir = stage.dir();
    let check_symlinks = stage.reject_symlinks();
    format!(
        "set -e; umask 077; \
         [ ! -L {STAGE_ROOT} ]; mkdir -p -- {STAGE_ROOT} && [ ! -L {STAGE_ROOT} ] && chmod -- 700 {STAGE_ROOT}; \
         [ ! -L {dir} ]; mkdir -p -- {dir} && [ ! -L {dir} ] && chmod -- 700 {dir}; \
         {check_symlinks}; \
         cp -f -- {} {win}; cp -f -- {} {data}; cp -f -- {} {virtio}; \
         rm -f -- {disk}; qemu-img create -q -f qcow2 {disk} {}G; \
         cp -f -- {OVMF_VARS} {efivars}",
        from(&plan.windows_iso),
        from(&plan.data_iso),
        from(&plan.virtio_iso),
        plan.disk_gb,
        win = stage.file("windows.iso"),
        data = stage.file("unattend.iso"),
        virtio = stage.file("virtio-win.iso"),
        disk = stage.file("disk.qcow2"),
        efivars = stage.file("efivars.fd"),
    )
}

/// The shell script that runs QEMU for the install inside WSL, on the files in
/// the plan's staging directory under `"${HOME:?}/cua-build"`.
///
/// * QMP is QEMU's stdin and stdout, and nothing listens on a socket. When
///   this process closes stdin or dies, `cat` ends and the script tells QEMU to
///   quit, so no install runs on with nobody waiting for it. (Negotiating again
///   first is an error QEMU ignores when the client already did.)
/// * QEMU starts in the staging directory and opens its files by fixed relative
///   names, so no path is ever part of a QEMU option list, where a comma would
///   start another option.
/// * No port is forwarded to the guest: its cua-spacesd takes the first caller
///   as its owner until the image is sealed, and the build waits for the guest
///   to power itself off, not for that port. User networking stays on because
///   the guest downloads cua-spacesd through it.
pub fn qemu_command(plan: &InstallPlan) -> Result<String> {
    let stage = StageDir::new(&plan.name)?;
    Ok(qemu_command_in(plan, &stage))
}

fn qemu_command_in(plan: &InstallPlan, stage: &StageDir) -> String {
    let m = plan.memory_mb;
    let c = plan.cpus;
    let args = [
        "qemu-system-x86_64 -enable-kvm -cpu host".to_string(),
        "-machine q35,smm=off".into(),
        format!("-m {m} -smp {c}"),
        "-drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd".into(),
        "-drive if=pflash,format=raw,file=efivars.fd".into(),
        // AHCI, as the Space's own QEMU boots it, so the sealed disk boots there.
        "-drive file=disk.qcow2,id=disk0,format=qcow2,if=none".into(),
        "-device ahci,id=ahci".into(),
        "-device ide-hd,drive=disk0,bus=ahci.0,bootindex=1".into(),
        // The Windows ISO first: a blank disk first leaves OVMF in the EFI shell.
        "-drive file=windows.iso,format=raw,if=none,media=cdrom,readonly=on,id=cd0".into(),
        "-device ide-cd,drive=cd0,bus=ahci.1,bootindex=0".into(),
        "-drive file=unattend.iso,format=raw,if=none,media=cdrom,readonly=on,id=cd1".into(),
        "-device ide-cd,drive=cd1,bus=ahci.2".into(),
        "-drive file=virtio-win.iso,format=raw,if=none,media=cdrom,readonly=on,id=cd2".into(),
        "-device ide-cd,drive=cd2,bus=ahci.3".into(),
        "-display none -vnc none -serial none -monitor none -qmp stdio".into(),
        "-netdev user,id=net0".into(),
        "-device virtio-net-pci,netdev=net0,mac=52:55:00:d1:55:01".into(),
        "-global ICH9-LPC.disable_s3=1 -global ICH9-LPC.disable_s4=1".into(),
        "-rtc base=localtime".into(),
    ];
    let dir = stage.dir();
    let check_symlinks = stage.reject_symlinks();
    format!(
        "set -e; {check_symlinks}; CDPATH= cd -- {dir} >/dev/null && \
         {{ cat; echo; echo '{{\"execute\":\"qmp_capabilities\"}}'; \
         echo '{{\"execute\":\"quit\"}}'; }} | {}",
        args.join(" ")
    )
}

/// Copies the installed disk from `stage` to `out` and drops the stage. The
/// guest wrote that disk, so its format is given, never probed.
fn copy_back_script(stage: &StageDir, out: &str) -> String {
    let out = shell_quote(out);
    let dir = stage.dir();
    let disk = stage.file("disk.qcow2");
    let check_symlinks = stage.reject_symlinks();
    format!(
        "set -e; {check_symlinks}; qemu-img convert -f qcow2 -O qcow2 {disk} {out}; \
         {check_symlinks}; rm -rf -- {dir}"
    )
}

/// Why a QMP command got no answer.
#[derive(Debug, PartialEq, Eq)]
enum QmpError {
    /// QEMU exited (or closed the channel).
    Gone,
    /// No answer in time; the VM may still run.
    Timeout,
    /// QEMU refused the command, or did not speak QMP.
    Refused(String),
}

/// How long QEMU gets to greet, and to answer one command.
const QMP_TIMEOUT: Duration = Duration::from_secs(30);

/// A QMP session over the pipes of the `wsl.exe` that runs QEMU.
struct Qmp {
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    stdout: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
    /// The line being read; it outlives a read that timed out half-way.
    line: Vec<u8>,
    last_id: u64,
}

impl Qmp {
    /// Waits for QEMU's greeting and negotiates.
    async fn open(
        stdin: Box<dyn AsyncWrite + Send + Unpin>,
        stdout: Box<dyn AsyncRead + Send + Unpin>,
    ) -> std::result::Result<Self, QmpError> {
        let mut q = Self {
            stdin,
            stdout: BufReader::new(stdout),
            line: Vec::new(),
            last_id: 0,
        };
        let greeting = tokio::time::timeout(QMP_TIMEOUT, q.read())
            .await
            .map_err(|_| QmpError::Timeout)??;
        if greeting.get("QMP").is_none() {
            return Err(QmpError::Refused(format!(
                "unexpected greeting: {greeting}"
            )));
        }
        q.execute("qmp_capabilities", Value::Null).await?;
        Ok(q)
    }

    /// The next message.
    async fn read(&mut self) -> std::result::Result<Value, QmpError> {
        // `read_until` returns without the newline only at the end of the stream.
        let read = self.stdout.read_until(b'\n', &mut self.line).await;
        if read.is_err() || !self.line.ends_with(b"\n") {
            return Err(QmpError::Gone);
        }
        let line = std::mem::take(&mut self.line);
        serde_json::from_slice(&line).map_err(|e| QmpError::Refused(format!("not QMP: {e}")))
    }

    /// Runs one command and returns its `return` value. Events, and late
    /// answers to commands that timed out, are skipped.
    async fn execute(
        &mut self,
        command: &str,
        arguments: Value,
    ) -> std::result::Result<Value, QmpError> {
        self.last_id += 1;
        let id = self.last_id;
        let mut msg = json!({ "execute": command, "id": id });
        if !arguments.is_null() {
            msg["arguments"] = arguments;
        }
        let answer = async {
            let line = format!("{msg}\n");
            self.stdin
                .write_all(line.as_bytes())
                .await
                .map_err(|_| QmpError::Gone)?;
            self.stdin.flush().await.map_err(|_| QmpError::Gone)?;
            loop {
                let v = self.read().await?;
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    return cua_vmm::qemu::qmp::decode_reply(v)
                        .map_err(|e| QmpError::Refused(e.to_string()));
                }
            }
        };
        tokio::time::timeout(QMP_TIMEOUT, answer)
            .await
            .map_err(|_| QmpError::Timeout)?
    }
}

/// Installs through QEMU with KVM in WSL2.
pub struct WslInstaller<W: Wsl + 'static> {
    pub wsl: std::sync::Arc<W>,
}

impl WslInstaller<WslExe> {
    pub fn new() -> Self {
        Self {
            wsl: std::sync::Arc::new(WslExe),
        }
    }
}

impl Default for WslInstaller<WslExe> {
    fn default() -> Self {
        Self::new()
    }
}

/// The text of an error that lists what to do.
pub fn not_ready_message(s: &WslStatus) -> String {
    let steps: Vec<String> = setup_steps(s)
        .into_iter()
        .map(|st| match st {
            Setup::Auto { what, .. } => format!("cua will {what}"),
            Setup::Guide { what, how } => format!("{what}: {how}"),
        })
        .collect();
    format!(
        "this Windows PC is not ready to build a Windows image with hardware acceleration. {}",
        steps.join(". ")
    )
}

const BOOT_KEY_PRESSES: usize = 47;

#[derive(Clone, Copy)]
struct Timings {
    key_interval: Duration,
    poll: Duration,
    child_exit: Duration,
}

impl Timings {
    const DEFAULT: Self = Self {
        key_interval: Duration::from_millis(300),
        poll: Duration::from_secs(10),
        child_exit: Duration::from_secs(60),
    };
}

impl<W: Wsl + 'static> WslInstaller<W> {
    async fn install_with(&self, plan: &InstallPlan, timings: Timings) -> Result<PathBuf> {
        if plan.arch != WindowsArch::Amd64 {
            return Err(ImageError::Build {
                step: "windows".into(),
                detail: "a Windows PC builds x64 Windows; ARM64 Windows would run under software emulation, which cua does not do".into(),
            });
        }
        let stage = StageDir::new(&plan.name)?;
        let mut status = probe(&*self.wsl).await;
        if status.wsl && status.kvm && !(status.qemu && status.qemu_img && status.ovmf) {
            // Inside an existing distribution cua can do this itself.
            let (code, _) = self
                .wsl
                .sh(
                    &format!("sudo -n sh -c '{INSTALL_QEMU_IN_WSL}' || ({INSTALL_QEMU_IN_WSL})"),
                    Duration::from_secs(900),
                )
                .await?;
            if code == 0 {
                status = probe(&*self.wsl).await;
            }
        }
        if !status.ready() {
            return Err(ImageError::Build {
                step: "windows".into(),
                detail: not_ready_message(&status),
            });
        }
        let (code, _) = self
            .wsl
            .sh(&stage_script(plan, &stage), Duration::from_secs(1800))
            .await?;
        if code != 0 {
            return Err(ImageError::Build {
                step: "windows".into(),
                detail: "could not stage the install files on the WSL disk (is it full?)".into(),
            });
        }
        let WslProcess {
            stdin,
            stdout,
            child,
        } = self.wsl.spawn(&qemu_command_in(plan, &stage))?;
        let result = match Qmp::open(stdin, stdout).await {
            Ok(mut qmp) => {
                let result = drive_with(plan, &mut qmp, timings.key_interval, timings.poll).await;
                // Whatever happened, the VM goes away before we look at its disk.
                let _ = qmp.execute("quit", Value::Null).await;
                result
            }
            Err(e) => Err(ImageError::Build {
                step: "windows".into(),
                detail: format!("QEMU did not start inside WSL ({e:?})"),
            }),
        };
        // The pipes are closed by now, which ends QEMU if the quit did not.
        // Only a zero exit status counts as a clean guest power-off; a crash,
        // `wsl --shutdown`, wait error, or timeout must not copy back the disk
        // or remove the stage while QEMU may still be alive.
        let exit = match child {
            Some(child) => wait_for_child(child, timings.child_exit).await,
            None => Ok(()),
        };
        result?;
        exit?;
        let out = plan.work_dir.join("installed.qcow2");
        let copy = copy_back_script(&stage, &to_wsl_path(&out));
        let (code, _) = self.wsl.sh(&copy, Duration::from_secs(1800)).await?;
        if code != 0 || !out.exists() {
            return Err(ImageError::Build {
                step: "windows".into(),
                detail: "could not copy the installed disk back from the WSL disk".into(),
            });
        }
        Ok(out)
    }
}

#[async_trait]
impl<W: Wsl + 'static> Installer for WslInstaller<W> {
    async fn install(&self, plan: &InstallPlan) -> Result<PathBuf> {
        self.install_with(plan, Timings::DEFAULT).await
    }
}

/// Waits up to `timeout` for the WSL child carrying QEMU to exit with status 0.
async fn wait_for_child(mut child: tokio::process::Child, timeout: Duration) -> Result<()> {
    match tokio::time::timeout(timeout, child.wait()).await {
        Err(_) => {
            let _ = child.start_kill();
            Err(ImageError::Build {
                step: "windows install".into(),
                detail: format!("QEMU did not exit within {timeout:?}"),
            })
        }
        Ok(Err(e)) => Err(ImageError::Build {
            step: "windows install".into(),
            detail: format!("could not wait for QEMU inside WSL: {e}"),
        }),
        Ok(Ok(status)) if !status.success() => Err(ImageError::Build {
            step: "windows install".into(),
            detail: format!("QEMU exited unsuccessfully inside WSL ({status})"),
        }),
        Ok(Ok(_)) => Ok(()),
    }
}

/// Presses through the boot prompt, then waits for the QMP channel to close:
/// the guest installs cua-spacesd, seals the image and shuts down
/// (`setup-spacesd.ps1`), and the caller verifies QEMU exited with status 0.
async fn drive_with(
    plan: &InstallPlan,
    qmp: &mut Qmp,
    key_interval: Duration,
    poll: Duration,
) -> Result<()> {
    // Enter every 0.3 s for the first 14 s: the "Press any key to boot from
    // CD" prompt is up from about 7 s for a few seconds, and Setup's own
    // window (whose Cancel button an Enter would press) opens soon after the
    // CD boots. (The native installer reads the screen instead; a screendump
    // here would land on the WSL side.)
    for _ in 0..BOOT_KEY_PRESSES {
        let enter = json!({ "keys": [{ "type": "qcode", "data": "ret" }] });
        if qmp.execute("send-key", enter).await == Err(QmpError::Gone) {
            return Err(ImageError::Build {
                step: "windows install".into(),
                detail: "QEMU stopped before Windows Setup started".into(),
            });
        }
        tokio::time::sleep(key_interval).await;
    }
    wait_for_power_off(qmp, plan.timeout, poll).await
}

/// Asks every `poll` whether the VM runs, until the QMP channel closes. The
/// caller must also check the child's exit status so a crash is not mistaken
/// for a clean guest power-off.
async fn wait_for_power_off(qmp: &mut Qmp, timeout: Duration, poll: Duration) -> Result<()> {
    let deadline = std::time::Instant::now() + timeout;
    // Only a closed channel means QEMU stopped answering: a slow answer does not.
    while qmp.execute("query-status", Value::Null).await != Err(QmpError::Gone) {
        if std::time::Instant::now() > deadline {
            return Err(ImageError::Build {
                step: "windows install".into(),
                detail: format!("Windows did not finish installing within {timeout:?}"),
            });
        }
        tokio::time::sleep(poll).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Fake {
        present: bool,
        output: String,
        ran: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl Wsl for Fake {
        fn available(&self) -> bool {
            self.present
        }
        async fn sh(&self, script: &str, _: Duration) -> Result<(i32, String)> {
            self.ran.lock().unwrap().push(script.to_string());
            Ok((0, self.output.clone()))
        }
        /// A QEMU that exits at once.
        fn spawn(&self, script: &str) -> Result<WslProcess> {
            self.ran.lock().unwrap().push(script.to_string());
            Ok(WslProcess {
                stdin: Box::new(tokio::io::sink()),
                stdout: Box::new(tokio::io::empty()),
                child: None,
            })
        }
    }

    fn plan(arch: WindowsArch) -> InstallPlan {
        InstallPlan {
            name: "n".into(),
            arch,
            windows_iso: "x".into(),
            data_iso: "y".into(),
            virtio_iso: "z".into(),
            disk_gb: 64,
            cpus: 4,
            memory_mb: 6144,
            work_dir: "w".into(),
            timeout: Duration::from_secs(1),
        }
    }

    #[tokio::test]
    async fn no_wsl_means_nothing_is_ready_and_the_guide_says_how() {
        let s = probe(&Fake::default()).await;
        assert_eq!(s, WslStatus::default());
        let steps = setup_steps(&s);
        assert!(matches!(&steps[0], Setup::Guide { how, .. } if how.contains("wsl --install")));
        assert!(not_ready_message(&s).contains("wsl --install"));
    }

    #[tokio::test]
    async fn a_ready_pc_has_nothing_to_set_up() {
        let f = Fake {
            present: true,
            output: "wsl\nkvm\nqemu\nqemu-img\novmf\n".into(),
            ..Default::default()
        };
        let s = probe(&f).await;
        assert!(s.ready());
        assert!(setup_steps(&s).is_empty());
    }

    #[tokio::test]
    async fn missing_qemu_is_installed_by_cua_and_missing_kvm_is_not_faked() {
        let f = Fake {
            present: true,
            output: "wsl\nkvm\n".into(),
            ..Default::default()
        };
        let steps = setup_steps(&probe(&f).await);
        assert_eq!(steps.len(), 1);
        assert!(
            matches!(&steps[0], Setup::Auto { script, .. } if script.contains("qemu-system-x86"))
        );

        let nokvm = WslStatus {
            wsl: true,
            qemu: true,
            qemu_img: true,
            ovmf: true,
            ..Default::default()
        };
        let steps = setup_steps(&nokvm);
        assert!(
            matches!(&steps[0], Setup::Guide { how, .. } if how.contains("software emulation"))
        );
    }

    #[test]
    fn windows_paths_become_mnt_paths() {
        assert_eq!(
            to_wsl_path(Path::new(r"C:\Users\me\x.iso")),
            "/mnt/c/Users/me/x.iso"
        );
        assert_eq!(to_wsl_path(Path::new(r"\\?\D:\a\b")), "/mnt/d/a/b");
        assert_eq!(to_wsl_path(Path::new("/already/linux")), "/already/linux");
        for non_drive in ["1:/foo", ".:/foo", "$:/foo"] {
            assert_eq!(to_wsl_path(Path::new(non_drive)), non_drive);
        }
    }

    #[tokio::test]
    async fn invalid_stage_names_are_rejected() {
        for ok in ["n", "A_1.2-b", "cua-build-windows-11-amd64", "a..b"] {
            assert_eq!(validate_stage_name(ok).unwrap(), ok);
            assert!(StageDir::new(ok).is_ok(), "{ok}");
        }
        let f = std::sync::Arc::new(Fake::default());
        let installer = WslInstaller { wsl: f.clone() };
        for bad in [
            "",
            ".",
            "..",
            "../x",
            "x/y",
            "x\\y",
            "x\0y",
            ".hidden",
            "-flag",
            "--rf",
            "a b",
            "n,readonly=off",
            "$(id)",
            "n;rm",
            "caf\u{00e9}",
        ] {
            assert!(validate_stage_name(bad).is_err(), "{bad:?}");
            assert!(StageDir::new(bad).is_err(), "{bad:?}");
            let mut p = plan(WindowsArch::Amd64);
            p.name = bad.into();
            assert!(qemu_command(&p).is_err(), "{bad:?}");
            assert!(installer.install(&p).await.is_err(), "{bad:?}");
        }
        assert!(f.ran.lock().unwrap().is_empty());
    }

    #[test]
    fn the_qemu_command_is_kvm_with_the_install_media_first_and_ext4_files() {
        let plan = plan(WindowsArch::Amd64);
        let c = qemu_command(&plan).unwrap();
        assert!(c.contains("-enable-kvm -cpu host"));
        assert!(!c.contains("tcg") && !c.contains("whpx"));
        assert!(c.contains("ide-cd,drive=cd0,bus=ahci.1,bootindex=0"), "{c}");
        assert!(
            c.contains(r#"; CDPATH= cd -- "${HOME:?}/cua-build/n" >/dev/null && "#),
            "{c}"
        );
        assert!(c.contains("-drive file=windows.iso,"));
        assert!(!c.contains("/mnt/"), "{c}");
        assert!(c.contains("-m 6144 -smp 4"));
    }

    #[test]
    fn qemu_listens_nowhere_and_forwards_no_port() {
        let c = qemu_command(&plan(WindowsArch::Amd64)).unwrap();
        assert_eq!(c.matches("-qmp ").count(), 1);
        assert!(c.contains(" -qmp stdio "), "{c}");
        for off in ["-monitor none", "-serial none", "-vnc none"] {
            assert!(c.contains(off), "{off}: {c}");
        }
        for listener in [
            "0.0.0.0",
            "127.0.0.1",
            "tcp:",
            "udp:",
            "telnet:",
            "server",
            "hostfwd",
            "-chardev",
            "-gdb",
            "-spice",
            "-incoming",
        ] {
            assert!(!c.contains(listener), "{listener}: {c}");
        }
    }

    #[test]
    fn no_path_reaches_a_qemu_option_list() {
        let mut p = plan(WindowsArch::Amd64);
        p.name = "n,readonly=off".into();
        assert!(qemu_command(&p).is_err());

        p.name = "win11_24h2.1-amd64".into();
        p.windows_iso = "/i/a,file=b.iso".into();
        let c = qemu_command(&p).unwrap();
        let (cd, qemu) = c.split_once(" | ").unwrap();
        assert!(
            cd.contains(r#"CDPATH= cd -- "${HOME:?}/cua-build/win11_24h2.1-amd64" >/dev/null && "#),
            "{c}"
        );
        assert!(
            !qemu.contains("win11_24h2")
                && !qemu.contains("cua-build")
                && !qemu.contains("HOME")
                && !qemu.contains("a,file=b"),
            "{c}"
        );
    }

    #[test]
    fn the_stage_is_private_and_file_names_are_quoted() {
        let mut p = plan(WindowsArch::Amd64);
        p.windows_iso = r"D:\Downloads\w'; touch pwned; '.iso".into();
        let stage = StageDir::new(&p.name).unwrap();
        let s = stage_script(&p, &stage);
        assert!(s.contains("umask 077;"), "{s}");
        assert!(
            s.contains(
                r#"[ ! -L "${HOME:?}/cua-build" ]; mkdir -p -- "${HOME:?}/cua-build" && [ ! -L "${HOME:?}/cua-build" ] && chmod -- 700 "${HOME:?}/cua-build";"#
            ),
            "{s}"
        );
        assert!(
            s.contains(
                r#"[ ! -L "${HOME:?}/cua-build/n" ]; mkdir -p -- "${HOME:?}/cua-build/n" && [ ! -L "${HOME:?}/cua-build/n" ] && chmod -- 700 "${HOME:?}/cua-build/n";"#
            ),
            "{s}"
        );
        assert!(!s.contains("cp -u"), "{s}");
        assert!(
            s.contains(
                r#"cp -f -- '/mnt/d/Downloads/w'\''; touch pwned; '\''.iso' "${HOME:?}/cua-build/n/windows.iso""#
            ),
            "{s}"
        );
        assert!(
            s.contains(r#"rm -f -- "${HOME:?}/cua-build/n/disk.qcow2""#),
            "{s}"
        );
        assert!(
            s.contains(
                r#"cp -f -- /usr/share/OVMF/OVMF_VARS_4M.fd "${HOME:?}/cua-build/n/efivars.fd""#
            ),
            "{s}"
        );
    }

    #[test]
    fn the_installed_disk_is_read_as_qcow2_never_probed() {
        let stage = StageDir::new("n").unwrap();
        let s = copy_back_script(&stage, "/mnt/c/w/installed.qcow2");
        assert!(
            s.contains(
                r#"qemu-img convert -f qcow2 -O qcow2 "${HOME:?}/cua-build/n/disk.qcow2" /mnt/c/w/installed.qcow2;"#
            ),
            "{s}"
        );
        assert!(s.ends_with(r#"; rm -rf -- "${HOME:?}/cua-build/n""#), "{s}");
    }

    #[tokio::test]
    async fn arm64_on_a_windows_pc_is_refused() {
        let plan = plan(WindowsArch::Arm64);
        let i = WslInstaller {
            wsl: std::sync::Arc::new(Fake::default()),
        };
        let e = i.install(&plan).await.unwrap_err().to_string();
        assert!(e.contains("software emulation"), "{e}");
    }

    #[tokio::test]
    async fn an_unready_pc_fails_with_the_steps_and_runs_nothing_heavy() {
        let plan = plan(WindowsArch::Amd64);
        let f = std::sync::Arc::new(Fake {
            present: true,
            output: "wsl\n".into(),
            ..Default::default()
        });
        let i = WslInstaller { wsl: f.clone() };
        let e = i.install(&plan).await.unwrap_err().to_string();
        assert!(e.contains("/dev/kvm"), "{e}");
        // Only probes ran: no staging, no qemu.
        assert!(
            f.ran
                .lock()
                .unwrap()
                .iter()
                .all(|s| !s.contains("qemu-system-x86_64 -enable-kvm"))
        );
    }

    #[tokio::test]
    async fn a_qemu_that_does_not_start_is_an_error_not_an_installed_disk() {
        let f = std::sync::Arc::new(Fake {
            present: true,
            output: "wsl\nkvm\nqemu\nqemu-img\novmf\n".into(),
            ..Default::default()
        });
        let i = WslInstaller { wsl: f.clone() };
        let e = i
            .install(&plan(WindowsArch::Amd64))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("QEMU did not start"), "{e}");
        let ran = f.ran.lock().unwrap();
        assert!(ran.last().unwrap().contains("-qmp stdio"));
        assert!(!ran.iter().any(|s| s.contains("qemu-img convert")));
    }

    #[tokio::test]
    async fn answers_are_matched_past_events_late_answers_and_errors() {
        let (host, qemu) = tokio::io::duplex(4096);
        let (r, w) = tokio::io::split(host);
        let server = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(qemu);
            let mut lines = BufReader::new(r).lines();
            w.write_all(b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n")
                .await
                .unwrap();
            let mut seen = Vec::new();
            while let Some(l) = lines.next_line().await.unwrap() {
                let v: Value = serde_json::from_str(&l).unwrap();
                let id = v["id"].as_u64().unwrap();
                let answer = match v["execute"].as_str().unwrap() {
                    "query-status" => format!(
                        "{{\"event\":\"RESUME\"}}\n{{\"return\":\"late\",\"id\":{}}}\n\
                         {{\"return\":{{\"status\":\"running\"}},\"id\":{id}}}\n",
                        id - 1
                    ),
                    "send-key" => format!(
                        "{{\"error\":{{\"class\":\"GenericError\",\"desc\":\"no\"}},\"id\":{id}}}\n"
                    ),
                    _ => format!("{{\"return\":{{}},\"id\":{id}}}\n"),
                };
                // In two writes: a message may arrive in pieces.
                let (a, b) = answer.split_at(answer.len() / 2);
                w.write_all(a.as_bytes()).await.unwrap();
                tokio::task::yield_now().await;
                w.write_all(b.as_bytes()).await.unwrap();
                seen.push(v["execute"].as_str().unwrap().to_string());
                if seen.len() == 3 {
                    break;
                }
            }
            seen
        });
        let mut q = Qmp::open(Box::new(w), Box::new(r)).await.unwrap();
        let v = q.execute("query-status", Value::Null).await.unwrap();
        assert_eq!(v["status"], "running");
        let e = q.execute("send-key", json!({ "keys": [] })).await;
        assert!(
            matches!(&e, Err(QmpError::Refused(m)) if m.contains("no")),
            "{e:?}"
        );
        assert_eq!(
            server.await.unwrap(),
            ["qmp_capabilities", "query-status", "send-key"]
        );
        let e = q.execute("query-status", Value::Null).await;
        assert_eq!(e, Err(QmpError::Gone));
    }

    #[tokio::test]
    async fn something_that_is_not_qmp_is_refused() {
        for said in ["{\"hello\":1}\n", "sh: not found\n"] {
            let e = Qmp::open(Box::new(tokio::io::sink()), Box::new(said.as_bytes())).await;
            assert!(matches!(e, Err(QmpError::Refused(_))), "{said}");
        }
    }

    /// The real scripts under this machine's `sh`, with stand-ins for QEMU.
    #[cfg(unix)]
    mod shell {
        use super::*;
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        use std::time::SystemTime;

        struct Pc {
            root: tempfile::TempDir,
            home: PathBuf,
        }

        impl Pc {
            fn new() -> Self {
                Self::with_home_name(None)
            }
            fn with_home_name(sub: Option<&str>) -> Self {
                let root = tempfile::tempdir().unwrap();
                let home = match sub {
                    Some(name) => {
                        let h = root.path().join(name);
                        std::fs::create_dir_all(&h).unwrap();
                        h
                    }
                    None => root.path().to_path_buf(),
                };
                let pc = Self { root, home };
                std::fs::create_dir_all(pc.path("bin")).unwrap();
                std::fs::create_dir_all(pc.path("cua-build/n")).unwrap();
                pc
            }
            fn path(&self, p: &str) -> PathBuf {
                self.home.join(p)
            }
            fn program(&self, name: &str, body: &str) {
                let p = self.path("bin").join(name);
                std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            /// A QEMU that logs every command, exits after `commands` of them
            /// with `after`, and logs `exit` when told to quit.
            fn qemu_with_after(&self, commands: u32, after: &str) {
                self.program(
                    "qemu-system-x86_64",
                    &format!(
                        r#"log="$HOME/log"; n=0
echo '{{"QMP":{{}}}}'
while [ "$n" -lt {commands} ] && read -r l; do
  [ -n "$l" ] || continue
  n=$((n+1)); echo "$l" >> "$log"
  case "$l" in *'"id":'*) id=${{l##*\"id\":}}; echo "{{\"return\":{{}},\"id\":${{id%%[!0-9]*}}}}";; esac
  case "$l" in *'"quit"'*) echo exit >> "$log"; exit 0;; esac
done
{after}
"#
                    ),
                );
            }
            fn qemu(&self, commands: u32) {
                self.qemu_with_after(commands, "exit 0");
            }
            fn fake_qemu_img(&self) {
                self.program(
                    "qemu-img",
                    r#"case "$1" in
  create) : > "$5" ;;
  convert) : > "$7" ;;
esac
"#,
                );
            }
            fn command(&self, script: &str) -> tokio::process::Command {
                let mut c = tokio::process::Command::new("sh");
                c.args(["-c", script]).env("HOME", &self.home).env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", self.path("bin").display()),
                );
                c
            }
            /// Prepares real source ISO files, a local OVMF vars stand-in, and
            /// a work directory under `self.home`.
            fn fixture_plan(&self) -> (InstallPlan, PathBuf) {
                let src = self.path("src");
                let work = self.path("work");
                std::fs::create_dir_all(&src).unwrap();
                std::fs::create_dir_all(&work).unwrap();
                let win = src.join("win.iso");
                let data = src.join("data.iso");
                let virtio = src.join("virtio.iso");
                let ovmf = src.join("ovmf_vars.fd");
                std::fs::write(&win, b"fresh-win").unwrap();
                std::fs::write(&data, b"fresh-data").unwrap();
                std::fs::write(&virtio, b"fresh-virtio").unwrap();
                std::fs::write(&ovmf, b"fresh-ovmf").unwrap();
                let mut p = plan(WindowsArch::Amd64);
                p.windows_iso = win;
                p.data_iso = data;
                p.virtio_iso = virtio;
                p.work_dir = work;
                p.timeout = Duration::from_secs(20);
                (p, ovmf)
            }
            fn rewrite_ovmf(script: &str, ovmf: &Path) -> String {
                script.replace(OVMF_VARS, &shell_quote(&ovmf.to_string_lossy()))
            }
            /// Whether QEMU was told to quit; clears the log.
            fn told_to_quit(&self) -> bool {
                let log = std::fs::read_to_string(self.path("log")).unwrap();
                std::fs::remove_file(self.path("log")).unwrap();
                log.ends_with("exit\n")
            }
            fn boot(&self) -> WslProcess {
                let p = plan(WindowsArch::Amd64);
                WslProcess::spawn(&mut self.command(&qemu_command(&p).unwrap())).unwrap()
            }
        }

        struct ShellWsl {
            pc: Pc,
            ovmf: PathBuf,
            hang_child: bool,
            ran: Mutex<Vec<String>>,
        }

        impl ShellWsl {
            fn new(pc: Pc, ovmf: PathBuf) -> std::sync::Arc<Self> {
                std::sync::Arc::new(Self {
                    pc,
                    ovmf,
                    hang_child: false,
                    ran: Mutex::new(Vec::new()),
                })
            }
        }

        #[async_trait]
        impl Wsl for ShellWsl {
            fn available(&self) -> bool {
                true
            }
            async fn sh(&self, script: &str, _: Duration) -> Result<(i32, String)> {
                self.ran.lock().unwrap().push(script.to_string());
                if script.contains("echo wsl;") {
                    return Ok((0, "wsl\nkvm\nqemu\nqemu-img\novmf\n".into()));
                }
                let run = Pc::rewrite_ovmf(script, &self.ovmf);
                let out = self.pc.command(&run).output().await?;
                Ok((
                    out.status.code().unwrap_or(-1),
                    String::from_utf8_lossy(&out.stdout).into_owned(),
                ))
            }
            fn spawn(&self, script: &str) -> Result<WslProcess> {
                self.ran.lock().unwrap().push(script.to_string());
                let mut proc = WslProcess::spawn(&mut self.pc.command(script))?;
                if self.hang_child {
                    // Simulate `wsl.exe` lingering after QEMU's stdout closed.
                    if let Some(mut inner) = proc.child.take() {
                        tokio::spawn(async move {
                            let _ = inner.wait().await;
                        });
                    }
                    let lingered = tokio::process::Command::new("sleep")
                        .arg("5")
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .kill_on_drop(true)
                        .spawn()?;
                    proc.child = Some(lingered);
                }
                Ok(proc)
            }
        }

        fn fast_timings() -> Timings {
            Timings {
                key_interval: Duration::from_millis(1),
                poll: Duration::from_millis(10),
                child_exit: Duration::from_secs(5),
            }
        }

        async fn ended(child: Option<tokio::process::Child>) {
            tokio::time::timeout(Duration::from_secs(20), child.unwrap().wait())
                .await
                .expect("QEMU must not outlive the installer")
                .unwrap();
        }

        #[tokio::test]
        async fn closing_the_pipes_ends_qemu() {
            let pc = Pc::new();
            pc.qemu(1000);
            // Before the client negotiated. (Its stdout stays open: only the
            // closed stdin may end it.)
            let vm = pc.boot();
            drop(vm.stdin);
            ended(vm.child).await;
            assert!(pc.told_to_quit());
            // And after.
            let vm = pc.boot();
            let mut q = Qmp::open(vm.stdin, vm.stdout).await.unwrap();
            q.execute("query-status", Value::Null).await.unwrap();
            drop(q);
            ended(vm.child).await;
            assert!(pc.told_to_quit());
        }

        #[tokio::test]
        async fn a_guest_power_off_ends_the_wait() {
            let pc = Pc::new();
            pc.qemu(4);
            let vm = pc.boot();
            let mut q = Qmp::open(vm.stdin, vm.stdout).await.unwrap();
            wait_for_power_off(&mut q, Duration::from_secs(20), Duration::from_millis(50))
                .await
                .unwrap();
            drop(q);
            ended(vm.child).await;
        }

        #[tokio::test]
        async fn an_install_that_never_ends_times_out() {
            let pc = Pc::new();
            pc.qemu(100_000);
            let vm = pc.boot();
            let mut q = Qmp::open(vm.stdin, vm.stdout).await.unwrap();
            let e = wait_for_power_off(
                &mut q,
                Duration::from_millis(200),
                Duration::from_millis(20),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(e.contains("did not finish"), "{e}");
            drop(q);
            ended(vm.child).await;
        }

        #[tokio::test]
        async fn a_qemu_that_exits_nonzero_after_boot_keys_is_rejected() {
            for code in [1, 137] {
                let pc = Pc::new();
                let (p, ovmf) = pc.fixture_plan();
                pc.fake_qemu_img();
                // Greeting + qmp_capabilities (1) + all boot keys + one poll.
                pc.qemu_with_after(1 + BOOT_KEY_PRESSES as u32 + 1, &format!("exit {code}"));
                let wsl = ShellWsl::new(pc, ovmf);
                let installer = WslInstaller { wsl: wsl.clone() };
                let e = installer
                    .install_with(&p, fast_timings())
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(e.contains("exited unsuccessfully"), "code {code}: {e}");
                let ran = wsl.ran.lock().unwrap();
                assert!(
                    !ran.iter().any(|s| s.contains("qemu-img convert")),
                    "code {code}: copy-back must not run"
                );
                assert!(!p.work_dir.join("installed.qcow2").exists());
                assert!(wsl.pc.path("cua-build/n").exists());
            }
        }

        #[tokio::test]
        async fn a_qemu_that_hangs_after_closing_stdout_times_out_without_copying() {
            let pc = Pc::new();
            let (p, ovmf) = pc.fixture_plan();
            pc.fake_qemu_img();
            pc.qemu(1 + BOOT_KEY_PRESSES as u32 + 1);
            let wsl = std::sync::Arc::new(ShellWsl {
                pc,
                ovmf,
                hang_child: true,
                ran: Mutex::new(Vec::new()),
            });
            let installer = WslInstaller { wsl: wsl.clone() };
            let timings = Timings {
                child_exit: Duration::from_millis(150),
                ..fast_timings()
            };
            let e = installer
                .install_with(&p, timings)
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("did not exit"), "{e}");
            let ran = wsl.ran.lock().unwrap();
            assert!(!ran.iter().any(|s| s.contains("qemu-img convert")));
            assert!(!p.work_dir.join("installed.qcow2").exists());
            assert!(wsl.pc.path("cua-build/n").exists());
        }

        #[tokio::test]
        async fn a_qemu_that_exits_cleanly_copies_back_the_disk() {
            let pc = Pc::new();
            let (p, ovmf) = pc.fixture_plan();
            pc.fake_qemu_img();
            pc.qemu(1 + BOOT_KEY_PRESSES as u32 + 1);
            let wsl = ShellWsl::new(pc, ovmf);
            let installer = WslInstaller { wsl: wsl.clone() };
            let out = installer.install_with(&p, fast_timings()).await.unwrap();
            assert_eq!(out, p.work_dir.join("installed.qcow2"));
            assert!(out.exists());
            assert!(!wsl.pc.path("cua-build/n").exists());
        }

        #[tokio::test]
        async fn unset_or_empty_home_fails_closed() {
            let pc = Pc::new();
            let (p, ovmf) = pc.fixture_plan();
            let stage = StageDir::new(&p.name).unwrap();
            let scripts = [
                Pc::rewrite_ovmf(&stage_script(&p, &stage), &ovmf),
                qemu_command(&p).unwrap(),
                copy_back_script(
                    &stage,
                    &p.work_dir.join("installed.qcow2").to_string_lossy(),
                ),
            ];
            for script in scripts {
                let st_unset = tokio::process::Command::new("sh")
                    .args(["-c", &script])
                    .current_dir(pc.root.path())
                    .env_remove("HOME")
                    .output()
                    .await
                    .unwrap()
                    .status;
                assert!(!st_unset.success(), "unset HOME succeeded: {script}");

                let st_empty = tokio::process::Command::new("sh")
                    .args(["-c", &script])
                    .current_dir(pc.root.path())
                    .env("HOME", "")
                    .output()
                    .await
                    .unwrap()
                    .status;
                assert!(!st_empty.success(), "empty HOME succeeded: {script}");
            }
        }

        #[tokio::test]
        async fn spaces_and_globs_in_home_work_without_splitting() {
            let pc = Pc::with_home_name(Some("my home a* [1]"));
            let (p, ovmf) = pc.fixture_plan();
            pc.fake_qemu_img();
            pc.qemu(10);

            // A stale ISO with a future mtime must still be overwritten.
            let stale_win = pc.path("cua-build/n/windows.iso");
            {
                let f = std::fs::File::create(&stale_win).unwrap();
                std::fs::write(&stale_win, b"stale").unwrap();
                f.set_modified(SystemTime::now() + Duration::from_secs(3600))
                    .unwrap();
            }

            let stage = StageDir::new(&p.name).unwrap();
            let stage_cmd = Pc::rewrite_ovmf(&stage_script(&p, &stage), &ovmf);
            let stage_out = pc.command(&stage_cmd).output().await.unwrap();
            assert!(
                stage_out.status.success(),
                "stage failed: {}",
                String::from_utf8_lossy(&stage_out.stderr)
            );
            assert_eq!(std::fs::read(&stale_win).unwrap(), b"fresh-win");
            for dir in ["cua-build", "cua-build/n"] {
                let mode = std::fs::symlink_metadata(pc.path(dir))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o700, "{dir}: {mode:o}");
            }

            // CDPATH must never pollute QMP stdout or redirect relative HOME.
            let mut boot_cmd = pc.command(&qemu_command(&p).unwrap());
            boot_cmd.env("CDPATH", pc.root.path());
            let vm = WslProcess::spawn(&mut boot_cmd).unwrap();
            let mut q = Qmp::open(vm.stdin, vm.stdout).await.unwrap();
            q.execute("query-status", Value::Null).await.unwrap();
            drop(q);
            ended(vm.child).await;
            assert!(pc.told_to_quit());

            let decoy = pc.root.path().join("decoy");
            std::fs::create_dir_all(decoy.join("my home a* [1]/cua-build/n")).unwrap();
            let cwd_file = pc.root.path().join("qemu-cwd");
            pc.program(
                "qemu-system-x86_64",
                &format!(
                    r#"pwd > {}
echo '{{"QMP":{{}}}}'
while read -r l; do
  case "$l" in *'"id":'*) id=${{l##*\"id\":}}; echo "{{\"return\":{{}},\"id\":${{id%%[!0-9]*}}}}";; esac
  case "$l" in *'"quit"'*) exit 0;; esac
done
"#,
                    shell_quote(&cwd_file.to_string_lossy()),
                ),
            );
            let mut rel_cmd = tokio::process::Command::new("sh");
            rel_cmd
                .args(["-c", &qemu_command(&p).unwrap()])
                .current_dir(pc.root.path())
                .env("HOME", "my home a* [1]")
                .env(
                    "CDPATH",
                    format!("{}:{}", decoy.display(), pc.root.path().display()),
                )
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", pc.path("bin").display()),
                );
            let vm = WslProcess::spawn(&mut rel_cmd).unwrap();
            let q = Qmp::open(vm.stdin, vm.stdout).await.unwrap();
            drop(q);
            ended(vm.child).await;
            assert_eq!(
                std::fs::canonicalize(std::fs::read_to_string(&cwd_file).unwrap().trim()).unwrap(),
                std::fs::canonicalize(pc.path("cua-build/n")).unwrap()
            );

            let out = p.work_dir.join("installed.qcow2");
            let copy = copy_back_script(&stage, &out.to_string_lossy());
            assert!(pc.command(&copy).output().await.unwrap().status.success());
            assert!(out.exists());
            assert!(!pc.path("cua-build/n").exists());
        }

        #[tokio::test]
        async fn symlinks_in_stage_root_dir_or_files_are_refused() {
            // 1. Symlink at $HOME/cua-build.
            {
                let pc = Pc::new();
                let (p, ovmf) = pc.fixture_plan();
                pc.fake_qemu_img();
                pc.qemu(10);
                std::fs::remove_dir_all(pc.path("cua-build")).unwrap();
                let outside = pc.path("outside");
                std::fs::create_dir(&outside).unwrap();
                std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
                symlink(&outside, pc.path("cua-build")).unwrap();

                let stage = StageDir::new(&p.name).unwrap();
                let out = p.work_dir.join("installed.qcow2");
                for script in [
                    Pc::rewrite_ovmf(&stage_script(&p, &stage), &ovmf),
                    qemu_command(&p).unwrap(),
                    copy_back_script(&stage, &out.to_string_lossy()),
                ] {
                    assert!(
                        !pc.command(&script).output().await.unwrap().status.success(),
                        "root symlink allowed: {script}"
                    );
                }
                assert_eq!(
                    std::fs::symlink_metadata(&outside)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o755
                );
                assert!(!outside.join("n").exists());
            }

            // 2. Symlink at $HOME/cua-build/n.
            {
                let pc = Pc::new();
                let (p, ovmf) = pc.fixture_plan();
                pc.fake_qemu_img();
                pc.qemu(10);
                std::fs::remove_dir_all(pc.path("cua-build/n")).unwrap();
                let outside = pc.path("outside");
                std::fs::create_dir(&outside).unwrap();
                std::fs::write(outside.join("keep"), b"keep").unwrap();
                std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
                symlink(&outside, pc.path("cua-build/n")).unwrap();

                let stage = StageDir::new(&p.name).unwrap();
                let out = p.work_dir.join("installed.qcow2");
                for script in [
                    Pc::rewrite_ovmf(&stage_script(&p, &stage), &ovmf),
                    qemu_command(&p).unwrap(),
                    copy_back_script(&stage, &out.to_string_lossy()),
                ] {
                    assert!(
                        !pc.command(&script).output().await.unwrap().status.success(),
                        "stage symlink allowed: {script}"
                    );
                }
                assert_eq!(
                    std::fs::symlink_metadata(&outside)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o755
                );
                assert_eq!(std::fs::read(outside.join("keep")).unwrap(), b"keep");
                assert!(!outside.join("windows.iso").exists());
            }

            // 3. Symlinks (live and dangling) at files inside $HOME/cua-build/n.
            for (name, dangling) in [
                ("windows.iso", false),
                ("disk.qcow2", false),
                ("efivars.fd", true),
            ] {
                let pc = Pc::new();
                let (p, ovmf) = pc.fixture_plan();
                pc.fake_qemu_img();
                pc.qemu(10);
                let victim = pc.path("victim");
                let target = if dangling {
                    pc.path("missing")
                } else {
                    std::fs::write(&victim, b"keep").unwrap();
                    victim.clone()
                };
                symlink(&target, pc.path("cua-build/n").join(name)).unwrap();

                let stage = StageDir::new(&p.name).unwrap();
                let out = p.work_dir.join("installed.qcow2");
                for script in [
                    Pc::rewrite_ovmf(&stage_script(&p, &stage), &ovmf),
                    qemu_command(&p).unwrap(),
                    copy_back_script(&stage, &out.to_string_lossy()),
                ] {
                    assert!(
                        !pc.command(&script).output().await.unwrap().status.success(),
                        "file symlink {name} allowed: {script}"
                    );
                }
                if !dangling {
                    assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
                }
                assert!(
                    std::fs::symlink_metadata(pc.path("cua-build/n").join(name))
                        .unwrap()
                        .file_type()
                        .is_symlink()
                );
                assert!(!pc.path("cua-build/n/unattend.iso").exists());
                assert!(pc.path("cua-build/n").exists());
            }
        }

        #[tokio::test]
        async fn a_hostile_file_name_is_one_argument() {
            let pc = Pc::new();
            pc.program(
                "qemu-img",
                "for a; do echo \"$a\" >> \"$HOME/args\"; done\n",
            );
            let out = "/w/a'; touch \"$HOME/pwned\"; '$(touch $HOME/pwned)/installed.qcow2";
            let stage = StageDir::new("n").unwrap();
            let script = copy_back_script(&stage, out);
            assert!(pc.command(&script).status().await.unwrap().success());
            let args = std::fs::read_to_string(pc.path("args")).unwrap();
            assert_eq!(args.lines().last(), Some(out));
            assert!(!pc.path("pwned").exists());
            assert!(!pc.path("cua-build/n").exists(), "the stage is removed");
        }
    }
}
