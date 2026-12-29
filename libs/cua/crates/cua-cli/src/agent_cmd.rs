//! `cua agent`: agents inside Spaces (`cua connect` is host onboarding:
//! skills and the cua MCP server in your local agents).
//!
//! ```text
//! cua agent add ada --harness claude-code --in local:dev "say hello"
//! cua agent send ada "what changed since yesterday?"
//! cua agent ls
//! cua agent schedule add ada --title Morning --prompt "Plan the day" --daily 08:00
//! cua agent rm ada
//! cua agent run local:dev claude-code "fix the failing test" --env-from-host ANTHROPIC_API_KEY --follow
//! cua agent ls local:dev
//! cua agent logs local:dev run-1a2b3c4d --follow
//! cua agent send local:dev run-1a2b3c4d "now add a regression test"
//! cua agent interrupt local:dev run-1a2b3c4d
//! cua agent stop local:dev run-1a2b3c4d
//! ```

use crate::sandbox::{Narrow, env_of};
use crate::util::{ProgramState, boxed, line, program_status};
use clap::Subcommand;
use cua_sdk::{AgentFile, AgentRun, AgentRunMcpServer, AgentRunOptions, Cua, CuaError};
use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

#[derive(Subcommand, Debug)]
pub enum AgentCmd {
    /// Add an agent: a name, a harness and a Space.
    ///
    /// With PROMPT it starts at once. --daily, --every or --weekly schedule
    /// PROMPT instead; --once runs PROMPT as a one-off task; --durable keeps
    /// it running through crashes.
    #[command(after_help = "Examples:
  cua agent add ada --harness hermes --in local:dev --env-from-host OPENAI_API_KEY
  cua agent add ada --harness claude-code --in local:dev \"summarize the repo\"
  cua agent add ada --harness claude-code --in local:dev --daily 08:00 \"plan the day\"
  cua agent add fix-1 --harness claude-code --in local:dev --once \"fix the failing test\"
  cua agent add nightly --harness claude-code --durable --on auto \"refactor the parser\"")]
    Add(Box<AddArgs>),
    /// Start a coding agent in a sandbox (returns at once unless --follow).
    #[command(after_help = "Examples:
  cua agent run local:dev claude-code \"fix the failing test\" --env-from-host ANTHROPIC_API_KEY -f
  cua agent run local:ci openai-codex \"add tests\" --repo https://github.com/org/repo --exit-when-idle")]
    Run(Box<RunArgs>),
    /// List your agents, or with SANDBOX the runs in it.
    #[command(
        visible_alias = "list",
        after_help = "Examples:
  cua agent ls
  cua agent ls local:dev"
    )]
    Ls {
        #[command(flatten)]
        at: Narrow,
        /// Sandbox (`local:NAME`, `direct:HOST:PORT`, or NAME). Without it:
        /// your named agents.
        sandbox: Option<String>,
    },
    /// Print a run's normalized events (--follow to stream).
    #[command(after_help = "Examples:
  cua agent logs local:dev run-1a2b3c4d -f
  cua agent logs session:refactor -f")]
    Logs {
        #[command(flatten)]
        at: Narrow,
        /// Sandbox, or `session:NAME` for a durable session.
        sandbox: String,
        /// The run (not for a session).
        run_id: Option<String>,
        /// Keep streaming until the turn ends.
        #[arg(long, short)]
        follow: bool,
        /// Print each event's JSON (raw ACP payload included).
        #[arg(long)]
        raw: bool,
    },
    /// Message a named agent (`send NAME TEXT`), or send a follow-up to a
    /// run (`send SANDBOX RUN_ID TEXT`, queued while a turn runs).
    #[command(after_help = "Examples:
  cua agent send ada \"what did you learn yesterday?\"
  cua agent send local:dev run-1a2b3c4d \"now add a regression test\" -f")]
    Send {
        #[command(flatten)]
        at: Narrow,
        /// A named agent, or the sandbox of a run.
        #[arg(value_name = "NAME|SANDBOX")]
        sandbox: String,
        /// The message for a named agent, or the run.
        #[arg(value_name = "TEXT|RUN_ID")]
        run_id: String,
        /// The message for a run.
        text: Option<String>,
        /// Follow a run's turn (`send SANDBOX RUN_ID TEXT` only).
        #[arg(long, short)]
        follow: bool,
    },
    /// Cancel the turn in flight (the session stays open).
    #[command(after_help = "Examples:
  cua agent interrupt local:dev run-1a2b3c4d")]
    Interrupt {
        #[command(flatten)]
        at: Narrow,
        sandbox: String,
        run_id: String,
    },
    /// Stop a run and verify it is gone.
    #[command(after_help = "Examples:
  cua agent stop local:dev run-1a2b3c4d
  cua agent stop session:refactor")]
    Stop {
        #[command(flatten)]
        at: Narrow,
        /// Sandbox, or `session:NAME` for a durable session.
        sandbox: String,
        /// The run (not for a session).
        run_id: Option<String>,
    },
    /// A run's status and last result.
    #[command(after_help = "Examples:
  cua agent status local:dev run-1a2b3c4d
  cua agent status session:refactor")]
    Status {
        #[command(flatten)]
        at: Narrow,
        /// Sandbox, or `session:NAME` for a durable session.
        sandbox: String,
        /// The run (not for a session).
        run_id: Option<String>,
    },
    /// Remove a named agent (its home stays in the Cua Volume), or stop a
    /// run and delete its record (secrets included).
    #[command(after_help = "Examples:
  cua agent rm ada
  cua agent rm local:dev run-1a2b3c4d
  cua agent rm session:refactor")]
    Rm {
        #[command(flatten)]
        at: Narrow,
        /// A named agent, a sandbox, or `session:NAME` for a durable session.
        #[arg(value_name = "NAME|SANDBOX")]
        sandbox: String,
        /// The run (not for a session).
        run_id: Option<String>,
    },
    /// Install harnesses or apps now (`claude-code`, `blender`, ...).
    #[command(after_help = "Examples:
  cua agent ensure local:dev claude-code vscode")]
    Ensure {
        #[command(flatten)]
        at: Narrow,
        sandbox: String,
        #[arg(required = true)]
        ids: Vec<String>,
    },
    /// A named agent's schedules: turns the daemon starts with or without
    /// the app open.
    #[command(subcommand)]
    Schedule(crate::persistent_cmd::RoutineCmd),
    /// Durable sessions: agents your machines keep alive (`run --durable`).
    #[command(after_help = "Examples:
  cua agent sessions
  cua --json agent sessions")]
    Sessions,
    /// The harnesses: readiness, installs, key variables, limits.
    #[command(after_help = "Examples:
  cua agent harnesses
  cua --json agent harnesses")]
    Harnesses,
    /// The provider keys agents get, kept in the Keychain by the Cua daemon
    /// (Cua Spaces → Settings → Connections). Values are read from stdin and never
    /// printed.
    #[command(after_help = "Examples:
  cua agent keys
  cua agent keys set anthropic
  cua agent keys rm OPENAI_API_KEY")]
    Keys {
        #[command(subcommand)]
        cmd: Option<crate::agent_keys_cmd::KeysCmd>,
    },
    #[command(flatten)]
    Persistent(crate::persistent_cmd::PersistentCmd),
}

