//! Overlays: put freshly built binaries into a running sandbox, so tests
//! always exercise the code under test and never a copy bundled in the
//! image (`cua sb create --overlay cua-driver=PATH`, `Sandbox.overlay`).
//!
//! For each overlay, as root in the guest: through the container engine for
//! local container sandboxes (`docker exec -u 0`, no in-guest
//! agent needed), else through cua-spacesd (as root, or with passwordless
//! sudo):
//!
//! 1. copy the file to a temporary guest path and check its sha256;
//! 2. copy it next to the target and `rename(2)` it over the target (atomic:
//!    a reader sees the old or the new file, never a partial one; running
//!    processes keep their old executable);
//! 3. record it in `/var/lib/cua/overlays/<name>.json` (path, sha256, the
//!    previous sha256, source, time), which `cua-spacesd doctor` checks as
//!    `build.overlay.<name>`;
//! 4. restart what runs it. `cua-spacesd` (the daemon this goes through) is
//!    restarted through its supervisor (supervisord program, systemd unit, or
//!    a signal and the supervisor's restart policy) in a detached session,
//!    then this waits until a new daemon process runs the injected
//!    executable. For any other name, processes still running an older copy
//!    of that executable are stopped (a supervisor, or the next call,
//!    starts the new one).
//!
//! Known names resolve their guest path: `cua-spacesd` is the executable of
//! the running daemon (`cua-guestd` and `cua-env-driver` in older images),
//! `cua-driver` the one on PATH (else `/usr/local/bin/cua-driver`). Other
//! names need `target`.

use super::{Sandbox, SpacesdClient, run};
use crate::{CuaError, Result};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Where overlay records live in the guest.
pub const OVERLAY_RECORD_DIR: &str = "/var/lib/cua/overlays";

/// A binary to inject into a sandbox.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct Overlay {
    /// `cua-driver`, `cua-spacesd`, or any name (then `target` is required).
    /// Letters, digits, `.`, `_`, `-`.
    pub name: String,
    /// The local file to inject.
    pub path: String,
    /// Guest path to replace. Default: resolved for `cua-driver` and
    /// `cua-spacesd`.
    #[uniffi(default = None)]
    pub target: Option<String>,
    /// Provenance recorded with it (for example the git sha it was built
    /// from). Default: the local path.
    #[uniffi(default = None)]
    pub source: Option<String>,
}

impl Overlay {
    /// `NAME=PATH` or `NAME=PATH:GUEST_PATH` (the CLI's `--overlay`).
    pub fn parse(spec: &str) -> Result<Overlay> {
        let (name, rest) = spec.split_once('=').ok_or_else(|| {
            CuaError::InvalidArgument(format!(
                "--overlay {spec:?}: use NAME=PATH or NAME=PATH:GUEST_PATH, e.g. cua-driver=./target/release/cua-driver"
            ))
        })?;
        // A guest path is absolute: split at the last ":/" (not a Windows
        // drive letter, `C:/...`).
        let drive = |i: usize| i == 1 && rest.as_bytes()[0].is_ascii_alphabetic();
        let (path, target) = match rest.rfind(":/") {
            Some(i) if i > 0 && !drive(i) => (&rest[..i], Some(rest[i + 1..].to_string())),
            _ => (rest, None),
        };
        let o = Overlay {
            name: name.trim().to_string(),
            path: path.to_string(),
            target,
            source: None,
        };
        o.validate()?;
        Ok(o)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let bad = |m: String| {
            Err(CuaError::InvalidArgument(format!(
                "overlay {}: {m}",
                self.name
            )))
        };
        if self.name.is_empty()
            || self.name.len() > 64
            || !self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            || self.name.starts_with('.')
        {
            return bad("the name must be 1 to 64 letters, digits, '.', '_' or '-'".into());
        }
        if self.path.is_empty() {
            return bad("no local path".into());
        }
        if let Some(t) = &self.target {
            if !t.starts_with('/') || t.ends_with('/') || !safe_text(t) || t.contains("/../") {
                return bad(format!("guest path {t:?} must be an absolute file path"));
            }
        } else if !matches!(self.name.as_str(), "cua-driver" | "cua-spacesd") {
            return bad("give the guest path: NAME=PATH:GUEST_PATH".into());
        }
        if let Some(s) = &self.source
            && !safe_text(s)
        {
            return bad("the source must be printable text without quotes or backslashes".into());
        }
        Ok(())
    }
}

/// What an overlay did.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct OverlayResult {
    /// Overlay name.
    pub name: String,
    /// Guest path that was replaced.
    pub target: String,
    /// sha256 (hex) of the injected file (pass it to `cua doctor --expect
    /// NAME=sha256:<hex>`).
    pub sha256: String,
    /// sha256 of the file it replaced, empty when there was none.
    pub previous_sha256: String,
    /// Bytes.
    pub size: u64,
    /// How the running program was restarted (`supervisor:cua-spacesd`,
    /// `systemd:cua-spacesd.service`, `stopped:<pids>`), empty when nothing
    /// ran it.
    pub restarted: String,
}

/// Printable, no quotes, backslashes or control characters (it is written
/// into a JSON record by a shell script).
fn safe_text(s: &str) -> bool {
    s.len() <= 1024
        && s.chars()
            .all(|c| !c.is_control() && c != '"' && c != '\\' && c != '\'')
}

