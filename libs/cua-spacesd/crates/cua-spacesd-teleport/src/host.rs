// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The single choke point for every side effect a provider has on the host.
//!
//! Importing a session is inherently invasive on the destination: it looks up
//! and terminates running apps (`ps`/`kill`), writes the login Keychain
//! (`security`), inspects code signatures (`codesign`), launches the imported
//! app and resolves `$HOME`. None of that may ever happen from a test on a
//! developer's machine: a unit test that imports a "Slack" bundle must not
//! stop the user's real Slack, and a Keychain test must not write
//! real credentials. (Reading a source machine — AppleScript, DevTools, Touch
//! ID — is the sender's business and lives in `cua-teleport`.)
//!
//! So importers never spawn a process, open a socket or read `$HOME`
//! themselves. They go through a [`HostEffects`] they were constructed with:
//!
//! - [`RealHost`] is the production implementation. It refuses every effect
//!   (and reports no home directory) when compiled into this crate's own tests
//!   or when [`TEST_SANDBOX_ENV`]` = 1` is set, so a test that forgot to inject
//!   a fake fails closed instead of touching the machine.
//! - [`FakeHost`] records every requested effect and answers from a scripted
//!   responder. It is the default for every provider constructor under
//!   `cfg(test)`, and what integration tests in other crates must inject.
//!
//! A source scan in this module's tests pins the structure: no file in this
//! crate other than `host.rs` may name `std::process::Command` or open a
//! `TcpStream`.

use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Setting this to `1` makes [`RealHost`] refuse every host effect. Test
/// harnesses that link this crate (cua-spacesd-server's integration tests, e2e
/// drivers) set it so a missing injection fails closed.
pub const TEST_SANDBOX_ENV: &str = "CUA_ENV_TEST_SANDBOX";

/// How long [`HostEffects::run`] waits for a command that sets no deadline of
/// its own: an import holds the ledger lock while it runs one, so none may
/// wait forever.
pub const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(60);

/// Most bytes [`HostEffects::run`] keeps of each output stream. The rest is
/// read, so the child never blocks on a full pipe, and dropped.
pub const MAX_CAPTURED_BYTES: usize = 1024 * 1024;

/// The secrets spacesd is given in its environment. No program it starts may
/// inherit them: an app launched with the Space's token hands it to every page
/// helper, extension and terminal it starts.
///
/// The daemon calls [`take`](secrets::take) before it starts a thread or a
/// child, so nothing it runs, in this workspace or in a library, has to
/// remember to remove them.
pub mod secrets {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::sync::{Mutex, PoisonError};

    /// Every variable that carries a secret, in each spelling spacesd accepts
    /// (`CUA_SPACESD_*` and `CUA_GUESTD_*` stand for `CUA_ENV_*`).
    pub const ENV_VARS: [&str; 7] = [
        "CUA_ENV_TOKEN",
        "CUA_SPACESD_TOKEN",
        "CUA_GUESTD_TOKEN",
        "CUA_RELAY_TOKEN",
        LOGIN_KEYCHAIN_PW,
        "CUA_SPACESD_LOGIN_KEYCHAIN_PW",
        "CUA_GUESTD_LOGIN_KEYCHAIN_PW",
    ];

    /// The login keychain's password.
    pub const LOGIN_KEYCHAIN_PW: &str = "CUA_ENV_LOGIN_KEYCHAIN_PW";

    static HELD: Mutex<BTreeMap<&'static str, OsString>> = Mutex::new(BTreeMap::new());

    /// Moves the secrets out of this process's environment; [`get`] still
    /// answers with them. Call it while the process has one thread.
    pub fn take() {
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        for name in ENV_VARS {
            if let Some(value) = std::env::var_os(name) {
                held.insert(name, value);
                std::env::remove_var(name);
            }
        }
    }

    /// The secret `name`: the one held, else the environment's (a program
    /// that never called [`take`]). `None` when unset or not text.
    pub fn get(name: &str) -> Option<String> {
        let held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        match held.get(name) {
            Some(value) => value.clone().into_string().ok(),
            None => std::env::var(name).ok(),
        }
    }

    /// Replaces the held secret `name`, for the next [`held`].
    pub fn set(name: &'static str, value: &str) {
        HELD.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name, value.into());
    }

    /// The held secrets, only for the environment of spacesd's own program: a
    /// restart, or a run that resolves the same configuration.
    pub fn held() -> BTreeMap<&'static str, OsString> {
        HELD.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

/// What a host effect does, so a fake can assert on intent rather than on a
/// command line, and so a denial can say what was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EffectKind {
    /// Which processes are running? (`ps`)
    ProcessLookup,
    /// Stop a running process before its profile is replaced. (`kill`)
    ProcessTerminate,
    /// Launch an application (the imported app's [`crate::LaunchSpec`]).
    AppLaunch,
    /// Read Keychain configuration. (`security list-keychains`, …)
    KeychainRead,
    /// Write, delete, unlock or reconfigure Keychain items. (`security add-*`)
    KeychainWrite,
    /// Inspect an installed app's code signature. (`codesign -dv`)
    CodeSignInspect,
}