#[derive(clap::Args, Debug)]
pub struct RunArgs {
    #[command(flatten)]
    pub(crate) at: Narrow,
    /// Sandbox (`local:NAME`, `direct:HOST:PORT`, or NAME).
    pub(crate) sandbox: String,
    /// Harness (`cua agent harnesses`).
    pub(crate) harness: String,
    /// The task.
    pub(crate) prompt: String,
    /// Forward a provider key from this shell's environment (repeatable),
    /// for example ANTHROPIC_API_KEY. The value never appears in argv.
    #[arg(long = "env-from-host", value_name = "VAR")]
    pub(crate) env_from_host: Vec<String>,
    /// Git repository cloned into the working directory first.
    #[arg(long)]
    pub(crate) repo: Option<String>,
    #[arg(long)]
    pub(crate) branch: Option<String>,
    /// Working directory in the sandbox.
    #[arg(long)]
    pub(crate) cwd: Option<String>,
    #[arg(long)]
    pub(crate) model: Option<String>,
    /// A custom model endpoint (proxy or compatible server).
    #[arg(long)]
    pub(crate) base_url: Option<String>,
    /// Its wire format: anthropic, openai-responses, openai-chat, gemini.
    #[arg(long)]
    pub(crate) wire: Option<String>,
    /// An MCP server for the agent: NAME=URL (HTTP, as reachable inside the
    /// sandbox) or NAME=cmd:COMMAND ARGS... (stdio, run in the sandbox).
    #[arg(long = "mcp", value_name = "NAME=URL")]
    pub(crate) mcp: Vec<String>,
    /// Attach a local file to the prompt (repeatable).
    #[arg(long = "file", value_name = "PATH")]
    pub(crate) files: Vec<std::path::PathBuf>,
    /// Do not give the agent the sandbox's own MCP tools.
    #[arg(long)]
    pub(crate) no_sandbox_mcp: bool,
    /// Do not copy the cua skills into the harness.
    #[arg(long)]
    pub(crate) no_skills: bool,
    /// Stop (resumably) once the prompt is answered.
    #[arg(long)]
    pub(crate) exit_when_idle: bool,
    #[arg(long)]
    pub(crate) label: Option<String>,
    /// Stream events until the turn ends.
    #[arg(long, short)]
    pub(crate) follow: bool,
    /// Keep the agent alive across a lost driver or machine: your machines'
    /// coordinator starts it again (a higher epoch each time, with backoff
    /// and a cap). SANDBOX is then a durable Space by name, or `auto` for
    /// none.
    #[arg(long)]
    pub(crate) durable: bool,
    /// With --durable: the machine the driver runs on (`auto`, or a
    /// machine's name; default: this machine).
    #[arg(long, value_name = "MACHINE", requires = "durable")]
    pub(crate) on: Option<String>,
    /// With --durable: drives allowed in total before the session fails
    /// (default 5).
    #[arg(long, value_name = "N", requires = "durable")]
    pub(crate) max_attempts: Option<u32>,
    /// With --durable: seconds the driver may write no output before it
    /// counts as wedged, is cancelled and started again (default 120; 0:
    /// never). Drivers print a heartbeat every quarter of it.
    #[arg(long, value_name = "SECS", requires = "durable")]
    pub(crate) stall_secs: Option<u32>,
    /// With --durable: the session's name (default: generated).
    #[arg(long, requires = "durable")]
    pub(crate) name: Option<String>,
    #[arg(long, hide = true, requires = "durable")]
    pub(crate) driver_cmd: Option<String>,
    #[arg(long, hide = true, requires = "durable")]
    pub(crate) driver_bundle: Option<std::path::PathBuf>,
}

/// `cua agent add`.
#[derive(clap::Args, Debug)]
pub struct AddArgs {
    /// The agent's name: 1-63 of a-z, 0-9, `.`, `_`, `-`.
    pub(crate) name: String,
    /// What it starts on: a first message, a scheduled task (with
    /// --daily/--every/--weekly) or the task (--once, --durable).
    pub(crate) prompt: Option<String>,
    /// Harness id (`cua agent harnesses`).
    #[arg(long)]
    pub(crate) harness: String,
    /// The Space it works in (with --durable: a durable Space by name;
    /// default `auto`, none).
    #[arg(long = "in", value_name = "SPACE", required_unless_present = "durable")]
    pub(crate) space: Option<String>,
    #[arg(long)]
    pub(crate) model: Option<String>,
    #[arg(long)]
    pub(crate) base_url: Option<String>,
    /// Provider key variable to forward at each start. Repeatable.
    #[arg(long = "env-from-host", value_name = "VAR")]
    pub(crate) env_from_host: Vec<String>,
    /// A one-off task: run PROMPT and stop when it is answered (no name
    /// kept, no memory).
    #[arg(long, requires = "prompt", conflicts_with_all = ["durable", "every", "daily", "weekly"])]
    pub(crate) once: bool,
    /// Keep it running through crashes: your machines' coordinator starts
    /// it again (a durable session, `cua agent run --durable`).
    #[arg(long, requires = "prompt", conflicts_with_all = ["every", "daily", "weekly"])]
    pub(crate) durable: bool,
    /// With --durable: the machine the driver runs on (`auto`, or a
    /// machine's name; default: this machine).
    #[arg(long, value_name = "MACHINE", requires = "durable")]
    pub(crate) on: Option<String>,
    /// With --durable: drives allowed in total before the session fails
    /// (default 5).
    #[arg(long, value_name = "N", requires = "durable")]
    pub(crate) max_attempts: Option<u32>,
    /// With --durable: seconds the driver may write no output before it
    /// counts as wedged, is cancelled and started again (default 120; 0:
    /// never). Drivers print a heartbeat every quarter of it.
    #[arg(long, value_name = "SECS", requires = "durable")]
    pub(crate) stall_secs: Option<u32>,
    /// Schedule PROMPT every N minutes.
    #[arg(long, value_name = "MINUTES", requires = "prompt", conflicts_with_all = ["daily", "weekly"])]
    pub(crate) every: Option<i64>,
    /// Schedule PROMPT every day at HH:MM.
    #[arg(
        long,
        value_name = "HH:MM",
        requires = "prompt",
        conflicts_with = "weekly"
    )]
    pub(crate) daily: Option<String>,
    /// Schedule PROMPT every week, `mon 09:00`.
    #[arg(long, value_name = "DAY HH:MM", requires = "prompt")]
    pub(crate) weekly: Option<String>,
    /// The schedule's title (default: the agent's name).
    #[arg(long, requires = "prompt")]
    pub(crate) title: Option<String>,
}