/// Shell single-quoting.
fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Shell helpers. `cua_exe PID` prints a process's executable (from
/// `/proc/PID/exe`, else its argv[0]: root in gVisor may not read another
/// user's `exe` link), without a ` (deleted)` suffix. `cua_exe_sha PID`
/// prints the sha256 of what it runs. The kernel lets a caller read
/// `/proc/PID/exe` only as the process's owner holding every capability the
/// process holds (or with CAP_SYS_PTRACE), so when a plain read fails it
/// retries as the owner, then as the owner with the process's permitted
/// capabilities (the image starts cua-spacesd as `cua` with CAP_SETUID,
/// CAP_SETGID and CAP_KILL, which neither plain root nor a plain `runuser`
/// satisfies). `cua_daemon` prints `<pid> <exe>` of the running cua-spacesd
/// (the exec's parent first).
const FIND_DAEMON: &str = r#"cua_exe() {
  e=$(readlink "/proc/$1/exe" 2>/dev/null) || e=""
  # A failed `<` is reported before the `2>/dev/null` beside it applies, so
  # bind stderr first: a pid with no /proc entry must stay quiet.
  [ -n "$e" ] || e=$( (exec 2>/dev/null; tr '\0' '\n' <"/proc/$1/cmdline") | head -n1 ) || true
  [ -n "$e" ] || return 1
  echo "${e% (deleted)}"
}
cua_caps() {
  h=$(sed -n 's/^CapPrm:[[:space:]]*//p' "/proc/$1/status" 2>/dev/null | head -n1)
  [ -n "$h" ] || return 0
  v=$((0x$h)); n=0; l=""
  while [ "$v" -ne 0 ] && [ "$n" -lt 63 ]; do
    [ $((v & 1)) -eq 0 ] || l="$l,+cap_$n"
    v=$((v >> 1)); n=$((n + 1))
  done
  echo "${l#,}"
}
cua_exe_sha() {
  s=$(sha256sum "/proc/$1/exe" 2>/dev/null | cut -d' ' -f1)
  if [ -z "$s" ]; then
    R=""
    if [ "$(id -u)" != 0 ]; then R="sudo -n"; $R true 2>/dev/null || { echo ""; return 0; }; fi
    u=$(stat -c %U "/proc/$1" 2>/dev/null) || u=""
    [ -n "$u" ] || { echo ""; return 0; }
    s=$($R runuser -u "$u" -- sha256sum "/proc/$1/exe" 2>/dev/null | cut -d' ' -f1)
    c=$(cua_caps "$1")
    if [ -z "$s" ] && [ -n "$c" ]; then
      s=$($R setpriv --reuid "$u" --regid "$u" --init-groups --inh-caps "$c" --ambient-caps "$c" -- sha256sum "/proc/$1/exe" 2>/dev/null | cut -d' ' -f1)
    fi
  fi
  echo "$s"
}
cua_server_exe() {
  exe=$(cua_exe "$1") || return 1
  case "${exe##*/}" in cua-spacesd|cua-guestd|cua-env-driver) ;; *) return 1;; esac
  args=$(cat "/proc/$1/cmdline" 2>/dev/null | tr '\0' '\n')
  if [ -z "$args" ]; then
    # An exe link that resolved, then no argv: the process exited during the
    # scan (a restart, most often). Skip it; a live one refuses below.
    test -d "/proc/$1" || return 1
    echo "cannot identify cua-spacesd role for pid $1" >&2; return 2
  fi
  arg=$(printf '%s\n' "$args" | sed -n '2p')
  case "$arg" in
    --help|-h|--version|-V) return 1;;
    ''|serve|join|-*) echo "$exe";;
    *) return 1;;
  esac
}
cua_daemon() {
  if exe=$(cua_server_exe "$PPID"); then echo "$PPID $exe"; return 0
  else rc=$?; [ "$rc" = 1 ] || return "$rc"; fi
  found=""
  for p in $(ls /proc 2>/dev/null | grep -E '^[0-9]+$'); do
    [ "$p" != "$PPID" ] || continue
    if exe=$(cua_server_exe "$p"); then
      [ -z "$found" ] || { echo "multiple cua-spacesd servers in the guest" >&2; return 2; }
      found="$p $exe"
    else rc=$?; [ "$rc" = 1 ] || return "$rc"; fi
  done
  [ -n "$found" ] || return 1
  echo "$found"
}
"#;

const ROOT: &str = r#"S=""
if [ "$(id -u)" != 0 ]; then
  S="sudo -n"
  $S true 2>/dev/null || { echo "overlays need root in the guest: run as root or give this user passwordless sudo" >&2; exit 5; }
fi
"#;

/// `$1` name, `$2` explicit target (may be empty). Prints `target=<path>`.
const RESOLVE: &str = r#"set -eu
name=$1; target=$2
if [ -z "$target" ]; then
  case "$name" in
    cua-spacesd)
      # The image's daemon may still be starting: wait for it (bounded).
      i=0; d=""
      while [ $i -lt 120 ]; do
        if d=$(cua_daemon); then break
        else rc=$?; [ "$rc" = 1 ] || exit "$rc"; fi
        sleep 1; i=$((i + 1))
      done
      if [ -n "$d" ]; then target=${d#* }
      elif [ -e /usr/local/bin/cua-spacesd ]; then target=$(readlink -f /usr/local/bin/cua-spacesd)
      else echo "no cua-spacesd runs in this guest" >&2; exit 4; fi ;;
    cua-driver)
      if p=$(command -v cua-driver 2>/dev/null); then target=$(readlink -f "$p"); else target=/usr/local/bin/cua-driver; fi ;;
    *) echo "overlay $name needs a guest path" >&2; exit 4 ;;
  esac
fi
echo "target=$target"
"#;

