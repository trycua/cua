// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The first-run "Command line" step: put the app's bundled `cua` CLI on
//! PATH. Both Spaces shells run this (the Tauri app through its
//! `installer_*` commands, the SwiftUI app through the cua SDK's
//! `AppCliInstaller`), so the plan they show and the files they write are
//! the same.
//!
//! What the CLI is installed as depends on the build's [`CuaChannel`]:
//! Stable installs `~/.local/bin/cua-spaces` (leaving `~/.local/bin/cua`
//! untouched); Local ("Cua Spaces Local") installs `~/.local/bin/cua-local`
//! and never touches `cua-spaces` or `cua`, so the apps keep their own
//! commands. The bundled file is `cua` in both. Local
//! adds `~/.local/bin` to PATH the way Stable does, only when it is not on
//! PATH already and its line is not in the profile yet.
//!
//! [`CliInstaller::plan`] shows the exact target path before anything is
//! written; [`CliInstaller::install`] writes only after the user consents.
//! Paths and environment are injected, so tests run against temp dirs and
//! fake binaries only.

use std::path::{Path, PathBuf};
#[cfg(feature = "installer")]
use std::process::Stdio;
#[cfg(feature = "installer")]
use std::time::Duration;

/// The build channel that names the installed CLI (re-exported for the
/// shells that build a [`CliInstaller`]).
pub use cua_home::channel::CuaChannel;
use serde::{Deserialize, Serialize};

/// Marker line written above a PATH edit (same text as install.sh).
pub const PATH_MARKER: &str = "# Added by the cua installer";

#[cfg(feature = "installer")]
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

/// File name of the CLI the app bundles (its sidecar) on this OS. Every app
/// ships it as `cua`; what it is installed as depends on the channel
/// ([`installed_cli_file_name`]).
pub fn cli_file_name() -> &'static str {
    if cfg!(windows) { "cua.exe" } else { "cua" }
}

/// File name the CLI is installed under on this OS: `cua-spaces` for Stable,
/// `cua-local` for Local (`.exe` on Windows).
pub fn installed_cli_file_name(channel: CuaChannel) -> String {
    format!(
        "{}{}",
        channel.cli_name(),
        if cfg!(windows) { ".exe" } else { "" }
    )
}

/// The sidecar `cua` next to the app executable, when the bundle has one.
pub fn bundled_cli(exe: &Path) -> Option<PathBuf> {
    let candidate = exe.parent()?.join(cli_file_name());
    candidate.is_file().then_some(candidate)
}

/// Where the GUI installs the CLI: `~/.local/bin` on macOS/Linux (the same
/// place install.sh uses), `%LOCALAPPDATA%\Programs\cua\bin` on Windows.
/// Both channels share the folder (the file name tells them apart).
pub fn default_bin_dir(home: &Path, local_app_data: Option<&Path>) -> PathBuf {
    if cfg!(windows) {
        local_app_data
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.join("AppData").join("Local"))
            .join("Programs")
            .join("cua")
            .join("bin")
    } else {
        home.join(".local").join("bin")
    }
}

/// The shell profile install.sh would edit for `shell` (`$SHELL`).
pub fn profile_for_shell(home: &Path, shell: Option<&str>, xdg_config: Option<&Path>) -> PathBuf {
    let name = shell.and_then(|s| s.rsplit('/').next()).unwrap_or_default();
    match name {
        "zsh" => home.join(".zshrc"),
        "bash" if cfg!(target_os = "macos") => home.join(".bash_profile"),
        "bash" => home.join(".bashrc"),
        "fish" => xdg_config
            .map(Path::to_path_buf)
            .unwrap_or_else(|| home.join(".config"))
            .join("fish")
            .join("config.fish"),
        _ => home.join(".profile"),
    }
}

/// The line that puts `dir` on PATH in `profile`. The profile runs in every
/// new shell, so what is special inside double quotes there is escaped.
pub fn path_line(dir: &Path, profile: &Path) -> String {
    let quoted = |special: &[char]| {
        let mut out = String::new();
        for c in dir.display().to_string().chars() {
            if special.contains(&c) {
                out.push('\\');
            }
            out.push(c);
        }
        out
    };
    if profile.extension().is_some_and(|e| e == "fish") {
        format!("fish_add_path \"{}\"", quoted(&['\\', '"', '$']))
    } else {
        format!("export PATH=\"{}:$PATH\"", quoted(&['\\', '"', '$', '`']))
    }
}

/// Whether `dir` is an entry of a PATH-style string.
pub fn path_contains(path_env: &str, dir: &Path) -> bool {
    std::env::split_paths(path_env).any(|p| p == dir)
}

/// How the CLI lands at its target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InstallMethod {
    /// A symlink into the app bundle: app updates update the CLI too.
    Symlink,
    /// A copy of the bundled binary.
    Copy,
}

/// What the "Install the cua CLI" step shows before asking for consent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliInstallPlan {
    /// The bundled CLI, when this build carries one.
    pub source: Option<String>,
    /// Exact file the CLI is written to.
    pub target: String,
    /// Directory of `target`.
    pub bin_dir: String,
    /// `symlink` or `copy`.
    pub method: Option<InstallMethod>,
    /// Something already exists at `target`.
    pub installed: bool,
    /// `target` resolves to this app's bundled CLI (nothing to do).
    pub up_to_date: bool,
    /// `cua --version` of what is at `target`.
    pub installed_version: Option<String>,
    /// `cua --version` of the bundled CLI.
    pub bundled_version: Option<String>,
    /// Another CLI of the same name found earlier on PATH (it would shadow
    /// `target`).
    pub shadowed_by: Option<String>,
    /// `bin_dir` is already on PATH.
    pub on_path: bool,
    /// Shell profile (or "user PATH" on Windows) the PATH change would edit.
    pub path_profile: Option<String>,
    /// The line that would be added to `path_profile`.
    pub path_line: Option<String>,
    /// A working CLI of this channel already on this machine: `target`, else
    /// the first in the usual install folders or on PATH (a Finder-launched
    /// app's PATH lacks `~/.local/bin`, so the folders are searched too).
    /// Local looks for `cua-local` only: a Stable `cua` is not its CLI.
    #[serde(default)]
    pub found: Option<String>,
}

/// What the user agreed to in the CLI step.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CliInstallRequest {
    /// Also add the bin dir to PATH (edits `path_profile`).
    #[serde(default)]
    pub modify_path: bool,
}

/// Installs the bundled CLI onto PATH. Paths and environment are injected.
#[derive(Clone, Debug)]
#[cfg(feature = "installer")]
pub struct CliInstaller {
    /// The build channel: names the installed CLI (`cua-spaces` or `cua-local`).
    pub channel: CuaChannel,
    pub bundled: Option<PathBuf>,
    pub bin_dir: PathBuf,
    /// Value of PATH used for the on-path / shadow checks.
    pub path_env: String,
    /// Shell profile edited by `modify_path` (non-Windows).
    pub profile: PathBuf,
    /// Symlink rather than copy (stable app location on macOS).
    pub prefer_symlink: bool,
    /// Other folders a `cua` is usually installed in (Homebrew, a root
    /// install.sh), searched with PATH for one already there.
    pub search_dirs: Vec<PathBuf>,
}

#[cfg(feature = "installer")]
impl CliInstaller {
    /// The real machine: sidecar next to `exe`, `$HOME`, `$PATH`, `$SHELL`,
    /// and the channel of this process ([`CuaChannel::current`]; the app
    /// sets `CUA_CHANNEL` before anything starts, and a Local app's own path
    /// says Local too).
    pub fn from_env(exe: &Path) -> Self {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        let shell = std::env::var("SHELL").ok();
        let bundled = bundled_cli(exe);
        Self {
            channel: CuaChannel::current(),
            prefer_symlink: bundled.as_deref().is_some_and(stable_app_location),
            bundled,
            bin_dir: default_bin_dir(&home, local.as_deref()),
            path_env: std::env::var("PATH").unwrap_or_default(),
            profile: profile_for_shell(&home, shell.as_deref(), xdg.as_deref()),
            search_dirs: known_bin_dirs(&home),
        }
    }

    /// A working `cua` CLI already here: `target` when it runs as one (its
    /// `--version` is `installed_version`), else the first in
    /// [`Self::search_dirs`] or on PATH.
    async fn find_installed_on(
        &self,
        target: &Path,
        installed_version: Option<&str>,
        is_linux: bool,
    ) -> Option<String> {
        if installed_version.is_some_and(is_cua_cli) {
            return Some(target.display().to_string());
        }
        let mut seen = vec![target.to_path_buf()];
        let dirs = self
            .search_dirs
            .iter()
            .cloned()
            .chain(std::env::split_paths(&self.path_env));
        for dir in dirs {
            let cli = dir.join(self.installed_name());
            if seen.contains(&cli) || !cli.is_file() || self.is_linux_gui_binary_on(&cli, is_linux)
            {
                continue;
            }
            seen.push(cli.clone());
            if cli_version(&cli).await.as_deref().is_some_and(is_cua_cli) {
                return Some(cli.display().to_string());
            }
        }
        None
    }