/// A `cua agent` command the new names (`add`, `send NAME`, `ls`, `rm
/// NAME`, `schedule`) spell, as the commands that already do it, in order.
/// The new names are aliases: they run exactly these.
pub(crate) fn desugar(cmd: AgentCmd) -> Result<Vec<AgentCmd>, CuaError> {
    use crate::persistent_cmd::{PersistentCmd as P, RoutineCmd};
    Ok(match cmd {
        AgentCmd::Add(a) => {
            let a = *a;
            let run = |sandbox: String, durable: bool| RunArgs {
                at: Narrow::default(),
                sandbox,
                harness: a.harness.clone(),
                prompt: a.prompt.clone().unwrap_or_default(),
                env_from_host: a.env_from_host.clone(),
                repo: None,
                branch: None,
                cwd: None,
                model: a.model.clone(),
                base_url: a.base_url.clone(),
                wire: None,
                mcp: vec![],
                files: vec![],
                no_sandbox_mcp: false,
                no_skills: false,
                exit_when_idle: !durable,
                label: (!durable).then(|| a.name.clone()),
                follow: false,
                durable,
                on: a.on.clone(),
                max_attempts: a.max_attempts,
                stall_secs: a.stall_secs,
                name: durable.then(|| a.name.clone()),
                driver_cmd: None,
                driver_bundle: None,
            };
            if a.once {
                let space = a.space.clone().unwrap_or_default();
                return Ok(vec![AgentCmd::Run(Box::new(run(space, false)))]);
            }
            if a.durable {
                let space = a.space.clone().unwrap_or_else(|| "auto".into());
                return Ok(vec![AgentCmd::Run(Box::new(run(space, true)))]);
            }
            let mut steps = vec![AgentCmd::Persistent(P::Create {
                name: a.name.clone(),
                harness: a.harness,
                space: a.space.unwrap_or_default(),
                model: a.model,
                base_url: a.base_url,
                env_from_host: a.env_from_host,
            })];
            let scheduled = a.every.is_some() || a.daily.is_some() || a.weekly.is_some();
            match a.prompt {
                Some(prompt) if scheduled => {
                    steps.push(AgentCmd::Persistent(P::Routine(RoutineCmd::Add {
                        title: a.title.unwrap_or_else(|| a.name.clone()),
                        agent: a.name,
                        prompt,
                        every: a.every,
                        daily: a.daily,
                        weekly: a.weekly,
                    })));
                }
                Some(text) => steps.push(AgentCmd::Persistent(P::Tell { name: a.name, text })),
                None => {}
            }
            steps
        }
        AgentCmd::Send {
            sandbox,
            run_id,
            text: None,
            follow,
            at,
        } => {
            if follow || at.is_narrowed() {
                return Err(CuaError::InvalidArgument(
                    "`cua agent send NAME TEXT` messages a named agent; --follow and --local \
                     take `cua agent send SANDBOX RUN_ID TEXT`"
                        .into(),
                ));
            }
            vec![AgentCmd::Persistent(P::Tell {
                name: sandbox,
                text: run_id,
            })]
        }
        AgentCmd::Ls { sandbox: None, at } => {
            if at.is_narrowed() {
                return Err(CuaError::InvalidArgument(
                    "--local narrows a sandbox: `cua agent ls --local NAME`".into(),
                ));
            }
            vec![AgentCmd::Persistent(P::Persistent)]
        }
        AgentCmd::Rm {
            sandbox,
            run_id: None,
            at,
        } if !at.is_narrowed() && !sandbox.contains(':') => {
            vec![AgentCmd::Persistent(P::Forget { name: sandbox })]
        }
        AgentCmd::Schedule(r) => vec![AgentCmd::Persistent(P::Routine(r))],
        other => vec![other],
    })
}

pub(crate) fn mcp_arg(s: &str) -> Result<AgentRunMcpServer, CuaError> {
    let (name, rest) = s
        .split_once('=')
        .ok_or_else(|| CuaError::InvalidArgument(format!("--mcp {s:?}: expected NAME=URL")))?;
    let mut m = AgentRunMcpServer {
        name: name.into(),
        ..Default::default()
    };
    if let Some(cmd) = rest.strip_prefix("cmd:") {
        let mut words = cmd.split_whitespace().map(str::to_string);
        m.command = words.next();
        m.args = words.collect();
    } else {
        m.url = Some(rest.into());
    }
    Ok(m)
}

