// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Hardened git/kubectl-style plugin dispatch (`cua <subcmd>` -> `cua-<subcmd>`)
//! and two-release deprecated forwarding for legacy Cua Spaces commands.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::{CliError, Result};

/// Built-in command names and aliases that never fall through to plugin dispatch.
pub const BUILTIN_COMMANDS: &[&str] = &[
    "login", "create", "ls", "list", "ps", "fork", "ssh", "exec", "view", "vnc", "snapshot", "rm",
    "destroy", "mcp", "help",
];

/// The 42 non-overlapping visible legacy commands plus 4 aliases (`sb`, `traj`, `img`, `drive`)
/// forwarded to `cua-spaces` with a stderr deprecation warning in `1.0.x` and `1.1.x`.
/// `spaces` dispatches directly to the `cua-spaces` plugin without a warning.
pub const LEGACY_FORWARD_COMMANDS: &[&str] = &[
    "auth",
    "connect",
    "agents",
    "share",
    "agent",
    "sandbox",
    "sb",
    "config",
    "viewer",
    "do",
    "do-host-consent",
    "join",
    "thread",
    "skills",
    "trajectory",
    "traj",
    "build",
    "network",
    "hotspot",
    "mesh",
    "experiments",
    "image",
    "img",
    "images",
    "spacesd",
    "daemon",
    "runtime",
    "compat",
    "cache",
    "doctor",
    "run",
    "jobs",
    "computers",
    "host",
    "cloud",
    "devices",
    "team",
    "ci",
    "usage",
    "connections",
    "teleport",
    "keyvault",
    "volume",
    "drive",
    "telemetry",
    "bench",
];

pub const LINUX_SPACES_FALLBACK: &str = "/opt/Cua Spaces/resources/native/cua";
pub const MACOS_SPACES_FALLBACK: &str = "/Applications/Cua Spaces.app/Contents/MacOS/cua";

/// AppImage type-2 magic bytes located at byte offset 8 of the ELF file.
const APPIMAGE_MAGIC_OFFSET: usize = 8;
const APPIMAGE_MAGIC: [u8; 3] = [b'A', b'I', 0x02];

/// Validate a plugin subcommand name (`^[a-z0-9][a-z0-9-]{0,62}$`).
pub fn is_valid_subcommand(subcmd: &str) -> bool {
    let bytes = subcmd.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Return true if `cmd` is one of the 46 legacy commands forwarded to `cua-spaces`.
pub fn is_legacy_forward(cmd: &str) -> bool {
    LEGACY_FORWARD_COMMANDS.contains(&cmd)
}

/// Format the stderr-only deprecation warning for a legacy command.
pub fn deprecation_warning(cmd: &str) -> String {
    format!(
        "warning: 'cua {cmd}' is deprecated and will be removed in cua 1.2.0; run 'cua-spaces {cmd}' (or 'cua spaces {cmd}')."
    )
}

/// Format the stderr-only legacy MCP guidance message.
pub fn legacy_mcp_hint() -> &'static str {
    "'cua mcp' connects to Cua Cloud. For legacy Cua Spaces MCP, run 'cua-spaces mcp' (or 'cua spaces mcp')."
}

/// Return true if `path` carries the AppImage type-2 signature (`AI\x02` at offset 8).
pub fn is_appimage(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; APPIMAGE_MAGIC_OFFSET + APPIMAGE_MAGIC.len()];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    header[APPIMAGE_MAGIC_OFFSET..] == APPIMAGE_MAGIC
}

/// Return true if `path` (or its resolved symlink target) sits inside an Electron GUI bundle
/// (`resources/native/cua` or `resources/app.asar` beside the binary).
pub fn is_electron_gui_binary(path: &Path) -> bool {
    let mut dirs = Vec::new();
    if let Some(parent) = path.parent() {
        dirs.push(parent.to_path_buf());
    }
    if let Ok(canon) = fs::canonicalize(path)
        && let Some(parent) = canon.parent()
        && !dirs.iter().any(|d| d == parent)
    {
        dirs.push(parent.to_path_buf());
    }
    dirs.into_iter().any(|dir| {
        dir.join("resources/native/cua").exists() || dir.join("resources/app.asar").exists()
    })
}

/// Options controlling plugin resolution (parameterized for cross-platform unit testing).
#[derive(Debug, Clone, Copy)]
pub struct LookupOptions<'a> {
    pub windows_mode: bool,
    pub linux_spaces_guard: bool,
    pub spaces_fallbacks: &'a [&'a Path],
}