/// One external program invocation, described rather than executed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCommand {
    pub kind: EffectKind,
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    /// Hard deadline for [`HostEffects::run`], [`DEFAULT_RUN_TIMEOUT`] when
    /// `None`; the child is killed and the call fails with
    /// [`io::ErrorKind::TimedOut`] when it is exceeded.
    pub timeout: Option<Duration>,
    /// Bytes written to the child's stdin, then closed. This is how secrets
    /// reach a child: argv is world-readable (`ps`), stdin is not. `None`
    /// connects stdin to `/dev/null`.
    pub stdin: Option<StdinBytes>,
}

/// Bytes fed to a child's stdin. Treated as secret: `Debug` never prints
/// them, so a logged or recorded [`HostCommand`] cannot leak them.
#[derive(Clone, PartialEq, Eq)]
pub struct StdinBytes(Vec<u8>);

impl StdinBytes {
    /// Wraps `bytes`.
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }

    /// The bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for StdinBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StdinBytes(<{} bytes redacted>)", self.0.len())
    }
}

impl HostCommand {
    pub fn new(kind: EffectKind, program: impl Into<String>) -> Self {
        Self {
            kind,
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            timeout: None,
            stdin: None,
        }
    }

    /// Feed `bytes` to the child's stdin (and close it).
    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(StdinBytes::new(bytes));
        self
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
}

/// The result of a completed [`HostCommand`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl HostOutput {
    /// A successful run with the given stdout.
    pub fn ok(stdout: impl Into<Vec<u8>>) -> Self {
        Self {
            success: true,
            stdout: stdout.into(),
            stderr: Vec::new(),
        }
    }

    /// A failed run (non-zero exit) with empty output.
    pub fn failed() -> Self {
        Self::default()
    }
}

/// Every host side effect an importer may perform.
pub trait HostEffects: Send + Sync {
    /// Run a program to completion and capture its output.
    fn run(&self, command: &HostCommand) -> io::Result<HostOutput>;

    /// Spawn a program detached (an app launch) and return its pid.
    fn spawn(&self, command: &HostCommand) -> io::Result<u32>;

    /// The destination user's home directory (where the default Keychain
    /// lives), or `None` when there is none (or it must not be touched).
    fn home_dir(&self) -> Option<PathBuf>;
}

/// The host effects every importer constructor uses when none is injected:
/// [`FakeHost`] in this crate's own tests, [`RealHost`] otherwise.
pub fn default_host() -> Arc<dyn HostEffects> {
    #[cfg(test)]
    {
        Arc::new(FakeHost::new())
    }
    #[cfg(not(test))]
    {
        Arc::new(RealHost)
    }
}

/// Whether [`RealHost`] must refuse to act: always in this crate's unit tests,
/// and whenever [`TEST_SANDBOX_ENV`] is `1`.
pub fn host_effects_forbidden() -> bool {
    cfg!(test)
        || std::env::var(TEST_SANDBOX_ENV)
            .map(|value| value == "1")
            .unwrap_or(false)
}

/// `CUA_NO_UI` on (any value but empty or `0`): nothing may put a window, a
/// dialog or a notification on this computer's screen.
pub fn no_ui() -> bool {
    no_ui_says(std::env::var("CUA_NO_UI").ok().as_deref())
}

/// What a `CUA_NO_UI` value means.
pub fn no_ui_says(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Whether `kind` shows something to the person at this computer: launching an
/// application puts its window on the screen.
pub fn is_ui(kind: EffectKind) -> bool {
    matches!(kind, EffectKind::AppLaunch)
}

fn refused_no_ui(kind: EffectKind) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("host effect {kind:?} refused: CUA_NO_UI is set, nothing may show on this computer's screen"),
    )
}

fn refused(kind: EffectKind) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "host effect {kind:?} refused: running under a test sandbox \
             (cfg(test) or {TEST_SANDBOX_ENV}=1); inject a FakeHost instead"
        ),
    )
}

/// Whether [`RealHost`] may perform `kind`, however it is performed: macOS
/// launches an app with a command that is run (`open`), others spawn it.
fn permit(kind: EffectKind) -> io::Result<()> {
    if host_effects_forbidden() {
        return Err(refused(kind));
    }
    if no_ui() && is_ui(kind) {
        return Err(refused_no_ui(kind));
    }
    Ok(())
}

/// The production host: really runs programs and reads `$HOME`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RealHost;

impl HostEffects for RealHost {
    fn run(&self, command: &HostCommand) -> io::Result<HostOutput> {
        permit(command.kind)?;
        real::run(command)
    }

