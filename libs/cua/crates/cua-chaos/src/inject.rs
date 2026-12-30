//! Fault injection. A [`FaultTable`] maps a fault name of a plan to the
//! shell command that causes it and the one that undoes it, with `{arg}`
//! placeholders filled from the plan step. The table is data, so each
//! client (a gateway, the daemon, a Space on a pool host) supplies its own
//! commands; [`FaultTable::host_defaults`] has the generic Linux ones.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How long an undo may take.
pub(crate) const UNDO_TIMEOUT: Duration = Duration::from_secs(60);

/// How a fault is applied and undone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FaultCmd {
    /// A `sh -c` script; `{name}` is replaced by the step's argument `name`.
    pub apply: String,
    /// Run when the run ends (or by a heal step), newest first. Empty: none.
    #[serde(default)]
    pub undo: String,
}

/// Fault name -> commands.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FaultTable {
    pub faults: BTreeMap<String, FaultCmd>,
}

/// A fault that was applied and may need undoing.
#[derive(Debug, Clone)]
pub struct Applied {
    pub name: String,
    pub undo: Option<String>,
}

fn fill(tpl: &str, args: &BTreeMap<String, serde_json::Value>) -> String {
    let mut s = tpl.to_string();
    for (k, v) in args {
        let val = match v {
            serde_json::Value::String(x) => x.clone(),
            o => o.to_string(),
        };
        // Arguments come from a plan we generated; keep them shell-inert.
        let safe: String = val
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || "-_./:=,@".contains(*c))
            .collect();
        s = s.replace(&format!("{{{k}}}"), &safe);
    }
    s
}

/// Defines the `kill` of every script [`run_sh`] runs: the part of the KILL
/// RULE that only holds at run time, when the target is known.
const KILL_GUARD: &str = include_str!("kill_guard.sh");

/// Commands that run another one themselves, past the `kill` of
/// [`KILL_GUARD`].
const WRAPPERS: &[&str] = &[
    "builtin", "busybox", "command", "doas", "env", "exec", "ionice", "nice", "nohup", "setsid",
    "stdbuf", "sudo", "time", "timeout", "xargs",
];

/// Commands with a `kill` of their own, for what they manage.
const MANAGERS: &[&str] = &["docker", "nerdctl", "podman"];

/// The KILL RULE: a chaos script may signal only a PID it recorded when it
/// started the target (`kill -KILL "$(cat "$CHAOS_ROOT/x.pid")"`), and only
/// while that same process runs, which its recorded start time tells. Pattern
/// kills (`pkill`, `killall`, `pgrep`) and process-group or all-process
/// signals (`kill 0`, `kill -1`, `kill -- -N`) are refused, so a typo in a
/// pattern can never signal a process the run did not start. (A broad
/// `pkill -f x` once terminated most of a developer laptop's processes.)
/// This reads the text; the target itself is checked as the script runs, by
/// the `kill` that `kill_guard.sh` defines, so a `kill` that would go past
/// that one (`/bin/kill`, `sudo kill`, `sh -c 'kill ...'`) is refused too.
/// [`run_sh`] applies both to every script the runner executes.
pub fn lint_script(script: &str) -> Result<(), String> {
    for word in ["pkill", "killall", "pgrep", "skill "] {
        if script.contains(word) {
            return Err(format!(
                "refusing '{word}' in a chaos script: signal recorded PIDs only"
            ));
        }
    }
    let name = |w: &String| w.rsplit('/').next().unwrap_or_default().to_string();
    let among = |ws: &[String], list: &[&str]| ws.iter().any(|w| list.contains(&&*name(w)));
    // Once a shell was given a script (`sh -c '...'`), what follows may be
    // that script.
    let mut nested = false;
    for words in commands(script) {
        for (i, w) in words.iter().enumerate() {
            let before = &words[..i];
            if w.starts_with('-')
                && !w.starts_with("--")
                && w.contains('c')
                && among(before, &["sh", "bash", "dash", "ksh", "zsh"])
            {
                nested = true;
            }
            if name(w) != "kill" {
                continue;
            }
            lint_kill(&words[i + 1..])?;
            if among(before, MANAGERS) {
                continue;
            }
            if nested || w != "kill" || among(before, WRAPPERS) {
                return Err(format!(
                    "refusing '{w}' through another command: only the script's own `kill` checks its target"
                ));
            }
        }
    }
    Ok(())
}