    fn is_legacy_appimage_on(&self, path: &Path, is_linux: bool) -> bool {
        is_linux && self.channel == CuaChannel::Stable && is_appimage(path)
    }

    fn is_linux_gui_binary_on(&self, path: &Path, is_linux: bool) -> bool {
        is_linux && self.channel == CuaChannel::Stable && is_linux_gui_binary(path)
    }

    /// The file name the CLI is installed under: `cua-spaces` or `cua-local`.
    pub fn installed_name(&self) -> String {
        installed_cli_file_name(self.channel)
    }

    /// The file the CLI is written to.
    pub fn target(&self) -> PathBuf {
        self.bin_dir.join(self.installed_name())
    }

    fn method(&self) -> InstallMethod {
        if self.prefer_symlink && cfg!(unix) {
            InstallMethod::Symlink
        } else {
            InstallMethod::Copy
        }
    }

    pub async fn plan(&self) -> CliInstallPlan {
        self.plan_with_os(cfg!(target_os = "linux")).await
    }

    async fn plan_with_os(&self, is_linux: bool) -> CliInstallPlan {
        let target = self.target();
        let installed = target.symlink_metadata().is_ok();
        let installed_gui = installed && self.is_linux_gui_binary_on(&target, is_linux);
        let installed_version = if installed && !installed_gui {
            cli_version(&target).await
        } else {
            None
        };
        let bundled_version = match &self.bundled {
            Some(src) => cli_version(src).await,
            None => None,
        };
        // Up to date when `target` is the bundled CLI and runs as it, or
        // when it is a working `cua` that the bundled one would not be
        // newer than (a CLI the user upgraded with install.sh is never
        // replaced by an older app's). Another `cua` there that is not a
        // working one (an old Python cua-cli from `uv tool`, say) or one
        // that no longer starts gets replaced.
        let up_to_date = match (&self.bundled, installed) {
            (Some(src), true) => {
                let runs = installed_version.as_deref().is_some_and(is_cua_cli);
                runs && (same_file(src, &target)
                    || keeps_installed(installed_version.as_deref(), bundled_version.as_deref()))
            }
            _ => false,
        };
        let on_path = path_contains(&self.path_env, &self.bin_dir);
        let shadowed_by = first_on_path(&self.path_env, &self.installed_name())
            .filter(|found| {
                found != &target && !self.bundled.as_ref().is_some_and(|b| same_file(b, found))
            })
            .filter(|_| on_path_before(&self.path_env, &self.bin_dir, &self.installed_name()))
            .map(|p| p.display().to_string());
        let (path_profile, line) = if on_path {
            (None, None)
        } else if cfg!(windows) {
            (
                Some("user PATH".to_string()),
                Some(self.bin_dir.display().to_string()),
            )
        } else {
            (
                Some(self.profile.display().to_string()),
                Some(path_line(&self.bin_dir, &self.profile)),
            )
        };
        let found = self
            .find_installed_on(&target, installed_version.as_deref(), is_linux)
            .await;
        CliInstallPlan {
            found,
            source: self.bundled.as_ref().map(|p| p.display().to_string()),
            target: target.display().to_string(),
            bin_dir: self.bin_dir.display().to_string(),
            method: self.bundled.as_ref().map(|_| self.method()),
            installed,
            up_to_date,
            installed_version,
            bundled_version,
            shadowed_by,
            on_path,
            path_profile,
            path_line: line,
        }
    }

    /// Writes the CLI to [`Self::target`] (atomically replacing what is
    /// there) and, when asked, adds the bin dir to PATH.
    pub async fn install(&self, request: &CliInstallRequest) -> Result<CliInstallPlan, String> {
        self.install_with_os(request, cfg!(target_os = "linux"), None)
            .await
    }

    async fn install_with_os(
        &self,
        request: &CliInstallRequest,
        is_linux: bool,
        desktop_entries: Option<&[PathBuf]>,
    ) -> Result<CliInstallPlan, String> {
        let source = self
            .bundled
            .as_ref()
            .ok_or("this build of Cua Spaces does not bundle the cua CLI")?;
        let target = self.target();
        let installed_appimage =
            target.symlink_metadata().is_ok() && self.is_legacy_appimage_on(&target, is_linux);
        // Never a downgrade: a working `cua` there that the bundled one is
        // not newer than stays as it is.
        if !installed_appimage
            && self
                .keeps_newer_installed_on(source, &target, is_linux)
                .await
        {
            return self.finish_install(request, is_linux).await;
        }
        if installed_appimage {
            let app_dest = target.with_file_name("cua-spaces-app");
            if app_dest.symlink_metadata().is_err() {
                std::fs::rename(&target, &app_dest).map_err(|e| {
                    format!(
                        "cannot move existing AppImage {} to {}: {e}",
                        target.display(),
                        app_dest.display()
                    )
                })?;
            }
            let owned_entries;
            let entries = match desktop_entries {
                Some(entries) => entries,
                None => {
                    owned_entries = linux_desktop_entries_from_env();
                    &owned_entries
                }
            };
            for entry in entries {
                let _ = rewrite_desktop_entry(entry, &target, &app_dest);
            }
        }
        std::fs::create_dir_all(&self.bin_dir)
            .map_err(|e| format!("cannot create {}: {e}", self.bin_dir.display()))?;
        let staging = self
            .bin_dir
            .join(format!(".{}.cua-new", self.installed_name()));
        let _ = std::fs::remove_file(&staging);
        match self.method() {
            InstallMethod::Symlink => {
                #[cfg(unix)]
                std::os::unix::fs::symlink(source, &staging)
                    .map_err(|e| format!("cannot link {}: {e}", staging.display()))?;
            }
            InstallMethod::Copy => {
                std::fs::copy(source, &staging)
                    .map_err(|e| format!("cannot copy the CLI to {}: {e}", staging.display()))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755))
                        .map_err(|e| {
                            format!("cannot mark {} executable: {e}", staging.display())
                        })?;
                }
            }
        }
        std::fs::rename(&staging, &target).map_err(|e| {
            let _ = std::fs::remove_file(&staging);
            format!("cannot install {}: {e}", target.display())
        })?;
        // What is there now must run as this CLI before the app shows it as
        // "the cua command".
        let version = cli_version(&target).await;
        if !version.as_deref().is_some_and(is_cua_cli) {
            return Err(format!(
                "installed {} but it does not run as the cua CLI (`cua --version` printed {})",
                target.display(),
                version
                    .as_deref()
                    .map_or("nothing".into(), |v| format!("{v:?}"))
            ));
        }
        self.finish_install(request, is_linux).await
    }

    /// The CLI is in place: adds the bin dir to PATH when asked, and says
    /// how things are.
    async fn finish_install(
        &self,
        request: &CliInstallRequest,
        is_linux: bool,
    ) -> Result<CliInstallPlan, String> {
        if request.modify_path && !path_contains(&self.path_env, &self.bin_dir) {
            self.add_to_path()?;
        }
        let mut plan = self.plan_with_os(is_linux).await;
        if request.modify_path {
            // The running app's PATH is unchanged; new shells pick it up.
            plan.on_path = true;
            plan.path_profile = None;
            plan.path_line = None;
        }
        Ok(plan)
    }

    /// The `cua` at `target` runs as the cua CLI and `source` would not
    /// upgrade it ([`keeps_installed`]).
    async fn keeps_newer_installed_on(&self, source: &Path, target: &Path, is_linux: bool) -> bool {
        if target.symlink_metadata().is_err()
            || self.is_linux_gui_binary_on(target, is_linux)
            || same_file(source, target)
        {
            return false;
        }
        let installed = cli_version(target).await;
        installed.as_deref().is_some_and(is_cua_cli)
            && keeps_installed(installed.as_deref(), cli_version(source).await.as_deref())
    }

    fn add_to_path(&self) -> Result<(), String> {
        if cfg!(windows) {
            return add_to_windows_user_path(&self.bin_dir);
        }
        let line = path_line(&self.bin_dir, &self.profile);
        append_to_profile(&self.profile, &line).map_err(|e| {
            format!(
                "cannot add {} to PATH in {}, which was left as it is: {e}",
                self.bin_dir.display(),
                self.profile.display()
            )
        })
    }
}