    fn spawn(&self, command: &HostCommand) -> io::Result<u32> {
        permit(command.kind)?;
        real::spawn(command)
    }

    fn home_dir(&self) -> Option<PathBuf> {
        if host_effects_forbidden() {
            return None;
        }
        std::env::var_os("HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
    }
}

type Responder = dyn Fn(&HostCommand) -> io::Result<HostOutput> + Send + Sync;

/// A recording, scripted stand-in for the host. Touches nothing.
///
/// By default every command "fails" (non-zero exit, no output) — no process is
/// running, no Keychain is configured — launches report a fake pid and the
/// home directory is `None`. Each of those can be overridden.
pub struct FakeHost {
    calls: Mutex<Vec<HostCommand>>,
    responder: Option<Box<Responder>>,
    home: Option<PathBuf>,
}

impl Default for FakeHost {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for FakeHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FakeHost")
            .field("calls", &self.calls())
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

impl FakeHost {
    /// The pid [`HostEffects::spawn`] reports for a fake launch.
    pub const FAKE_PID: u32 = 0;

    pub fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            responder: None,
            home: None,
        }
    }

    /// Report `home` as the host's home directory.
    pub fn with_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = Some(home.into());
        self
    }

    /// Answer [`HostEffects::run`] with `responder` instead of a failure.
    pub fn with_responder(
        mut self,
        responder: impl Fn(&HostCommand) -> io::Result<HostOutput> + Send + Sync + 'static,
    ) -> Self {
        self.responder = Some(Box::new(responder));
        self
    }

    /// Every command requested so far, in order (runs and spawns).
    pub fn calls(&self) -> Vec<HostCommand> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// The commands of one kind requested so far.
    pub fn calls_of(&self, kind: EffectKind) -> Vec<HostCommand> {
        self.calls()
            .into_iter()
            .filter(|call| call.kind == kind)
            .collect()
    }

    fn record(&self, command: &HostCommand) {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(command.clone());
    }
}

impl HostEffects for FakeHost {
    fn run(&self, command: &HostCommand) -> io::Result<HostOutput> {
        self.record(command);
        match &self.responder {
            Some(responder) => responder(command),
            None => Ok(HostOutput::failed()),
        }
    }

    fn spawn(&self, command: &HostCommand) -> io::Result<u32> {
        self.record(command);
        Ok(Self::FAKE_PID)
    }

    fn home_dir(&self) -> Option<PathBuf> {
        self.home.clone()
    }
}

/// The only code in this crate that spawns processes.
mod real {
    use std::io::{self, Read, Write as _};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::mpsc::{channel, Receiver, Sender};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use super::{secrets, HostCommand, HostOutput, DEFAULT_RUN_TIMEOUT, MAX_CAPTURED_BYTES};

    /// How long the output of a child that has exited may still arrive. Only a
    /// process it left behind, holding its pipes, takes any time at all.
    const OUTPUT_GRACE: Duration = Duration::from_secs(1);

    fn command(spec: &HostCommand) -> Command {
        let mut command = Command::new(&spec.program);
        command.args(&spec.args);
        for name in secrets::ENV_VARS {
            command.env_remove(name);
        }
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        command
    }

