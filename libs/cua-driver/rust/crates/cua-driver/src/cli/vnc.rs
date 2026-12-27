// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver permissions vnc`: approve Cua Driver's macOS permission prompts
//! through the Mac's Screen Sharing (VNC) server, for a Mac nobody is sitting
//! at. "Operator-authorized hosts" in the skill's MACOS.md says when this may
//! be used.

use super::args::VncCommand;
use crate::vnc::{Credentials, RfbClient};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

const TIMEOUT: Duration = Duration::from_secs(30);

pub(super) fn run(server: Option<String>, command: VncCommand) {
    if let Err(message) = execute(server, command) {
        eprintln!("cua-driver permissions vnc: {message}");
        super::exit(1);
    }
}

fn execute(server: Option<String>, command: VncCommand) -> Result<(), String> {
    let server = server
        .or_else(|| std::env::var("CUA_VNC_SERVER").ok())
        .filter(|server| !server.trim().is_empty())
        .ok_or("set CUA_VNC_SERVER or pass --server <host[:port]>")?;
    match command {
        VncCommand::Shot { out } => {
            let frame = connect(&server)?.screenshot().map_err(|e| e.to_string())?;
            let png = frame.to_png().map_err(|e| e.to_string())?;
            let out_name = out.display();
            write_private(&out, &png).map_err(|e| format!("cannot write {out_name}: {e}"))?;
            println!(
                "Saved the {}x{} screen of {server} to {out_name}. Click coordinates are pixels in this image.",
                frame.width, frame.height
            );
        }
        VncCommand::Click { x, y, label } => {
            let entry = format!("{server} click {x},{y} {label}");
            send_logged(&server, &entry, |client| client.click(x, y))?;
            println!("Clicked ({x}, {y}) on {server}: {label}");
        }
        VncCommand::TypeEnv { name } => {
            let text =
                secret(&name).ok_or_else(|| format!("environment variable {name} is not set"))?;
            let entry = format!("{server} type ${name} (value not logged)");
            send_logged(&server, &entry, |client| client.type_line(&text))?;
            println!("Typed ${name} and Return on {server}.");
        }
    }
    Ok(())
}

fn secret(name: &str) -> Option<Zeroizing<String>> {
    std::env::var(name).ok().map(Zeroizing::new)
}

fn connect(server: &str) -> Result<RfbClient<std::net::TcpStream>, String> {
    let credentials = Credentials {
        username: secret("CUA_VNC_USER"),
        password: secret("CUA_VNC_PASSWORD"),
    };
    RfbClient::connect(server, &credentials, TIMEOUT).map_err(|e| e.to_string())
}

/// Send input that is already in the approval log. The log opens before the
/// connection, so an unwritable log stops the input.
fn send_logged(
    server: &str,
    entry: &str,
    send: impl FnOnce(&mut RfbClient<std::net::TcpStream>) -> crate::vnc::Result<()>,
) -> Result<(), String> {
    let mut log = ApprovalLog::open()?;
    let mut client = connect(server)?;
    log.record(entry)?;
    send(&mut client).map_err(|error| {
        if let Err(log_error) = log.record(&format!("{server} failed: {error}")) {
            eprintln!("warning: {log_error}");
        }
        error.to_string()
    })
}

/// The append-only log of every click and typed variable.
struct ApprovalLog {
    path: PathBuf,
    file: File,
}

impl ApprovalLog {
    fn open() -> Result<Self, String> {
        let home = || std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
        let path = std::env::var_os("CUA_VNC_LOG")
            .map(PathBuf::from)
            .or_else(|| Some(Path::new(&home()?).join(".cache/cua-driver/vnc-approvals.log")))
            .ok_or("no home directory for the approval log; set CUA_VNC_LOG")?;
        path.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| open_private(OpenOptions::new().append(true).create(true), &path))
            .map_err(|error| format!("cannot open the approval log {}: {error}", path.display()))
            .map(|file| Self { path, file })
    }

    fn record(&mut self, entry: &str) -> Result<(), String> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|now| cua_driver_core::timestamp::unix_secs_to_rfc3339(now.as_secs() as i64))
            .unwrap_or_default();
        self.file
            .write_all(format!("{now} {entry}\n").as_bytes())
            .map_err(|error| {
                let path = self.path.display();
                format!("cannot write the approval log {path}: {error}")
            })
    }
}

/// A screenshot shows the whole screen, so only its owner may read it.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    open_private(&mut options, path)?.write_all(bytes)
}

/// Open an owner-only file. The creation mode does not apply to an existing
/// file, so that is restricted too, before anything is written to it.
fn open_private(options: &mut OpenOptions, path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(options, 0o600);
    let file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    #[cfg(windows)]
    restrict_to_owner(path).map_err(|error| std::io::Error::other(format!("{error:#}")))?;
    Ok(file)
}

/// The Windows counterpart of mode 0600: only this user, SYSTEM and
/// Administrators, and nothing inherited from the directory.
#[cfg(windows)]
fn restrict_to_owner(path: &Path) -> anyhow::Result<()> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        SetFileSecurityW, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR,
    };
    let sid = cua_driver_core::ipc::lanes::process_user_sid(None)?;
    let sddl = HSTRING::from(format!("D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)"));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: both strings outlive their calls. The descriptor is allocated by
    // the conversion and freed once, after its last use.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &sddl,
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let applied = SetFileSecurityW(
            &HSTRING::from(path),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        )
        .ok();
        LocalFree(Some(HLOCAL(descriptor.0)));
        Ok(applied?)
    }
}
