//! The Windows half of the microVM backend: QEMU on the Windows Hypervisor
//! Platform (WHPX). Hardware acceleration only: a PC without WHPX has no
//! microVMs (QEMU's software emulation is never used).
//!
//! Everything above the monitor is the Linux backend's: the same guest kernel
//! and init, the image as a read-only squashfs (written in process,
//! [`super::rootfs::build_squashfs_native`]) under an overlay whose upper layer
//! is the VM's own sparse ext4 scratch disk. What differs:
//!
//! * **The monitor** is `qemu-system-x86_64` (`-M q35 -accel whpx`), one
//!   process per VM. `-M microvm` hangs under WHPX in QEMU 11, so the guest
//!   gets virtio over PCI.
//! * **The host link** is a loopback TCP port the VM's user-mode network
//!   forwards to the init (`cua.agent=tcp:` on the kernel command line, a key in
//!   every connection's first line): Windows QEMU has no vsock.
//! * **The network** is QEMU's user-mode stack. It enforces no rules, so under
//!   the secure default a VM has no network at all (as on a Mac) unless the user
//!   chose No protection; published ports are `hostfwd` rules on loopback.
//! * **Disk-only snapshots**: WHPX blocks QEMU migration, so there is no saved
//!   memory. A checkpoint is the scratch disk (qcow2 over a shared template),
//!   a fork copies it and boots cold, and a pool member is booted and paused.
//!
//! [`status`] answers whether WHPX is there without elevation (a call to
//! `WHvGetCapability`); [`enable_elevated`] turns the Windows feature on through
//! one UAC prompt.

use std::path::PathBuf;

use crate::error::{Result, VmmError};
use crate::host;

/// The oldest QEMU whose WHPX accelerator the backend uses.
pub const MIN_QEMU_MAJOR: u32 = 9;

/// What the Windows Hypervisor Platform says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Whpx {
    /// The hypervisor runs and WHP answers.
    Ready,
    /// `WinHvPlatform.dll` is not on this PC: the Windows feature
    /// "Windows Hypervisor Platform" is off.
    FeatureOff,
    /// The feature is on but no hypervisor runs: virtualization is off in the
    /// firmware, or a restart is pending after turning the feature on.
    NoHypervisor,
    /// Not Windows.
    NotWindows,
}

/// Asks the Windows Hypervisor Platform, without elevation.
pub fn status() -> Whpx {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };
        let name: Vec<u16> = "WinHvPlatform.dll\0".encode_utf16().collect();
        // System32 only: with the feature off the DLL is not there, and the
        // default search would go on to the current directory and PATH.
        let dll = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if dll.is_null() {
            return Whpx::FeatureOff;
        }
        type GetCapability =
            unsafe extern "system" fn(u32, *mut core::ffi::c_void, u32, *mut u32) -> i32;
        let f = unsafe { GetProcAddress(dll, c"WHvGetCapability".as_ptr().cast()) };
        let Some(f) = f else {
            return Whpx::FeatureOff;
        };
        let f: GetCapability = unsafe { std::mem::transmute(f) };
        // WHvCapabilityCodeHypervisorPresent = 0: a BOOL.
        let mut present: u32 = 0;
        let mut written: u32 = 0;
        let hr = unsafe { f(0, (&mut present as *mut u32).cast(), 4, &mut written) };
        if hr >= 0 && present != 0 {
            Whpx::Ready
        } else {
            Whpx::NoHypervisor
        }
    }
    #[cfg(not(windows))]
    {
        Whpx::NotWindows
    }
}

/// Why this PC cannot run WHPX microVMs, as the doctor and New Space say it
/// (`None` when it can).
pub fn unsupported_reason(w: &Whpx) -> Option<String> {
    match w {
        Whpx::Ready => None,
        Whpx::FeatureOff => Some(
            "microVMs need the Windows feature Windows Hypervisor Platform: Cua Spaces can turn \
             it on (one administrator prompt), then restart this PC"
                .into(),
        ),
        Whpx::NoHypervisor => Some(
            "microVMs need the Windows hypervisor, which is not running: restart this PC if you \
             just turned on Windows Hypervisor Platform, else turn on virtualization (Intel VT-x \
             or AMD SVM) in the PC's firmware settings"
                .into(),
        ),
        Whpx::NotWindows => Some("WHPX microVMs run on Windows".into()),
    }
}