impl LookupOptions<'static> {
    pub fn host() -> Self {
        #[cfg(target_os = "linux")]
        static FALLBACKS: &[&str] = &[LINUX_SPACES_FALLBACK];
        #[cfg(target_os = "macos")]
        static FALLBACKS: &[&str] = &[MACOS_SPACES_FALLBACK];
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        static FALLBACKS: &[&str] = &[];

        let _ = FALLBACKS;
        Self {
            windows_mode: cfg!(windows),
            linux_spaces_guard: cfg!(target_os = "linux"),
            spaces_fallbacks: host_spaces_fallbacks(),
        }
    }
}

fn host_spaces_fallbacks() -> &'static [&'static Path] {
    #[cfg(target_os = "linux")]
    {
        static LIST: std::sync::OnceLock<Vec<&'static Path>> = std::sync::OnceLock::new();
        LIST.get_or_init(|| vec![Path::new(LINUX_SPACES_FALLBACK)])
    }
    #[cfg(target_os = "macos")]
    {
        static LIST: std::sync::OnceLock<Vec<&'static Path>> = std::sync::OnceLock::new();
        LIST.get_or_init(|| vec![Path::new(MACOS_SPACES_FALLBACK)])
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        &[]
    }
}

/// Resolve `cua-<subcmd>` from `path_env`, skipping empty and relative entries.
/// On Windows mode, only `cua-<subcmd>.exe` is accepted (never `.cmd` or `.bat`).
/// On Linux when resolving `spaces`, AppImage and Electron GUI binaries are skipped
/// before trying `opts.spaces_fallbacks`.
pub fn resolve_plugin(
    subcmd: &str,
    path_env: Option<&OsStr>,
    opts: LookupOptions<'_>,
) -> Option<PathBuf> {
    if !is_valid_subcommand(subcmd) {
        return None;
    }
    let file_name = if opts.windows_mode {
        format!("cua-{subcmd}.exe")
    } else {
        format!("cua-{subcmd}")
    };

    if let Some(raw_path) = path_env {
        for segment in std::env::split_paths(raw_path) {
            if segment.as_os_str().is_empty() || !segment.is_absolute() {
                continue;
            }
            let candidate = segment.join(&file_name);
            if !is_executable_file(&candidate, opts.windows_mode) {
                continue;
            }
            if opts.linux_spaces_guard && subcmd == "spaces" && is_gui_spaces_binary(&candidate) {
                continue;
            }
            return Some(candidate);
        }
    }

    if subcmd == "spaces" {
        for fallback in opts.spaces_fallbacks {
            if !fallback.is_absolute() {
                continue;
            }
            if !is_executable_file(fallback, opts.windows_mode) {
                continue;
            }
            if opts.linux_spaces_guard && is_appimage(fallback) {
                continue;
            }
            return Some(fallback.to_path_buf());
        }
    }

    None
}

fn is_gui_spaces_binary(candidate: &Path) -> bool {
    is_appimage(candidate) || is_electron_gui_binary(candidate)
}