/// Adds `line` under [`PATH_MARKER`] to the shell profile at `profile`
/// unless it is there already. The profile is the user's own file: it is
/// handled as bytes, so a line in any encoding is kept, and only a missing
/// one is empty. One that cannot be read is an error.
#[cfg(feature = "installer")]
fn append_to_profile(profile: &Path, line: &str) -> std::io::Result<()> {
    let file = profile_target(profile)?;
    let mut body = match std::fs::read(&file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    if body
        .split(|b| *b == b'\n')
        .any(|l| l.trim_ascii() == line.as_bytes())
    {
        return Ok(());
    }
    if !body.is_empty() && !body.ends_with(b"\n") {
        body.push(b'\n');
    }
    body.extend_from_slice(format!("\n{PATH_MARKER}\n{line}\n").as_bytes());
    replace_profile(&file, &body)
}

/// The file `profile` names: where it points when it is a symlink (dotfile
/// managers), so replacing the file keeps the link. A link to nothing (an
/// unmounted disk) is an error, not an empty profile.
#[cfg(feature = "installer")]
fn profile_target(profile: &Path) -> std::io::Result<PathBuf> {
    match std::fs::symlink_metadata(profile) {
        Ok(m) if m.file_type().is_symlink() => std::fs::canonicalize(profile),
        Ok(_) => Ok(profile.to_path_buf()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(profile.to_path_buf()),
        Err(e) => Err(e),
    }
}

/// Replaces the file at `path` with `data` in one step: a synced temporary
/// file beside it is renamed over it, so a crash or a full disk leaves the
/// old contents or the new ones, never a cut-off file. An existing file
/// keeps its permissions and owner; a read-only one is refused.
#[cfg(feature = "installer")]
fn replace_profile(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let old = match std::fs::metadata(path) {
        Ok(m) if m.permissions().readonly() => {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "the file is read-only",
            ));
        }
        Ok(m) => Some(m),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let (file, tmp) = create_beside(path, dir, old.is_some())?;
    let written = write_as(file, data, old.as_ref()).and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // Makes the rename itself durable. The new file is already in place, so
    // a file system that cannot sync a directory is no failure.
    #[cfg(unix)]
    let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

/// A new temporary file in `dir` for `path`: created exclusively, so nothing
/// already at the name (a planted link, another run's file) is opened.
/// `private`: the owner's alone until it gets the old file's permissions.
#[cfg(feature = "installer")]
fn create_beside(
    path: &Path,
    dir: &Path,
    private: bool,
) -> std::io::Result<(std::fs::File, PathBuf)> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut n = 0;
    loop {
        let tmp = dir.join(format!(".{name}.cua-{}-{n}.tmp", std::process::id()));
        match opts.open(&tmp) {
            Ok(file) => return Ok((file, tmp)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            Err(e) => return Err(e),
        }
    }
}

/// Writes and syncs `data`, with the owner and permissions of `old`.
#[cfg(feature = "installer")]
fn write_as(
    mut file: std::fs::File,
    data: &[u8],
    old: Option<&std::fs::Metadata>,
) -> std::io::Result<()> {
    use std::io::Write;
    file.write_all(data)?;
    if let Some(old) = old {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, fchown};
            let new = file.metadata()?;
            if (old.uid(), old.gid()) != (new.uid(), new.gid()) {
                fchown(&file, Some(old.uid()), Some(old.gid()))?;
            }
        }
        file.set_permissions(old.permissions())?;
    }
    file.sync_all()
}

/// A program Windows ships in its system directory (`relative` to it, for
/// example `reg.exe`), by full path. A bare name would be looked up beside
/// the app, in the current directory and on `PATH`, where another program
/// can take its place. The directory comes from the system, not from the
/// environment, which whoever starts the app controls.
#[cfg(all(windows, feature = "installer"))]
pub fn windows_system_program(relative: &str) -> Result<PathBuf, String> {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }
    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: `buf` is writable for the length passed.
        let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if len == 0 {
            return Err(format!(
                "cannot find the Windows system directory: {}",
                std::io::Error::last_os_error()
            ));
        }
        // Longer than the buffer: `len` is the size it needs.
        if len >= buf.len() {
            buf.resize(len + 1, 0);
            continue;
        }
        let dir = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
        return program_in(&dir, relative);
    }
}

/// The program at `relative` in the system directory `dir`: only a file
/// that is there, by its absolute path, and nothing outside `dir`.
#[cfg(all(any(windows, test), feature = "installer"))]
fn program_in(dir: &Path, relative: &str) -> Result<PathBuf, String> {
    let inside = !relative.is_empty()
        && Path::new(relative)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    let program = dir.join(relative);
    if dir.is_absolute() && inside && program.is_file() {
        Ok(program)
    } else {
        Err(format!("{} is not a system program", program.display()))
    }
}

#[cfg(all(windows, feature = "installer"))]
fn add_to_windows_user_path(dir: &Path) -> Result<(), String> {
    // HKCU\Environment Path through .NET, which also broadcasts the change.
    // The directory goes in as a variable, never as script text: PowerShell
    // ends a quoted string at typographic quotes too.
    const SCRIPT: &str = "$d=$env:CUA_PATH_DIR; $p=[Environment]::GetEnvironmentVariable('Path','User'); \
         $parts=@(if($p){$p -split ';' | ? { $_ }}); \
         if($parts -notcontains $d){[Environment]::SetEnvironmentVariable('Path',(($parts+$d) -join ';'),'User')}";
    let mut cmd = std::process::Command::new(windows_system_program(
        r"WindowsPowerShell\v1.0\powershell.exe",
    )?);
    // CREATE_NO_WINDOW: the app has no console, so PowerShell would open one (#7641).
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000);
    let status = cmd
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .env("CUA_PATH_DIR", dir)
        .status()
        .map_err(|e| format!("cannot run powershell: {e}"))?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| "could not update the user PATH".to_string())
}

#[cfg(all(not(windows), feature = "installer"))]
fn add_to_windows_user_path(_dir: &Path) -> Result<(), String> {
    Err("not Windows".into())
}

/// App locations that survive relaunches (not a mounted dmg or App
/// Translocation, not an AppImage's mount), where a symlink into the bundle
/// stays valid: app updates update the CLI too, and removing the app takes
/// it away, as dragging the Swift app to the Trash does.
pub fn stable_app_location(cli: &Path) -> bool {
    if cfg!(target_os = "linux") {
        return linux_package_location(cli);
    }
    if !cfg!(target_os = "macos") {
        return false;
    }
    let s = cli.display().to_string();
    let in_apps = s.starts_with("/Applications/")
        || std::env::var_os("HOME")
            .map(|h| s.starts_with(&format!("{}/Applications/", PathBuf::from(h).display())))
            .unwrap_or(false);
    in_apps && !s.contains("/AppTranslocation/")
}

/// A Linux package's install tree (the `.deb`'s `/opt/Cua Spaces`, or a
/// distribution's `/usr`): root-owned and replaced in place by upgrades.
pub fn linux_package_location(cli: &Path) -> bool {
    cli.is_absolute() && (cli.starts_with("/opt") || cli.starts_with("/usr"))
}

/// Whether `path` carries the type-2 AppImage magic bytes (`AI\x02`) at offset 8.
/// Checks that `path` resolves to a regular file first so it never blocks on
/// FIFOs or other special files.
#[cfg(feature = "installer")]
fn is_appimage(path: &Path) -> bool {
    use std::io::Read;
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = [0u8; 11];
    file.read_exact(&mut header).is_ok() && &header[8..11] == b"AI\x02"
}

#[cfg(feature = "installer")]
fn points_to_linux_gui_executable(path: &Path) -> bool {
    let mut components = path.components().rev();
    let Some(file) = components.next().and_then(|c| c.as_os_str().to_str()) else {
        return false;
    };
    let Some(parent) = components.next().and_then(|c| c.as_os_str().to_str()) else {
        return false;
    };
    parent == "Cua Spaces" && matches!(file, "cua-spaces" | "cua-spaces-app")
}

#[cfg(feature = "installer")]
fn is_linux_gui_symlink(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    if std::fs::read_link(path).is_ok_and(|t| points_to_linux_gui_executable(&t)) {
        return true;
    }
    std::fs::canonicalize(path).is_ok_and(|t| points_to_linux_gui_executable(&t))
}

/// Whether `path` is a Cua Spaces Linux GUI binary (a type-2 AppImage or a
/// symlink resolving into `.../Cua Spaces/cua-spaces` or
/// `.../Cua Spaces/cua-spaces-app`), not the CLI.
#[cfg(feature = "installer")]
fn is_linux_gui_binary(path: &Path) -> bool {
    is_linux_gui_symlink(path) || is_appimage(path)
}