/// `$CUA_QEMU`, then QEMU in `C:\Program Files\qemu` (the installer's folder),
/// then `~/.cua/bin`, then `PATH`.
pub fn qemu_bin() -> Option<PathBuf> {
    const NAME: &str = "qemu-system-x86_64.exe";
    if let Some(p) = std::env::var_os("CUA_QEMU").map(PathBuf::from)
        && p.is_file()
    {
        return Some(p);
    }
    for var in ["ProgramFiles", "ProgramW6432"] {
        if let Some(dir) = std::env::var_os(var) {
            let p = PathBuf::from(dir).join("qemu").join(NAME);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let own = host::cua_home().join("bin").join(NAME);
    if own.is_file() {
        return Some(own);
    }
    host::which(NAME).or_else(|| host::which("qemu-system-x86_64"))
}

/// `qemu-img` next to the QEMU in use (the installer ships both): it makes and
/// copies the VMs' qcow2 scratch disks.
pub fn qemu_img_bin() -> Option<PathBuf> {
    let dir = qemu_bin()?.parent()?.to_path_buf();
    let p = dir.join("qemu-img.exe");
    p.is_file().then_some(p).or_else(|| host::which("qemu-img"))
}

/// `qemu-system-x86_64 --version`'s first line's major version.
pub fn qemu_major(version_line: &str) -> Option<u32> {
    version_line
        .split_whitespace()
        .skip_while(|w| *w != "version")
        .nth(1)
        .and_then(|v| v.split('.').next())
        .and_then(|m| m.parse().ok())
}

/// The error for a PC without QEMU: how to get it.
pub fn qemu_missing() -> VmmError {
    VmmError::missing(
        "QEMU",
        "microVM Spaces on Windows run in QEMU: `cua runtime setup microvm` installs it with \
         winget (winget install SoftwareFreedomConservancy.QEMU), then create the Space again",
    )
}

/// What `dism.exe` gets to turn the Windows Hypervisor Platform feature on.
#[cfg(any(windows, test))]
const DISM_ARGS: &str = "/online /enable-feature /featurename:HypervisorPlatform /all /norestart";

/// `ERROR_SUCCESS_REBOOT_REQUIRED`: done, once Windows restarts.
#[cfg(any(windows, test))]
const REBOOT_REQUIRED: i32 = 3010;
/// `ERROR_CANCELLED`: what starting an elevated program fails with when the
/// UAC prompt is declined, in every display language.
#[cfg(any(windows, test))]
const CANCELLED: i32 = 1223;

/// What turning the feature on came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Enabled {
    /// On, and the hypervisor answers.
    Ready,
    /// On; Windows needs a restart before it runs.
    RestartNeeded,
}

/// How the elevated `dism` run ended, as [`enable_script`] reports it.
#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DismRun {
    /// It ran and exited with this code.
    Exited(i32),
    /// Windows did not start it: the Win32 error.
    NotStarted(i32),
}

/// Reads [`enable_script`]'s one line of output.
#[cfg(any(windows, test))]
fn parse_run(stdout: &str) -> Option<DismRun> {
    let (kind, code) = stdout.trim().split_once('=')?;
    let code = code.parse().ok()?;
    match kind {
        "exit" => Some(DismRun::Exited(code)),
        "win32" => Some(DismRun::NotStarted(code)),
        _ => None,
    }
}