/// `$1` name `$2` uploaded file `$3` target `$4` sha256 `$5` source `$6`
/// time. Prints `previous=<sha256>`.
const INSTALL: &str = r#"set -eu
name=$1; tmp=$2; dst=$3; want=$4; src=$5; now=$6
got=$(sha256sum "$tmp" | cut -d' ' -f1)
[ "$got" = "$want" ] || { echo "uploaded $name has sha256 $got, expected $want" >&2; exit 3; }
prev=""
[ -f "$dst" ] && prev=$(sha256sum "$dst" | cut -d' ' -f1)
$S mkdir -p "$(dirname "$dst")" /var/lib/cua/overlays
$S cp "$tmp" "$dst.cua-overlay-new"
$S chmod 0755 "$dst.cua-overlay-new"
$S mv -f "$dst.cua-overlay-new" "$dst"
rm -f "$tmp"
got=$(sha256sum "$dst" | cut -d' ' -f1)
[ "$got" = "$want" ] || { echo "$dst has sha256 $got after the rename, expected $want" >&2; exit 3; }
printf '{"name":"%s","path":"%s","sha256":"%s","previous_sha256":"%s","source":"%s","applied_at":"%s"}\n' \
  "$name" "$dst" "$want" "$prev" "$src" "$now" | $S tee "/var/lib/cua/overlays/$name.json" >/dev/null
echo "previous=$prev"
"#;

/// Schedules a restart of the running cua-spacesd in a detached session
/// (this exec runs under it). Prints `pid=<old pid>` and `how=<method>`.
const RESTART_DAEMON: &str = r#"set -eu
d=$(cua_daemon) || { rc=$?; [ "$rc" = 1 ] || exit "$rc"; echo "how="; exit 0; }
pid=${d%% *}
unit=$(sed -n 's#.*/\([^/]*\.service\)$#\1#p' "/proc/$pid/cgroup" 2>/dev/null | head -n1 || true)
prog=""
if test -S /run/supervisor.sock || test -S /var/run/supervisor.sock; then
  programs=$($S supervisorctl status 2>/dev/null | awk '{print $1}' | grep -E '^(cua-spacesd|cua-guestd|cua-env-driver)$' || true)
  for candidate in $programs; do
    managed_pid=$($S supervisorctl pid "$candidate" 2>/dev/null) || managed_pid=""
    if [ "$managed_pid" = "$pid" ]; then
      [ -z "$prog" ] || { echo "multiple supervisor programs identify the selected cua-spacesd server" >&2; exit 2; }
      prog=$candidate
    fi
  done
  [ -n "$prog" ] || { echo "supervisor does not identify the selected cua-spacesd server" >&2; exit 2; }
fi
if [ -n "$prog" ]; then cmd="supervisorctl restart $prog"; how="supervisor:$prog"
elif [ -n "$unit" ] && command -v systemctl >/dev/null 2>&1; then cmd="systemctl restart $unit"; how="systemd:$unit"
else cmd="kill -TERM $pid"; how="signal:$pid"; fi
$S setsid -f sh -c "sleep 1; $cmd" >/dev/null 2>&1 </dev/null
sleep 0.3
echo "pid=$pid"
echo "how=$how"
"#;

/// Prints `<pid> <sha256>` of the running cua-spacesd, or `none` when no
/// serving daemon runs (the process exited, or has not started): the restart
/// wait has to tell that apart from a daemon that runs another build.
const DAEMON_IDENTITY: &str = r#"d=$(cua_daemon) || { rc=$?; case "$rc" in 1) echo none; exit 0;; *) exit "$rc";; esac; }
pid=${d%% *}
echo "$pid $(cua_exe_sha "$pid")"
"#;

/// `$1` program basename `$2` sha256: stops processes running another
/// build of it (restarting a supervisor program of that name instead).
/// Prints `how=<method>`.
const RESTART_PROGRAM: &str = r#"set -eu
prog=$1; want=$2; how=""
if [ -S /run/supervisor.sock ] && $S supervisorctl status "$prog" >/dev/null 2>&1; then
  $S supervisorctl restart "$prog" >/dev/null && how="supervisor:$prog"
fi
stopped=""
for p in $(ls /proc 2>/dev/null | grep -E '^[0-9]+$'); do
  exe=$(cua_exe "$p") || continue
  case "${exe##*/}" in "$prog") ;; *) continue ;; esac
  sha=$(cua_exe_sha "$p")
  [ -n "$sha" ] || continue
  if [ "$sha" != "$want" ]; then $S kill -TERM "$p" 2>/dev/null && stopped="$stopped,$p"; fi
done
[ -n "$stopped" ] && how="${how:+$how;}stopped:${stopped#,}"
echo "how=$how"
"#;

fn field<'a>(stdout: &'a str, key: &str) -> Option<&'a str> {
    stdout
        .lines()
        .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .map(str::trim)
}

/// How overlays reach the guest as root.
enum Guest {
    /// `docker exec -u 0` into a local container.
    Engine { engine: String, container: String },
    /// cua-spacesd's process and file services (root or `sudo -n`).
    Spacesd(Arc<SpacesdClient>),
}