    /// Reads `pipe` to its end on a thread of its own, keeping the first
    /// [`MAX_CAPTURED_BYTES`]. `done` is dropped when the end is reached.
    fn drain(pipe: Option<impl Read + Send + 'static>, done: Sender<()>) -> Arc<Mutex<Vec<u8>>> {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let Some(mut pipe) = pipe else {
            return kept;
        };
        let into = kept.clone();
        std::thread::spawn(move || {
            let _done = done;
            let mut buffer = [0u8; 8 * 1024];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => return,
                    Ok(n) => {
                        let mut kept = into.lock().unwrap_or_else(PoisonError::into_inner);
                        let room = MAX_CAPTURED_BYTES.saturating_sub(kept.len());
                        kept.extend_from_slice(&buffer[..n.min(room)]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => return,
                }
            }
        });
        kept
    }

    /// Waits for `child` until `budget` has passed.
    fn wait(child: &mut Child, budget: Duration) -> io::Result<Option<ExitStatus>> {
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(Some(status));
            }
            if start.elapsed() >= budget {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub(super) fn run(spec: &HostCommand) -> io::Result<HostOutput> {
        let mut child = command(spec)
            .stdin(if spec.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // None of the pipes' threads is ever joined: a process the child left
        // behind can hold a pipe open for as long as it likes.
        if let (Some(mut pipe), Some(bytes)) = (child.stdin.take(), &spec.stdin) {
            // Dropping the pipe when done lets the child see EOF.
            let bytes = bytes.as_bytes().to_vec();
            std::thread::spawn(move || {
                let _ = pipe.write_all(&bytes);
            });
        }
        let (done, finished): (Sender<()>, Receiver<()>) = channel();
        let stdout = drain(child.stdout.take(), done.clone());
        let stderr = drain(child.stderr.take(), done);
        let budget = spec.timeout.unwrap_or(DEFAULT_RUN_TIMEOUT);
        let status = match wait(&mut child, budget) {
            Ok(Some(status)) => status,
            unfinished => {
                let _ = child.kill();
                let _ = child.wait();
                unfinished?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "{} did not finish within {} ms",
                        spec.program,
                        budget.as_millis()
                    ),
                ));
            }
        };
        // Nothing is ever sent: this returns once both senders are dropped.
        let _ = finished.recv_timeout(OUTPUT_GRACE);
        let take = |kept: Arc<Mutex<Vec<u8>>>| {
            std::mem::take(&mut *kept.lock().unwrap_or_else(PoisonError::into_inner))
        };
        Ok(HostOutput {
            success: status.success(),
            stdout: take(stdout),
            stderr: take(stderr),
        })
    }

    pub(super) fn spawn(spec: &HostCommand) -> io::Result<u32> {
        if spec.stdin.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "stdin is only supported for run(), not spawn()",
            ));
        }
        // An app's own output is not spacesd's: in its log it would grow
        // without bound and carry whatever the app prints about the session.
        let mut child = command(spec)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let pid = child.id();
        // Reaped when it exits, or it stays a zombie for as long as spacesd
        // runs, and still looks like a running app to the next import.
        let _ = std::thread::Builder::new()
            .name("teleport-reaper".into())
            .stack_size(64 * 1024)
            .spawn(move || child.wait());
        Ok(pid)
    }
}

#[cfg(test)]
mod tests {
    /// `CUA_NO_UI` makes the real host refuse what shows on the screen (and only that).
    #[test]
    fn no_ui_refuses_what_shows_on_the_screen() {
        assert!(is_ui(EffectKind::AppLaunch));
        assert!(!is_ui(EffectKind::ProcessLookup) && !is_ui(EffectKind::KeychainRead));
        assert!(no_ui_says(Some("1")) && no_ui_says(Some("yes")));
        assert!(!no_ui_says(Some("0")) && !no_ui_says(Some("")) && !no_ui_says(None));
        let e = refused_no_ui(EffectKind::AppLaunch);
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(e.to_string().contains("CUA_NO_UI"));
    }

    use super::*;

    /// The crate's own tests must never get a real host by default.
    #[test]
    fn default_host_is_fake_under_test() {
        let host = default_host();
        assert!(host.home_dir().is_none());
        let output = host
            .run(&HostCommand::new(EffectKind::ProcessLookup, "ps").arg("anything"))
            .unwrap();
        assert!(!output.success);
    }

    /// Even an explicitly constructed RealHost refuses to act under test: it
    /// fails closed with PermissionDenied for every kind of effect and reports
    /// no home directory, so a test that bypassed injection cannot reach
    /// ps/kill/security/codesign/open or the real `$HOME`.
    #[test]
    fn real_host_refuses_every_effect_under_test() {
        assert!(host_effects_forbidden());
        let host = RealHost;
        for (kind, program) in [
            (EffectKind::ProcessLookup, "ps"),
            (EffectKind::ProcessTerminate, "kill"),
            (EffectKind::KeychainRead, "security"),
            (EffectKind::KeychainWrite, "security"),
            (EffectKind::CodeSignInspect, "codesign"),
        ] {
            let error = host
                .run(&HostCommand::new(kind, program).arg("--version"))
                .expect_err("real host must refuse under test");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{kind:?}");
        }
        let error = host
            .spawn(&HostCommand::new(EffectKind::AppLaunch, "open").arg("-a"))
            .expect_err("real host must refuse launches under test");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(host.home_dir().is_none());
    }

    /// Structural guard: host effects live in exactly one file. Any other
    /// source file in this crate that names a process or socket API is a new
    /// path to the real machine that bypasses injection.
    #[test]
    fn no_source_file_outside_host_rs_spawns_or_connects() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs")
                    || path.file_name().is_some_and(|name| name == "host.rs")
                {
                    continue;
                }
                // `HostCommand::new` is the sanctioned way to *describe* an
                // effect; only a bare `Command::new` spawns one.
                let text = std::fs::read_to_string(&path)
                    .unwrap()
                    .replace("HostCommand::new", "");
                for needle in [
                    "process::Command",
                    "Command::new",
                    "TcpStream",
                    "UdpSocket",
                    "std::net",
                    "var_os(\"HOME\")",
                    "var(\"HOME\")",
                    "set_var",
                    "remove_var",
                ] {
                    if text.contains(needle) {
                        offenders.push(format!("{}: {needle}", path.display()));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "host effects outside host.rs: {offenders:#?}"
        );
    }
}