/// The words of each simple command in `script`, quotes removed (a quoted
/// script, `sh -c '...'`, is read like the rest). A command substitution is
/// a command of its own, and stays one word of the command around it.
fn commands(script: &str) -> Vec<Vec<String>> {
    fn end_word(cur: &mut (Vec<String>, String)) {
        if !cur.1.is_empty() {
            cur.0.push(std::mem::take(&mut cur.1));
        }
    }
    let script = script.replace("\\\n", " ");
    let mut out = Vec::new();
    let mut cur = (Vec::new(), String::new());
    // The commands around the current substitution, and what closes it.
    let mut outer: Vec<((Vec<String>, String), char)> = Vec::new();
    for c in script.chars() {
        let closes = outer.last().is_some_and(|(_, close)| *close == c);
        match c {
            '"' | '\'' | '\\' => {}
            _ if closes => {
                end_word(&mut cur);
                out.push(std::mem::take(&mut cur.0));
                if let Some((around, _)) = outer.pop() {
                    cur = around;
                }
            }
            '(' | '`' => {
                // Something stands here, whatever the command prints.
                cur.1.push('$');
                let close = if c == '(' { ')' } else { '`' };
                outer.push((std::mem::take(&mut cur), close));
            }
            ';' | '&' | '|' | ')' | '\n' => {
                end_word(&mut cur);
                out.push(std::mem::take(&mut cur.0));
            }
            c if c.is_whitespace() => end_word(&mut cur),
            c => cur.1.push(c),
        }
    }
    end_word(&mut cur);
    out.push(cur.0);
    for ((words, word), _) in outer {
        let mut around = (words, word);
        end_word(&mut around);
        out.push(around.0);
    }
    out
}

/// Checks the arguments of one `kill`.
fn lint_kill(args: &[String]) -> Result<(), String> {
    let refuse = |a: &str| Err(format!("refusing 'kill {a}': broad signal"));
    let mut targets = args;
    if let Some((first, rest)) = args.split_first() {
        let named = |s: &str| s.starts_with(|c: char| c.is_ascii_alphabetic());
        match first.strip_prefix('-') {
            Some("l" | "L") => return Ok(()),
            Some("s" | "n" | "-signal") => targets = rest.get(1..).unwrap_or_default(),
            Some(sig) if named(sig) || sig.starts_with("-signal=") => targets = rest,
            // `-9 PID`; alone, a number is a process group. `-1 PID` would
            // be SIGHUP, but reads as every process: write `-HUP`.
            Some(sig)
                if sig.parse::<u32>().is_ok_and(|n| n != 1) && (sig == "0" || !rest.is_empty()) =>
            {
                targets = rest;
            }
            _ => {}
        }
    }
    for a in targets {
        if a == "--" {
            continue;
        }
        // A number no PID has wraps around to a negative one.
        let number = !a.is_empty() && a.bytes().all(|b| b.is_ascii_digit());
        if a.starts_with('-') || number && !a.parse::<i32>().is_ok_and(|n| n > 1) {
            return refuse(a);
        }
    }
    Ok(())
}

/// Bytes kept of each stream of a child; the rest is read and dropped.
const OUTPUT_MAX: usize = 4 << 20;

/// How long a finished child's streams may stay open: a daemon it started in
/// the background inherits them and holds them for as long as it lives.
const STREAMS_GRACE: Duration = Duration::from_millis(500);

/// How a child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    /// By itself; whether it succeeded.
    Exited(bool),
    /// Killed after `kill_after`.
    Killed,
    /// Killed at the deadline.
    TimedOut,
}

/// A finished child.
pub(crate) struct Finished {
    pub(crate) end: End,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Reads a stream to its end in the background, so that the child never
/// waits for a reader; `done` is told at the end.
fn drain(
    mut from: impl std::io::Read + Send + 'static,
    done: mpsc::Sender<()>,
) -> Arc<Mutex<Vec<u8>>> {
    let kept = Arc::new(Mutex::new(Vec::new()));
    let into = kept.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 16 * 1024];
        loop {
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut v = into.lock().expect("output");
                    let room = OUTPUT_MAX.saturating_sub(v.len());
                    v.extend_from_slice(&buf[..n.min(room)]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = done.send(());
    });
    kept
}