#[cfg(feature = "installer")]
fn linux_desktop_entries(
    home: Option<&Path>,
    xdg_data: Option<&Path>,
    xdg_config: Option<&Path>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(data) = xdg_data
        .map(Path::to_path_buf)
        .or_else(|| home.map(|h| h.join(".local").join("share")))
    {
        out.push(data.join("applications").join("cua-spaces.desktop"));
    }
    if let Some(config) = xdg_config
        .map(Path::to_path_buf)
        .or_else(|| home.map(|h| h.join(".config")))
    {
        let autostart = config.join("autostart").join("cua-spaces.desktop");
        if !out.contains(&autostart) {
            out.push(autostart);
        }
    }
    out
}

#[cfg(feature = "installer")]
fn linux_desktop_entries_from_env() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let xdg_data = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let xdg_config = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    linux_desktop_entries(home.as_deref(), xdg_data.as_deref(), xdg_config.as_deref())
}

#[cfg(feature = "installer")]
fn rewrite_desktop_key_line(line: &str, key: &str, old: &str, new: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?;
    let quoted_old = format!("\"{old}\"");
    if let Some(after) = rest
        .strip_prefix(&quoted_old)
        .filter(|a| a.is_empty() || a.starts_with([' ', '\t']))
    {
        return Some(format!("{key}\"{new}\"{after}"));
    }
    if let Some(after) = rest
        .strip_prefix(old)
        .filter(|a| a.is_empty() || a.starts_with([' ', '\t']))
    {
        return Some(format!("{key}{new}{after}"));
    }
    None
}

#[cfg(feature = "installer")]
fn rewrite_desktop_entry_content(content: &str, old: &str, new: &str) -> Option<String> {
    let mut out = String::with_capacity(content.len());
    let mut changed = false;
    for raw_line in content.split_inclusive('\n') {
        let (body, eol) = if let Some(b) = raw_line.strip_suffix("\r\n") {
            (b, "\r\n")
        } else if let Some(b) = raw_line.strip_suffix('\n') {
            (b, "\n")
        } else {
            (raw_line, "")
        };
        if let Some(rewritten) = rewrite_desktop_key_line(body, "Exec=", old, new)
            .or_else(|| rewrite_desktop_key_line(body, "TryExec=", old, new))
        {
            out.push_str(&rewritten);
            changed = true;
        } else {
            out.push_str(body);
        }
        out.push_str(eol);
    }
    changed.then_some(out)
}

#[cfg(feature = "installer")]
fn rewrite_desktop_entry(entry: &Path, old_app: &Path, new_app: &Path) -> std::io::Result<()> {
    if !std::fs::symlink_metadata(entry).is_ok_and(|m| m.is_file()) {
        return Ok(());
    }
    let old = old_app.to_str().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "non-UTF-8 old path")
    })?;
    let new = new_app.to_str().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "non-UTF-8 new path")
    })?;
    let content = std::fs::read_to_string(entry)?;
    let Some(updated) = rewrite_desktop_entry_content(&content, old, new) else {
        return Ok(());
    };
    replace_profile(entry, updated.as_bytes())
}

#[cfg(feature = "installer")]
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) if x == y => true,
        _ => match (std::fs::read(a), std::fs::read(b)) {
            (Ok(x), Ok(y)) => x == y,
            _ => false,
        },
    }
}