/// What a `dism` run came to. Its success alone does not make the feature
/// usable: `probe` ([`status`], asked again after the run) has to say so.
#[cfg(any(windows, test))]
fn enable_outcome(
    run: DismRun,
    probe: impl FnOnce() -> Whpx,
) -> std::result::Result<Enabled, String> {
    match run {
        DismRun::Exited(0) => match probe() {
            Whpx::Ready => Ok(Enabled::Ready),
            Whpx::FeatureOff => Err(
                "dism reported success, but Windows Hypervisor Platform is still not there: \
                 restart this PC, then run `cua runtime setup microvm` again"
                    .into(),
            ),
            // No restart was asked for, so firmware may be the cause: the
            // reason names both.
            w => Err(unsupported_reason(&w).unwrap_or_default()),
        },
        DismRun::Exited(REBOOT_REQUIRED) => Ok(Enabled::RestartNeeded),
        // DISM's own failures are HRESULTs, looked up in hexadecimal.
        DismRun::Exited(n) => Err(format!(
            "turning on Windows Hypervisor Platform failed: dism exited with code {n} ({n:#010x})"
        )),
        DismRun::NotStarted(CANCELLED) => Err(
            "the administrator prompt was declined: Windows Hypervisor Platform stays off. \
             Run `cua runtime setup microvm` again and accept it"
                .into(),
        ),
        DismRun::NotStarted(n) => Err(format!(
            "turning on Windows Hypervisor Platform failed: dism did not start (Windows error {n})"
        )),
    }
}

/// `dism.exe` in the system directory.
#[cfg(any(windows, test))]
fn dism_exe(system_dir: &str) -> String {
    format!(r"{system_dir}\dism.exe")
}

/// Windows PowerShell in the system directory.
#[cfg(any(windows, test))]
fn powershell_exe(system_dir: &str) -> String {
    format!(r"{system_dir}\WindowsPowerShell\v1.0\powershell.exe")
}

/// The PowerShell that runs `dism` elevated (one UAC prompt) and prints
/// `exit=<its exit code>`, or `win32=<error>` when Windows did not start it.
/// It calls .NET directly: Windows PowerShell's `Start-Process` turns the
/// Win32 error into a message in the user's language and drops the code.
#[cfg(any(windows, test))]
fn enable_script(system_dir: &str) -> String {
    let dism = dism_exe(system_dir).replace('\'', "''");
    format!(
        "$ErrorActionPreference = 'Stop'; \
         $i = [System.Diagnostics.ProcessStartInfo]::new('{dism}', '{DISM_ARGS}'); \
         $i.UseShellExecute = $true; $i.Verb = 'runas'; \
         try {{ $p = [System.Diagnostics.Process]::Start($i) }} catch {{ \
         $e = $_.Exception; \
         while ($e -and $e -isnot [System.ComponentModel.Win32Exception]) \
         {{ $e = $e.InnerException }}; \
         if (-not $e) {{ throw }}; \
         [Console]::Out.Write('win32=' + $e.NativeErrorCode); exit 0 }}; \
         $p.WaitForExit(); \
         [Console]::Out.Write('exit=' + $p.ExitCode)"
    )
}

/// The Windows system directory (`C:\Windows\System32`), asked of Windows:
/// `%SystemRoot%` and `PATH` are the caller's to change, and what is started
/// from here gets administrator rights.
#[cfg(windows)]
fn system_dir() -> Result<String> {
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 1024];
    // SAFETY: a buffer of its own length, in UTF-16 units.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    buf.get(..n)
        .and_then(|b| String::from_utf16(b).ok())
        .ok_or_else(|| VmmError::other("Windows gave no usable system directory"))
}