impl Guest {
    /// The engine for a local container sandbox, when its CLI answers.
    async fn engine_for(sandbox: &Sandbox) -> Option<Guest> {
        let info = sandbox.info();
        let container = info.provider_details.get("container_id")?.clone();
        if container.is_empty() {
            return None;
        }
        let engine = std::env::var("CUA_CONTAINER_ENGINE")
            .ok()
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "docker".into());
        let ok = tokio::process::Command::new(&engine)
            .args(["inspect", "-f", "{{.State.Running}}", &container])
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "true");
        ok.then_some(Guest::Engine { engine, container })
    }

    async fn sh(&self, script: String, what: &str) -> Result<String> {
        let (success, stdout, stderr) = match self {
            Guest::Engine { engine, container } => {
                let o = tokio::time::timeout(
                    Duration::from_secs(300),
                    tokio::process::Command::new(engine)
                        .args(["exec", "-u", "0", container, "/bin/sh", "-c", &script])
                        .stdin(std::process::Stdio::null())
                        .output(),
                )
                .await
                .map_err(|_| CuaError::Timeout(format!("overlay {what}: {engine} exec timed out")))?
                .map_err(|e| CuaError::HostCapabilityMissing(format!("{engine} exec: {e}")))?;
                (
                    o.status.success(),
                    String::from_utf8_lossy(&o.stdout).into_owned(),
                    String::from_utf8_lossy(&o.stderr).into_owned(),
                )
            }
            Guest::Spacesd(env) => {
                let o = env.sh(script, Some(120_000)).await?;
                (
                    o.exit.success,
                    String::from_utf8_lossy(&o.stdout).into_owned(),
                    String::from_utf8_lossy(&o.stderr).into_owned(),
                )
            }
        };
        if !success {
            return Err(CuaError::Runtime(format!(
                "overlay {what}: {}",
                stderr.trim().lines().last().unwrap_or("failed")
            )));
        }
        Ok(stdout)
    }

    /// Copies `local` to `guest`; returns the sha256 the transfer reports
    /// (empty when it reports none; the install step checks it anyway).
    async fn upload(&self, local: &str, guest: &str) -> Result<String> {
        match self {
            Guest::Engine { engine, container } => {
                // Streamed through `exec -i` rather than `cp`: gVisor keeps the
                // rootfs overlay (and /tmp) inside the sandbox, where `cp`
                // into the container's filesystem would not be seen.
                let file = std::fs::File::open(local)
                    .map_err(|e| CuaError::NotFound(format!("overlay file {local}: {e}")))?;
                let o = tokio::time::timeout(
                    Duration::from_secs(600),
                    tokio::process::Command::new(engine)
                        .args([
                            "exec",
                            "-i",
                            "-u",
                            "0",
                            container,
                            "/bin/sh",
                            "-c",
                            &format!("umask 077; cat >{}", sq(guest)),
                        ])
                        .stdin(std::process::Stdio::from(file))
                        .output(),
                )
                .await
                .map_err(|_| CuaError::Timeout(format!("overlay upload: {engine} exec timed out")))?
                .map_err(|e| CuaError::HostCapabilityMissing(format!("{engine} exec: {e}")))?;
                if !o.status.success() {
                    return Err(CuaError::Runtime(format!(
                        "overlay upload: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    )));
                }
                Ok(String::new())
            }
            Guest::Spacesd(env) => Ok(env
                .upload_file(local.to_string(), guest.to_string(), None)
                .await?
                .sha256),
        }
    }
}

/// sha256 (hex) and size of a local file.
fn local_digest(path: &str) -> Result<(String, u64)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let meta = std::fs::metadata(path)
        .map_err(|e| CuaError::NotFound(format!("overlay file {path}: {e}")))?;
    if !meta.is_file() {
        return Err(CuaError::InvalidArgument(format!(
            "overlay file {path} is not a file"
        )));
    }
    let mut file = std::fs::File::open(path)
        .map_err(|e| CuaError::NotFound(format!("overlay file {path}: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| CuaError::Internal(format!("reading {path}: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok((hex::encode(hasher.finalize()), meta.len()))
}

fn now_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    // Civil date from days since the epoch (proleptic Gregorian).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

async fn apply_one(
    sandbox: &Sandbox,
    guest: &Guest,
    o: Overlay,
    deadline: Instant,
) -> Result<OverlayResult> {
    o.validate()?;
    let (sha256, size) = local_digest(&o.path)?;
    let stdout = guest
        .sh(
            format!(
                "set -- {} {}\n{FIND_DAEMON}{RESOLVE}",
                sq(&o.name),
                sq(o.target.as_deref().unwrap_or(""))
            ),
            "resolving the guest path",
        )
        .await?;
    let target = field(&stdout, "target")
        .filter(|t| t.starts_with('/') && safe_text(t))
        .ok_or_else(|| CuaError::Runtime(format!("overlay {}: no guest path resolved", o.name)))?
        .to_string();

    let tmp = format!(
        "/tmp/.cua-overlay-{}-{}-{}",
        o.name,
        std::process::id(),
        &sha256[..12]
    );
    let sent = guest.upload(&o.path, &tmp).await?;
    if !sent.is_empty() && !sent.eq_ignore_ascii_case(&sha256) {
        return Err(CuaError::Runtime(format!(
            "overlay {}: uploaded sha256 {sent} differs from the local file's {sha256}",
            o.name
        )));
    }
    let source = o.source.clone().unwrap_or_else(|| o.path.clone());
    let source = if safe_text(&source) {
        source
    } else {
        String::new()
    };
    let stdout = guest
        .sh(
            format!(
                "set -- {} {} {} {} {} {}\n{ROOT}{INSTALL}",
                sq(&o.name),
                sq(&tmp),
                sq(&target),
                sq(&sha256),
                sq(&source),
                sq(&now_rfc3339()),
            ),
            "installing",
        )
        .await?;
    let previous_sha256 = field(&stdout, "previous").unwrap_or_default().to_string();

    let restarted = if o.name == "cua-spacesd" {
        restart_daemon(sandbox, guest, &sha256, deadline).await?
    } else {
        let program = target.rsplit('/').next().unwrap_or_default().to_string();
        let stdout = guest
            .sh(
                format!(
                    "set -- {} {}\n{FIND_DAEMON}{ROOT}{RESTART_PROGRAM}",
                    sq(&program),
                    sq(&sha256)
                ),
                "restarting",
            )
            .await?;
        field(&stdout, "how").unwrap_or_default().to_string()
    };
    Ok(OverlayResult {
        name: o.name,
        target,
        sha256,
        previous_sha256,
        size,
        restarted,
    })
}

/// Restarts the guest's cua-spacesd and waits (bounded by `deadline`)
/// until a new process runs the injected build. Times out with an observation
/// that says whether the daemon exited, kept another build, or refused to be
/// read.
async fn restart_daemon(
    sandbox: &Sandbox,
    guest: &Guest,
    injected: &str,
    deadline: Instant,
) -> Result<String> {
    let identity = format!("{FIND_DAEMON}{DAEMON_IDENTITY}");
    // Already running this build (the same overlay applied twice): no restart.
    if let Ok(out) = guest.sh(identity.clone(), "identity").await
        && out.split_whitespace().nth(1) == Some(injected)
    {
        return Ok(String::new());
    }
    let stdout = guest
        .sh(
            format!("{FIND_DAEMON}{ROOT}{RESTART_DAEMON}"),
            "restarting cua-spacesd",
        )
        .await?;
    let how = field(&stdout, "how").unwrap_or_default().to_string();
    if how.is_empty() {
        return Err(CuaError::Runtime(
            "overlay cua-spacesd: the daemon process was not found in the guest".into(),
        ));
    }
    let old_pid = field(&stdout, "pid").unwrap_or_default().to_string();
    let mut last = None;
    // Bounded: one probe per second until the deadline.
    for _ in 0..600 {
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        // Through spacesd, a fresh attachment each time (the old process is
        // gone); through the engine, the same exec.
        let probe = match guest {
            Guest::Engine { .. } => guest.sh(identity.clone(), "identity").await,
            Guest::Spacesd(_) => match sandbox.spacesd(Some(5_000)).await {
                Ok(env) => Guest::Spacesd(env).sh(identity.clone(), "identity").await,
                Err(e) => Err(e),
            },
        };
        let observed = Identity::of(probe);
        if let Identity::Daemon { pid, sha256 } = &observed
            && pid != &old_pid
            && sha256 == injected
        {
            return Ok(how);
        }
        last = Some(observed);
    }
    Err(CuaError::Timeout(format!(
        "overlay cua-spacesd: {}",
        restart_timeout_message(last.as_ref())
    )))
}

/// What one identity probe observed of the guest's cua-spacesd.
#[derive(Debug, PartialEq, Eq)]
enum Identity {
    /// A serving daemon; `sha256` is empty when its executable cannot be read.
    Daemon { pid: String, sha256: String },
    /// No serving cua-spacesd process: it exited, or has not started.
    Gone,
    /// The probe itself failed (an ambiguous guest, or a refused exec).
    Failed(String),
}

impl Identity {
    /// Classifies one probe. [`DAEMON_IDENTITY`] prints `none` or
    /// `<pid> <sha256>`; anything else is a probe that answered nothing
    /// usable.
    fn of(probe: Result<String>) -> Identity {
        let out = match probe {
            Ok(out) => out,
            Err(e) => return Identity::Failed(e.to_string()),
        };
        let mut parts = out.split_whitespace();
        match (parts.next(), parts.next(), parts.next()) {
            (Some("none"), None, None) => Identity::Gone,
            (Some(pid), sha256, None) if pid.bytes().all(|b| b.is_ascii_digit()) => {
                Identity::Daemon {
                    pid: pid.to_string(),
                    sha256: sha256.unwrap_or_default().to_string(),
                }
            }
            _ => Identity::Failed(format!("the identity probe answered {out:?}")),
        }
    }
}

/// The timeout diagnostic for the last observation. A wait that ended with no
/// daemon must not read like a daemon running another build.
fn restart_timeout_message(observed: Option<&Identity>) -> String {
    match observed {
        None => "no identity probe ran before the deadline".into(),
        Some(Identity::Gone) => "the daemon exited and no cua-spacesd process ran again".into(),
        Some(Identity::Daemon { pid, sha256 }) if sha256.is_empty() => {
            format!("pid {pid}: its executable's sha256 could not be read")
        }
        Some(Identity::Daemon { pid, sha256 }) => format!(
            "the restarted daemon does not run the injected build (pid {pid} runs sha256 {})",
            sha256.chars().take(12).collect::<String>()
        ),
        Some(Identity::Failed(e)) => format!("the restart verification failed: {e}"),
    }
}

#[uniffi::export]
impl Sandbox {
    /// Injects binaries (see [`Overlay`]): each replaces its guest file
    /// atomically, is recorded under `/var/lib/cua/overlays` with its
    /// sha256, and what runs it is restarted. Local containers go through
    /// the container engine; other sandboxes need cua-spacesd and root (or
    /// passwordless sudo) in the guest. `timeout_ms`
    /// bounds a cua-spacesd restart (default 180 s).
    #[uniffi::method(default(timeout_ms = None))]
    pub async fn overlay(
        self: Arc<Self>,
        overlays: Vec<Overlay>,
        timeout_ms: Option<u32>,
    ) -> Result<Vec<OverlayResult>> {
        for o in &overlays {
            o.validate()?;
        }
        let timeout = Duration::from_millis(u64::from(timeout_ms.unwrap_or(180_000)));
        let ordered_has_daemon = overlays.iter().any(|o| o.name == "cua-spacesd");
        run(async move {
            let deadline = Instant::now() + timeout;
            let guest = match Guest::engine_for(&self).await {
                Some(g) => {
                    // Replacing the daemon: let the image's own start first,
                    // so there is a running process to resolve and restart.
                    if ordered_has_daemon {
                        let _ = self.spacesd(Some(120_000)).await;
                    }
                    g
                }
                None => Guest::Spacesd(self.spacesd(Some(120_000)).await?),
            };
            // cua-spacesd last: its restart drops the connection the others use.
            let mut ordered = overlays;
            ordered.sort_by_key(|o| o.name == "cua-spacesd");
            let mut out = Vec::with_capacity(ordered.len());
            for o in ordered {
                out.push(apply_one(&self, &guest, o, deadline).await?);
            }
            Ok(out)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake /proc for `script`: `ls` lists `processes`, and each answers
    /// `readlink /proc/PID/exe`, `cat /proc/PID/cmdline` and
    /// `sha256sum /proc/PID/exe`. Pids in `exiting` answer their exe link but
    /// no cmdline: the process was there when the scan started and exited
    /// before its argv was read. `test -d /proc/PID` answers the same way, so
    /// no test depends on what the host's /proc happens to hold.
    #[cfg(unix)]
    fn daemon_shell_exiting(
        processes: &[(&str, &str, &str, &str)],
        exiting: &[&str],
        setup: &str,
        script: &str,
    ) -> std::process::Output {
        let mut fixture = String::new();
        for (command, suffix, column) in [
            ("readlink", "exe", 1),
            ("cat", "cmdline", 2),
            ("sha256sum", "exe", 3),
        ] {
            fixture.push_str(&format!("{command}() {{ case \"$1\" in\n"));
            for &(pid, exe, args, hash) in processes {
                let output = match column {
                    1 => format!("printf '%s\\n' {}", sq(exe)),
                    2 if exiting.contains(&pid) => "return 1".to_string(),
                    2 => format!(
                        "printf '%s\\0' {}",
                        std::iter::once(exe)
                            .chain(args.split('\n').filter(|arg| !arg.is_empty()))
                            .map(sq)
                            .collect::<Vec<_>>()
                            .join(" ")
                    ),
                    _ => format!("printf '%s\\n' {}", sq(hash)),
                };
                fixture.push_str(&format!("/proc/{pid}/{suffix}) {output};;\n"));
            }
            fixture.push_str(if command == "readlink" {
                "*) echo /bin/sh;; esac; }\n"
            } else {
                "*) return 1;; esac; }\n"
            });
        }
        fixture.push_str(&format!(
            "ls() {{ printf '%s\\n' {}; }}\n",
            processes
                .iter()
                .map(|p| sq(p.0))
                .collect::<Vec<_>>()
                .join(" ")
        ));
        let gone = exiting
            .iter()
            .map(|pid| format!("\"-d /proc/{pid}\") return 1;;"))
            .collect::<String>();
        fixture.push_str(&format!(
            "test() {{ case \"$*\" in {gone}\"-d /proc/\"*) return 0;; *) command test \"$@\";; esac; }}\n"
        ));
        std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("{FIND_DAEMON}\n{fixture}\n{setup}\n{script}"))
            .output()
            .unwrap()
    }

    #[cfg(unix)]
    fn daemon_shell(
        processes: &[(&str, &str, &str, &str)],
        setup: &str,
        script: &str,
    ) -> std::process::Output {
        daemon_shell_exiting(processes, &[], setup, script)
    }

    #[cfg(unix)]
    #[test]
    fn daemon_identity_ignores_helpers() {
        for (helper_hash, server_hash) in [("old", "new"), ("new", "old")] {
            let out = daemon_shell(
                &[
                    (
                        "25",
                        "/usr/local/bin/cua-spacesd (deleted)",
                        "volume-helper\n--allow-uid\n1000",
                        helper_hash,
                    ),
                    ("30", "/usr/local/bin/cua-spacesd", "", server_hash),
                ],
                "",
                DAEMON_IDENTITY,
            );
            assert!(out.status.success(), "{out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                format!("30 {server_hash}")
            );
        }
    }

    /// The image starts cua-spacesd as `cua` holding CAP_SETUID, CAP_SETGID and
    /// CAP_KILL (permitted 0xe0). The kernel then refuses `/proc/PID/exe` to
    /// plain root and to the owner alike; only the owner holding the same
    /// capabilities may read it.
    #[cfg(unix)]
    const UNREADABLE_EXE: &str = r#"
sed() { case "$*" in *CapPrm*) echo 00000000000000e0;; *) command sed "$@";; esac; }
sha256sum() { return 1; }
stat() { echo cua; }
runuser() { return 1; }
setpriv() {
  [ "$*" = "--reuid cua --regid cua --init-groups --inh-caps +cap_5,+cap_6,+cap_7 --ambient-caps +cap_5,+cap_6,+cap_7 -- sha256sum /proc/30/exe" ] || return 1
  echo "new  /proc/30/exe"
}
"#;

    #[cfg(unix)]
    #[test]
    fn daemon_identity_reads_an_exe_only_its_capabilities_open() {
        let process = [("30", "/usr/local/bin/cua-spacesd", "", "unused")];
        let root = format!("id() {{ echo 0; }}\n{UNREADABLE_EXE}");
        let out = daemon_shell(&process, &root, DAEMON_IDENTITY);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "30 new");

        // Not root: the same read goes through passwordless sudo.
        let sudo = "id() { echo 1000; }\nsudo() { [ \"$1\" = -n ] && shift; \"$@\"; }";
        let out = daemon_shell(
            &process,
            &format!("{sudo}\n{UNREADABLE_EXE}"),
            DAEMON_IDENTITY,
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "30 new");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_identity_is_empty_when_the_exe_cannot_be_read() {
        let process = [("30", "/usr/local/bin/cua-spacesd", "", "unused")];
        // Root, but neither the owner nor the owner with its capabilities can.
        let root = format!("id() {{ echo 0; }}\n{UNREADABLE_EXE}\nsetpriv() {{ return 1; }}");
        let out = daemon_shell(&process, &root, DAEMON_IDENTITY);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "30");
        // Not root and no sudo: nothing to retry with.
        let user = format!("id() {{ echo 1000; }}\nsudo() {{ return 1; }}\n{UNREADABLE_EXE}");
        let out = daemon_shell(&process, &user, DAEMON_IDENTITY);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "30");
    }

    /// A pid no process can have: above the kernel's `PID_MAX_LIMIT`
    /// (4194304). `daemon_shell`'s fake /proc does not answer for it, so the
    /// script reads the real `/proc` entry, exactly as it does for the parent
    /// `docker exec` gives the probe (a host-namespace pid that has no
    /// `/proc` entry inside the container).
    #[cfg(unix)]
    fn absent_pid() -> &'static str {
        "4194305"
    }

    /// The issue's `overlay identity: /bin/sh: 3: cannot open
    /// /proc/<pid>/cmdline: No such file` came from the exe fallback: the
    /// `2>/dev/null` behind a failed `<` redirect cannot suppress the shell's
    /// own message, and the restart report is built from the probe's last
    /// stderr line. Reading an absent pid must stay quiet.
    #[cfg(unix)]
    #[test]
    fn daemon_identity_does_not_report_an_absent_pids_exe_read() {
        let out = daemon_shell(
            &[("30", "/usr/local/bin/cua-spacesd", "serve", "new")],
            "readlink() { return 1; }",
            &format!("cua_exe {}; echo rc=$?", absent_pid()),
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "rc=1");
        assert!(
            out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// The restart wait has to tell "the daemon exited" from "it runs another
    /// build". A probe that sees no serving daemon says `none`, so the caller
    /// classifies the observation instead of reading a `/proc` message.
    #[cfg(unix)]
    #[test]
    fn daemon_identity_reports_no_serving_daemon_as_none() {
        let out = daemon_shell(
            &[("1", "/usr/sbin/init", "init", "aaa")],
            "",
            DAEMON_IDENTITY,
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "none");
        assert!(
            out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A cua-spacesd that exits between its exe read and its argv read is the
    /// reported race, not a failed identity check. The scan skips it and
    /// still answers with the daemon that is there.
    #[cfg(unix)]
    #[test]
    fn daemon_identity_skips_a_process_that_exits_during_the_scan() {
        let out = daemon_shell_exiting(
            &[
                ("25", "/usr/local/bin/cua-spacesd", "serve", "old"),
                ("30", "/usr/local/bin/cua-spacesd", "serve", "new"),
            ],
            &["25"],
            "",
            DAEMON_IDENTITY,
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "30 new");
    }

    #[test]
    fn identity_probes_classify_each_answer() {
        let ok = |s: &str| Identity::of(Ok(s.to_string()));
        assert_eq!(ok("none\n"), Identity::Gone);
        assert_eq!(
            ok("30 "),
            Identity::Daemon {
                pid: "30".into(),
                sha256: String::new(),
            }
        );
        assert_eq!(
            ok("30 new\n\n"),
            Identity::Daemon {
                pid: "30".into(),
                sha256: "new".into(),
            }
        );
        for answer in ["", "garbage", "none 30", "30 new extra"] {
            assert!(matches!(ok(answer), Identity::Failed(_)), "{answer:?}");
        }
        assert!(matches!(
            Identity::of(Err(CuaError::Runtime("no answer".into()))),
            Identity::Failed(e) if e.contains("no answer")
        ));
    }

    /// The reported confusion was one message covering both a daemon that had
    /// exited and a daemon running another build. Each observation names
    /// itself now.
    #[test]
    fn restart_timeouts_name_what_was_observed() {
        let gone = restart_timeout_message(Some(&Identity::Gone));
        assert!(gone.contains("exited"), "{gone}");
        assert!(!gone.contains("injected build"), "{gone}");

        let other = restart_timeout_message(Some(&Identity::Daemon {
            pid: "30".into(),
            sha256: "0123456789abcdef".into(),
        }));
        assert!(other.contains("does not run the injected build"), "{other}");
        assert!(other.contains("pid 30 runs sha256 0123456789ab"), "{other}");

        let unreadable = restart_timeout_message(Some(&Identity::Daemon {
            pid: "30".into(),
            sha256: String::new(),
        }));
        assert!(
            unreadable.contains("pid 30: its executable's sha256 could not be read"),
            "{unreadable}"
        );

        let failed =
            restart_timeout_message(Some(&Identity::Failed("overlay identity: boom".into())));
        assert!(failed.contains("overlay identity: boom"), "{failed}");

        let none = restart_timeout_message(None);
        assert!(none.contains("no identity probe"), "{none}");
    }

    #[cfg(unix)]
    #[test]
    fn daemon_selection_accepts_serving_roles_and_aliases() {
        for name in ["cua-spacesd", "cua-guestd", "cua-env-driver"] {
            for args in ["", "serve", "join", "--listen\n127.0.0.1:3211"] {
                let exe = format!("/usr/local/bin/{name}");
                let out = daemon_shell(&[("30", &exe, args, "new")], "", DAEMON_IDENTITY);
                assert!(out.status.success(), "{name} {args}: {out:?}");
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "30 new");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn daemon_selection_rejects_nonserving_roles() {
        for args in [
            "volume-helper",
            "volume-mount",
            "token-sync",
            "doctor",
            "build-info",
            "check-permissions",
            "legacy",
            "--help",
            "-h",
            "--version",
            "-V",
            "unknown",
        ] {
            let out = daemon_shell(
                &[("25", "/usr/local/bin/cua-spacesd", args, "old")],
                "",
                "cua_daemon",
            );
            assert_eq!(out.status.code(), Some(1), "{args}: {out:?}");
            assert!(out.stdout.is_empty());
        }
    }

    #[cfg(unix)]
    #[test]
    fn daemon_selection_refuses_ambiguous_or_unreadable_identity() {
        let processes = [
            ("25", "/usr/local/bin/cua-spacesd", "serve", "old"),
            ("30", "/usr/local/bin/cua-spacesd", "join", "new"),
        ];
        let out = daemon_shell(&processes, "", "cua_daemon");
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("multiple cua-spacesd servers"));
        let out = daemon_shell(&processes[..1], "cat() { return 1; }", "cua_daemon");
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("cannot identify cua-spacesd role"));
        let out = daemon_shell(&processes, "", &format!("set -- cua-spacesd ''\n{RESOLVE}"));
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("target="));
    }

    #[cfg(unix)]
    #[test]
    fn daemon_selection_prefers_its_serving_parent() {
        let out = daemon_shell(
            &[
                ("$PPID", "/usr/local/bin/cua-spacesd", "join", "parent"),
                ("30", "/usr/local/bin/cua-spacesd", "serve", "other"),
            ],
            "",
            DAEMON_IDENTITY,
        );
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .nth(1),
            Some("parent")
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemon_restart_matches_supervisor_pid_or_refuses() {
        let fixture = r#"
S=""
sleep() { :; }
setsid() { printf '%s\n' "$*" >&2; }
sed() { case "$*" in */cgroup*) return 0;; *) command sed "$@";; esac; }
test() { if [ "$1" = -S ]; then [ "$SUPERVISOR" != absent ]; else command test "$@"; fi; }
supervisorctl() {
  [ "$SUPERVISOR" != error ] || return 1
  if [ "$1" = pid ] && [ "$SUPERVISOR" = pid-error ]; then return 1; fi
  case "$1" in
    status) printf '%s\n' 'cua-guestd RUNNING pid 25, uptime 0:01:00' 'cua-spacesd RUNNING pid 30, uptime 0:01:00';;
    pid) case "$2" in cua-guestd) echo 25;; cua-spacesd) echo "$SERVER_PID";; esac;;
  esac
}
"#;
        for (mode, pid, expected) in [
            ("present", "30", Some("supervisor:cua-spacesd")),
            ("absent", "30", Some("signal:30")),
            ("present", "99", None),
            ("error", "30", None),
            ("pid-error", "30", None),
        ] {
            let setup = format!("{fixture}\nSUPERVISOR={mode}; SERVER_PID={pid}");
            let out = daemon_shell(
                &[("30", "/usr/local/bin/cua-spacesd", "serve", "new")],
                &setup,
                RESTART_DAEMON,
            );
            if let Some(how) = expected {
                assert!(out.status.success(), "{out:?}");
                assert!(
                    String::from_utf8_lossy(&out.stdout).contains(&format!("how={how}")),
                    "{out:?}"
                );
            } else {
                assert_eq!(out.status.code(), Some(2), "{out:?}");
                assert!(
                    String::from_utf8_lossy(&out.stderr)
                        .contains("supervisor does not identify the selected cua-spacesd server")
                );
                assert!(!String::from_utf8_lossy(&out.stderr).contains("sleep 1;"));
            }
        }
    }

    #[test]
    fn parses_specs() {
        let o = Overlay::parse("cua-driver=./target/release/cua-driver").unwrap();
        assert_eq!(o.name, "cua-driver");
        assert_eq!(o.path, "./target/release/cua-driver");
        assert_eq!(o.target, None);
        let o = Overlay::parse("tool=/tmp/a:b/tool:/opt/bin/tool").unwrap();
        assert_eq!(o.path, "/tmp/a:b/tool");
        assert_eq!(o.target.as_deref(), Some("/opt/bin/tool"));
        let o = Overlay::parse("cua-spacesd=C:/build/cua-spacesd").unwrap();
        assert_eq!(o.path, "C:/build/cua-spacesd");
        assert_eq!(o.target, None);
        assert!(Overlay::parse("cua-driver").is_err());
        assert!(
            Overlay::parse("tool=./tool").is_err(),
            "unknown names need a guest path"
        );
        assert!(Overlay::parse("../x=./x:/opt/x").is_err());
        assert!(Overlay::parse("x y=./x:/opt/x").is_err());
        assert!(Overlay::parse("x=./x:/opt/\"x").is_err());
        assert!(Overlay::parse("cua-driver=").is_err());
    }

    #[test]
    fn quoting_is_shell_safe() {
        assert_eq!(sq("a b"), "'a b'");
        assert_eq!(sq("it's"), "'it'\\''s'");
    }

    #[test]
    fn fields_are_read_from_script_output() {
        let out = "noise\ntarget=/usr/local/bin/cua-guestd\nprevious=\n";
        assert_eq!(field(out, "target"), Some("/usr/local/bin/cua-guestd"));
        assert_eq!(field(out, "previous"), Some(""));
        assert_eq!(field(out, "how"), None);
    }

    #[test]
    fn digests_local_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("abc");
        std::fs::write(&p, b"abc").unwrap();
        let (sha, size) = local_digest(p.to_str().unwrap()).unwrap();
        assert_eq!(
            sha,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(size, 3);
        assert!(local_digest(dir.path().to_str().unwrap()).is_err());
        assert!(local_digest("/nonexistent/cua-overlay").is_err());
    }

    #[test]
    fn timestamps_are_rfc3339() {
        let t = now_rfc3339();
        assert_eq!(t.len(), 20, "{t}");
        assert!(t.starts_with("20") && t.ends_with('Z') && t.as_bytes()[10] == b'T');
    }
}