/// Runs `c` to its end, or kills it after `kill_after` (when the plan says
/// so) or `timeout`.
pub(crate) fn run_child(
    c: &mut Command,
    kill_after: Option<Duration>,
    timeout: Duration,
) -> std::io::Result<Finished> {
    let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let (tx, rx) = mpsc::channel();
    let streams = [
        child.stdout.take().map(|s| drain(s, tx.clone())),
        child.stderr.take().map(|s| drain(s, tx)),
    ];
    let start = Instant::now();
    let end = loop {
        if let Some(st) = child.try_wait()? {
            break End::Exited(st.success());
        }
        let killed = if kill_after.is_some_and(|k| start.elapsed() >= k) {
            End::Killed
        } else if start.elapsed() > timeout {
            End::TimedOut
        } else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        child.kill()?;
        child.wait()?;
        break killed;
    };
    let grace = Instant::now() + STREAMS_GRACE;
    for _ in &streams {
        let _ = rx.recv_timeout(grace.saturating_duration_since(Instant::now()));
    }
    let [stdout, stderr] = streams.map(|s| {
        s.map(|v| String::from_utf8_lossy(&v.lock().expect("output")).into_owned())
            .unwrap_or_default()
    });
    Ok(Finished {
        end,
        stdout,
        stderr,
    })
}

/// Runs a script with a deadline; its standard output, or why it failed
/// (with what it printed). A script the KILL RULE refuses never runs, and
/// its `kill` signals only a recorded process ([`lint_script`]).
pub fn run_sh(script: &str, env: &[(String, String)], timeout: Duration) -> Result<String, String> {
    lint_script(script)?;
    let mut c = Command::new("sh");
    c.arg("-c").arg(format!("{KILL_GUARD}\n{script}"));
    for (k, v) in env {
        c.env(k, v);
    }
    let done = run_child(&mut c, None, timeout).map_err(|e| e.to_string())?;
    match done.end {
        End::Exited(true) => Ok(done.stdout),
        End::Exited(false) => Err(format!("{}{}", done.stdout, done.stderr)),
        End::Killed | End::TimedOut => Err("timed out".into()),
    }
}

impl FaultTable {
    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(s)
    }

    /// Generic Linux faults. `$CHAOS_DIR` holds pidfiles written by the
    /// scenario (`gateway.pid`, `daemon.pid`), each with the start time of
    /// its process (`gateway.pid.started`, see `kill_guard.sh`), start
    /// scripts (`gateway.start`, `daemon.start`) and the port a partition
    /// cuts off (`gateway.port`); nothing here matches processes by name, so
    /// a campaign only ever kills what it started.
    pub fn host_defaults() -> Self {
        let mut f = BTreeMap::new();
        let mut add = |n: &str, a: &str, u: &str| {
            f.insert(
                n.to_string(),
                FaultCmd {
                    apply: a.into(),
                    undo: u.into(),
                },
            );
        };
        add(
            "gateway_kill",
            "kill -KILL \"$(cat \"$CHAOS_DIR/gateway.pid\")\"",
            "",
        );
        add("gateway_start", "sh \"$CHAOS_DIR/gateway.start\"", "");
        add(
            "daemon_kill",
            "kill -KILL \"$(cat \"$CHAOS_DIR/daemon.pid\")\"",
            "",
        );
        add("daemon_start", "sh \"$CHAOS_DIR/daemon.start\"", "");
        let port = "port=$(cat \"$CHAOS_DIR/gateway.port\") || exit 1; ";
        let rule = "OUTPUT -p tcp --dport \"$port\" -m comment --comment cua-chaos -j DROP";
        // A heal step takes the rule away before the run undoes the fault:
        // the second finds none, which is not an error.
        let heal = format!(
            "{port}if sudo -n iptables -C {rule} 2>/dev/null; then sudo -n iptables -D {rule}; fi"
        );
        add(
            "partition",
            &format!("{port}sudo -n iptables -I {rule}"),
            &heal,
        );
        add("partition_heal", &heal, "");
        f.into()
    }
}

impl From<BTreeMap<String, FaultCmd>> for FaultTable {
    fn from(faults: BTreeMap<String, FaultCmd>) -> Self {
        FaultTable { faults }
    }
}