/// Turns the Windows Hypervisor Platform on through one UAC prompt. A refused
/// prompt is an error that says so; a feature that needs a restart is
/// [`Enabled::RestartNeeded`] (the caller keeps that state until a restart);
/// [`Enabled::Ready`] means the hypervisor was asked again and answered.
pub async fn enable_elevated() -> Result<Enabled> {
    #[cfg(windows)]
    {
        let dir = system_dir()?;
        let out = tokio::process::Command::new(powershell_exe(&dir))
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &enable_script(&dir),
            ])
            .creation_flags(0x0800_0000)
            .stdin(std::process::Stdio::null())
            .output()
            .await?;
        let text = String::from_utf8_lossy(&out.stdout);
        let run = parse_run(&text)
            .filter(|_| out.status.success())
            .ok_or_else(|| {
                VmmError::other(format!(
                    "turning on Windows Hypervisor Platform failed: PowerShell ended with {} \
                     and said {:?} {}",
                    out.status,
                    text.trim(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            })?;
        enable_outcome(run, status).map_err(VmmError::other)
    }
    #[cfg(not(windows))]
    {
        Err(VmmError::other(
            "Windows Hypervisor Platform is a Windows feature",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qemu_versions_are_read_from_its_banner() {
        assert_eq!(
            qemu_major("QEMU emulator version 11.1.0 (v11.1.0-12130-ge470268ff4)"),
            Some(11)
        );
        assert_eq!(qemu_major("QEMU emulator version 8.2.2"), Some(8));
        assert_eq!(qemu_major("not qemu"), None);
    }

    #[test]
    fn every_state_has_a_reason_that_says_what_to_do() {
        assert_eq!(unsupported_reason(&Whpx::Ready), None);
        let off = unsupported_reason(&Whpx::FeatureOff).unwrap();
        assert!(off.contains("Windows Hypervisor Platform") && off.contains("administrator"));
        let hv = unsupported_reason(&Whpx::NoHypervisor).unwrap();
        assert!(hv.contains("firmware") && hv.contains("restart"));
    }

    #[test]
    fn the_scripts_output_is_read_as_codes_only() {
        assert_eq!(parse_run("exit=0"), Some(DismRun::Exited(0)));
        assert_eq!(parse_run("exit=3010\r\n"), Some(DismRun::Exited(3010)));
        // DISM failures are HRESULTs, negative as an exit code.
        assert_eq!(
            parse_run("exit=-2146498548"),
            Some(DismRun::Exited(-2_146_498_548))
        );
        assert_eq!(parse_run("win32=1223"), Some(DismRun::NotStarted(1223)));
        for bad in [
            "",
            "0",
            "exit=",
            "exit=x",
            "other=0",
            "The operation was canceled by the user.",
        ] {
            assert_eq!(parse_run(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn dism_success_is_ready_only_when_the_hypervisor_answers() {
        let done = DismRun::Exited(0);
        assert_eq!(enable_outcome(done, || Whpx::Ready), Ok(Enabled::Ready));
        let e = enable_outcome(done, || Whpx::FeatureOff).unwrap_err();
        assert!(e.contains("restart"), "{e}");
        let e = enable_outcome(done, || Whpx::NoHypervisor).unwrap_err();
        assert!(e.contains("restart") && e.contains("firmware"), "{e}");
    }

    #[test]
    fn other_endings_are_told_apart_by_code_without_a_probe() {
        let run = |r| enable_outcome(r, || panic!("nothing to ask"));
        assert_eq!(run(DismRun::Exited(3010)), Ok(Enabled::RestartNeeded));
        let declined = run(DismRun::NotStarted(1223)).unwrap_err();
        assert!(declined.contains("declined"), "{declined}");
        // dism ran and was cancelled: the prompt was accepted.
        let e = run(DismRun::Exited(1223)).unwrap_err();
        assert!(e.contains("1223") && !e.contains("declined"), "{e}");
        let e = run(DismRun::NotStarted(2)).unwrap_err();
        assert!(e.contains("Windows error 2"), "{e}");
        let e = run(DismRun::Exited(-2_146_498_548)).unwrap_err();
        assert!(e.contains("0x800f080c"), "{e}");
    }

    #[test]
    fn programs_are_started_from_the_system_directory() {
        let dir = r"C:\Windows\System32";
        assert_eq!(
            powershell_exe(dir),
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
        );
        let s = enable_script(dir);
        assert!(
            s.contains(&format!(r"'C:\Windows\System32\dism.exe', '{DISM_ARGS}'")),
            "{s}"
        );
        assert!(
            s.contains("NativeErrorCode") && s.contains("'runas'"),
            "{s}"
        );
        // A quote in the path stays inside the PowerShell string.
        assert!(enable_script(r"C:\it's").contains(r"'C:\it''s\dism.exe'"));
    }

    #[cfg(windows)]
    #[test]
    fn the_system_directory_holds_both_programs() {
        let dir = system_dir().unwrap();
        for exe in [powershell_exe(&dir), dism_exe(&dir)] {
            let p = std::path::Path::new(&exe);
            assert!(p.is_absolute() && p.is_file(), "{exe}");
        }
    }

    /// The real call, on this PC (Windows only): it answers without elevation.
    #[cfg(windows)]
    #[test]
    fn whp_answers_without_elevation() {
        assert_ne!(status(), Whpx::NotWindows);
    }
}