/// Where a `cua` is usually installed besides the GUI's own target:
/// Homebrew and a root install.sh's `/usr/local/bin` (not on Windows).
pub fn known_bin_dirs(home: &Path) -> Vec<PathBuf> {
    if cfg!(windows) {
        return vec![];
    }
    vec![
        home.join(".local").join("bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ]
}

/// The first `name` on a PATH-style string.
pub fn first_on_path(path_env: &str, name: &str) -> Option<PathBuf> {
    std::env::split_paths(path_env)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

/// Whether some *other* PATH entry with a CLI file `name` comes before
/// `bin_dir` (or `bin_dir` is not on PATH at all).
#[cfg(feature = "installer")]
fn on_path_before(path_env: &str, bin_dir: &Path, name: &str) -> bool {
    for dir in std::env::split_paths(path_env) {
        if dir == bin_dir {
            return false;
        }
        if dir.join(name).is_file() {
            return true;
        }
    }
    true
}

/// Whether a `cua --version` line is the Rust cua CLI's: `cua <semver>`
/// (an optional suffix such as a build or commit may follow).
pub fn is_cua_cli(version_line: &str) -> bool {
    let mut words = version_line.split_whitespace();
    if words.next() != Some("cua") {
        return false;
    }
    let Some(v) = words.next() else {
        return false;
    };
    let core = v.split(['-', '+']).next().unwrap_or_default();
    let parts: Vec<&str> = core.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether the installed `cua` (its `--version` line) stays because the
/// bundled one (its line) would not be an upgrade: the same version or
/// newer installed, by semver, a dev build counting as older unless it is
/// the same build. A bundled CLI whose version cannot be read never
/// replaces a working one.
pub fn keeps_installed(installed: Option<&str>, bundled: Option<&str>) -> bool {
    let Some(installed) = installed.filter(|v| is_cua_cli(v)) else {
        return false;
    };
    match bundled {
        Some(bundled) => !cua_home::version::bundled_replaces(Some(installed), bundled),
        None => true,
    }
}

/// `ETXTBSY` ("text file busy") on Linux and macOS.
#[cfg(feature = "installer")]
const ETXTBSY: i32 = 26;

/// The most a `--version` may print. Whatever is called `cua` on PATH is
/// asked, so what it prints is not read without a limit.
#[cfg(feature = "installer")]
const VERSION_MAX: u64 = 4096;

/// Runs `cmd` to its end: what it printed, or `None` when it failed or
/// printed more than [`VERSION_MAX`] (it is stopped then).
#[cfg(feature = "installer")]
async fn short_output(cmd: &mut tokio::process::Command) -> std::io::Result<Option<Vec<u8>>> {
    use tokio::io::AsyncReadExt as _;
    let mut child = cmd.spawn()?;
    let mut out = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout.take(VERSION_MAX + 1).read_to_end(&mut out).await?;
    }
    if out.len() as u64 > VERSION_MAX {
        child.kill().await?;
        return Ok(None);
    }
    Ok(child.wait().await?.success().then_some(out))
}

/// `cua --version`, first line, or `None` if it does not run.
#[cfg(feature = "installer")]
pub async fn cli_version(cli: &Path) -> Option<String> {
    // A file just written can be briefly "busy" to exec (ETXTBSY) while a
    // process forked elsewhere still holds its write handle: try again.
    let mut attempt = 0;
    let out = loop {
        let mut cmd = tokio::process::Command::new(cli);
        // No console window from the app on Windows (#7641).
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let run = cmd
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(VERSION_TIMEOUT, short_output(run))
            .await
            .ok()?
        {
            Err(e) if e.raw_os_error() == Some(ETXTBSY) && attempt < 10 => {
                attempt += 1;
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            r => break r.ok()??,
        }
    };
    String::from_utf8_lossy(&out)
        .lines()
        .next()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
}

#[cfg(all(test, feature = "installer"))]
mod tests {
    use super::*;

    #[test]
    fn a_linux_package_links_its_cli_and_an_appimage_copies_it() {
        assert!(linux_package_location(Path::new(
            "/opt/Cua Spaces/resources/native/cua"
        )));
        assert!(linux_package_location(Path::new("/usr/lib/cua-spaces/cua")));
        // An AppImage mounts somewhere new each launch; its CLI is copied.
        assert!(!linux_package_location(Path::new(
            "/tmp/.mount_CuaSpaXYZ/resources/native/cua"
        )));
        assert!(!linux_package_location(Path::new(
            "/home/u/.local/share/cua-spaces/daemon/0.7.2-1/cua"
        )));
        assert!(!linux_package_location(Path::new("/optional/cua")));
        assert!(!linux_package_location(Path::new("opt/cua")));
    }

    #[test]
    fn profiles_and_path_lines() {
        let home = Path::new("/h");
        assert_eq!(
            profile_for_shell(home, Some("/bin/zsh"), None),
            home.join(".zshrc")
        );
        assert_eq!(profile_for_shell(home, None, None), home.join(".profile"));
        assert_eq!(
            profile_for_shell(home, Some("/usr/bin/fish"), Some(Path::new("/x"))),
            Path::new("/x/fish/config.fish")
        );
        assert_eq!(
            path_line(Path::new("/h/.local/bin"), Path::new("/h/.zshrc")),
            "export PATH=\"/h/.local/bin:$PATH\""
        );
        assert_eq!(
            path_line(Path::new("/b"), Path::new("/c/config.fish")),
            "fish_add_path \"/b\""
        );
    }

    #[test]
    fn only_the_rust_cli_version_counts_as_cua() {
        assert!(is_cua_cli("cua 0.4.0"));
        assert!(is_cua_cli("cua 1.2.3-rc.1 (abc123)"));
        assert!(!is_cua_cli("cua-cli 0.1.9"));
        assert!(!is_cua_cli("cua, version 0.1.9"));
        assert!(!is_cua_cli("cua 0.4"));
        assert!(!is_cua_cli("Traceback (most recent call last):"));
        assert!(!is_cua_cli(""));
    }

    #[test]
    fn path_contains_matches_whole_entries() {
        let env = std::env::join_paths(["/usr/bin", "/h/.local/bin"]).unwrap();
        let env = env.to_string_lossy();
        assert!(path_contains(&env, Path::new("/h/.local/bin")));
        assert!(!path_contains(&env, Path::new("/h/.local")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn plans_then_installs_into_a_temp_home_only() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("Cua Spaces.app/Contents/MacOS");
        std::fs::create_dir_all(&app).unwrap();
        let exe = app.join("CuaSpacesMac");
        std::fs::write(&exe, "").unwrap();
        let cua = app.join(cli_file_name());
        std::fs::write(&cua, "#!/bin/sh\necho \"cua 1.2.3\"\n").unwrap();
        std::fs::set_permissions(&cua, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = tmp.path().join("home");
        let cli = CliInstaller {
            channel: CuaChannel::Stable,
            bundled: bundled_cli(&exe),
            bin_dir: default_bin_dir(&home, None),
            path_env: "/usr/bin:/bin".into(),
            profile: profile_for_shell(&home, Some("/bin/zsh"), None),
            prefer_symlink: false,
            search_dirs: vec![],
        };
        let plan = cli.plan().await;
        assert_eq!(
            plan.target,
            home.join(".local/bin/cua-spaces").display().to_string()
        );
        assert_eq!(plan.bundled_version.as_deref(), Some("cua 1.2.3"));
        assert!(!plan.installed && !plan.on_path);
        assert!(!home.exists(), "planning writes nothing");
        let done = cli
            .install(&CliInstallRequest { modify_path: true })
            .await
            .unwrap();
        assert!(done.installed && done.up_to_date && done.on_path);
        let rc = std::fs::read_to_string(home.join(".zshrc")).unwrap();
        assert!(
            rc.contains(PATH_MARKER) && rc.contains(".local/bin"),
            "{rc}"
        );
        // A foreign CLI at the target (an old Python cua-cli) is not up
        // to date: the next install replaces it.
        std::fs::remove_file(home.join(".local/bin/cua-spaces")).unwrap();
        std::fs::write(
            home.join(".local/bin/cua-spaces"),
            "#!/bin/sh\necho 'cua, version 0.1.9'\n",
        )
        .unwrap();
        std::fs::set_permissions(
            home.join(".local/bin/cua-spaces"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let plan = cli.plan().await;
        assert!(plan.installed && !plan.up_to_date, "{plan:?}");
        assert_eq!(plan.found, None, "an old Python cua-cli is not the cua CLI");
        // install.sh's own copy (the cua CLI, not the app's): found, so the
        // app says it is installed even though it would still offer its own.
        let elsewhere = tmp.path().join("brew/bin");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(
            elsewhere.join("cua-spaces"),
            "#!/bin/sh\necho 'cua 0.4.4'\n",
        )
        .unwrap();
        std::fs::set_permissions(
            elsewhere.join("cua-spaces"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let searching = CliInstaller {
            search_dirs: vec![elsewhere.clone()],
            ..cli.clone()
        };
        let plan = searching.plan().await;
        assert_eq!(
            plan.found,
            Some(elsewhere.join("cua-spaces").display().to_string()),
            "{plan:?}"
        );
        assert!(!plan.up_to_date);
        let done = cli.install(&CliInstallRequest::default()).await.unwrap();
        assert!(done.up_to_date, "{done:?}");
        assert_eq!(done.installed_version.as_deref(), Some("cua 1.2.3"));
        // A bundled CLI that does not run as cua is not reported installed
        // (and never replaces a working one).
        std::fs::write(&cua, "#!/bin/sh\nexit 1\n").unwrap();
        assert!(
            cli.install(&CliInstallRequest::default())
                .await
                .unwrap()
                .up_to_date
        );
        std::fs::remove_file(home.join(".local/bin/cua-spaces")).unwrap();
        assert!(cli.install(&CliInstallRequest::default()).await.is_err());
        // Without a bundled CLI there is nothing to install.
        let none = CliInstaller {
            bundled: None,
            ..cli
        };
        assert!(none.install(&CliInstallRequest::default()).await.is_err());
    }

    #[cfg(unix)]
    fn script(path: &Path, version: &str) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::remove_file(path);
        std::fs::write(path, format!("#!/bin/sh\necho \"{version}\"\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// UL2: an app bundling an older cua never replaces a newer one a user
    /// installed with install.sh; it upgrades an older one, and a dev build
    /// counts as older unless it is the same build.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_app_never_downgrades_the_installed_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("opt/Cua Spaces");
        std::fs::create_dir_all(&app).unwrap();
        let exe = app.join("cua-spaces");
        std::fs::write(&exe, "").unwrap();
        let bundled = app.join(cli_file_name());
        script(&bundled, "cua 0.6.0");
        let home = tmp.path().join("home");
        let cli = CliInstaller {
            channel: CuaChannel::Stable,
            bundled: bundled_cli(&exe),
            bin_dir: default_bin_dir(&home, None),
            path_env: "/usr/bin:/bin".into(),
            profile: profile_for_shell(&home, Some("/bin/zsh"), None),
            prefer_symlink: true,
            search_dirs: vec![],
        };
        let target = cli.target();
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let installed = |v: &str| script(&target, v);
        let content = || std::fs::read_to_string(&target).unwrap();

        // Newer CLI on disk (0.7.99), app bundles 0.6.0: left alone.
        script(&bundled, "cua 0.6.0");
        installed("cua 0.7.99");
        let before = content();
        let plan = cli.plan().await;
        assert!(plan.up_to_date, "{plan:?}");
        let done = cli.install(&CliInstallRequest::default()).await.unwrap();
        assert!(done.up_to_date);
        assert_eq!(content(), before);
        assert!(!target.symlink_metadata().unwrap().file_type().is_symlink());

        // The same version: left alone.
        script(&bundled, "cua 0.7.99");
        installed("cua 0.7.99 (other build)");
        let before = content();
        cli.install(&CliInstallRequest::default()).await.unwrap();
        assert_eq!(content(), before);

        // Older CLI on disk: the newer app upgrades it.
        script(&bundled, "cua 0.7.0");
        installed("cua 0.6.0");
        assert!(!cli.plan().await.up_to_date);
        let done = cli.install(&CliInstallRequest::default()).await.unwrap();
        assert!(done.up_to_date);
        assert!(target.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(done.installed_version.as_deref(), Some("cua 0.7.0"));

        // A dev build on disk is older than a release; a release on disk is
        // not replaced by a dev build.
        installed("cua 0.7.0-dev");
        assert!(!cli.plan().await.up_to_date);
        script(&bundled, "cua 0.7.0-dev");
        installed("cua 0.7.0");
        assert!(cli.plan().await.up_to_date);
        let before = content();
        cli.install(&CliInstallRequest::default()).await.unwrap();
        assert_eq!(content(), before);
        // The same dev build counts as the same.
        installed("cua 0.7.0-dev");
        assert!(cli.plan().await.up_to_date);

        // None there: installed.
        std::fs::remove_file(&target).unwrap();
        assert!(!cli.plan().await.up_to_date);
        assert!(
            cli.install(&CliInstallRequest::default())
                .await
                .unwrap()
                .up_to_date
        );
    }

    /// The Local app (a `Cua Spaces Local.app` bundling `cua`) beside a
    /// Stable `cua` in the same `~/.local/bin`.
    #[cfg(unix)]
    struct LocalRig {
        _tmp: tempfile::TempDir,
        home: PathBuf,
        bin: PathBuf,
        local: CliInstaller,
        stable_cua: PathBuf,
        stable_before: Vec<u8>,
    }

    #[cfg(unix)]
    fn local_rig() -> LocalRig {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let app = home.join("Applications/Cua Spaces Local.app/Contents/MacOS");
        std::fs::create_dir_all(&app).unwrap();
        let exe = app.join("CuaSpacesMac");
        std::fs::write(&exe, "").unwrap();
        // Every bundle ships its CLI as `cua`.
        script(&app.join(cli_file_name()), "cua 1.2.3");
        let bin = default_bin_dir(&home, None);
        std::fs::create_dir_all(&bin).unwrap();
        let stable_cua = bin.join("cua-spaces");
        script(&stable_cua, "cua 0.4.4");
        let stable_before = std::fs::read(&stable_cua).unwrap();
        let local = CliInstaller {
            channel: CuaChannel::Local,
            bundled: bundled_cli(&exe),
            bin_dir: bin.clone(),
            path_env: "/usr/bin:/bin".into(),
            profile: profile_for_shell(&home, Some("/bin/zsh"), None),
            prefer_symlink: false,
            search_dirs: vec![bin.clone()],
        };
        LocalRig {
            _tmp: tmp,
            home,
            bin,
            local,
            stable_cua,
            stable_before,
        }
    }

    /// CUA-1776: Local installs `cua-local` and never touches `cua`.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_installs_cua_local_and_leaves_cua_alone() {
        let r = local_rig();
        let plan = r.local.plan().await;
        assert_eq!(plan.target, r.bin.join("cua-local").display().to_string());
        assert_eq!(plan.bundled_version.as_deref(), Some("cua 1.2.3"));
        assert!(!plan.installed && !plan.up_to_date, "{plan:?}");
        // Stable's `cua` is not Local's CLI, even in the folder searched.
        assert_eq!(plan.found, None, "{plan:?}");

        let done = r
            .local
            .install(&CliInstallRequest { modify_path: false })
            .await
            .unwrap();
        assert_eq!(done.target, r.bin.join("cua-local").display().to_string());
        assert!(done.installed && done.up_to_date, "{done:?}");
        assert_eq!(done.installed_version.as_deref(), Some("cua 1.2.3"));
        assert_eq!(
            done.found.as_deref(),
            Some(r.bin.join("cua-local").to_str().unwrap())
        );
        assert!(r.bin.join("cua-local").is_file());
        assert_eq!(
            std::fs::read(&r.stable_cua).unwrap(),
            r.stable_before,
            "Stable's cua is untouched"
        );
        // Nothing but the CLI was written: no profile, no staging file.
        assert!(!r.home.join(".zshrc").exists());
        let names: Vec<_> = std::fs::read_dir(&r.bin)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");

        // Stable's own installer still sees only its `cua` as its CLI.
        let stable = CliInstaller {
            channel: CuaChannel::Stable,
            ..r.local.clone()
        };
        let plan = stable.plan().await;
        assert_eq!(plan.target, r.stable_cua.display().to_string());
        assert_eq!(plan.installed_version.as_deref(), Some("cua 0.4.4"));
    }

    /// A Local app's CLI symlinks into its own app, like Stable's.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_links_its_cli_into_its_app() {
        let r = local_rig();
        let local = CliInstaller {
            prefer_symlink: true,
            ..r.local.clone()
        };
        let done = local.install(&CliInstallRequest::default()).await.unwrap();
        let target = r.bin.join("cua-local");
        assert!(target.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(done.method, Some(InstallMethod::Symlink));
        assert!(
            std::fs::read_link(&target)
                .unwrap()
                .starts_with(r.home.join("Applications/Cua Spaces Local.app")),
        );
        assert_eq!(std::fs::read(&r.stable_cua).unwrap(), r.stable_before);
    }

    /// Local adds `~/.local/bin` to PATH the way Stable does: once, and not
    /// at all when it is on PATH already or its line is in the profile.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_edits_the_shell_profile_once_and_only_when_needed() {
        let r = local_rig();
        let want = CliInstallRequest { modify_path: true };
        let line = path_line(&r.bin, &r.local.profile);
        let count = |profile: &Path, text: &str| {
            std::fs::read_to_string(profile)
                .unwrap()
                .matches(text)
                .count()
        };

        // Not on PATH: the profile gets the marker and the line.
        let plan = r.local.plan().await;
        assert!(!plan.on_path);
        assert_eq!(plan.path_line.as_deref(), Some(line.as_str()));
        let done = r.local.install(&want).await.unwrap();
        assert!(done.on_path && done.path_line.is_none(), "{done:?}");
        assert_eq!(count(&r.local.profile, PATH_MARKER), 1);
        assert_eq!(count(&r.local.profile, &line), 1);

        // Installing again (the PATH of this process is unchanged) adds no
        // second line.
        std::fs::remove_file(r.bin.join("cua-local")).unwrap();
        r.local.install(&want).await.unwrap();
        assert_eq!(count(&r.local.profile, PATH_MARKER), 1);
        assert_eq!(count(&r.local.profile, &line), 1);

        // Already on PATH: the profile is not touched, not even created.
        std::fs::remove_file(r.bin.join("cua-local")).unwrap();
        let on_path = CliInstaller {
            path_env: format!("/usr/bin:{}", r.bin.display()),
            profile: r.home.join(".profile-never-written"),
            ..r.local.clone()
        };
        let plan = on_path.plan().await;
        assert!(plan.on_path && plan.path_profile.is_none() && plan.path_line.is_none());
        on_path.install(&want).await.unwrap();
        assert!(!on_path.profile.exists());

        // Stable's app (or install.sh) already put the line in the profile:
        // Local leaves the file as it is.
        std::fs::remove_file(r.bin.join("cua-local")).unwrap();
        let shared = r.home.join(".zprofile");
        let body = format!("{PATH_MARKER}\n{line}\n");
        std::fs::write(&shared, &body).unwrap();
        let reuses = CliInstaller {
            profile: shared.clone(),
            ..r.local.clone()
        };
        reuses.install(&want).await.unwrap();
        assert_eq!(std::fs::read_to_string(&shared).unwrap(), body);
    }

    /// A `cua` ahead on PATH shadows Stable's CLI, not Local's; another
    /// `cua-local` ahead shadows Local's.
    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_cli_of_the_same_name_shadows_the_target() {
        let r = local_rig();
        let other = r._tmp.path().join("brew/bin");
        std::fs::create_dir_all(&other).unwrap();
        script(&other.join("cua-spaces"), "cua 0.3.0");
        let path_env = format!("{}:{}", other.display(), r.bin.display());
        let local = CliInstaller {
            path_env: path_env.clone(),
            ..r.local.clone()
        };
        let stable = CliInstaller {
            channel: CuaChannel::Stable,
            path_env,
            ..r.local.clone()
        };
        assert_eq!(local.plan().await.shadowed_by, None);
        assert_eq!(
            stable.plan().await.shadowed_by.as_deref(),
            Some(other.join("cua-spaces").to_str().unwrap())
        );
        script(&other.join("cua-local"), "cua 0.3.0");
        assert_eq!(
            local.plan().await.shadowed_by.as_deref(),
            Some(other.join("cua-local").to_str().unwrap())
        );
    }

    /// The names in `dir`, sorted: a write leaves no temporary file behind.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    const LINE: &str = "export PATH=\"/h/.local/bin:$PATH\"";

    /// A newer CLI is there already and stays; PATH is still set up.
    #[cfg(unix)]
    #[tokio::test]
    async fn keeping_a_newer_cli_still_adds_it_to_path() {
        use std::os::unix::fs::PermissionsExt;
        let r = local_rig();
        let target = r.bin.join("cua-local");
        let newer = "#!/bin/sh\necho 'cua 9.9.9'\n";
        std::fs::write(&target, newer).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let done = r
            .local
            .install(&CliInstallRequest { modify_path: true })
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), newer);
        assert!(done.on_path && done.path_line.is_none(), "{done:?}");
        let line = path_line(&r.bin, &r.local.profile);
        let rc = std::fs::read_to_string(&r.local.profile).unwrap_or_default();
        assert!(rc.contains(&line), "{rc:?}");
    }

    #[test]
    fn a_profile_that_is_not_utf8_keeps_every_byte() {
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join(".zshrc");
        // Latin-1 text, no newline at the end.
        let before = b"# caf\xe9\nalias ll='ls -l'\r\nexport X=\xff\xfe";
        std::fs::write(&rc, before).unwrap();
        append_to_profile(&rc, LINE).unwrap();
        let after = std::fs::read(&rc).unwrap();
        assert!(after.starts_with(before));
        assert_eq!(
            &after[before.len()..],
            format!("\n\n{PATH_MARKER}\n{LINE}\n").as_bytes()
        );
        // The line is found among such bytes too: added once.
        append_to_profile(&rc, LINE).unwrap();
        assert_eq!(std::fs::read(&rc).unwrap(), after);
        assert_eq!(names_in(dir.path()), [".zshrc"]);
    }

    #[test]
    fn a_missing_profile_is_created_with_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join("fish/config.fish");
        append_to_profile(&rc, LINE).unwrap();
        assert_eq!(
            std::fs::read_to_string(&rc).unwrap(),
            format!("\n{PATH_MARKER}\n{LINE}\n")
        );
        assert_eq!(names_in(rc.parent().unwrap()), ["config.fish"]);
    }

    #[test]
    fn a_profile_that_cannot_be_read_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // A read error other than "not found", for any user.
        let rc = dir.path().join(".zshrc");
        std::fs::create_dir(&rc).unwrap();
        std::fs::write(rc.join("inside"), "kept").unwrap();
        assert!(append_to_profile(&rc, LINE).is_err());
        assert_eq!(std::fs::read_to_string(rc.join("inside")).unwrap(), "kept");
        assert_eq!(names_in(dir.path()), [".zshrc"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn installing_reports_an_unreadable_profile_and_leaves_it() {
        use std::os::unix::fs::PermissionsExt;
        let r = local_rig();
        let rc = &r.local.profile;
        std::fs::write(rc, "alias a=b\n").unwrap();
        std::fs::set_permissions(rc, std::fs::Permissions::from_mode(0o200)).unwrap();
        // Root reads it anyway: nothing to refuse.
        if std::fs::read(rc).is_ok() {
            return;
        }
        let e = r
            .local
            .install(&CliInstallRequest { modify_path: true })
            .await
            .unwrap_err();
        assert!(e.contains(".zshrc") && e.contains("left as it is"), "{e}");
        std::fs::set_permissions(rc, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read_to_string(rc).unwrap(), "alias a=b\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_profile_is_replaced_whole_and_keeps_its_mode() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let rc = dir.path().join(".bashrc");
        for mode in [0o600, 0o640, 0o644] {
            std::fs::write(&rc, "alias a=b\n").unwrap();
            std::fs::set_permissions(&rc, std::fs::Permissions::from_mode(mode)).unwrap();
            // A reader that opened the old file still reads all of it: it
            // was replaced, not truncated and rewritten.
            let mut reader = std::fs::File::open(&rc).unwrap();
            append_to_profile(&rc, LINE).unwrap();
            let mut seen = String::new();
            reader.read_to_string(&mut seen).unwrap();
            assert_eq!(seen, "alias a=b\n");
            let now = std::fs::metadata(&rc).unwrap().permissions().mode() & 0o777;
            assert_eq!(now, mode, "{now:o}");
        }
        // Read-only: refused, although a rename could replace it.
        std::fs::write(&rc, "alias a=b\n").unwrap();
        std::fs::set_permissions(&rc, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(append_to_profile(&rc, LINE).is_err());
        assert_eq!(std::fs::read_to_string(&rc).unwrap(), "alias a=b\n");
        assert_eq!(names_in(dir.path()), [".bashrc"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_profile_is_edited_where_it_points() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (home, dotfiles) = (dir.path().join("home"), dir.path().join("dotfiles"));
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&dotfiles).unwrap();
        let (link, real) = (home.join(".zshrc"), dotfiles.join("zshrc"));
        symlink("../dotfiles/zshrc", &link).unwrap();

        // A link to nothing is not an empty profile.
        assert!(append_to_profile(&link, LINE).is_err());
        assert!(names_in(&dotfiles).is_empty());

        std::fs::write(&real, "alias a=b\n").unwrap();
        append_to_profile(&link, LINE).unwrap();
        assert_eq!(
            std::fs::read_link(&link).unwrap(),
            Path::new("../dotfiles/zshrc")
        );
        let text = std::fs::read_to_string(&real).unwrap();
        assert!(
            text.starts_with("alias a=b\n") && text.contains(LINE),
            "{text}"
        );
        assert_eq!(names_in(&home), [".zshrc"]);
        assert_eq!(names_in(&dotfiles), ["zshrc"]);
    }

    #[test]
    fn a_system_program_is_a_file_inside_the_system_directory() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("System32");
        std::fs::create_dir_all(system.join("sub")).unwrap();
        std::fs::write(system.join("reg.exe"), "").unwrap();
        std::fs::write(system.join("sub/tool.exe"), "").unwrap();
        std::fs::write(dir.path().join("evil.exe"), "").unwrap();
        assert_eq!(
            program_in(&system, "reg.exe").unwrap(),
            system.join("reg.exe")
        );
        assert!(program_in(&system, "sub/tool.exe").is_ok());
        let outside = dir.path().join("evil.exe").display().to_string();
        // Missing, a folder, or outside: refused, never a name for PATH.
        for bad in ["missing.exe", "sub", "../evil.exe", "", outside.as_str()] {
            assert!(program_in(&system, bad).is_err(), "{bad}");
        }
        assert!(program_in(Path::new("System32"), "reg.exe").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn the_windows_programs_the_app_starts_are_in_the_system_directory() {
        for program in [
            "reg.exe",
            "cmd.exe",
            r"WindowsPowerShell\v1.0\powershell.exe",
        ] {
            let path = windows_system_program(program).unwrap();
            assert!(path.is_absolute() && path.is_file(), "{}", path.display());
        }
        assert!(windows_system_program("not-a-windows-program.exe").is_err());
    }

    #[test]
    fn keeps_installed_decides_by_version() {
        assert!(keeps_installed(Some("cua 0.7.99"), Some("cua 0.6.0")));
        assert!(keeps_installed(
            Some("cua 1.0.0-preview.1"),
            Some("cua 0.31.28")
        ));
        assert!(keeps_installed(Some("cua 0.7.0"), Some("cua 0.7.0")));
        assert!(!keeps_installed(Some("cua 0.6.0"), Some("cua 0.7.0")));
        assert!(!keeps_installed(None, Some("cua 0.7.0")));
        assert!(!keeps_installed(
            Some("cua, version 0.1.9"),
            Some("cua 0.7.0")
        ));
        assert!(keeps_installed(Some("cua 0.7.0"), None));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stable_installs_cua_spaces_and_leaves_cua_1_0_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("Cua Spaces.app/Contents/MacOS");
        std::fs::create_dir_all(&app).unwrap();
        let exe = app.join("CuaSpacesMac");
        std::fs::write(&exe, "").unwrap();
        script(&app.join(cli_file_name()), "cua 0.31.28");
        let home = tmp.path().join("home");
        let bin = default_bin_dir(&home, None);
        std::fs::create_dir_all(&bin).unwrap();
        let cua_v1 = bin.join("cua");
        script(&cua_v1, "cua 1.0.0-preview.1");
        let v1_before = std::fs::read(&cua_v1).unwrap();
        let stable = CliInstaller {
            channel: CuaChannel::Stable,
            bundled: bundled_cli(&exe),
            bin_dir: bin.clone(),
            path_env: "/usr/bin:/bin".into(),
            profile: profile_for_shell(&home, Some("/bin/zsh"), None),
            prefer_symlink: false,
            search_dirs: vec![bin.clone()],
        };
        let done = stable.install(&CliInstallRequest::default()).await.unwrap();
        assert_eq!(done.target, bin.join("cua-spaces").display().to_string());
        assert_eq!(done.installed_version.as_deref(), Some("cua 0.31.28"));
        assert_eq!(
            std::fs::read(&cua_v1).unwrap(),
            v1_before,
            "existing cua >= 1.0 is never overwritten"
        );
        // If cua >= 1.0 sits at `cua-spaces` itself, the older bundled 0.31.28 leaves it alone.
        script(&bin.join("cua-spaces"), "cua 1.0.0-preview.1");
        let kept = stable.install(&CliInstallRequest::default()).await.unwrap();
        assert!(kept.up_to_date);
        assert_eq!(
            kept.installed_version.as_deref(),
            Some("cua 1.0.0-preview.1")
        );
    }

    #[test]
    fn is_appimage_checks_type_2_magic_at_offset_8() {
        let tmp = tempfile::tempdir().unwrap();
        let appimage = tmp.path().join("cua-spaces");
        std::fs::write(&appimage, b"\x7fELF\x02\x01\x01\x00AI\x02payload").unwrap();
        assert!(is_appimage(&appimage));
        let script_file = tmp.path().join("cli");
        std::fs::write(&script_file, b"#!/bin/sh\necho cua\n").unwrap();
        assert!(!is_appimage(&script_file));
        let short = tmp.path().join("short");
        std::fs::write(&short, b"AI\x02").unwrap();
        assert!(!is_appimage(&short));
        assert!(!is_appimage(tmp.path()));
    }

    #[cfg(unix)]
    #[test]
    fn is_appimage_skips_fifo_without_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("cua-spaces.fifo");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(!is_appimage(&fifo));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn linux_find_installed_and_plan_skip_deb_gui_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("gui-executed");
        let deb_dir = tmp.path().join("opt/Cua Spaces");
        std::fs::create_dir_all(&deb_dir).unwrap();
        let gui_body = format!(
            "#!/bin/sh\n: >\"{}\"\necho \"cua 9.9.9\"\n",
            marker.display()
        );
        for name in ["cua-spaces", "cua-spaces-app"] {
            let bin = deb_dir.join(name);
            std::fs::write(&bin, &gui_body).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let dir_old = tmp.path().join("usr-local-old");
        let dir_new = tmp.path().join("usr-local-new");
        let dir_chain = tmp.path().join("usr-local-chain");
        let dir_real = tmp.path().join("real-cli");
        for d in [&dir_old, &dir_new, &dir_chain, &dir_real] {
            std::fs::create_dir_all(d).unwrap();
        }
        symlink(deb_dir.join("cua-spaces"), dir_old.join("cua-spaces")).unwrap();
        symlink(deb_dir.join("cua-spaces-app"), dir_new.join("cua-spaces")).unwrap();
        let hop = tmp.path().join("hop-link");
        symlink(deb_dir.join("cua-spaces"), &hop).unwrap();
        symlink(&hop, dir_chain.join("cua-spaces")).unwrap();
        let real_cli = dir_real.join("cua-spaces");
        script(&real_cli, "cua 0.31.28");

        let home = tmp.path().join("home");
        let target_bin = default_bin_dir(&home, None);
        std::fs::create_dir_all(&target_bin).unwrap();
        symlink(deb_dir.join("cua-spaces"), target_bin.join("cua-spaces")).unwrap();

        let bundled = tmp.path().join("bundled/cua");
        std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        script(&bundled, "cua 0.31.28");

        let installer = CliInstaller {
            channel: CuaChannel::Stable,
            bundled: Some(bundled),
            bin_dir: target_bin.clone(),
            path_env: format!("{}:{}", dir_chain.display(), dir_real.display()),
            profile: profile_for_shell(&home, Some("/bin/bash"), None),
            prefer_symlink: false,
            search_dirs: vec![dir_old, dir_new],
        };
        let plan = installer.plan_with_os(true).await;
        assert!(plan.installed && !plan.up_to_date, "{plan:?}");
        assert_eq!(plan.installed_version, None);
        assert_eq!(plan.found.as_deref(), Some(real_cli.to_str().unwrap()));
        assert!(
            !marker.exists(),
            "GUI symlink target must never be executed"
        );

        // Installing over a GUI symlink replaces it without renaming it to cua-spaces-app.
        let done = installer
            .install_with_os(&CliInstallRequest::default(), true, Some(&[]))
            .await
            .unwrap();
        assert!(done.up_to_date);
        assert!(
            !marker.exists(),
            "GUI symlink target must never be executed"
        );
        assert!(!target_bin.join("cua-spaces-app").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn linux_plan_and_install_migrate_legacy_appimage_and_desktop_entries() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let bin = default_bin_dir(&home, None);
        std::fs::create_dir_all(&bin).unwrap();
        let target = bin.join("cua-spaces");
        let appimage_bytes = b"\x7fELF\x02\x01\x01\x00AI\x02legacy-appimage-bytes";
        std::fs::write(&target, appimage_bytes).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();

        let app_desktop = home.join(".local/share/applications/cua-spaces.desktop");
        let autostart_desktop = home.join(".config/autostart/cua-spaces.desktop");
        std::fs::create_dir_all(app_desktop.parent().unwrap()).unwrap();
        std::fs::create_dir_all(autostart_desktop.parent().unwrap()).unwrap();
        let old_str = target.display().to_string();
        let new_str = bin.join("cua-spaces-app").display().to_string();
        std::fs::write(
            &app_desktop,
            format!(
                "[Desktop Entry]\nType=Application\nName=Cua Spaces\nTryExec={old_str}\nExec=\"{old_str}\" %U\nIcon=cua-spaces\n"
            ),
        )
        .unwrap();
        std::fs::write(
            &autostart_desktop,
            format!(
                "[Desktop Entry]\nType=Application\nName=Cua Spaces\nTryExec={old_str}\nExec={old_str} --hidden\nIcon=cua-spaces\n"
            ),
        )
        .unwrap();

        let bundled = tmp.path().join("bundled/cua");
        std::fs::create_dir_all(bundled.parent().unwrap()).unwrap();
        script(&bundled, "cua 0.31.28");
        let installer = CliInstaller {
            channel: CuaChannel::Stable,
            bundled: Some(bundled),
            bin_dir: bin.clone(),
            path_env: "/usr/bin:/bin".into(),
            profile: profile_for_shell(&home, Some("/bin/bash"), None),
            prefer_symlink: false,
            search_dirs: vec![bin.clone()],
        };

        let plan = installer.plan_with_os(true).await;
        assert!(plan.installed && !plan.up_to_date, "{plan:?}");
        assert_eq!(plan.installed_version, None);
        assert_eq!(plan.found, None);

        let entries = vec![app_desktop.clone(), autostart_desktop.clone()];
        let done = installer
            .install_with_os(&CliInstallRequest::default(), true, Some(&entries))
            .await
            .unwrap();
        assert!(done.installed && done.up_to_date, "{done:?}");
        assert_eq!(done.installed_version.as_deref(), Some("cua 0.31.28"));
        assert_eq!(
            std::fs::read(bin.join("cua-spaces-app")).unwrap(),
            appimage_bytes
        );

        let app_text = std::fs::read_to_string(&app_desktop).unwrap();
        assert_eq!(
            app_text,
            format!(
                "[Desktop Entry]\nType=Application\nName=Cua Spaces\nTryExec={new_str}\nExec=\"{new_str}\" %U\nIcon=cua-spaces\n"
            )
        );
        let auto_text = std::fs::read_to_string(&autostart_desktop).unwrap();
        assert_eq!(
            auto_text,
            format!(
                "[Desktop Entry]\nType=Application\nName=Cua Spaces\nTryExec={new_str}\nExec={new_str} --hidden\nIcon=cua-spaces\n"
            )
        );
        // Rewriting already-migrated content is a no-op (never produces -app-app).
        assert_eq!(
            rewrite_desktop_entry_content(&app_text, &old_str, &new_str),
            None
        );
        assert_eq!(
            rewrite_desktop_entry_content(&auto_text, &old_str, &new_str),
            None
        );
    }

    #[test]
    fn linux_desktop_entries_respect_xdg_and_home_defaults() {
        let home = Path::new("/h");
        assert_eq!(
            linux_desktop_entries(Some(home), None, None),
            vec![
                PathBuf::from("/h/.local/share/applications/cua-spaces.desktop"),
                PathBuf::from("/h/.config/autostart/cua-spaces.desktop"),
            ]
        );
        assert_eq!(
            linux_desktop_entries(Some(home), Some(Path::new("/d")), Some(Path::new("/c"))),
            vec![
                PathBuf::from("/d/applications/cua-spaces.desktop"),
                PathBuf::from("/c/autostart/cua-spaces.desktop"),
            ]
        );
    }

    /// The profile runs in every new shell: a folder name is only a name.
    #[test]
    fn a_path_line_never_runs_the_folder_name() {
        let dir = Path::new(r#"/h/a"b$(id)`id`\c"#);
        assert_eq!(
            path_line(dir, Path::new("/h/.zshrc")),
            r#"export PATH="/h/a\"b\$(id)\`id\`\\c:$PATH""#
        );
        // fish has no backtick substitution, and would keep that backslash.
        assert_eq!(
            path_line(dir, Path::new("/c/config.fish")),
            r#"fish_add_path "/h/a\"b\$(id)`id`\\c""#
        );
    }

    #[cfg(unix)]
    #[test]
    fn sh_reads_a_path_line_back_as_the_folder() {
        let dir = r#"/h/a"b$(echo no)`echo no`\c $HOME"#;
        let line = path_line(Path::new(dir), Path::new("/h/.profile"));
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("{line}; printf %s \"$PATH\"")])
            .env("PATH", "/usr/bin")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("{dir}:/usr/bin")
        );
    }

    /// Whatever is called `cua` on PATH is asked for its version: one that
    /// never stops printing is read for a line, not into memory.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cli_that_never_stops_printing_is_not_read_whole() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("cua");
        std::fs::write(&cli, "#!/bin/sh\nwhile :; do echo 'cua 1.2.3'; done\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let began = std::time::Instant::now();
        assert_eq!(cli_version(&cli).await, None);
        assert!(
            began.elapsed() < Duration::from_secs(3),
            "read until the timeout: {:?}",
            began.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_rewritten_desktop_entry_keeps_its_mode_and_never_follows_a_link() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("cua-spaces.desktop");
        std::fs::write(&entry, "[Desktop Entry]\nExec=/b/cua-spaces\n").unwrap();
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o600)).unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep me").unwrap();
        let guessed = format!(".cua-spaces.desktop.tmp.{}", std::process::id());
        std::os::unix::fs::symlink(&victim, dir.path().join(guessed)).unwrap();
        rewrite_desktop_entry(
            &entry,
            Path::new("/b/cua-spaces"),
            Path::new("/b/cua-spaces-app"),
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me");
        assert!(
            std::fs::read_to_string(&entry)
                .unwrap()
                .contains("Exec=/b/cua-spaces-app")
        );
        assert_eq!(
            std::fs::metadata(&entry).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