impl FaultTable {
    /// Applies the fault `name`; `Err` carries the command output. A script
    /// that failed or timed out may have done part of its work, so it is
    /// undone before this returns.
    pub fn apply(
        &self,
        name: &str,
        args: &BTreeMap<String, serde_json::Value>,
        env: &[(String, String)],
    ) -> Result<Applied, String> {
        let Some(cmd) = self.faults.get(name) else {
            return Err(format!("no command for fault '{name}'"));
        };
        let script = fill(&cmd.apply, args);
        // As it will run, and before the fault it would have to undo.
        let undo = fill(&cmd.undo, args);
        lint_script(&undo)?;
        // A script that is refused never ran: nothing to undo.
        lint_script(&script).map_err(|e| format!("fault '{name}' failed: {e}"))?;
        if let Err(out) = run_sh(&script, env, Duration::from_secs(120)) {
            let mut why = format!("fault '{name}' failed: {}", out.trim());
            if !undo.is_empty()
                && let Err(out) = run_sh(&undo, env, UNDO_TIMEOUT)
            {
                why.push_str(&format!("; its undo failed: {}", out.trim()));
            }
            return Err(why);
        }
        Ok(Applied {
            name: name.into(),
            undo: (!undo.is_empty()).then_some(undo),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_filled_and_shell_inert() {
        let mut a = BTreeMap::new();
        a.insert("port".into(), serde_json::json!(8080));
        a.insert("path".into(), serde_json::json!("/x; rm -rf /"));
        assert_eq!(fill("p={port} q={path}", &a), "p=8080 q=/xrm-rf/");
    }

    #[test]
    fn apply_runs_the_command_and_remembers_the_undo() {
        let mut t = FaultTable::default();
        t.faults.insert(
            "touch".into(),
            FaultCmd {
                apply: "test \"$X\" = 1".into(),
                undo: "echo undo {n}".into(),
            },
        );
        let mut args = BTreeMap::new();
        args.insert("n".into(), serde_json::json!(3));
        let a = t
            .apply("touch", &args, &[("X".into(), "1".into())])
            .unwrap();
        assert_eq!(a.undo.as_deref(), Some("echo undo 3"));
        assert!(t.apply("touch", &args, &[]).is_err());
        assert!(t.apply("nope", &args, &[]).is_err());
    }

    #[test]
    fn the_kill_rule_refuses_pattern_and_broad_kills() {
        for bad in [
            "pkill -f x",
            "killall cua",
            "kill $(pgrep cua)",
            "kill -9 -1",
            "kill -KILL 0",
            "kill -KILL \"-1\"",
            "echo a; kill 1",
            "kill -KILL -123",
            "kill -123",
            "kill -- -123",
            "kill -9 -- -$PGID",
            "kill -TERM -\"$(cat x.pid)\"",
            "kill -s KILL -5",
            "kill -KILL '-1'",
            "/bin/kill -KILL -1",
            "x=`kill -9 0`",
            "sh -c 'kill -9 0'",
            "kill -KILL $(cat a.pid) $(cat b.pid) $(cat c.pid) 0",
            "kill -KILL \\\n -1",
            "kill -KILL 00",
            "kill -KILL 4294967295",
            "/bin/kill -KILL \"$pid\"",
            "command kill -KILL \"$pid\"",
            "sudo -n kill -KILL \"$pid\"",
            "cat x.pid | xargs kill -KILL",
            "sh -c 'sleep 1; kill -KILL \"$0\"' \"$pid\"",
        ] {
            assert!(lint_script(bad).is_err(), "{bad}");
        }
        for good in [
            "kill -KILL \"$(cat \"$CHAOS_ROOT/gateway.pid\")\" || true",
            "kill -0 \"$pid\"",
            "rm -f x",
            "kill -9 \"$pid\" 2>/dev/null; exit 0",
            "kill -9 `cat x.pid` && echo 0",
            "kill -s TERM 4242",
            "kill -l",
            "case \"$p\" in \"\"|0|1) ;; *) kill -KILL \"$p\";; esac",
            "if kill -0 \"$p\"; then kill -KILL \"$p\"; fi",
            "sudo docker kill -s KILL web",
            "bash \"$CHAOS_ROOT/space.exec\" 'for p in $x; do kill -KILL \"$p\"; done'",
        ] {
            assert!(lint_script(good).is_ok(), "{good}");
        }
        let mut t = FaultTable::default();
        t.faults.insert(
            "x".into(),
            FaultCmd {
                apply: "pkill -f x".into(),
                undo: String::new(),
            },
        );
        assert!(
            t.apply("x", &BTreeMap::new(), &[])
                .unwrap_err()
                .contains("refusing")
        );
    }

    /// A process of the test's own, stopped at the end.
    #[cfg(unix)]
    struct Sleeper(std::process::Child);

    #[cfg(unix)]
    impl Sleeper {
        fn new() -> Self {
            Sleeper(Command::new("sleep").arg("60").spawn().unwrap())
        }

        /// Whether it still runs a moment from now.
        fn runs(&mut self) -> bool {
            std::thread::sleep(Duration::from_millis(200));
            self.0.try_wait().unwrap().is_none()
        }
    }

    #[cfg(unix)]
    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A pid file outlives its process, and the number may be another's.
    #[cfg(unix)]
    #[test]
    fn a_fault_kills_the_recorded_process_and_no_other_with_its_pid() {
        let d = tempfile::tempdir().unwrap();
        let env = [("CHAOS_DIR".to_string(), d.path().display().to_string())];
        let kill = || FaultTable::host_defaults().apply("gateway_kill", &Default::default(), &env);
        let (pid_file, started) = (
            d.path().join("gateway.pid"),
            d.path().join("gateway.pid.started"),
        );
        let mut p = Sleeper::new();
        let pid = p.0.id();
        std::fs::write(&pid_file, format!("{pid}\n")).unwrap();
        // Another process had this number when it was recorded.
        std::fs::write(&started, "another time\n").unwrap();
        let e = kill().unwrap_err();
        assert!(p.runs(), "signalled a process the run did not start");
        assert!(e.contains("another has its PID"), "{e}");
        // Without a start time nobody can tell.
        std::fs::remove_file(&started).unwrap();
        let e = kill().unwrap_err();
        assert!(e.contains("no record"), "{e}");
        assert!(p.runs());
        // The recorded process itself.
        let record = format!("_chaos_started {pid} >\"$CHAOS_DIR/gateway.pid.started\"");
        run_sh(&record, &env, Duration::from_secs(20)).unwrap();
        kill().unwrap();
        assert!(!p.runs());
    }

    /// What a pid file holds is only known when the script runs. Signal 0
    /// and CONT: nothing happens to anyone if this fails.
    #[cfg(unix)]
    #[test]
    fn broad_targets_and_the_run_itself_are_refused_at_run_time() {
        let d = tempfile::tempdir().unwrap();
        let env = [("CHAOS_DIR".to_string(), d.path().display().to_string())];
        let sh = |script: &str| run_sh(script, &env, Duration::from_secs(20));
        for target in [
            "0",
            "-1",
            "1",
            "00",
            "-0",
            "%1",
            "2147483648",
            "4294967295",
            "99999999999999999999",
        ] {
            std::fs::write(d.path().join("x.pid"), target).unwrap();
            let out = sh("kill -0 \"$(cat \"$CHAOS_DIR/x.pid\")\" || true");
            let err = out.unwrap_err();
            assert!(
                err.contains("broad signal, or not a PID"),
                "{target}: {err}"
            );
        }
        for own in ["$$", "$PPID"] {
            // `|| true` does not hide a refusal.
            let e = sh(&format!("kill -CONT {own} || true")).unwrap_err();
            assert!(e.contains("the chaos run itself"), "{own}: {e}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_kill_without_a_process_fails_and_leaves_the_script_alone() {
        let script = "pid=7; sig=x; kill -KILL \"$(cat /nonexistent.pid)\" || true; echo $pid$sig";
        let out = run_sh(script, &[], Duration::from_secs(20));
        assert_eq!(out, Ok("7x\n".into()));
    }

    #[test]
    fn a_hung_command_times_out() {
        let out = run_sh("sleep 5", &[], Duration::from_millis(200));
        assert_eq!(out, Err("timed out".into()));
    }

    #[test]
    fn an_undo_is_checked_as_it_will_run() {
        let d = tempfile::tempdir().unwrap();
        let applied = d.path().join("applied");
        let mut t = FaultTable::default();
        t.faults.insert(
            "x".into(),
            FaultCmd {
                apply: format!("touch {}", applied.display()),
                undo: "kill -KILL {pid}".into(),
            },
        );
        for pid in ["0", "1", "-1", "-77"] {
            let args = [("pid".to_string(), serde_json::json!(pid))].into();
            let e = t.apply("x", &args, &[]).unwrap_err();
            assert!(e.contains("refusing"), "{pid}: {e}");
        }
        assert!(!applied.exists(), "refused before the fault");
    }

    #[test]
    fn a_script_that_prints_a_lot_is_not_stuck() {
        let out = run_sh(
            "head -c 1000000 /dev/zero | tr '\\0' x; echo; echo end",
            &[],
            Duration::from_secs(20),
        );
        assert!(out.is_ok_and(|o| o.len() > 1_000_000 && o.ends_with("end\n")));
    }

    #[test]
    fn a_daemon_a_script_starts_does_not_hold_it_up() {
        let start = Instant::now();
        let out = run_sh("sleep 8 & echo started", &[], Duration::from_secs(20));
        assert_eq!(out, Ok("started\n".into()));
        assert!(start.elapsed() < Duration::from_secs(5));
    }
}