async fn follow(
    run: &AgentRun,
    mut cursor: u64,
    until_turn_end: bool,
    raw: bool,
    json: bool,
    out: &mut dyn Write,
) -> Result<u64, CuaError> {
    let label = format!("{} {}", run.harness(), run.run_id());
    if until_turn_end && !json && std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        crate::util::exit_on_ctrl_c();
    }
    let mut reported = None;
    let mut report = |shown: &(ProgramState, String)| {
        if until_turn_end && !json && reported.replace(shown.clone()).as_ref() != Some(shown) {
            program_status(shown.0, None, &format!("{label}: {}", shown.1));
        }
    };
    let mut shown = (ProgramState::Working, "working".to_string());
    // Bounded: at most 24 h of polling at 500 ms.
    let mut last_event = std::time::Instant::now();
    let mut warned = false;
    for _ in 0..172_800 {
        let page = run.events(cursor, Some(500)).await?;
        cursor = page.cursor;
        let mut done = false;
        if !page.events.is_empty() {
            last_event = std::time::Instant::now();
            warned = false;
        }
        for e in &page.events {
            if json || raw {
                line(out, &e.json);
            } else if let Some(l) = &e.line {
                line(out, l);
            }
            if e.kind == "error"
                && let Some(h) = auth_hint(e.line.as_deref().unwrap_or(&e.json))
            {
                crate::errln!("{}", crate::util::hint(h));
            }
            if matches!(e.kind.as_str(), "turn_ended" | "exited") {
                done = true;
            }
            shown = run_state(shown, &e.kind, e.stop_reason.as_deref(), e.text.as_deref());
        }
        report(&shown);
        if !until_turn_end || (done && page.caught_up) {
            break;
        }
        if page.caught_up {
            let s = run.status().await?;
            if s.status != "running" && !done {
                report(&run_state(shown, &s.status, None, Some(&s.reason)));
                break;
            }
            match silence(last_event.elapsed(), warned) {
                Silence::Fine => {}
                Silence::Warn => {
                    warned = true;
                    crate::errln!(
                        "{}",
                        crate::util::hint(&format!(
                            "No output for {}s and the run still says \"working\". {SILENCE_NEXT_STEP}",
                            SILENCE_WARN.as_secs()
                        ))
                    );
                }
                Silence::Fail => {
                    return Err(CuaError::Env(format!(
                        "The agent has said nothing for {}s, so it is probably stuck (a model key it could not use is the usual cause). {SILENCE_NEXT_STEP}",
                        SILENCE_FAIL.as_secs()
                    )));
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    Ok(cursor)
}

fn run_state(
    shown: (ProgramState, String),
    kind: &str,
    stop_reason: Option<&str>,
    detail: Option<&str>,
) -> (ProgramState, String) {
    use ProgramState::*;
    let detail = detail.unwrap_or_default();
    match (kind, stop_reason) {
        ("turn_started", _) => (Working, "working".into()),
        ("turn_ended", None | Some("" | "end_turn")) => (Done, "turn done".into()),
        ("turn_ended", Some("cancelled")) => (Idle, "cancelled".into()),
        ("turn_ended", Some(reason)) => (Error, format!("turn ended ({reason})")),
        ("idle", _) => (Idle, detail.into()),
        ("exited", _) if shown.0 != Working => shown,
        ("error" | "exited" | "failed" | "crashed", _) => (Error, format!("{kind}: {detail}")),
        _ => shown,
    }
}

/// The harnesses with the readiness the Spaces server reports
/// (`agent_capabilities`, which counts the keys saved in Cua Spaces →
/// Settings → Connections and the server's environment), so `cua agent
/// harnesses`, MCP and the app agree. Without a server: the static list.
async fn harnesses(cua: &Arc<Cua>) -> serde_json::Value {
    let spaces = cua.spaces();
    let caps = boxed(|| spaces.call_tool_json("agent_capabilities".into(), None)).await;
    if let Ok(r) = caps
        && !r.is_error
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&r.text)
        && v["harnesses"].is_array()
    {
        return v["harnesses"].clone();
    }
    serde_json::from_str(&cua_sdk::agent_harnesses()).unwrap_or_default()
}

/// The provider key variables `--env-from-host` may name.
pub(crate) fn provider_key_names() -> Vec<String> {
    let v: serde_json::Value =
        serde_json::from_str(&cua_sdk::agent_harnesses()).unwrap_or_default();
    let mut names: Vec<String> = v
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|h| h["keys"].as_array().cloned().unwrap_or_default())
        .filter_map(|k| k.as_str().map(str::to_string))
        .chain(["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"].map(String::from))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// `--env-from-host`: names set in this shell go as the run's env (this
/// shell's value wins, as before); the others are left to the server,
/// which gives a run the keys saved in Cua Spaces and its own environment.
fn split_env_from_host(
    names: &[String],
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<(serde_json::Map<String, serde_json::Value>, Vec<String>), CuaError> {
    let allowed = provider_key_names();
    let mut env = serde_json::Map::new();
    let mut server = vec![];
    for n in names {
        match lookup(n).filter(|v| !v.is_empty()) {
            Some(v) if allowed.contains(n) => {
                env.insert(n.clone(), v.into());
            }
            Some(_) => {
                return Err(CuaError::InvalidArgument(format!(
                    "{n} is not a provider key variable; allowed: {}",
                    allowed.join(", ")
                )));
            }
            None => server.push(n.clone()),
        }
    }
    Ok((env, server))
}

/// `--wire` only describes `--base-url`; alone it would be ignored without a
/// word, so refuse it.
fn check_endpoint_flags(a: &RunArgs) -> Result<(), CuaError> {
    if a.wire.is_some() && a.base_url.is_none() {
        return Err(CuaError::InvalidArgument(
            "--wire describes a custom endpoint, so it needs --base-url too (it would be ignored on its own)"
                .into(),
        ));
    }
    Ok(())
}

/// How long a followed run may say nothing before the CLI speaks up, and
/// before it stops waiting. Claude Code retries a rejected key for about
/// three minutes without a word; a run that is working prints within seconds.
const SILENCE_WARN: Duration = Duration::from_secs(60);
const SILENCE_FAIL: Duration = Duration::from_secs(240);

#[derive(Debug, PartialEq, Eq)]
enum Silence {
    Fine,
    Warn,
    Fail,
}

/// What to do about `silent` time without an event; warns only once.
fn silence(silent: Duration, warned: bool) -> Silence {
    if silent >= SILENCE_FAIL {
        Silence::Fail
    } else if silent >= SILENCE_WARN && !warned {
        Silence::Warn
    } else {
        Silence::Fine
    }
}

const SILENCE_NEXT_STEP: &str = "If the provider key was not accepted, check it with `cua agent keys` \
(replace it with `cua agent keys set anthropic`, or pass a valid one with --env-from-host), and check \
--base-url/--wire if you set them. See what the agent did with `cua agent logs <space> <run> --raw`; \
stop it with `cua agent stop <space> <run>`.";

/// A plain-language next step for an authentication failure in `line`.
fn auth_hint(line: &str) -> Option<&'static str> {
    let l = line.to_ascii_lowercase();
    let auth = l.contains("authenticat")
        || l.contains("invalid x-api-key")
        || l.contains("invalid api key")
        || l.contains("incorrect api key")
        || l.contains("api error: 401")
        || l.contains("unauthorized");
    auth.then_some(
        "Your model key was not accepted. Run `cua agent keys set anthropic` (or openai, gemini) to save a valid one, or pass it with --env-from-host. If you use --base-url, the key must be one that endpoint accepts.",
    )
}

/// The `agent_start` arguments for `cua agent run`.
fn start_args(a: &RunArgs, space: &str) -> Result<serde_json::Value, CuaError> {
    check_endpoint_flags(a)?;
    let (env, env_from_host) = split_env_from_host(&a.env_from_host, |n| std::env::var(n).ok())?;
    let mut files = vec![];
    for p in &a.files {
        let abs = std::fs::canonicalize(p)
            .map_err(|e| CuaError::InvalidArgument(format!("{}: {e}", p.display())))?;
        files.push(abs.to_string_lossy().to_string());
    }
    let mut mcp = vec![];
    for m in &a.mcp {
        let m = mcp_arg(m)?;
        mcp.push(serde_json::json!({
            "name": m.name, "url": m.url, "command": m.command, "args": m.args,
        }));
    }
    Ok(serde_json::json!({
        "space": space,
        "agent": a.harness,
        "prompt": a.prompt,
        "env": env,
        "env_from_host": env_from_host,
        "repo": a.repo,
        "branch": a.branch,
        "cwd": a.cwd,
        "model": a.model,
        "base_url": a.base_url,
        "wire": a.wire,
        "mcp_servers": mcp,
        "files": files,
        "sandbox_mcp": !a.no_sandbox_mcp,
        "skills": !a.no_skills,
        "exit_when_idle": a.exit_when_idle,
        "label": a.label,
    }))
}

/// A tool error as the CLI reports it.
fn tool_error(r: &cua_sdk::SpaceToolResult) -> CuaError {
    let structured: serde_json::Value = r
        .structured_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let msg = structured["error"]["message"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| {
            r.text
                .strip_prefix("error: ")
                .unwrap_or(&r.text)
                .to_string()
        });
    match structured["error"]["kind"].as_str() {
        Some("invalid_argument") => CuaError::InvalidArgument(msg),
        Some("not_found") => CuaError::NotFound(msg),
        _ => CuaError::Env(msg),
    }
}

/// `cua agent run`: the Spaces server's `agent_start`, the one path MCP
/// and the app take too (saved keys, readiness, the failure
/// notification). A direct sandbox the server does not know (its token is
/// kept by this CLI) is started from here.
async fn start(
    cua: &Arc<Cua>,
    a: RunArgs,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    let sandbox = a.at.apply(&a.sandbox)?;
    let args = start_args(&a, &sandbox)?;
    let spaces = cua.spaces();
    let r = boxed(|| spaces.call_tool_json("agent_start".into(), Some(args.to_string()))).await?;
    if r.is_error {
        let e = tool_error(&r);
        // A direct sandbox the server does not know: its token is here.
        let sandboxes = cua.sandboxes();
        if matches!(e, CuaError::NotFound(_))
            && let Ok(info) = boxed(|| sandboxes.get(sandbox.clone())).await
            && info.location == "direct"
        {
            return boxed(|| start_direct(cua, a, &sandbox, json, out)).await;
        }
        return Err(e);
    }
    let v: serde_json::Value = serde_json::from_str(&r.text).unwrap_or_default();
    let run_id = v["run_id"].as_str().unwrap_or_default().to_string();
    let harness = v["agent"].as_str().unwrap_or(&a.harness).to_string();
    if json && !a.follow {
        line(
            out,
            serde_json::json!({"run_id": run_id, "harness": harness}).to_string(),
        );
    } else {
        for n in v["notes"].as_array().into_iter().flatten() {
            if let Some(n) = n.as_str() {
                crate::errln!("note: {n}");
            }
        }
        if let Some(b) = &a.base_url {
            crate::errln!(
                "note: using the model endpoint {b} (wire: {})",
                a.wire.as_deref().unwrap_or("the harness's default")
            );
        }
        crate::errln!(
            "{}",
            crate::util::hint(&format!(
                "{run_id} started ({harness}); follow with: cua agent logs {} {run_id} -f",
                a.sandbox
            ))
        );
    }
    if !a.follow {
        return Ok(0);
    }
    let guest = boxed(|| env_of(cua, &sandbox)).await?;
    let agents = boxed(|| guest.agents()).await?;
    let run = boxed(|| agents.get(run_id)).await?;
    boxed(|| finish(&run, json, out)).await
}

/// Follows `run` to the end of its turn; 1 when it failed.
async fn finish(run: &AgentRun, json: bool, out: &mut dyn Write) -> Result<i32, CuaError> {
    boxed(|| follow(run, 0, true, false, json, out)).await?;
    let r = boxed(|| run.result()).await?;
    Ok(if r.error.is_some() || r.status == "failed" {
        1
    } else {
        0
    })
}

/// `cua agent run` on a direct sandbox: the SDK's runner over the token
/// this CLI keeps (no keys saved in Cua Spaces; `--env-from-host` reads
/// this shell).
async fn start_direct(
    cua: &Arc<Cua>,
    a: RunArgs,
    sandbox: &str,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    let guest = boxed(|| env_of(cua, sandbox)).await?;
    let agents = boxed(|| guest.agents()).await?;
    let mut files = vec![];
    for p in &a.files {
        let bytes = std::fs::read(p)
            .map_err(|e| CuaError::InvalidArgument(format!("{}: {e}", p.display())))?;
        files.push(AgentFile {
            name: p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            bytes,
        });
    }
    let opts = AgentRunOptions {
        cwd: a.cwd,
        repo: a.repo,
        branch: a.branch,
        env: HashMap::new(),
        env_from_host: a.env_from_host,
        model: a.model,
        base_url: a.base_url,
        wire: a.wire,
        mcp_servers: a.mcp.iter().map(|m| mcp_arg(m)).collect::<Result<_, _>>()?,
        sandbox_mcp: Some(!a.no_sandbox_mcp),
        skills: Some(!a.no_skills),
        install: None,
        files,
        exit_when_idle: a.exit_when_idle,
        label: a.label,
    };
    let run = boxed(|| agents.run(a.harness, a.prompt, Some(opts))).await?;
    if json && !a.follow {
        line(
            out,
            serde_json::json!({"run_id": run.run_id(), "harness": run.harness()}).to_string(),
        );
    } else {
        crate::errln!(
            "{}",
            crate::util::hint(&format!(
                "{} started ({}); follow with: cua agent logs {} {} -f",
                run.run_id(),
                run.harness(),
                a.sandbox,
                run.run_id()
            ))
        );
    }
    if a.follow {
        return boxed(|| finish(&run, json, out)).await;
    }
    Ok(0)
}

pub async fn run(
    cua: &Arc<Cua>,
    cmd: AgentCmd,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    let mut code = 0;
    for step in desugar(cmd)? {
        code = boxed(|| run_one(cua, step, json, out)).await?;
        if code != 0 {
            break;
        }
    }
    Ok(code)
}

async fn run_one(
    cua: &Arc<Cua>,
    cmd: AgentCmd,
    json: bool,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    if let AgentCmd::Persistent(p) = cmd {
        return boxed(|| crate::persistent_cmd::run(cua, p, json, out)).await;
    }
    if let AgentCmd::Keys { cmd } = cmd {
        return boxed(|| crate::agent_keys_cmd::run(cua, cmd, json, out)).await;
    }
    if let AgentCmd::Harnesses = cmd {
        let v = boxed(|| harnesses(cua)).await;
        if json {
            line(out, serde_json::to_string_pretty(&v).unwrap_or_default());
        } else {
            for x in v.as_array().into_iter().flatten() {
                line(
                    out,
                    format!(
                        "{:<20} {:<6} {:<12} keys: {}",
                        x["id"].as_str().unwrap_or(""),
                        if x["ready"] == true { "ready" } else { "no" },
                        format!("auth: {}", x["auth"].as_str().unwrap_or("unknown")),
                        x["keys"]
                            .as_array()
                            .map(|k| k
                                .iter()
                                .filter_map(|s| s.as_str())
                                .collect::<Vec<_>>()
                                .join(", "))
                            .unwrap_or_default()
                    ),
                );
                if x["ready"] != true
                    && let Some(hint) = x["auth_hint"].as_str()
                {
                    line(out, format!("  {hint}"));
                }
            }
        }
        return Ok(0);
    }
    if let AgentCmd::Sessions = cmd {
        return boxed(|| crate::agent_session_cmd::sessions(json, out)).await;
    }
    if let AgentCmd::Run(a) = cmd {
        if a.durable {
            return boxed(|| crate::agent_session_cmd::start(cua, *a, json, out)).await;
        }
        return boxed(|| start(cua, *a, json, out)).await;
    }
    // `session:NAME` where a sandbox goes: a durable session.
    match &cmd {
        AgentCmd::Logs { sandbox, .. }
        | AgentCmd::Status { sandbox, .. }
        | AgentCmd::Stop { sandbox, .. }
        | AgentCmd::Rm { sandbox, .. } => {
            if let Some(name) = crate::agent_session_cmd::session_of(sandbox) {
                let name = name.to_string();
                return match &cmd {
                    AgentCmd::Logs { follow: f, .. } => {
                        boxed(|| crate::agent_session_cmd::logs(&name, *f, json, out)).await
                    }
                    AgentCmd::Status { .. } => {
                        boxed(|| crate::agent_session_cmd::status(&name, json, out)).await
                    }
                    AgentCmd::Stop { .. } => {
                        boxed(|| crate::agent_session_cmd::stop(&name, json, out)).await
                    }
                    _ => boxed(|| crate::agent_session_cmd::rm(&name, json, out)).await,
                };
            }
        }
        _ => {}
    }
    let (at, sandbox) = match &cmd {
        AgentCmd::Ls {
            at,
            sandbox: Some(sandbox),
        }
        | AgentCmd::Logs { at, sandbox, .. }
        | AgentCmd::Send { at, sandbox, .. }
        | AgentCmd::Interrupt { at, sandbox, .. }
        | AgentCmd::Stop { at, sandbox, .. }
        | AgentCmd::Status { at, sandbox, .. }
        | AgentCmd::Rm { at, sandbox, .. }
        | AgentCmd::Ensure { at, sandbox, .. } => (*at, sandbox.clone()),
        AgentCmd::Run(_)
        | AgentCmd::Add(_)
        | AgentCmd::Schedule(_)
        | AgentCmd::Ls { sandbox: None, .. }
        | AgentCmd::Sessions
        | AgentCmd::Harnesses
        | AgentCmd::Keys { .. }
        | AgentCmd::Persistent(_) => unreachable!("desugared or handled above"),
    };
    let sandbox = at.apply(&sandbox)?;
    let guest = boxed(|| env_of(cua, &sandbox)).await?;
    let agents = boxed(|| guest.agents()).await?;
    let info_line = |s: &cua_sdk::AgentRunInfo| {
        format!(
            "{}  {:<18} {:<8} {:<10} turn {}  {}",
            s.run_id,
            s.harness.clone().unwrap_or_default(),
            s.status,
            s.phase,
            s.turn,
            s.prompt
                .clone()
                .unwrap_or_default()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(60)
                .collect::<String>()
        )
    };
    let need_run = |r: Option<String>| {
        r.ok_or_else(|| {
            CuaError::InvalidArgument(
                "name the run (`cua agent ls SANDBOX` lists them), or use session:NAME for a \
                 durable session"
                    .into(),
            )
        })
    };
    match cmd {
        AgentCmd::Ls { .. } => {
            let runs = boxed(|| agents.list()).await?;
            if json {
                let v: Vec<serde_json::Value> = runs
                    .iter()
                    .map(|r| serde_json::from_str(&r.json).unwrap_or_default())
                    .collect();
                line(out, serde_json::Value::Array(v).to_string());
            } else if runs.is_empty() {
                line(out, "no agent runs");
            } else {
                for r in &runs {
                    line(out, info_line(r));
                }
            }
        }
        AgentCmd::Logs {
            run_id,
            follow: f,
            raw,
            ..
        } => {
            let run_id = need_run(run_id)?;
            let run = boxed(|| agents.get(run_id)).await?;
            boxed(|| follow(&run, 0, f, raw, json, out)).await?;
        }
        AgentCmd::Send {
            run_id,
            text,
            follow: f,
            ..
        } => {
            // `send NAME TEXT` (no third word) was desugared to `tell`.
            let text = text.unwrap_or_default();
            let run = boxed(|| agents.get(run_id)).await?;
            let start = boxed(|| run.events(0, Some(1_000_000))).await?.cursor;
            let s = boxed(|| run.send(text, None)).await?;
            if !f {
                line(out, info_line(&s));
            } else {
                boxed(|| follow(&run, start, true, false, json, out)).await?;
            }
        }
        AgentCmd::Interrupt { run_id, .. } => {
            let run = boxed(|| agents.get(run_id)).await?;
            let s = boxed(|| run.interrupt()).await?;
            line(out, info_line(&s));
        }
        AgentCmd::Stop { run_id, .. } => {
            let run_id = need_run(run_id)?;
            let run = boxed(|| agents.get(run_id)).await?;
            let s = boxed(|| run.stop()).await?;
            line(out, info_line(&s));
            return Ok(if s.alive == Some(false) { 0 } else { 1 });
        }
        AgentCmd::Status { run_id, .. } => {
            let run_id = need_run(run_id)?;
            let run = boxed(|| agents.get(run_id)).await?;
            let s = boxed(|| run.status()).await?;
            let r = boxed(|| run.result()).await?;
            if json {
                line(
                    out,
                    serde_json::json!({
                        "status": serde_json::from_str::<serde_json::Value>(&s.json).unwrap_or_default(),
                        "result": {"turn": r.turn, "text": r.text, "stop_reason": r.stop_reason,
                                   "error": r.error, "tool_calls": r.tool_calls},
                    })
                    .to_string(),
                );
            } else {
                line(out, info_line(&s));
                line(out, format!("reason: {}", s.reason));
                if !r.text.is_empty() {
                    line(out, format!("last turn ({:?}): {}", r.stop_reason, r.text));
                }
            }
        }
        AgentCmd::Rm { run_id, .. } => {
            let run_id = need_run(run_id)?;
            let run = boxed(|| agents.get(run_id.clone())).await?;
            boxed(|| run.remove()).await?;
            line(out, format!("removed {run_id}"));
        }
        AgentCmd::Ensure { ids, .. } => {
            for p in boxed(|| agents.ensure(ids)).await? {
                line(out, p);
            }
        }
        AgentCmd::Run(_)
        | AgentCmd::Add(_)
        | AgentCmd::Schedule(_)
        | AgentCmd::Sessions
        | AgentCmd::Harnesses
        | AgentCmd::Keys { .. }
        | AgentCmd::Persistent(_) => {}
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        cmd: AgentCmd,
    }

    fn parse(argv: &[&str]) -> Result<AgentCmd, clap::Error> {
        let mut v = vec!["agent"];
        v.extend_from_slice(argv);
        Cli::try_parse_from(v).map(|c| c.cmd)
    }

    #[test]
    fn the_future_of_one_command_is_small() {
        let size = crate::stack_tests::future_size(run_one);
        assert!(size <= crate::stack_tests::MAX_FUTURE, "{size} bytes");
    }

    /// The commands a spelling runs, as text (the commands compare by it).
    fn runs(argv: &[&str]) -> String {
        let cmd = parse(argv).unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        format!("{:?}", desugar(cmd).unwrap())
    }

    /// `agent add --durable` takes the same `--max-attempts` and
    /// `--stall-secs` as `agent run --durable`, and they reach the session.
    #[test]
    fn add_durable_passes_max_attempts_and_stall_secs() {
        let argv = [
            "add",
            "nightly",
            "fix the tests",
            "--harness",
            "claude-code",
            "--durable",
            "--on",
            "auto",
            "--max-attempts",
            "8",
            "--stall-secs",
            "45",
        ];
        let steps = desugar(parse(&argv).unwrap()).unwrap();
        let [AgentCmd::Run(r)] = steps.as_slice() else {
            panic!("one run: {steps:?}")
        };
        assert!(r.durable);
        assert_eq!((r.max_attempts, r.stall_secs), (Some(8), Some(45)));
        // Left out, they stay unset (the coordinator's defaults apply).
        let steps =
            desugar(parse(&["add", "n", "x", "--harness", "claude-code", "--durable"]).unwrap())
                .unwrap();
        let [AgentCmd::Run(r)] = steps.as_slice() else {
            panic!("one run: {steps:?}")
        };
        assert_eq!((r.max_attempts, r.stall_secs), (None, None));
        // Without --durable they mean nothing, so they are refused.
        for flag in ["--max-attempts", "--stall-secs"] {
            assert!(
                parse(&["add", "n", "x", "--harness", "h", "--once", flag, "3"]).is_err(),
                "{flag} needs --durable"
            );
        }
    }

    /// Alias equivalence: each new spelling runs exactly what the old
    /// commands it stands for run.
    #[test]
    fn new_names_run_the_old_commands() {
        let same = |new: &[&str], old: &[&[&str]]| {
            let old: Vec<String> = old.iter().map(|o| runs(o)).collect();
            // One step each: join the old commands' single steps.
            let joined = format!(
                "[{}]",
                old.iter()
                    .map(|o| o.trim_start_matches('[').trim_end_matches(']').to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            assert_eq!(runs(new), joined, "{new:?}");
        };
        let create = [
            "create",
            "ada",
            "--harness",
            "hermes",
            "--in",
            "local:dev",
            "--model",
            "m",
            "--base-url",
            "http://127.0.0.1:9",
            "--env-from-host",
            "OPENAI_API_KEY",
        ];
        same(
            &[
                "add",
                "ada",
                "--harness",
                "hermes",
                "--in",
                "local:dev",
                "--model",
                "m",
                "--base-url",
                "http://127.0.0.1:9",
                "--env-from-host",
                "OPENAI_API_KEY",
            ],
            &[&create],
        );
        same(
            &[
                "add",
                "ada",
                "hello",
                "--harness",
                "hermes",
                "--in",
                "local:dev",
                "--model",
                "m",
                "--base-url",
                "http://127.0.0.1:9",
                "--env-from-host",
                "OPENAI_API_KEY",
            ],
            &[&create, &["tell", "ada", "hello"]],
        );
        let create = ["create", "ada", "--harness", "hermes", "--in", "local:dev"];
        same(
            &[
                "add",
                "ada",
                "--harness",
                "hermes",
                "--in",
                "local:dev",
                "--daily",
                "08:00",
                "--title",
                "Morning",
                "plan the day",
            ],
            &[
                &create,
                &[
                    "routine",
                    "add",
                    "ada",
                    "--title",
                    "Morning",
                    "--prompt",
                    "plan the day",
                    "--daily",
                    "08:00",
                ],
            ],
        );
        same(
            &[
                "add",
                "ada",
                "--harness",
                "hermes",
                "--in",
                "local:dev",
                "--every",
                "60",
                "triage",
            ],
            &[
                &create,
                &[
                    "routine", "add", "ada", "--title", "ada", "--prompt", "triage", "--every",
                    "60",
                ],
            ],
        );
        same(
            &[
                "add",
                "ada",
                "--harness",
                "hermes",
                "--in",
                "local:dev",
                "--weekly",
                "mon 09:00",
                "plan",
            ],
            &[
                &create,
                &[
                    "routine",
                    "add",
                    "ada",
                    "--title",
                    "ada",
                    "--prompt",
                    "plan",
                    "--weekly",
                    "mon 09:00",
                ],
            ],
        );
        same(
            &[
                "add",
                "fix-1",
                "--harness",
                "claude-code",
                "--in",
                "local:dev",
                "--once",
                "fix the test",
                "--env-from-host",
                "ANTHROPIC_API_KEY",
            ],
            &[&[
                "run",
                "local:dev",
                "claude-code",
                "fix the test",
                "--label",
                "fix-1",
                "--exit-when-idle",
                "--env-from-host",
                "ANTHROPIC_API_KEY",
            ]],
        );
        same(
            &[
                "add",
                "nightly",
                "--harness",
                "claude-code",
                "--durable",
                "--on",
                "auto",
                "refactor",
            ],
            &[&[
                "run",
                "--durable",
                "auto",
                "claude-code",
                "refactor",
                "--name",
                "nightly",
                "--on",
                "auto",
            ]],
        );
        same(
            &[
                "add",
                "nightly",
                "--harness",
                "claude-code",
                "--durable",
                "--in",
                "build-box",
                "refactor",
            ],
            &[&[
                "run",
                "--durable",
                "build-box",
                "claude-code",
                "refactor",
                "--name",
                "nightly",
            ]],
        );
        same(&["send", "ada", "hi"], &[&["tell", "ada", "hi"]]);
        same(&["ls"], &[&["persistent"]]);
        same(&["list"], &[&["persistent"]]);
        same(&["rm", "ada"], &[&["forget", "ada"]]);
        for sub in [
            &["ls"][..],
            &["ls", "ada"],
            &["rm", "0F3A"],
            &["enable", "0F3A"],
            &["disable", "0F3A"],
            &[
                "add", "ada", "--title", "t", "--prompt", "p", "--daily", "08:00",
            ],
        ] {
            let mut new = vec!["schedule"];
            new.extend_from_slice(sub);
            let mut old = vec!["routine"];
            old.extend_from_slice(sub);
            same(&new, &[&old]);
        }
    }

    /// The run, sandbox and session spellings keep their meaning.
    #[test]
    fn run_spellings_are_unchanged() {
        for argv in [
            &["send", "local:dev", "run-1", "more", "-f"][..],
            &["ls", "local:dev"],
            &["ls", "--local", "dev"],
            &["rm", "local:dev", "run-1"],
            &["rm", "dev", "run-1"],
            &["rm", "--local", "dev"],
            &["rm", "session:refactor"],
            &["run", "local:dev", "claude-code", "x"],
        ] {
            let cmd = parse(argv).unwrap();
            let before = format!("{cmd:?}");
            assert_eq!(runs(argv), format!("[{before}]"), "{argv:?}");
        }
    }

    #[test]
    fn new_names_refuse_what_they_cannot_mean() {
        // A one-off, durable or scheduled agent needs its task.
        for argv in [
            &["add", "a", "--harness", "h", "--in", "s", "--once"][..],
            &["add", "a", "--harness", "h", "--durable"],
            &[
                "add",
                "a",
                "--harness",
                "h",
                "--in",
                "s",
                "--daily",
                "08:00",
            ],
            // Placement is for durable agents today.
            &[
                "add",
                "a",
                "--harness",
                "h",
                "--in",
                "s",
                "--on",
                "auto",
                "x",
            ],
            &[
                "add",
                "a",
                "--harness",
                "h",
                "--in",
                "s",
                "--once",
                "--durable",
                "x",
            ],
            &[
                "add",
                "a",
                "--harness",
                "h",
                "--in",
                "s",
                "--durable",
                "--daily",
                "08:00",
                "x",
            ],
            &[
                "add",
                "a",
                "--harness",
                "h",
                "--in",
                "s",
                "--daily",
                "08:00",
                "--every",
                "5",
                "x",
            ],
            // A plain agent needs its Space.
            &["add", "a", "--harness", "h"],
        ] {
            assert!(parse(argv).is_err(), "{argv:?} parsed");
        }
        for argv in [
            &["send", "ada", "hi", "-f"][..],
            &["send", "--local", "ada", "hi"],
            &["ls", "--local"],
        ] {
            let e = desugar(parse(argv).unwrap()).unwrap_err();
            assert!(matches!(e, CuaError::InvalidArgument(_)), "{argv:?}: {e}");
        }
    }

    fn run_args(argv: &[&str]) -> RunArgs {
        let mut v = vec!["agent", "run"];
        v.extend_from_slice(argv);
        match Cli::parse_from(v).cmd {
            AgentCmd::Run(a) => *a,
            _ => unreachable!(),
        }
    }

    #[test]
    fn env_from_host_uses_this_shell_then_the_server() {
        let shell = |n: &str| match n {
            "ANTHROPIC_API_KEY" => Some("sk-ant-test-0000".to_string()),
            "AWS_SECRET_ACCESS_KEY" => Some("aws".to_string()),
            "OPENAI_API_KEY" => Some(String::new()),
            _ => None,
        };
        let names = [
            "ANTHROPIC_API_KEY".to_string(),
            "OPENAI_API_KEY".to_string(),
        ];
        let (env, server) = split_env_from_host(&names, shell).unwrap();
        assert_eq!(env["ANTHROPIC_API_KEY"], "sk-ant-test-0000");
        // Unset (or empty) here: the server resolves it from the keys saved
        // in Cua Spaces or its own environment.
        assert_eq!(server, vec!["OPENAI_API_KEY"]);
        let e = split_env_from_host(&["AWS_SECRET_ACCESS_KEY".into()], shell).unwrap_err();
        assert!(
            !e.to_string().contains("aws"),
            "the value is never quoted: {e}"
        );
        assert!(e.to_string().contains("not a provider key variable"));
    }

    #[test]
    fn turn_events_and_run_statuses_map_to_program_states() {
        use ProgramState::*;
        let working = || (Working, "working".to_string());
        let done = || (Done, "turn done".to_string());
        assert_eq!(
            run_state(done(), "turn_started", None, Some("fix it")),
            working()
        );
        assert_eq!(
            run_state(working(), "turn_ended", Some("end_turn"), None),
            done()
        );
        assert_eq!(run_state(working(), "turn_ended", None, None), done());
        assert_eq!(
            run_state(working(), "turn_ended", Some("cancelled"), None),
            (Idle, "cancelled".into())
        );
        assert_eq!(
            run_state(working(), "turn_ended", Some("max_tokens"), None),
            (Error, "turn ended (max_tokens)".into())
        );
        assert_eq!(
            run_state(working(), "error", None, Some("boom")),
            (Error, "error: boom".into())
        );
        assert_eq!(run_state(done(), "exited", None, Some("code 1")), done());
        assert_eq!(
            run_state(working(), "exited", None, Some("code 1")),
            (Error, "exited: code 1".into())
        );
        assert_eq!(
            run_state(working(), "crashed", None, Some("oom")),
            (Error, "crashed: oom".into())
        );
        assert_eq!(
            run_state(working(), "idle", None, Some("waiting for a follow-up")),
            (Idle, "waiting for a follow-up".into())
        );
        assert_eq!(run_state(working(), "message", None, Some("hi")), working());
        assert_eq!(run_state(working(), "unknown", None, Some("")), working());
    }

    #[test]
    fn turn_end_text_is_not_a_stop_reason() {
        let working = (ProgramState::Working, "working".to_string());
        assert_eq!(
            run_state(working.clone(), "turn_ended", None, Some("All done.")),
            (ProgramState::Done, "turn done".into())
        );
        assert_eq!(
            run_state(working, "turn_ended", Some("max_tokens"), Some("All done.")),
            (ProgramState::Error, "turn ended (max_tokens)".into())
        );
    }

    #[test]
    fn agent_run_is_a_valid_agent_start() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("brief.md");
        std::fs::write(&f, "x").unwrap();
        let a = run_args(&[
            "local:dev",
            "claude-code",
            "fix it",
            "--file",
            f.to_str().unwrap(),
            "--mcp",
            "docs=http://127.0.0.1:9/mcp",
            "--no-skills",
            "--exit-when-idle",
            "--label",
            "e2e",
            "--base-url",
            "http://127.0.0.1:9",
            "--wire",
            "anthropic",
        ]);
        let v = start_args(&a, "local:dev").unwrap();
        // No key is named, so none is sent: the server adds the saved one.
        assert_eq!(v["env"], serde_json::json!({}));
        assert_eq!(v["env_from_host"], serde_json::json!([]));
        assert_eq!(v["skills"], false);
        assert_eq!(v["sandbox_mcp"], true);
        assert_eq!(
            v["files"][0],
            std::fs::canonicalize(&f).unwrap().to_str().unwrap()
        );
        let parsed: cua_spaces::contract::inputs::AgentStart =
            serde_json::from_value(v).expect("the contract's agent_start input");
        assert_eq!(parsed.agent, "claude-code");
        assert_eq!(
            parsed.mcp_servers[0].url.as_deref(),
            Some("http://127.0.0.1:9/mcp")
        );
        assert_eq!(parsed.label.as_deref(), Some("e2e"));
        assert_eq!(parsed.exit_when_idle, Some(true));
        let missing = run_args(&["local:dev", "claude-code", "x", "--file", "/no/such/file"]);
        assert!(start_args(&missing, "local:dev").is_err());
    }

    #[test]
    fn base_url_and_wire_reach_agent_start_and_wire_alone_is_refused() {
        let a = run_args(&[
            "local:dev",
            "claude-code",
            "hi",
            "--base-url",
            "http://gw:4000",
            "--wire",
            "anthropic",
            "--model",
            "m",
        ]);
        let v = start_args(&a, "local:dev").unwrap();
        let parsed: cua_spaces::contract::inputs::AgentStart = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.base_url.as_deref(), Some("http://gw:4000"));
        assert_eq!(parsed.wire.as_deref(), Some("anthropic"));
        let alone = run_args(&["local:dev", "claude-code", "hi", "--wire", "anthropic"]);
        let e = start_args(&alone, "local:dev").unwrap_err().to_string();
        assert!(e.contains("--base-url"), "{e}");
    }

    #[test]
    fn a_silent_run_is_called_out_then_given_up_on() {
        let s = Duration::from_secs;
        assert_eq!(silence(s(5), false), Silence::Fine);
        assert_eq!(silence(SILENCE_WARN, false), Silence::Warn);
        assert_eq!(silence(SILENCE_WARN, true), Silence::Fine);
        assert_eq!(silence(SILENCE_FAIL, true), Silence::Fail);
    }

    #[test]
    fn an_auth_error_gets_a_plain_next_step() {
        let h = auth_hint("Failed to authenticate. Anthropic API Error: 401 invalid x-api-key")
            .unwrap();
        assert!(h.contains("cua agent keys set"));
        assert!(auth_hint("Rate limited, retry in 5s").is_none());
    }
}