fn is_executable_file(path: &Path, windows_mode: bool) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if windows_mode {
        return path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Dispatch an external or legacy subcommand, passing `args` verbatim without injecting
/// any keychain- or file-fetched Cua Cloud credentials into the child environment.
pub fn dispatch_external(subcmd: &str, trailing_args: &[OsString]) -> Result<i32> {
    if subcmd == "serve-mcp" {
        return Err(CliError::InvalidArg(legacy_mcp_hint().to_string()));
    }

    if is_legacy_forward(subcmd) {
        let suppress = std::env::var("CUA_NO_DEPRECATION_WARNINGS")
            .ok()
            .is_some_and(|v| v == "1");
        if !suppress {
            eprintln!("{}", deprecation_warning(subcmd));
        }
        let path_env = std::env::var_os("PATH");
        let binary = resolve_plugin("spaces", path_env.as_deref(), LookupOptions::host())
            .ok_or_else(|| {
                CliError::MissingPlugin(format!(
                    "cua-spaces is required to run 'cua {subcmd}'; install Cua Spaces from https://cua.ai"
                ))
            })?;
        let mut forward_args = Vec::with_capacity(1 + trailing_args.len());
        forward_args.push(OsString::from(subcmd));
        forward_args.extend(trailing_args.iter().cloned());
        return exec_binary(&binary, &forward_args);
    }

    if !is_valid_subcommand(subcmd) {
        return Err(CliError::InvalidArg(format!(
            "invalid command '{subcmd}': must match ^[a-z0-9][a-z0-9-]{{0,62}}$"
        )));
    }

    let path_env = std::env::var_os("PATH");
    let binary =
        resolve_plugin(subcmd, path_env.as_deref(), LookupOptions::host()).ok_or_else(|| {
            CliError::MissingPlugin(format!(
                "unknown command '{subcmd}' (no executable 'cua-{subcmd}' found in PATH)"
            ))
        })?;
    exec_binary(&binary, trailing_args)
}

/// Replace the current process on Unix via `execv` (never `execvp`), or spawn and wait
/// on Windows. Preserves the caller's original environment without adding credentials.
pub fn exec_binary(binary: &Path, args: &[OsString]) -> Result<i32> {
    if !binary.is_absolute() {
        return Err(CliError::General(format!(
            "refusing to execute non-absolute plugin path: {}",
            binary.display()
        )));
    }
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let c_path = CString::new(binary.as_os_str().as_bytes()).map_err(|_| {
            CliError::InvalidArg("plugin path contains an interior NUL byte".to_string())
        })?;
        let mut c_args = Vec::with_capacity(args.len() + 2);
        c_args.push(c_path.clone());
        for arg in args {
            let c_arg = CString::new(arg.as_os_str().as_bytes()).map_err(|_| {
                CliError::InvalidArg("plugin argument contains an interior NUL byte".to_string())
            })?;
            c_args.push(c_arg);
        }
        let mut ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());

        // SAFETY: `c_path` and every entry in `c_args` are NUL-terminated and live until
        // `execv` returns (or replaces the process image); `ptrs` is NULL-terminated.
        // We call `execv` explicitly (never `execvp`) with an absolute path and inherit
        // `environ` unmodified.
        unsafe {
            libc::execv(c_path.as_ptr(), ptrs.as_ptr());
        }
        let err = std::io::Error::last_os_error();
        Err(CliError::General(format!(
            "failed to execute {}: {err}",
            binary.display()
        )))
    }

    #[cfg(windows)]
    {
        let status = std::process::Command::new(binary)
            .args(args)
            .status()
            .map_err(|e| {
                CliError::General(format!("failed to execute {}: {e}", binary.display()))
            })?;
        Ok(status.code().unwrap_or(1))
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = args;
        Err(CliError::General(
            "plugin execution is not supported on this platform".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_exec(path: &Path, contents: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = File::create(path).unwrap();
        f.write_all(contents).unwrap();
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn legacy_forward_table_has_exact_46_entries_and_excludes_builtins_and_spaces() {
        assert_eq!(LEGACY_FORWARD_COMMANDS.len(), 46);
        let unique: std::collections::BTreeSet<&str> =
            LEGACY_FORWARD_COMMANDS.iter().copied().collect();
        assert_eq!(unique.len(), 46);
        for cmd in LEGACY_FORWARD_COMMANDS {
            assert!(
                !BUILTIN_COMMANDS.contains(cmd),
                "legacy entry '{cmd}' collides with built-in"
            );
            assert_ne!(*cmd, "spaces");
            assert_ne!(*cmd, "mcp");
            assert_ne!(*cmd, "serve-mcp");
        }
        for alias in ["sb", "traj", "img", "drive"] {
            assert!(is_legacy_forward(alias));
        }
    }

    #[test]
    fn subcommand_validation_rejects_traversal_and_bad_chars() {
        assert!(is_valid_subcommand("driver"));
        assert!(is_valid_subcommand("spaces"));
        assert!(is_valid_subcommand("my-plugin-2"));
        assert!(!is_valid_subcommand(""));
        assert!(!is_valid_subcommand("-bad"));
        assert!(!is_valid_subcommand("../evil"));
        assert!(!is_valid_subcommand("a/b"));
        assert!(!is_valid_subcommand(r"a\b"));
        assert!(!is_valid_subcommand("a\0b"));
        assert!(!is_valid_subcommand("Upper"));
        assert!(!is_valid_subcommand(&"a".repeat(64)));
        assert!(is_valid_subcommand(&"a".repeat(63)));
    }

    #[test]
    fn resolve_plugin_skips_empty_and_relative_path_segments() {
        let tmp = tempfile::tempdir().unwrap();
        let good_dir = tmp.path().join("bin");
        let good_bin = good_dir.join("cua-driver");
        make_exec(&good_bin, b"#!/bin/sh\necho ok\n");

        #[cfg(unix)]
        let sep = ":";
        #[cfg(windows)]
        let sep = ";";

        let raw = format!("{sep}.{sep}relative/bin{sep}{}", good_dir.display());
        let opts = LookupOptions {
            windows_mode: false,
            linux_spaces_guard: false,
            spaces_fallbacks: &[],
        };
        let found = resolve_plugin("driver", Some(OsStr::new(&raw)), opts);
        assert_eq!(found, Some(good_bin));
    }

    #[test]
    fn resolve_plugin_windows_accepts_only_exe() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        make_exec(&bin_dir.join("cua-driver.cmd"), b"@echo off\n");
        make_exec(&bin_dir.join("cua-driver.bat"), b"@echo off\n");
        make_exec(&bin_dir.join("cua-driver"), b"sh\n");

        let opts = LookupOptions {
            windows_mode: true,
            linux_spaces_guard: false,
            spaces_fallbacks: &[],
        };
        let path_val = std::env::join_paths([&bin_dir]).unwrap();
        assert_eq!(resolve_plugin("driver", Some(&path_val), opts), None);

        let exe = bin_dir.join("cua-driver.exe");
        make_exec(&exe, b"MZ");
        assert_eq!(resolve_plugin("driver", Some(&path_val), opts), Some(exe));
    }

    #[test]
    fn linux_spaces_guard_skips_appimage_and_electron_gui_and_uses_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let dir1 = tmp.path().join("local-bin");
        let dir2 = tmp.path().join("electron-app");
        let opt_native = tmp.path().join("opt-cua-spaces/resources/native/cua");

        // AppImage: ELF header + `AI\x02` at offset 8.
        let mut appimage_bytes = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
        appimage_bytes.extend_from_slice(&APPIMAGE_MAGIC);
        appimage_bytes.extend_from_slice(&[0u8; 16]);
        let appimage_path = dir1.join("cua-spaces");
        make_exec(&appimage_path, &appimage_bytes);
        assert!(is_appimage(&appimage_path));

        // Electron GUI binary next to resources/app.asar.
        let electron_bin = dir2.join("cua-spaces");
        make_exec(&electron_bin, b"\x7fELF\x02\x01\x01\x00\x00\x00\x00");
        fs::create_dir_all(dir2.join("resources")).unwrap();
        fs::write(dir2.join("resources/app.asar"), b"asar").unwrap();
        assert!(is_electron_gui_binary(&electron_bin));

        // Native fallback binary.
        make_exec(&opt_native, b"\x7fELF\x02\x01\x01\x00\x00\x00\x00");

        let path_val = std::env::join_paths([&dir1, &dir2]).unwrap();
        let fallbacks = [opt_native.as_path()];
        let opts = LookupOptions {
            windows_mode: false,
            linux_spaces_guard: true,
            spaces_fallbacks: &fallbacks,
        };
        assert_eq!(
            resolve_plugin("spaces", Some(&path_val), opts),
            Some(opt_native.clone())
        );

        // Also test symlink in /usr/bin pointing to the Electron GUI binary.
        #[cfg(unix)]
        {
            let usr_bin = tmp.path().join("usr-bin");
            fs::create_dir_all(&usr_bin).unwrap();
            let link = usr_bin.join("cua-spaces");
            std::os::unix::fs::symlink(&electron_bin, &link).unwrap();
            let path_val2 = std::env::join_paths([&usr_bin]).unwrap();
            assert_eq!(
                resolve_plugin("spaces", Some(&path_val2), opts),
                Some(opt_native)
            );
        }
    }

    #[test]
    fn non_spaces_plugin_is_not_blocked_by_linux_spaces_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bin");
        let mut bytes = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
        bytes.extend_from_slice(&APPIMAGE_MAGIC);
        let drv = dir.join("cua-driver");
        make_exec(&drv, &bytes);
        let path_val = std::env::join_paths([&dir]).unwrap();
        let opts = LookupOptions {
            windows_mode: false,
            linux_spaces_guard: true,
            spaces_fallbacks: &[],
        };
        assert_eq!(resolve_plugin("driver", Some(&path_val), opts), Some(drv));
    }

    #[test]
    fn deprecation_warning_matches_contract() {
        assert_eq!(
            deprecation_warning("sandbox"),
            "warning: 'cua sandbox' is deprecated and will be removed in cua 1.2.0; run 'cua-spaces sandbox' (or 'cua spaces sandbox')."
        );
    }
}
