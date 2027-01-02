// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-vnc`: approve Cua Driver's macOS permission prompts through the Mac's
//! Screen Sharing (VNC) server, for a test Mac nobody is sitting at. Never
//! shipped. Use it only with the owner's authorization.

use clap::{Parser, Subcommand};
use rfb::{Credentials, RfbClient};
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

mod rfb;

/// Approve macOS permission prompts through a Mac's Screen Sharing server.
///
/// Run `cua-driver permissions grant` on the Mac to raise the prompts, approve
/// each one from screenshots, then check with `cua-driver permissions status`.
///
/// Credentials come only from the environment: CUA_VNC_USER and
/// CUA_VNC_PASSWORD for a macOS account, or CUA_VNC_PASSWORD alone for a VNC
/// password. Each click and typed variable is logged to $CUA_VNC_LOG, default
/// ~/.cache/cua-driver/vnc-approvals.log, before it is sent; an unwritable log
/// stops it.
///
/// VNC encrypts only the macOS account credentials, not the session:
/// screenshots and typed text cross the network in the clear. Reach a remote
/// Mac through an SSH tunnel or a network you trust.
#[derive(Debug, Parser)]
#[command(name = "cua-vnc")]
struct Cli {
    /// The Mac's Screen Sharing server, host[:port]. Default $CUA_VNC_SERVER,
    /// port 5900.
    #[arg(long, global = true, value_name = "HOST")]
    server: Option<String>,
    #[command(subcommand)]
    command: VncCommand,
}

#[derive(Debug, Subcommand)]
enum VncCommand {
    /// Save a PNG of the whole screen, readable only by you.
    Shot {
        /// PNG path to write.
        out: PathBuf,
    },
    /// Click at a pixel of the screenshot and log what the click approves.
    Click {
        /// Pixel column in the screenshot.
        x: u16,
        /// Pixel row in the screenshot.
        y: u16,
        /// What the click approves, such as 'CuaDriver: Accessibility'.
        #[arg(long, value_name = "TEXT", value_parser = not_blank)]
        label: String,
    },
    /// Type the value of an environment variable, then press Return. The value
    /// is never printed or logged.
    TypeEnv {
        /// Environment variable that holds the text.
        name: String,
    },
}

fn not_blank(text: &str) -> Result<String, &'static str> {
    let named = !text.trim().is_empty();
    named.then(|| text.to_owned()).ok_or("name the prompt")
}

const TIMEOUT: Duration = Duration::from_secs(30);

fn main() {
    let cli = Cli::parse();
    if let Err(message) = execute(cli.server, cli.command) {
        eprintln!("cua-vnc: {message}");
        std::process::exit(1);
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
    send: impl FnOnce(&mut RfbClient<std::net::TcpStream>) -> rfb::Result<()>,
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
    restrict_to_owner(path).map_err(|error| std::io::Error::other(format!("{error}")))?;
    Ok(file)
}

/// The Windows counterpart of mode 0600: only this user, SYSTEM and
/// Administrators, and nothing inherited from the directory.
#[cfg(windows)]
fn restrict_to_owner(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_needs_a_label_and_a_password_never_takes_an_argument() {
        let parse = |line: &str| Cli::try_parse_from(line.split_whitespace());
        for line in [
            "cua-vnc shot s.png --server mac:5901",
            "cua-vnc --server mac click 10 20 --label=Accessibility",
            "cua-vnc type-env VM_PASSWORD",
        ] {
            assert!(parse(line).is_ok(), "{line}");
        }
        for line in [
            "cua-vnc",
            "cua-vnc paste x",
            "cua-vnc shot",
            "cua-vnc shot s.png --label x",
            "cua-vnc shot s.png --password x",
            "cua-vnc click 1 2",
            "cua-vnc click 1 2 --label=",
            "cua-vnc click 1 -2 --label x",
            "cua-vnc click 1 65536 --label x",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }
}
