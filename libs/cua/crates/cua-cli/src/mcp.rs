//! `cua mcp` (alias `serve-mcp`) and `cua daemon mcp`: one stdio Model
//! Context Protocol server, `cua_spaces::mcp::McpServer`.
//!
//! - The **Spaces contract tools** (`add_space`, `space_bash`, `send_file`,
//!   `teleport_app`, ...; `libs/cua/spaces-contract/manifest.json`) are the
//!   daemon's own implementation: `cua_sdk::Spaces::call_tool_json` runs
//!   them in the embedded runtime, or in `cua daemon` through
//!   `SpaceService.CallSpaceTool`.
//! - The **sandbox, computer and skills tools** below are an extension of
//!   that server ([`Server`] is a `ToolExtension`). The two that overlap
//!   the contract, `computer_shell` and `computer_file_write`, run the
//!   contract's `space_bash` / `space_write` handlers on the sandbox's
//!   spacesd (`cua_spaces::mcp::call_on`): one implementation.
//!
//! Tools are gated by permissions (`--permissions` or `CUA_MCP_PERMISSIONS`;
//! default: all). Computer coordinates are in the pixel space of the last
//! `computer_screenshot` of that sandbox (identity until one is taken).

use crate::{
    computer::{self, Computer, MAX_LENGTH, split_keys},
    sandbox, skills,
};
use cua_sdk::{Cua, CuaError};
use cua_spaces::mcp::{McpServer, ToolOutcome};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex},
    time::Duration,
};

/// Spaces contract permissions are `spaces:<tool>`; groups `spaces:all` and
/// `spaces:readonly` (tools annotated read-only). `spaces:all` also has the
/// permissions of the arguments that make a read-only tool write.
fn spaces_permissions(readonly: bool) -> Vec<String> {
    let write_args = cua_spaces::contract::WRITE_ARGS
        .iter()
        .filter(|_| !readonly)
        .map(|(_, _, permission)| format!("spaces:{permission}"));
    cua_spaces::contract::tools()
        .into_iter()
        // A person's tool is never a permission an agent can be given.
        .filter(|t| !cua_spaces::contract::person_only(t.name))
        .filter(|t| !readonly || t.annotations.read_only)
        .map(|t| format!("spaces:{}", t.name))
        .chain(write_args)
        .collect()
}

const SANDBOX_ALL: &[&str] = &[
    "sandbox:list",
    "sandbox:create",
    "sandbox:delete",
    "sandbox:start",
    "sandbox:stop",
    "sandbox:restart",
    "sandbox:suspend",
    "sandbox:get",
    "sandbox:view",
    "sandbox:browser",
    "sandbox:pools",
];
const IMAGES_ALL: &[&str] = &["images:list"];
const TELEPORT_ALL: &[&str] = &["teleport:browser"];
const COMPUTER_ALL: &[&str] = &[
    "computer:screenshot",
    "computer:click",
    "computer:type",
    "computer:key",
    "computer:scroll",
    "computer:drag",
    "computer:hotkey",
    "computer:clipboard",
    "computer:file",
    "computer:shell",
    "computer:window",
    "computer:accessibility",
];
const RUNS_ALL: &[&str] = &["runs:run", "runs:read", "runs:cancel"];
const SHARE_ALL: &[&str] = &["share:create", "share:read", "share:stop"];
/// `connect_status`: whether each agent on this computer is connected
/// (read-only; the same rows as `cua connect status --json` and the app).
const CONNECT_ALL: &[&str] = &["connect:status"];
const SKILLS_ALL: &[&str] = &[
    "skills:list",
    "skills:read",
    "skills:record",
    "skills:delete",
];

/// Expands a comma-separated permission list (groups `sandbox:all`,
/// `sandbox:readonly`, `computer:all`, `computer:readonly`, `skills:all`,
/// `skills:readonly`, `images:all`, `teleport:all`, `runs:all`,
/// `runs:readonly`, `share:all`, `share:readonly`, `spaces:all`,
/// `spaces:readonly`, `all`; single `spaces:<tool>`). Empty means all.
pub fn parse_permissions(s: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let spaces_all = spaces_permissions(false);
    let spaces_ro = spaces_permissions(true);
    let mut all: Vec<&str> = SANDBOX_ALL
        .iter()
        .chain(COMPUTER_ALL)
        .chain(SKILLS_ALL)
        .chain(CONNECT_ALL)
        .chain(IMAGES_ALL)
        .chain(TELEPORT_ALL)
        .chain(RUNS_ALL)
        .chain(SHARE_ALL)
        .copied()
        .collect();
    all.extend(spaces_all.iter().map(String::as_str));
    for p in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let spaces_group: Vec<&str>;
        let group: &[&str] = match p {
            "spaces:all" => {
                spaces_group = spaces_all.iter().map(String::as_str).collect();
                &spaces_group
            }
            "spaces:readonly" => {
                spaces_group = spaces_ro.iter().map(String::as_str).collect();
                &spaces_group
            }
            "all" => &all,
            "sandbox:all" => SANDBOX_ALL,
            "sandbox:readonly" => &["sandbox:list", "sandbox:get"],
            "computer:all" => COMPUTER_ALL,
            "computer:readonly" => &["computer:screenshot"],
            "skills:all" => SKILLS_ALL,
            "skills:readonly" => &["skills:list", "skills:read"],
            "connect:all" | "connect:readonly" => CONNECT_ALL,
            // Deprecated name of `sandbox:view`.
            "sandbox:vnc" => &["sandbox:view"],
            "images:all" | "images:readonly" => IMAGES_ALL,
            "teleport:all" => TELEPORT_ALL,
            "runs:all" => RUNS_ALL,
            "runs:readonly" => &["runs:read"],
            "share:all" => SHARE_ALL,
            "share:readonly" => &["share:read"],
            one if all.contains(&one) => {
                out.insert(one.to_string());
                continue;
            }
            // A former Spaces tool name (`spaces:persistent_agent_send`)
            // grants the tool it now is (`spaces:agent_send`).
            one if one.strip_prefix("spaces:").is_some_and(|t| {
                cua_spaces::contract::canonical(t) != t
                    && all.contains(
                        &format!("spaces:{}", cua_spaces::contract::canonical(t)).as_str(),
                    )
            }) =>
            {
                let t = &one["spaces:".len()..];
                out.insert(format!("spaces:{}", cua_spaces::contract::canonical(t)));
                continue;
            }
            unknown => {
                crate::errln!(
                    "{}",
                    crate::util::hint(&format!("cua mcp: unknown permission {unknown:?}"))
                );
                continue;
            }
        };
        out.extend(group.iter().map(|g| g.to_string()));
    }
    if out.is_empty() && s.trim().is_empty() {
        out.extend(all.iter().map(|g| g.to_string()));
    }
    out
}

/// Arguments of this server's own tools that need a permission besides the
/// tool's, as `(tool, argument, permission)`: the counterpart of
/// `cua_spaces::contract::WRITE_ARGS`.
const WRITE_ARGS: &[(&str, &str, &str)] = &[("space_runs", "cancel", "runs:cancel")];

/// The refusal of a call that sets an argument `permissions` does not cover.
fn refused_argument(
    permissions: &BTreeSet<String>,
    tool: &str,
    arguments: &Value,
) -> Option<ToolOutcome> {
    let contract = cua_spaces::contract::WRITE_ARGS
        .iter()
        .map(|(t, arg, p)| (*t, *arg, format!("spaces:{p}")));
    WRITE_ARGS
        .iter()
        .map(|(t, arg, p)| (*t, *arg, p.to_string()))
        .chain(contract)
        .find(|(t, arg, permission)| {
            *t == tool
                && cua_spaces::contract::sets_flag(arguments, arg)
                && !permissions.contains(permission)
        })
        .map(|(_, arg, permission)| {
            ToolOutcome::error_message(
                "permission_denied",
                format!("{tool}: {arg} needs the permission {permission}"),
            )
        })
}

struct Tool {
    name: &'static str,
    permission: &'static str,
    description: &'static str,
    /// (name, JSON type, required, description)
    params: &'static [(&'static str, &'static str, bool, &'static str)],
}

const SB: (&str, &str, bool, &str) = (
    "sandbox",
    "string",
    false,
    "Sandbox ref (local:<name>, direct:<host:port>) or a name unique across locations (default: --sandbox / CUA_SANDBOX)",
);
const NAME: (&str, &str, bool, &str) = (
    "name",
    "string",
    true,
    "Sandbox ref (local:<name>, direct:<host:port>) or a name unique across locations",
);
const X: (&str, &str, bool, &str) = ("x", "integer", true, "X in screenshot pixels");
const Y: (&str, &str, bool, &str) = ("y", "integer", true, "Y in screenshot pixels");
const WID: (&str, &str, bool, &str) = ("window_id", "string", true, "Window id");

/// The names of this server's own tools (the Spaces contract tools come
/// on top), for the 0.7.0 compatibility test.
#[cfg(test)]
pub(crate) fn own_tool_names() -> Vec<&'static str> {
    TOOLS.iter().map(|t| t.name).collect()
}

const TOOLS: &[Tool] = &[
    Tool {
        name: "space_run",
        permission: "runs:run",
        description: "Run a command in new Spaces, `count` times (each in its own Space, deleted afterwards): on this machine by default, or with on=\"auto\" on the least-loaded of the user's machines that provide Spaces (signed in to their account, or added by address), or on one machine by name. Returns the run id at once; read progress and results with space_runs. A run on the user's machines keeps going when this machine sleeps. Each job's result is recorded once, but a job may run more than once when a machine is lost, so make it safe to repeat. For batch work (many browser sessions, tests, renders); for one interactive Space use create_space.",
        params: &[
            (
                "command",
                "array",
                true,
                "The command and its arguments (run without a shell; use [\"sh\", \"-c\", \"...\"] for one)",
            ),
            (
                "on",
                "string",
                false,
                "local (default: this machine), auto (the least-loaded of your machines), or a machine's name",
            ),
            (
                "count",
                "integer",
                false,
                "How many times to run it (default 1, at most 10000)",
            ),
            (
                "image",
                "string",
                false,
                "Image of each Space (default: the canonical Linux image)",
            ),
            (
                "kind",
                "string",
                false,
                "container, vm or microvm (default: what the image is)",
            ),
            (
                "runtime",
                "string",
                false,
                "A runtime: gvisor, runc, firecracker, ... (default: auto)",
            ),
            (
                "cpus",
                "number",
                false,
                "CPUs reserved for each (default 1)",
            ),
            (
                "memory_mb",
                "integer",
                false,
                "Memory reserved for each, in MiB (default 1024)",
            ),
            (
                "timeout_secs",
                "integer",
                false,
                "How long each may run (default 600)",
            ),
            (
                "concurrency",
                "integer",
                false,
                "Most at once (default: as many as the machines take)",
            ),
            (
                "env",
                "object",
                false,
                "Environment variables for the command",
            ),
        ],
    },
    Tool {
        name: "share",
        permission: "share:create",
        description: "Get a link to something you ran, that opens on the user's other signed-in devices (phone included): a dev server or dashboard on a port, a port in a Space, or a file or folder (read-only). ANY link to something you ran (a preview, a dashboard, a report, a file) must come from this tool: never hand the user localhost, 127.0.0.1 or a Space-internal address, which they cannot open. It creates a persistent share (it keeps working after this session, until `ttl`, share_stop, or the Space is deleted), then opens the link once itself and returns `check`. Only send the link when `check.ok` is true; if it is false, say so, fix what is wrong (start the server, fix the path) and check again with a new share. Default access is private (only the user's cua.ai account); team shares it with the user's team; public makes a link anyone can open (expires, default 1h). Team and public shares go live only after the user confirms them on this computer (Touch ID or their password), so the call waits for that and is refused when they decline or nobody can be asked: use them only when the user asked for it, and do not retry a refusal.",
        params: &[
            (
                "target",
                "string",
                true,
                "What to share: a port on this machine (\"3000\"), a port in a Space (\"space:NAME:3000\"), or a file or folder path (absolute, or relative to the server's directory)",
            ),
            (
                "access",
                "string",
                false,
                "private (default: the user's own devices), team, or public (anyone with the link; expires)",
            ),
            (
                "ttl",
                "string",
                false,
                "How long it lasts: 10m, 1h, 24h (60s to 24h). Public shares default to 1h; others have no end",
            ),
            ("name", "string", false, "A name for share_list"),
        ],
    },
    Tool {
        name: "share_list",
        permission: "share:read",
        description: "The active shares: id, link, access, what each serves and when it ends.",
        params: &[],
    },
    Tool {
        name: "share_stop",
        permission: "share:stop",
        description: "Stop a share so its link stops working at once. Pass its id or name from share_list, or \"all\".",
        params: &[("id", "string", true, "A share's id or name, or \"all\"")],
    },
    Tool {
        name: "space_runs",
        permission: "runs:read",
        description: "A run's progress and results (pass `run`: its summary, counts by state, done, and its jobs with machine, attempt, exit code, stdout, stderr), one job with its output (`run` and `job`), or the recent runs (neither; on=\"local\" for this machine's, else your machines'). With cancel=true it cancels the run (or the job), which needs the permission runs:cancel.",
        params: &[
            ("run", "string", false, "A run id from space_run"),
            ("job", "integer", false, "One job of the run"),
            (
                "state",
                "string",
                false,
                "With run: only jobs in this state (queued, running, succeeded, failed, error, canceled)",
            ),
            (
                "on",
                "string",
                false,
                "Without run: local or auto (default)",
            ),
            (
                "cancel",
                "boolean",
                false,
                "Cancel the run or the job (permission runs:cancel)",
            ),
        ],
    },
    Tool {
        name: "images_list",
        permission: "images:list",
        description: "List the sandbox image catalog (the images the docs list): ref, OS, container or VM, local runtime, whether it ships cua-spacesd and which browsers, its other variants, and the command that creates it. browser_tools=true means the in-sandbox cua-driver browser tools can drive its browser. Call this first to choose an image.",
        params: &[
            (
                "os",
                "string",
                false,
                "Only this OS: linux, windows or macos",
            ),
            (
                "browser",
                "boolean",
                false,
                "Only images whose browser the cua-driver browser tools drive",
            ),
            (
                "all",
                "boolean",
                false,
                "Include unpublished entries (benchmark images)",
            ),
        ],
    },
    Tool {
        name: "sandbox_list",
        permission: "sandbox:list",
        description: "List sandboxes: local and direct ones by default, each row with location (local or direct). Pass location to list only one kind. When the user is signed in and has other machines, a note after the rows names them and the route to use: a machine's own desktop is the Space relay:<id> (computer tools and space_bash take it as `space`), and new Spaces go to one with create_space on=\"host:<name>\".",
        params: &[(
            "location",
            "string",
            false,
            "Only sandboxes in this location: local or direct (default: all)",
        )],
    },
    Tool {
        name: "sandbox_create",
        permission: "sandbox:create",
        description: "Create a sandbox from any image. `on` says where (local, the default unless the user configured another with `cua config set default.on`), `kind` what (auto, container, vm, microvm) and `runtime` which engine (auto, or gvisor, runc, qemu, lume, firecracker, vz, containerization); an impossible combination fails and lists the valid values. To browse the web, pass browser=true (and optionally url): it starts the canonical Linux image, registers it as a Space, launches Chromium with a throwaway profile inside it and returns the space, session, target_id and tab_id to pass to call_tool with the in-sandbox browser_cdp tool (Page.navigate, Runtime.evaluate, Input.*). The returned next.call_tool reads the page. Pass command, env and services to run a server in it, for example an MCP server: services {\"mcp\": 8765}. Without browser=true it does not register a Space: to reach its MCP server with list_tools/call_tool (service=\"mcp\"), use create_space instead (same arguments), or add this one with add_space (address local:<name>).",
        params: &[
            (
                "browser",
                "boolean",
                false,
                "Start a browser in it, ready for the cua-driver browser tools (default image: the canonical Linux image)",
            ),
            (
                "url",
                "string",
                false,
                "With browser=true: open this URL first",
            ),
            ("os_type", "string", false, "linux (default) or macos"),
            (
                "image",
                "string",
                false,
                "Image reference, any registry (overrides os_type)",
            ),
            ("name", "string", false, "Sandbox name"),
            (
                "command",
                "array",
                false,
                "Entrypoint override (argv), for example [\"python\", \"-m\", \"my_mcp\"]",
            ),
            (
                "env",
                "object",
                false,
                "Environment variables (string values)",
            ),
            (
                "services",
                "object",
                false,
                "Named services: name to guest port, for example {\"mcp\": 8765}; each is probed for readiness",
            ),
            (
                "on",
                "string",
                false,
                "Where it runs: local (default: the user's default location, else local)",
            ),
            (
                "kind",
                "string",
                false,
                "What kind of computer: auto (default; from the image), container, vm or microvm",
            ),
            (
                "runtime",
                "string",
                false,
                "Which engine: auto (default) or one the location offers for the kind (gvisor, runc, qemu, lume, firecracker)",
            ),
            (
                "pool",
                "string",
                false,
                "Create from this pool (sandbox_pool_create): takes one of its ready sandboxes in about 0.1 s (on this computer)",
            ),
        ],
    },
    Tool {
        name: "sandbox_pool_list",
        permission: "sandbox:list",
        description: "List the pools: sandboxes of one image kept ready on this machine (min always, up to max while creates come fast), each with how many are ready and why.",
        params: &[],
    },
    Tool {
        name: "sandbox_pool_create",
        permission: "sandbox:pools",
        description: "Create a pool (or update the pool of that name): sandboxes of one image kept ready on this machine, min at all times (refilled right after each create from it) and up to max while creates come faster than sandboxes start. sandbox_create with pool=<name> then takes one in about 0.1 s. Use it before creating many sandboxes of one kind (an agent loop, a batch); without pools, ready sandboxes are kept only where repeated creates pay for it.",
        params: &[
            (
                "image",
                "string",
                true,
                "Image its sandboxes run (for example linux)",
            ),
            (
                "name",
                "string",
                false,
                "Pool name (lower-case letters, digits, '-'; default: a new one)",
            ),
            (
                "min",
                "integer",
                false,
                "Sandboxes kept ready at all times (default 1)",
            ),
            (
                "max",
                "integer",
                false,
                "Most kept ready, not counting those created from the pool (default: min)",
            ),
            (
                "idle_seconds",
                "integer",
                false,
                "After this long without a create from the pool it keeps none ready until the next one (default: never)",
            ),
            (
                "kind",
                "string",
                false,
                "auto (default), container, vm or microvm",
            ),
            (
                "runtime",
                "string",
                false,
                "auto (default) or an engine (gvisor, runc, qemu, ...)",
            ),
            ("cpus", "integer", false, "vCPUs of each sandbox"),
            (
                "memory_mb",
                "integer",
                false,
                "Memory (MiB) of each sandbox",
            ),
            (
                "env",
                "object",
                false,
                "Environment variables (string values)",
            ),
        ],
    },
    Tool {
        name: "sandbox_pool_delete",
        permission: "sandbox:pools",
        description: "Delete a pool. Its ready sandboxes go; sandboxes created from it stay.",
        params: &[("name", "string", true, "Pool name")],
    },
    Tool {
        name: "sandbox_get",
        permission: "sandbox:get",
        description: "Get details for a sandbox.",
        params: &[NAME],
    },
    Tool {
        name: "sandbox_start",
        permission: "sandbox:start",
        description: "Start (resume) a sandbox.",
        params: &[NAME],
    },
    Tool {
        name: "sandbox_stop",
        permission: "sandbox:stop",
        description: "Stop (suspend) a sandbox.",
        params: &[NAME],
    },
    Tool {
        name: "sandbox_restart",
        permission: "sandbox:restart",
        description: "Restart a sandbox.",
        params: &[NAME],
    },
    Tool {
        name: "sandbox_suspend",
        permission: "sandbox:suspend",
        description: "Suspend a sandbox.",
        params: &[NAME],
    },
    Tool {
        name: "sandbox_delete",
        permission: "sandbox:delete",
        description: "Delete a sandbox.",
        params: &[NAME],
    },
    Tool {
        name: "sandbox_view",
        permission: "sandbox:view",
        description: "Get a browser link to the sandbox desktop in the cua-spacesd HTML5 viewer (video, audio, input, clipboard, files). The link expires after an hour.",
        params: &[NAME],
    },
    Tool {
        name: "sandbox_vnc",
        permission: "sandbox:view",
        description: "Deprecated: use sandbox_view. Returns the same viewer link.",
        params: &[NAME],
    },
    Tool {
        name: "sandbox_open_browser",
        permission: "sandbox:browser",
        description: "Launch Chromium with a fresh throwaway profile inside an existing sandbox (an image with cua-spacesd and Chromium, see images_list), bind it and optionally open a URL. Returns the space, session, target_id and tab_id for call_tool with the in-sandbox browser tools. sandbox_create with browser=true already does this.",
        params: &[
            NAME,
            ("url", "string", false, "Open this URL first"),
            (
                "session",
                "string",
                false,
                "cua-driver session label to use on every later browser call (default: browse)",
            ),
        ],
    },
    Tool {
        name: "teleport_browser_session",
        permission: "teleport:browser",
        description: "Teleport the user's signed-in session for specific sites (for example github.com) from their Firefox or Chrome into a sandbox, through the Cua Keyvault. Name each site: nothing is selected by default and there is no all-sessions option. The first call moves nothing: it files a Keyvault request and returns consent_required, a summary and a request_id. Show the summary to the user; they approve it in Cua (Touch ID or password). Then call again with the request_id to move exactly those sites. Use it only when the user asks to browse as themselves.",
        params: &[
            NAME,
            (
                "browser",
                "string",
                true,
                "firefox or chrome (chromium, brave and edge profiles use chrome)",
            ),
            (
                "sites",
                "array",
                true,
                "The exact sites to teleport, for example [\"github.com\"]",
            ),
            (
                "duration_minutes",
                "integer",
                false,
                "How long the sandbox may keep them (default 15, at most 1440)",
            ),
            (
                "reason",
                "string",
                false,
                "Why, in a few words; shown to the user as unverified",
            ),
            (
                "request_id",
                "string",
                false,
                "The request_id from the first call, after the user approved it in Cua",
            ),
        ],
    },
    Tool {
        name: "computer_screenshot",
        permission: "computer:screenshot",
        description: "Take a screenshot (long edge at most 1200 px). Later coordinates are in its pixel space.",
        params: &[SB],
    },
    Tool {
        name: "computer_click",
        permission: "computer:click",
        description: "Click at screenshot coordinates.",
        params: &[
            X,
            Y,
            ("button", "string", false, "left (default), right or middle"),
            SB,
        ],
    },
    Tool {
        name: "computer_double_click",
        permission: "computer:click",
        description: "Double-click at screenshot coordinates.",
        params: &[X, Y, SB],
    },
    Tool {
        name: "computer_move_cursor",
        permission: "computer:click",
        description: "Move the cursor.",
        params: &[X, Y, SB],
    },
    Tool {
        name: "computer_mouse_down",
        permission: "computer:click",
        description: "Press a mouse button.",
        params: &[
            X,
            Y,
            ("button", "string", false, "left, right or middle"),
            SB,
        ],
    },
    Tool {
        name: "computer_mouse_up",
        permission: "computer:click",
        description: "Release a mouse button.",
        params: &[
            X,
            Y,
            ("button", "string", false, "left, right or middle"),
            SB,
        ],
    },
    Tool {
        name: "computer_type",
        permission: "computer:type",
        description: "Type text.",
        params: &[("text", "string", true, "Text"), SB],
    },
    Tool {
        name: "computer_key",
        permission: "computer:key",
        description: "Press a key (enter, escape, tab, a, ...).",
        params: &[("key", "string", true, "Key"), SB],
    },
    Tool {
        name: "computer_key_down",
        permission: "computer:key",
        description: "Hold a key.",
        params: &[("key", "string", true, "Key"), SB],
    },
    Tool {
        name: "computer_key_up",
        permission: "computer:key",
        description: "Release a key.",
        params: &[("key", "string", true, "Key"), SB],
    },
    Tool {
        name: "computer_hotkey",
        permission: "computer:hotkey",
        description: "Press a shortcut such as ctrl+c or cmd+shift+s.",
        params: &[("keys", "string", true, "Keys joined by +"), SB],
    },
    Tool {
        name: "computer_scroll",
        permission: "computer:scroll",
        description: "Scroll up, down, left or right.",
        params: &[
            (
                "direction",
                "string",
                false,
                "down (default), up, left, right",
            ),
            ("amount", "integer", false, "Lines (default 3)"),
            SB,
        ],
    },
    Tool {
        name: "computer_drag",
        permission: "computer:drag",
        description: "Drag between two points.",
        params: &[
            ("start_x", "integer", true, "Start X"),
            ("start_y", "integer", true, "Start Y"),
            ("end_x", "integer", true, "End X"),
            ("end_y", "integer", true, "End Y"),
            SB,
        ],
    },
    Tool {
        name: "computer_clipboard_get",
        permission: "computer:clipboard",
        description: "Read clipboard text.",
        params: &[SB],
    },
    Tool {
        name: "computer_clipboard_set",
        permission: "computer:clipboard",
        description: "Set clipboard text.",
        params: &[("text", "string", true, "Text"), SB],
    },
    Tool {
        name: "computer_file_read",
        permission: "computer:file",
        description: "Read a text file.",
        params: &[("path", "string", true, "Path"), SB],
    },
    Tool {
        name: "computer_file_write",
        permission: "computer:file",
        description: "Write a text file (the Spaces `space_write` implementation, on this sandbox).",
        params: &[
            ("path", "string", true, "Path"),
            ("content", "string", true, "Content"),
            SB,
        ],
    },
    Tool {
        name: "computer_file_list",
        permission: "computer:file",
        description: "List a directory.",
        params: &[("path", "string", false, "Path (default .)"), SB],
    },
    Tool {
        name: "computer_shell",
        permission: "computer:shell",
        description: "Run a shell command (sh -c, 120 s timeout; the Spaces `space_bash` implementation, on this sandbox).",
        params: &[("command", "string", true, "Command line"), SB],
    },
    Tool {
        name: "computer_window_list",
        permission: "computer:window",
        description: "List windows.",
        params: &[("app", "string", false, "Filter by app or title"), SB],
    },
    Tool {
        name: "computer_window_open",
        permission: "computer:window",
        description: "Open a file or URL.",
        params: &[("path", "string", true, "Path or URL"), SB],
    },
    Tool {
        name: "computer_window_focus",
        permission: "computer:window",
        description: "Focus a window.",
        params: &[WID, SB],
    },
    Tool {
        name: "computer_window_unfocus",
        permission: "computer:window",
        description: "Remove focus from the current window (Escape).",
        params: &[SB],
    },
    Tool {
        name: "computer_window_minimize",
        permission: "computer:window",
        description: "Minimize a window.",
        params: &[WID, SB],
    },
    Tool {
        name: "computer_window_maximize",
        permission: "computer:window",
        description: "Maximize a window.",
        params: &[WID, SB],
    },
    Tool {
        name: "computer_window_close",
        permission: "computer:window",
        description: "Close a window.",
        params: &[WID, SB],
    },
    Tool {
        name: "computer_window_resize",
        permission: "computer:window",
        description: "Resize a window.",
        params: &[
            WID,
            ("width", "integer", true, "Width"),
            ("height", "integer", true, "Height"),
            SB,
        ],
    },
    Tool {
        name: "computer_window_move",
        permission: "computer:window",
        description: "Move a window.",
        params: &[
            WID,
            ("x", "integer", true, "X"),
            ("y", "integer", true, "Y"),
            SB,
        ],
    },
    Tool {
        name: "computer_window_get_info",
        permission: "computer:window",
        description: "Get a window's title, position and size.",
        params: &[WID, SB],
    },
    Tool {
        name: "computer_launch",
        permission: "computer:window",
        description: "Launch an application.",
        params: &[
            ("app", "string", true, "App name"),
            ("args", "array", false, "Arguments"),
            SB,
        ],
    },
    Tool {
        name: "computer_get_screen_size",
        permission: "computer:screenshot",
        description: "Primary display size in points.",
        params: &[SB],
    },
    Tool {
        name: "computer_get_cursor_position",
        permission: "computer:screenshot",
        description: "Cursor position in points.",
        params: &[SB],
    },
    Tool {
        name: "computer_get_current_window",
        permission: "computer:screenshot",
        description: "The focused window's id and title.",
        params: &[SB],
    },
    Tool {
        name: "computer_get_accessibility_tree",
        permission: "computer:screenshot",
        description: "Accessibility tree of the focused (or given) window.",
        params: &[
            ("window_id", "string", false, "Window id"),
            ("max_depth", "integer", false, "Depth limit"),
            SB,
        ],
    },
    Tool {
        name: "computer_accessibility_act",
        permission: "computer:accessibility",
        description: "Act on an accessibility element (press, focus, set_value, ...).",
        params: &[
            ("element_id", "string", true, "Element id"),
            (
                "action",
                "string",
                false,
                "press (default), focus, set_value, ...",
            ),
            ("value", "string", false, "Value for set_value"),
            ("snapshot_id", "string", false, "Snapshot id from the tree"),
            SB,
        ],
    },
    Tool {
        name: "connect_status",
        permission: "connect:status",
        description: "Whether each AI agent on this computer (Hermes, Claude Code, Codex, Cursor, OpenClaw, T3 Code, ...) is really connected to Cua: installed and its version, signed in, Cua's MCP entry present and answering, its sign-in copied to Keyvault, and one line saying what to do when something is wrong. Read-only.",
        params: &[],
    },
    Tool {
        name: "skills_list",
        permission: "skills:list",
        description: "List recorded skills.",
        params: &[],
    },
    Tool {
        name: "skills_read",
        permission: "skills:read",
        description: "Read a skill and its steps.",
        params: &[("name", "string", true, "Skill name")],
    },
    Tool {
        name: "skills_delete",
        permission: "skills:delete",
        description: "Delete a skill.",
        params: &[("name", "string", true, "Skill name")],
    },
    Tool {
        name: "skills_record",
        permission: "skills:record",
        description: "How to record a skill (recording is interactive: cua skills record).",
        params: &[("name", "string", true, "Skill name")],
    },
];

fn schema(t: &Tool) -> Value {
    let mut props = serde_json::Map::new();
    let mut req = vec![];
    for (n, ty, required, d) in t.params {
        let mut p = json!({"type": ty, "description": d});
        if *ty == "array" {
            p["items"] = json!({"type": "string"});
        }
        if t.name == "sandbox_create" && *n == "kind" {
            p["enum"] = json!(["auto", "container", "vm", "microvm"]);
        }
        if t.name == "teleport_browser_session" && *n == "browser" {
            p["enum"] = json!(["firefox", "chrome"]);
        }
        if t.name == "sandbox_list" && *n == "location" {
            p["enum"] = json!(["local", "direct"]);
        }
        props.insert(n.to_string(), p);
        if *required {
            req.push(*n);
        }
    }
    json!({"type": "object", "properties": props, "required": req})
}

/// The `cua mcp` tool list for `cua dump-docs --type mcp`: every tool the
/// server can expose (all permissions), in `tools/list` order, with its
/// permission and, for the Spaces contract tools, the manifest facts.
pub fn docs() -> Value {
    let groups = |ro: &[&str], all: &[&str]| json!({"all": all, "readonly": ro});
    let mut tools: Vec<Value> = cua_spaces::contract::tools()
        .into_iter()
        // Not served over MCP (a person's tool): documented with the SDK.
        .filter(|t| !cua_spaces::contract::person_only(t.name))
        .map(|t| {
            json!({
                "name": t.name,
                "group": "spaces",
                "permission": format!("spaces:{}", t.name),
                "description": t.description,
                "instructions": t.instructions,
                "input_schema": t.input_schema,
                "providers": t.providers,
                "platforms": t.platforms,
                "metering": t.metering,
                "capabilities": t.capabilities,
                "annotations": t.annotations,
                "sdk_symbol": t.sdk_symbol,
                "rust_symbol": t.rust_symbol,
                "notes": t.notes,
            })
        })
        .collect();
    tools.extend(TOOLS.iter().map(|t| {
        json!({
            "name": t.name,
            "group": t.permission.split(':').next().unwrap_or_default(),
            "permission": t.permission,
            "description": t.description,
            "input_schema": schema(t),
        })
    }));
    json!({
        "version": cua_sdk::VERSION,
        "contract_version": cua_spaces::contract::CONTRACT_VERSION,
        "mcp_protocol_version": cua_spaces::contract::MCP_PROTOCOL_VERSION,
        "permission_groups": {
            "sandbox": groups(&["sandbox:list", "sandbox:get"], SANDBOX_ALL),
            "computer": groups(&["computer:screenshot"], COMPUTER_ALL),
            "skills": groups(&["skills:list", "skills:read"], SKILLS_ALL),
            "connect": groups(CONNECT_ALL, CONNECT_ALL),
            "images": groups(IMAGES_ALL, IMAGES_ALL),
            "teleport": groups(&[], TELEPORT_ALL),
            "runs": groups(&["runs:read"], RUNS_ALL),
            "share": groups(&["share:read"], SHARE_ALL),
            "spaces": {"all": spaces_permissions(false), "readonly": spaces_permissions(true)},
        },
        "tools": tools,
    })
}

/// The server.
pub struct Server {
    cua: Arc<Cua>,
    permissions: BTreeSet<String>,
    default_sandbox: String,
    /// sandbox → (scale, origin) of its last screenshot.
    mapping: Mutex<HashMap<String, Mapping>>,
    /// The Cua Keyvault, which owns every teleport and its consent.
    keyvault: Arc<dyn crate::teleport_session::Broker>,
}

/// Scale and origin of a sandbox's last screenshot.
type Mapping = (f64, (f64, f64));

type ToolResult = Result<Vec<Value>, CuaError>;

fn text(s: impl Into<String>) -> ToolResult {
    Ok(vec![json!({"type": "text", "text": s.into()})])
}

/// The user's other machines, from the Spaces list (`list_spaces` rows `relay:<machine>`,
/// a Space on a machine is `relay:<machine>/<name>`), and the route that reaches each. `None`
/// when the user is not signed in or has no other machine: nothing to say then.
async fn other_machines_note(cua: &Cua) -> Option<String> {
    let text = cua
        .spaces()
        .call_tool_json("list_spaces".into(), None)
        .await
        .ok()?
        .text;
    machines_note(&serde_json::from_str::<Vec<Value>>(&text).ok()?)
}

/// See [`other_machines_note`].
fn machines_note(rows: &[Value]) -> Option<String> {
    let machines: Vec<(String, String, bool)> = rows
        .iter()
        .filter_map(|r| {
            let id = r["id"].as_str()?;
            let rest = id.strip_prefix("relay:")?;
            if rest.is_empty() || rest.contains('/') {
                return None;
            }
            let name = r["name"].as_str().filter(|n| !n.is_empty()).unwrap_or(rest);
            Some((
                id.to_string(),
                name.to_string(),
                r["phase"].as_str() == Some("ready"),
            ))
        })
        .collect();
    if machines.is_empty() {
        return None;
    }
    let list = machines
        .iter()
        .map(|(id, name, ready)| {
            format!(
                "{name} ({id}, {})",
                if *ready { "online" } else { "offline" }
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let (first_id, first_name, _) = &machines[0];
    Some(format!(
        "note: the sandboxes above are on this machine. The user's other machines: {list}. \
         To use one machine's own desktop, pass its id as `space` (for example \
         space=\"{first_id}\") to computer_screenshot, computer_click, computer_type or space_bash; \
         it must be online and sharing its desktop. To create a Space on one, call create_space \
         with on=\"host:{first_name}\". list_spaces shows their Spaces."
    ))
}

fn jtext(v: Value) -> ToolResult {
    text(serde_json::to_string_pretty(&v).unwrap_or_default())
}

impl Server {
    /// A server over `cua`.
    pub fn new(cua: Arc<Cua>, permissions: BTreeSet<String>, default_sandbox: String) -> Self {
        Self {
            cua,
            permissions,
            default_sandbox,
            mapping: Mutex::new(HashMap::new()),
            keyvault: crate::teleport_session::default_broker(),
        }
    }

    fn permitted(&self) -> impl Iterator<Item = &'static Tool> + '_ {
        TOOLS
            .iter()
            .filter(|t| self.permissions.contains(t.permission))
    }

    /// Runs a Spaces contract handler on this sandbox's spacesd.
    async fn via_space(&self, sb: &str, tool: &str, args: Value) -> ToolResult {
        let env = sandbox::env_of(&self.cua, sb).await?;
        let caps = env
            .inner()
            .capabilities()
            .await
            .map_err(|e| CuaError::Env(e.to_string()))?;
        let space = cua_spaces::Space::attach(
            cua_spaces::SpaceId::Local {
                name: sb.to_string(),
            },
            sb,
            env.inner().clone(),
            caps,
            env.ws_headers(),
        );
        let out = cua_spaces::mcp::call_on(&space, tool, args).await;
        if out.is_error {
            return Err(CuaError::Env(
                out.first_text()
                    .unwrap_or("tool failed")
                    .trim_start_matches("error: ")
                    .to_string(),
            ));
        }
        Ok(out.content)
    }

    fn target(&self, a: &Value) -> Result<String, CuaError> {
        let s = a["sandbox"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.default_sandbox);
        if s.is_empty() {
            return Err(CuaError::InvalidArgument(
                "no sandbox specified; pass sandbox, or start with --sandbox / CUA_SANDBOX".into(),
            ));
        }
        Ok(s.to_string())
    }

    async fn computer(&self, a: &Value) -> Result<(String, Computer), CuaError> {
        let name = self.target(a)?;
        let env = sandbox::env_of(&self.cua, &name).await?;
        Ok((name, Computer::new(env)))
    }

    fn map(&self, sb: &str, a: &Value, kx: &str, ky: &str) -> Result<(f64, f64), CuaError> {
        let x = num(a, kx)?;
        let y = num(a, ky)?;
        let (scale, origin) = self
            .mapping
            .lock()
            .unwrap()
            .get(sb)
            .copied()
            .unwrap_or((1.0, (0.0, 0.0)));
        let (sx, sy) = computer::map_point((x, y), scale, origin);
        Ok((sx.round(), sy.round()))
    }

    async fn call(&self, name: &str, a: &Value) -> ToolResult {
        let s = |k: &str| a[k].as_str().unwrap_or_default().to_string();
        if let Some(r) = self.call_sandbox(name, a).await {
            return r;
        }
        if let Some(r) = self.call_skills(name, a) {
            return r;
        }
        if name == "connect_status" {
            return tokio::task::spawn_blocking(|| {
                crate::agents::connection_report(&cua_agent_setup::AgentSetup::from_env())
            })
            .await
            .map_err(|e| CuaError::Internal(e.to_string()))
            .and_then(|r| serde_json::to_value(r).map_err(|e| CuaError::Internal(e.to_string())))
            .and_then(jtext);
        }
        if name == "space_run" || name == "space_runs" {
            return runs_tool(name, a).await;
        }
        if matches!(name, "share" | "share_list" | "share_stop") {
            return share_tool(name, a).await;
        }
        match name {
            "images_list" => {
                return jtext(crate::catalog::mcp_result(&crate::catalog::Filter {
                    all: a["all"].as_bool().unwrap_or(false),
                    os: a["os"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    browser: a["browser"].as_bool().unwrap_or(false),
                }));
            }
            "sandbox_open_browser" => {
                let sb = self.cua.sandboxes().get(s("name")).await?.id;
                crate::browse::register_space(&self.cua, &sb).await?;
                let session = a["session"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(crate::browse::DEFAULT_SESSION);
                return jtext(
                    crate::browse::start(&self.cua, &sb, a["url"].as_str(), session).await?,
                );
            }
            "teleport_browser_session" => return self.teleport_browser(a).await,
            _ => {}
        }
        let (sb, c) = self.computer(a).await?;
        let ok = |m: String| jtext(json!({"success": true, "message": m}));
        match name {
            "computer_screenshot" => {
                let shot = c.screenshot(None, MAX_LENGTH).await?;
                self.mapping
                    .lock()
                    .unwrap()
                    .insert(sb, (shot.scale, shot.origin));
                use base64::Engine;
                Ok(vec![json!({
                    "type": "image",
                    "data": base64::engine::general_purpose::STANDARD.encode(&shot.png),
                    "mimeType": "image/png",
                })])
            }
            "computer_click" | "computer_double_click" => {
                let (x, y) = self.map(&sb, a, "x", "y")?;
                let button = a["button"].as_str().unwrap_or("left");
                let count = if name == "computer_double_click" {
                    2
                } else {
                    1
                };
                c.click(x, y, button, count).await?;
                ok(format!("clicked ({x}, {y})"))
            }
            "computer_move_cursor" => {
                let (x, y) = self.map(&sb, a, "x", "y")?;
                c.move_to(x, y).await?;
                ok(format!("moved to ({x}, {y})"))
            }
            "computer_mouse_down" | "computer_mouse_up" => {
                let p = self.map(&sb, a, "x", "y")?;
                c.mouse_button(
                    name == "computer_mouse_down",
                    Some(p),
                    a["button"].as_str().unwrap_or("left"),
                )
                .await?;
                ok(name.trim_start_matches("computer_").into())
            }
            "computer_type" => {
                c.type_text(&s("text")).await?;
                ok("typed".into())
            }
            "computer_key" => {
                c.press(&s("key")).await?;
                ok(format!("pressed {}", s("key")))
            }
            "computer_key_down" | "computer_key_up" => {
                c.key_state(&s("key"), name == "computer_key_down").await?;
                ok(name.trim_start_matches("computer_").into())
            }
            "computer_hotkey" => {
                let keys = split_keys(&s("keys"));
                c.hotkey(&keys).await?;
                ok(format!("hotkey {}", keys.join("+")))
            }
            "computer_scroll" => {
                let dir = a["direction"].as_str().unwrap_or("down");
                let amount = a["amount"].as_i64().unwrap_or(3);
                c.scroll(dir, amount, None).await?;
                ok(format!("scrolled {dir} {amount}"))
            }
            "computer_drag" => {
                let from = self.map(&sb, a, "start_x", "start_y")?;
                let to = self.map(&sb, a, "end_x", "end_y")?;
                c.drag(from, to).await?;
                ok("dragged".into())
            }
            "computer_clipboard_get" => {
                jtext(json!({"success": true, "content": c.clipboard().await?}))
            }
            "computer_clipboard_set" => {
                c.set_clipboard(&s("text")).await?;
                ok("clipboard set".into())
            }
            "computer_file_read" | "computer_file_write" | "computer_file_list" => {
                let env = sandbox::env_of(&self.cua, &sb).await?;
                match name {
                    "computer_file_read" => {
                        let b = env.download(s("path"), None).await?;
                        jtext(json!({"success": true, "content": String::from_utf8_lossy(&b)}))
                    }
                    "computer_file_write" => {
                        self.via_space(
                            &sb,
                            "space_write",
                            json!({"path": s("path"), "content": s("content")}),
                        )
                        .await
                    }
                    _ => {
                        let p = a["path"].as_str().filter(|p| !p.is_empty()).unwrap_or(".");
                        let files: Vec<Value> = env
                            .list_dir(p.to_string(), 1, None, None)
                            .await?
                            .into_iter()
                            .map(|e| json!({"name": e.name, "kind": e.kind, "size": e.size}))
                            .collect();
                        jtext(json!({"success": true, "files": files}))
                    }
                }
            }
            "computer_shell" => {
                self.via_space(
                    &sb,
                    "space_bash",
                    json!({"command": s("command"), "timeout": 120}),
                )
                .await
            }
            "computer_window_list" => {
                let ws = c.windows(&s("app")).await?;
                jtext(
                    json!({"success": true, "windows": ws.iter().map(computer::window_json).collect::<Vec<_>>()}),
                )
            }
            "computer_window_open" => {
                c.open(&s("path")).await?;
                ok(format!("opened {}", s("path")))
            }
            "computer_window_focus" => {
                c.window_op(&s("window_id"), "activate").await?;
                ok("focused".into())
            }
            "computer_window_unfocus" => {
                c.press("escape").await?;
                ok("unfocused".into())
            }
            "computer_window_minimize" | "computer_window_maximize" | "computer_window_close" => {
                let op = name.trim_start_matches("computer_window_");
                c.window_op(&s("window_id"), op).await?;
                ok(format!("{op}d"))
            }
            "computer_window_resize" => {
                let w = c
                    .set_bounds(
                        &s("window_id"),
                        None,
                        Some((num(a, "width")?, num(a, "height")?)),
                    )
                    .await?;
                jtext(computer::window_json(&w))
            }
            "computer_window_move" => {
                let w = c
                    .set_bounds(&s("window_id"), Some((num(a, "x")?, num(a, "y")?)), None)
                    .await?;
                jtext(computer::window_json(&w))
            }
            "computer_window_get_info" => {
                jtext(computer::window_json(&c.window(&s("window_id")).await?))
            }
            "computer_launch" => {
                let args = match &a["args"] {
                    Value::Null => vec![],
                    args => strings(args, "args")?,
                };
                let pid = c.launch(&s("app"), args).await?;
                jtext(json!({"success": true, "pid": pid}))
            }
            "computer_get_screen_size" => {
                let (w, h) = c.screen_size().await?;
                jtext(json!({"success": true, "size": {"width": w, "height": h}}))
            }
            "computer_get_cursor_position" => {
                let (x, y) = c.cursor().await?;
                jtext(json!({"success": true, "position": {"x": x, "y": y}}))
            }
            "computer_get_current_window" => {
                let w = c.focused_window().await?;
                jtext(json!({
                    "window_id": w.as_ref().map(computer::window_id),
                    "title": w.as_ref().map(|w| w.title.clone()).unwrap_or_else(|| "Desktop".into()),
                }))
            }
            "computer_get_accessibility_tree" => {
                let w = a["window_id"].as_str().filter(|w| !w.is_empty());
                let depth = a["max_depth"].as_u64().unwrap_or(0) as u32;
                let t = c.a11y_tree(w, depth).await?;
                jtext(json!({
                    "success": true,
                    "snapshot_id": t.snapshot_id,
                    "truncated": t.truncated,
                    "nodes": t.nodes.iter().map(computer::node_json).collect::<Vec<_>>(),
                }))
            }
            "computer_accessibility_act" => {
                let action = a["action"]
                    .as_str()
                    .filter(|x| !x.is_empty())
                    .unwrap_or("press");
                c.a11y_act(&s("snapshot_id"), &s("element_id"), action, &s("value"))
                    .await?;
                ok(format!("{action} {}", s("element_id")))
            }
            other => Err(CuaError::InvalidArgument(format!("unknown tool {other}"))),
        }
    }

    async fn call_sandbox(&self, name: &str, a: &Value) -> Option<ToolResult> {
        let sbx = self.cua.sandboxes();
        let n = a["name"].as_str().unwrap_or_default().to_string();
        let done = |m: String| jtext(json!({"success": true, "message": m}));
        Some(match name {
            "sandbox_list" => {
                async {
                    let location = match a["location"].as_str().unwrap_or("") {
                        "" | "all" => None,
                        "cloud" => return Err(crate::util::cloud_ended()),
                        l @ ("local" | "direct") => Some(l.to_string()),
                        other => {
                            return Err(CuaError::InvalidArgument(format!(
                                "sandbox_list: location must be local or direct, not {other:?}"
                            )));
                        }
                    };
                    let all_locations = location.is_none();
                    let l = sbx.list_with_warnings(location).await?;
                    let mut content = jtext(Value::Array(
                        l.sandboxes.iter().map(sandbox::info_json).collect(),
                    ))?;
                    for w in l.warnings {
                        content.push(json!({"type": "text", "text": format!("warning: {w}")}));
                    }
                    // These are this machine's sandboxes. The user's other machines are
                    // somewhere else: say so, and which route reaches them.
                    if all_locations && let Some(note) = other_machines_note(&self.cua).await {
                        content.push(json!({"type": "text", "text": note}));
                    }
                    Ok(content)
                }
                .await
            }
            "sandbox_get" => async { jtext(sandbox::info_json(&sbx.get(n).await?)) }.await,
            "sandbox_pool_list" => {
                async {
                    let pools = sbx.list_pools().await?;
                    jtext(Value::Array(pools.iter().map(sandbox::pool_json).collect()))
                }
                .await
            }
            "sandbox_pool_create" => {
                async {
                    let image = a["image"].as_str().unwrap_or_default();
                    if image.is_empty() {
                        return Err(CuaError::InvalidArgument(
                            "sandbox_pool_create needs an image".into(),
                        ));
                    }
                    let (img, os) = sandbox::resolve_image_os(image, None)?;
                    let text =
                        |k: &str| a[k].as_str().filter(|s| !s.is_empty()).map(str::to_string);
                    let options = cua_sdk::PoolCreateOptions {
                        name: text("name"),
                        kind: text("kind"),
                        runtime: text("runtime"),
                        os,
                        cpus: a["cpus"].as_u64().map(|c| c as u32),
                        memory_mb: a["memory_mb"].as_u64(),
                        env: a["env"]
                            .as_object()
                            .map(|env| {
                                env.iter()
                                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        min: a["min"].as_u64().unwrap_or(1) as u32,
                        max: a["max"].as_u64().map(|m| m as u32),
                        idle_ms: a["idle_seconds"].as_u64().map(|s| s.saturating_mul(1000)),
                        ..Default::default()
                    };
                    let p = sbx.create_pool(img, options).await?;
                    jtext(sandbox::pool_json(&p))
                }
                .await
            }
            "sandbox_pool_delete" => {
                async {
                    if sbx.delete_pool(n.clone()).await? {
                        done(format!("Pool {n} deleted"))
                    } else {
                        Err(CuaError::NotFound(format!("no pool named {n:?}")))
                    }
                }
                .await
            }
            "sandbox_create" => {
                async {
                    let browser = a["browser"].as_bool().unwrap_or(false);
                    let image = match a["image"].as_str().filter(|i| !i.is_empty()) {
                        Some(i) => i.to_string(),
                        None if browser => "linux".to_string(),
                        None => a["os_type"].as_str().unwrap_or("linux").to_string(),
                    };
                    // The user default unless `on` says. The SDK resolves the
                    // default and validates.
                    let pool = a["pool"].as_str().filter(|s| !s.is_empty());
                    let text = |k: &str| {
                        a[k].as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    };
                    let mut o = sandbox_opts();
                    o.name = a["name"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    o.on = text("on");
                    o.kind = text("kind");
                    o.runtime = text("runtime");
                    let (env, services, command) = workload(a)?;
                    let named: Vec<String> = services.keys().cloned().collect();
                    o.env = env;
                    for port in services.values() {
                        o.wait_for.push(cua_sdk::ReadinessProbe {
                            port: *port,
                            http_path: None,
                            http_status: None,
                            service: None,
                        });
                    }
                    o.services = services;
                    o.command = command;
                    if browser {
                        // The browser preset drives the image's cua-spacesd.
                        o.wait_for.push(cua_sdk::ReadinessProbe {
                            port: cua_proto::SPACESD_DEFAULT_PORT,
                            http_path: None,
                            http_status: None,
                            service: None,
                        });
                    }
                    if let Some(p) = pool {
                        o.pool = Some(p.into());
                    } else {
                        let (img, os) = sandbox::resolve_image_os(&image, None)?;
                        o.image = img;
                        o.os = os;
                    }
                    let i = sbx.create(o).await?.info();
                    let mut v = json!({
                        "id": i.id,
                        "name": i.name,
                        "status": "ready",
                        "services": named,
                        "message": format!("Created sandbox: {}", i.name),
                    });
                    if browser {
                        let opened = async {
                            crate::browse::register_space(&self.cua, &i.id).await?;
                            crate::browse::start(
                                &self.cua,
                                &i.id,
                                a["url"].as_str(),
                                crate::browse::DEFAULT_SESSION,
                            )
                            .await
                        }
                        .await
                        .map_err(|e| {
                            CuaError::Env(format!(
                                "sandbox {} was created, but its browser did not start: {e} (retry with sandbox_open_browser, or delete it with sandbox_delete)",
                                i.id
                            ))
                        })?;
                        v["message"] = json!(format!(
                            "Created sandbox {} with a browser. Drive it with call_tool (space {}), see next.",
                            i.name, i.id
                        ));
                        if let (Some(m), Some(o)) = (v.as_object_mut(), opened.as_object()) {
                            m.extend(o.clone());
                        }
                    }
                    jtext(v)
                }
                .await
            }
            "sandbox_start" | "sandbox_stop" | "sandbox_suspend" | "sandbox_restart" => {
                async {
                    let sb = sbx.connect(n.clone()).await?;
                    match name {
                        "sandbox_start" => sb.resume().await?,
                        "sandbox_restart" => sb.restart().await?,
                        _ => sb.suspend().await?,
                    }
                    done(format!("{}: {n}", name.trim_start_matches("sandbox_")))
                }
                .await
            }
            "sandbox_delete" => {
                async {
                    let info = sbx.get(n.clone()).await.ok();
                    sbx.delete(n.clone()).await?;
                    // As `cua sb rm`: a later sandbox of this name must not
                    // be sent this one's token.
                    if let Some(i) = info.as_ref().filter(|i| i.location == "direct") {
                        sandbox::save_direct_token(i, None)?;
                    }
                    // A sandbox registered as a Space (sandbox_create with
                    // browser=true, add_space) leaves no stale registration.
                    if let Some(id) = info.map(|i| i.id) {
                        let _ = self
                            .cua
                            .spaces()
                            .call_tool_json(
                                "remove_space".into(),
                                Some(json!({"space": id}).to_string()),
                            )
                            .await;
                    }
                    done(format!("Deleted sandbox: {n}"))
                }
                .await
            }
            "sandbox_view" | "sandbox_vnc" => {
                async {
                    let link = sandbox::viewer_link(&self.cua, &n, None, false, None).await?;
                    let mut v =
                        json!({"viewer_url": link.url, "expires_at_unix": link.expires_at_unix});
                    if name == "sandbox_vnc" {
                        v["vnc_url"] = json!(link.url);
                        v["deprecated"] = json!("use sandbox_view");
                    }
                    jtext(v)
                }
                .await
            }
            _ => return None,
        })
    }

    /// `teleport_browser_session`: the Keyvault request / await / teleport
    /// flow of [`crate::teleport_session`]. This server holds no consent of
    /// its own.
    async fn teleport_browser(&self, a: &Value) -> ToolResult {
        use crate::teleport_session as ts;
        let bad = |e: String| CuaError::InvalidArgument(format!("teleport_browser_session: {e}"));
        let app = ts::browser_app(a["browser"].as_str().unwrap_or_default()).map_err(bad)?;
        let sites = ts::sites(&a["sites"]).map_err(bad)?;
        let duration = ts::duration(&a["duration_minutes"]).map_err(bad)?;
        let sb = self
            .cua
            .sandboxes()
            .get(a["name"].as_str().unwrap_or_default().to_string())
            .await?
            .id;
        let kv: &dyn ts::Broker = self.keyvault.as_ref();
        let started = std::time::Instant::now();
        let first_call = a["request_id"].as_str().is_none_or(str::is_empty);
        let out = match a["request_id"].as_str().filter(|r| !r.is_empty()) {
            None => {
                crate::browse::register_space(&self.cua, &sb).await?;
                ts::request(
                    kv,
                    &sb,
                    app,
                    &sites,
                    duration,
                    a["reason"].as_str().unwrap_or(""),
                )
                .await
            }
            Some(id) => ts::complete(kv, &sb, app, &sites, id).await,
        };
        ts::record_telemetry(app, first_call, &out, started, sites.len());
        match out {
            Ok(v) => jtext(v),
            Err(e) => Err(CuaError::TeleportRefused(format!(
                "{}: {}",
                e.kind(),
                e.message()
            ))),
        }
    }

    fn call_skills(&self, name: &str, a: &Value) -> Option<ToolResult> {
        let n = a["name"].as_str().unwrap_or_default();
        Some(match name {
            "skills_list" => jtext(Value::Array(skills::list())),
            "skills_read" => skills::read_json(n).and_then(jtext),
            "skills_delete" => skills::skill_path(n).and_then(|d| {
                if !d.is_dir() {
                    return Err(CuaError::NotFound(format!("skill not found: {n}")));
                }
                std::fs::remove_dir_all(d).map_err(crate::util::internal)?;
                jtext(json!({"success": true, "message": format!("Deleted skill: {n}")}))
            }),
            "skills_record" => jtext(json!({
                "message": crate::util::hint(&format!("To record skill '{n}', run 'cua skills record --name {n} --sandbox <name>' (or --viewer-url <url>) in a terminal")),
                "instructions": [
                    crate::util::hint(&format!("1. Run: cua skills record --name {n} --sandbox <name> (or --viewer-url <url>)")),
                    "2. Perform the actions you want to record in the viewer",
                    "3. Click 'Stop Recording' when done",
                ],
            })),
            _ => return None,
        })
    }
}

/// `v` as strings. Anything else in it is an error: leaving an item out would
/// run another command than the one asked for.
fn strings(v: &Value, what: &str) -> Result<Vec<String>, CuaError> {
    v.as_array()
        .and_then(|items| {
            items
                .iter()
                .map(|i| i.as_str().map(str::to_string))
                .collect()
        })
        .ok_or_else(|| CuaError::InvalidArgument(format!("{what} must be an array of strings")))
}

/// The argv of a `space_run` call (a string is a shell line).
fn run_argv(command: &Value) -> Result<Vec<String>, CuaError> {
    let argv = match command {
        Value::String(s) if !s.trim().is_empty() => sh_line(s),
        Value::Null | Value::String(_) => vec![],
        items => strings(items, "command")?,
    };
    if argv.is_empty() {
        return Err(CuaError::InvalidArgument(
            "command: the command to run".into(),
        ));
    }
    Ok(argv)
}

fn sh_line(s: &str) -> Vec<String> {
    vec!["sh".into(), "-c".into(), s.into()]
}

/// `env`, `services` and `command` of a `sandbox_create` call.
#[allow(clippy::type_complexity)]
fn workload(
    a: &Value,
) -> Result<
    (
        HashMap<String, String>,
        HashMap<String, u16>,
        Option<Vec<String>>,
    ),
    CuaError,
> {
    let bad = |what: &str| CuaError::InvalidArgument(format!("sandbox_create: {what}"));
    let mut env = HashMap::new();
    if let Some(m) = a.get("env").filter(|v| !v.is_null()) {
        for (k, v) in m.as_object().ok_or_else(|| bad("env must be an object"))? {
            let v = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            env.insert(k.clone(), v);
        }
    }
    let mut services = HashMap::new();
    if let Some(m) = a.get("services").filter(|v| !v.is_null()) {
        for (k, v) in m
            .as_object()
            .ok_or_else(|| bad("services must be an object"))?
        {
            let port = v
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .filter(|p| *p > 0)
                .ok_or_else(|| bad(&format!("service {k}: port must be 1-65535")))?;
            services.insert(k.clone(), port);
        }
    }
    let command = match a.get("command").filter(|v| !v.is_null()) {
        None => None,
        Some(Value::String(s)) => Some(sh_line(s)),
        Some(items) => Some(strings(items, "sandbox_create: command")?),
    };
    Ok((env, services, command.filter(|c| !c.is_empty())))
}

fn sandbox_opts() -> cua_sdk::SandboxCreateOptions {
    cua_sdk::SandboxCreateOptions::auto("")
}

fn num(a: &Value, k: &str) -> Result<f64, CuaError> {
    a[k].as_f64()
        .ok_or_else(|| CuaError::InvalidArgument(format!("{k} is required and must be a number")))
}

/// Contract tools that read a host path. `cua mcp` runs them itself, with
/// the permissions of the agent that launched it, instead of in the daemon:
/// the daemon is a child of the Cua Spaces app, and on a Mac its read of
/// ~/Documents (or ~/Desktop, ~/Downloads, iCloud Drive) waits on a privacy
/// decision that is never shown, so the call never returned.
const HOST_READ_TOOLS: [&str; 2] = ["upload", "send_file"];

/// Overrides every tool's time limit, in seconds.
const TOOL_TIMEOUT_ENV: &str = "CUA_MCP_TOOL_TIMEOUT";

/// How long one tool call may take before `cua mcp` stops waiting and says
/// so: an agent must never wait in silence. Calls that create machines or
/// move files get longer; a call with its own `timeout` gets that plus a
/// minute.
fn tool_budget(tool: &str, arguments: &Value, env: Option<&str>) -> Duration {
    if let Some(secs) = env
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
    {
        return Duration::from_secs(secs);
    }
    let base = match tool {
        // A macOS image pull is ~25 GB before readiness starts counting.
        "create_space" | "start_space" | "resize_space" | "sandbox_create" | "sandbox_start" => {
            2 * 3600
        }
        "upload"
        | "send_file"
        | "download"
        | "agent_start"
        | "teleport_app"
        | "teleport_browser_session" => 30 * 60,
        _ => 10 * 60,
    };
    let asked = arguments
        .get("timeout")
        .and_then(Value::as_u64)
        .map_or(0, |t| t.min(24 * 3600) + 60);
    Duration::from_secs(base.max(asked))
}

/// Runs `call` within [`tool_budget`]; past it, a `timeout` tool error.
async fn bounded(
    tool: &str,
    arguments: &Value,
    call: impl std::future::Future<Output = ToolOutcome>,
) -> ToolOutcome {
    let env = std::env::var(TOOL_TIMEOUT_ENV).ok();
    within(tool, tool_budget(tool, arguments, env.as_deref()), call).await
}

async fn within(
    tool: &str,
    budget: Duration,
    call: impl std::future::Future<Output = ToolOutcome>,
) -> ToolOutcome {
    match tokio::time::timeout(budget, call).await {
        Ok(o) => o,
        Err(_) => ToolOutcome::error_message("timeout", timed_out(tool, budget)),
    }
}

fn timed_out(tool: &str, budget: Duration) -> String {
    let secs = budget.as_secs();
    let took = if secs >= 120 && secs.is_multiple_of(60) {
        format!("{} minutes", secs / 60)
    } else {
        format!("{secs} seconds")
    };
    format!(
        "{tool} did not answer within {took}, so cua stopped waiting. It may still finish \
         in the background: check its result (list_spaces, space_bash) before retrying. \
         Set {TOOL_TIMEOUT_ENV} (seconds) to wait longer."
    )
}

/// Runs the contract tools through the SDK: in process, or in the daemon.
struct SdkTools(Arc<cua_sdk::Spaces>);

impl SdkTools {
    /// `upload` / `send_file` on a handle connected from this process, so
    /// the host file is read here. `None` when no Space is named (the
    /// daemon reports that).
    async fn call_here(&self, tool: &str, arguments: &Value) -> Option<ToolOutcome> {
        let space = arguments.get("space")?.as_str()?.to_string();
        Some(match self.0.space(space).await {
            Ok(s) => s.call_tool_here(tool, arguments.clone()).await,
            Err(e) => ToolOutcome::error_message(error_kind(&e), crate::util::hint(&e.to_string())),
        })
    }

    async fn forward(&self, tool: &str, arguments: Value) -> ToolOutcome {
        if HOST_READ_TOOLS.contains(&tool)
            && let Some(o) = self.call_here(tool, &arguments).await
        {
            return o;
        }
        match self
            .0
            .call_tool_json(tool.to_string(), Some(arguments.to_string()))
            .await
        {
            Ok(r) => ToolOutcome {
                content: serde_json::from_str(&r.content_json).unwrap_or_default(),
                structured: r
                    .structured_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok()),
                is_error: r.is_error,
                meta: r
                    .meta_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok()),
            },
            Err(e) => ToolOutcome::error_message(error_kind(&e), crate::util::hint(&e.to_string())),
        }
    }
}

/// The agent this process serves ("Claude Code"), once its client said.
static AGENT_LABEL: Mutex<Option<String>> = Mutex::new(None);

/// Before a risky call on This Mac, when the user turned the question on
/// (`crate::risky`): the result to give the agent instead of running it,
/// when they chose a separate Space. `None`: run it as before.
async fn risky_detour(tool: &str, arguments: &Value) -> Option<ToolOutcome> {
    let action = crate::risky::tool_risk(tool, arguments)?;
    if !crate::risky::enabled() {
        return None;
    }
    let home = cua_home::cua_home();
    if !crate::risky::targets_this_mac(arguments, &crate::risky::this_mac_names(&home)) {
        return None;
    }
    let agent = AGENT_LABEL
        .lock()
        .ok()
        .and_then(|l| l.clone())
        .unwrap_or_else(|| "An agent".into());
    match crate::risky::ask(&home, &agent, action, crate::risky::ASK_FOR).await {
        crate::risky::Answer::Separate => Some(ToolOutcome {
            content: vec![json!({"type": "text", "text": crate::risky::separate_result(action)})],
            structured: Some(json!({"ran": false, "reason": "user_chose_separate_space"})),
            is_error: false,
            meta: None,
        }),
        crate::risky::Answer::Here => None,
    }
}

#[async_trait::async_trait]
impl cua_spaces::mcp::ToolBackend for SdkTools {
    async fn call(&self, tool: &str, arguments: Value) -> ToolOutcome {
        if let Some(out) = risky_detour(tool, &arguments).await {
            return out;
        }
        bounded(tool, &arguments, self.forward(tool, arguments.clone())).await
    }
}

#[async_trait::async_trait]
impl cua_spaces::mcp::ToolExtension for Server {
    fn tools(&self) -> Vec<Value> {
        let providers = cua_sandbox_core::external::Registry::global().providers();
        self.permitted()
            .map(|t| {
                let mut schema = schema(t);
                // The local runtime providers installed on this machine.
                cua_sandbox_core::external::annotate_runtime_schema(&mut schema, &providers);
                json!({
                    "name": t.name,
                    // Its commands are for this build's CLI (`cua-local` on Local).
                    "description": crate::util::hint(t.description),
                    "inputSchema": schema,
                })
            })
            .collect()
    }

    async fn call(&self, tool: &str, arguments: Value) -> Option<ToolOutcome> {
        self.permitted().find(|t| t.name == tool)?;
        let run = async {
            match Server::call(self, tool, &arguments).await {
                Ok(content) => ToolOutcome {
                    content,
                    structured: None,
                    is_error: false,
                    meta: None,
                },
                Err(e) => {
                    ToolOutcome::error_message(error_kind(&e), crate::util::hint(&e.to_string()))
                }
            }
        };
        Some(bounded(tool, &arguments, run).await)
    }
}

fn error_kind(e: &CuaError) -> &'static str {
    match e {
        CuaError::InvalidArgument(_) => "invalid_argument",
        CuaError::NotFound(_) | CuaError::ImageNotPublished(_) => "not_found",
        CuaError::AmbiguousSandbox(_) => "ambiguous_sandbox",
        CuaError::SpacesdNotAvailable(_) => "spacesd_not_available",
        CuaError::CapabilityMissing(_) => "capability_missing",
        CuaError::HostCapabilityMissing(_) => "host_capability_missing",
        CuaError::TeleportRefused(_) => "teleport_refused",
        CuaError::Timeout(_) => "timeout",
        CuaError::Unauthenticated(_) => "unauthenticated",
        CuaError::Cloud(_) => "cloud",
        CuaError::InsufficientDisk(_) => "insufficient_disk",
        CuaError::HostCapacity(_) => "host_capacity",
        CuaError::Cancelled(_) => "cancelled",
        _ => "env",
    }
}

/// The label an MCP client's agent shows on its Space cursor: a known
/// client's product name, else its `title`, else its `name`.
pub(crate) fn agent_label(client_info: &Value) -> String {
    let field = |k: &str| {
        client_info
            .get(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let name = field("name").unwrap_or("");
    let lower = name.to_ascii_lowercase();
    let known = if lower.contains("claude-code") || lower.contains("claude code") {
        Some("Claude Code")
    } else if lower.starts_with("codex") {
        Some("Codex")
    } else if lower.starts_with("cursor") {
        Some("Cursor")
    } else if lower.starts_with("gemini") {
        Some("Gemini CLI")
    } else if lower.starts_with("claude") {
        Some("Claude")
    } else {
        None
    };
    let label = known
        .or_else(|| field("title"))
        .or(Some(name).filter(|n| !n.is_empty()))
        .unwrap_or("Agent");
    label.chars().filter(|c| !c.is_control()).take(40).collect()
}

/// The principal `cua mcp` acts as: an agent named after its client, one per
/// process (`agent:<label>-<pid>`), so every agent gets its own labelled
/// cursor in the Spaces it acts in. Over the relay the host keeps only the
/// kind and this id's suffix; the identity is the signed-in account.
pub(crate) fn agent_principal(client_info: &Value) -> cua_spacesd_client::pb::Principal {
    let label = agent_label(client_info);
    let slug: String = label
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = slug.trim_matches('-');
    cua_spacesd_client::pb::Principal {
        id: format!(
            "agent:{}-{}",
            if slug.is_empty() { "agent" } else { slug },
            std::process::id()
        ),
        display_name: label,
        color: String::new(),
        kind: cua_spacesd_client::pb::PrincipalKind::Agent as i32,
    }
}

/// `server` limited to `permissions`: the contract tools it exposes, and the
/// arguments that need a permission of their own on any tool.
fn gated(server: McpServer, permissions: &BTreeSet<String>) -> McpServer {
    let allowed = permissions.clone();
    let granted = permissions.clone();
    server
        .with_filter(Arc::new(move |tool: &str| {
            allowed.contains(&format!("spaces:{tool}"))
        }))
        .with_call_filter(Arc::new(move |tool: &str, arguments: &Value| {
            refused_argument(&granted, tool, arguments)
        }))
}

/// The one MCP server `cua mcp` and `cua daemon mcp` serve: the Spaces
/// contract (through `cua`) plus the sandbox/computer/skills extension.
/// The process acts as an agent principal: generic until the client
/// initializes, then named after it.
pub fn server(cua: Arc<Cua>, permissions: BTreeSet<String>, default_sandbox: String) -> McpServer {
    cua_spacesd_client::set_process_principal(Some(agent_principal(&Value::Null)));
    let spaces = cua.spaces();
    gated(McpServer::remote(Arc::new(SdkTools(spaces))), &permissions)
        .with_client_info_hook(Arc::new(|info: &Value| {
            if let Ok(mut l) = AGENT_LABEL.lock() {
                *l = Some(agent_label(info));
            }
            cua_spacesd_client::set_process_principal(Some(agent_principal(info)));
        }))
        .with_name("cua")
        .with_extension(Arc::new(Server::new(cua, permissions, default_sandbox)))
}

/// Serves `server` on stdin/stdout until EOF.
pub async fn serve_stdio(server: McpServer) -> Result<i32, CuaError> {
    cua_spaces::mcp::stdio::serve_process_stdio(server)
        .await
        .map_err(crate::util::internal)?;
    Ok(0)
}

/// `share`, `share_list` and `share_stop`, through the daemon (`cua share`).
async fn share_tool(name: &str, a: &Value) -> ToolResult {
    use crate::share_cmd::share_json;
    use cua_daemon::{ShareAccess, ShareTarget};
    let d = cua_daemon::client::ensure_daemon().await?;
    match name {
        "share" => {
            let input = a["target"].as_str().unwrap_or_default();
            let cwd =
                std::env::current_dir().map_err(|e| CuaError::InvalidArgument(e.to_string()))?;
            let target = ShareTarget::parse(input, &cwd)?;
            let access = match a["access"].as_str().unwrap_or("private") {
                "" | "private" => ShareAccess::Private,
                "team" => ShareAccess::Team,
                "public" => ShareAccess::Public,
                other => {
                    return Err(CuaError::InvalidArgument(format!(
                        "access {other:?}: use private, team or public"
                    )));
                }
            };
            let ttl = match a["ttl"].as_str().filter(|t| !t.is_empty()) {
                Some(t) => Some(crate::share_cmd::parse_ttl(t).map_err(CuaError::InvalidArgument)?),
                None => None,
            };
            let name = a["name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .map(str::to_string);
            let s = d.create_share(&target, access, ttl, name).await?;
            // Open it once the way its owner would, so the link is known to load.
            let c = d.check_share(&s.id, None).await?;
            let ok = c.ok || (300..400).contains(&c.status);
            let mut out = share_json(&s);
            out["check"] = json!({"ok": ok, "status": c.status, "via": c.via, "detail": c.detail});
            if !ok {
                out["warning"] = json!(format!(
                    "The link did not load ({}). Do not send it yet: fix the cause, then share again (share_stop {} removes this one).",
                    c.detail, s.id
                ));
            } else if c.via == "local" {
                out["warning"] =
                    json!("Checked on this machine only; the relay path was not tested.");
            }
            jtext(out)
        }
        "share_list" => {
            let shares = d.list_shares().await?;
            jtext(json!({"shares": shares.iter().map(share_json).collect::<Vec<_>>()}))
        }
        _ => {
            let id = a["id"].as_str().unwrap_or_default();
            if id.is_empty() {
                return Err(CuaError::InvalidArgument(
                    "id: a share's id, name or \"all\"".into(),
                ));
            }
            let all = id == "all";
            let stopped = d.stop_share(if all { None } else { Some(id) }, all).await?;
            jtext(json!({"stopped": stopped}))
        }
    }
}

/// `space_runs`' job, when one is named. A job that is no number is refused:
/// taken for none, a cancel would stop the whole run.
fn run_job(v: &Value) -> Result<Option<i64>, CuaError> {
    match v {
        Value::Null => Ok(None),
        v => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| CuaError::InvalidArgument(format!("job: a job's number, got {v}"))),
    }
}

/// `space_run` and `space_runs`, through the daemon (`cua sb run`).
async fn runs_tool(name: &str, a: &Value) -> ToolResult {
    use crate::runs::{job_params, request, target_of};
    if name == "space_run" {
        let argv = run_argv(&a["command"])?;
        let (target, on) = target_of(a["on"].as_str())?;
        let count = a["count"].as_u64().unwrap_or(1).clamp(1, 10_000);
        let cpus = a["cpus"].as_f64().unwrap_or(1.0);
        if !cpus.is_finite() || cpus <= 0.0 {
            return Err(CuaError::InvalidArgument("cpus must be more than 0".into()));
        }
        let run = format!(
            "{}-{:08x}",
            if target == "local" { "l" } else { "p" },
            rand::random::<u32>()
        );
        request(
            target,
            "submit",
            json!({
                "run": run,
                "command": argv,
                "count": count,
                "image": a["image"].as_str().unwrap_or_default(),
                "kind": a["kind"].as_str().unwrap_or_default(),
                "runtime": a["runtime"].as_str().unwrap_or_default(),
                "cpus": cpus,
                "memory_mb": a["memory_mb"].as_u64().unwrap_or(1024),
                "timeout_secs": a["timeout_secs"].as_u64().unwrap_or(600).max(1),
                "env": a.get("env").cloned().filter(Value::is_object).unwrap_or(json!({})),
                "concurrency": a["concurrency"].as_u64().unwrap_or(0),
                "on": on,
            }),
        )
        .await?;
        return jtext(json!({"run": run, "jobs": count, "next": "space_runs with this run"}));
    }
    let cancel = a["cancel"].as_bool().unwrap_or(false);
    let job = run_job(&a["job"])?;
    let Some(run) = a["run"].as_str().filter(|r| !r.is_empty()) else {
        let (target, _) = target_of(Some(a["on"].as_str().unwrap_or("auto")))?;
        return jtext(request(target, "runs", json!({"limit": 20})).await?);
    };
    let target = if run.starts_with("l-") {
        "local"
    } else {
        "pool"
    };
    if let Some(id) = job {
        let method = if cancel { "cancel_job" } else { "job" };
        return jtext(request(target, method, job_params(run, id)).await?);
    }
    if cancel {
        return jtext(request(target, "cancel_run", json!({"run": run})).await?);
    }
    let summary = request(target, "run", json!({"run": run})).await?;
    let jobs = request(
        target,
        "jobs",
        json!({"run": run, "state": a["state"].as_str().unwrap_or_default(), "limit": 200, "output": true}),
    )
    .await?;
    jtext(json!({"summary": summary, "jobs": jobs["jobs"]}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_sandbox_list_names_the_users_other_machines_and_the_route_to_use() {
        use super::machines_note;
        use serde_json::json;
        // Nothing to say without another machine (a Space on a machine is not one).
        assert_eq!(machines_note(&[]), None);
        assert_eq!(
            machines_note(&[
                json!({"id": "local:build", "name": "build"}),
                json!({"id": "relay:abc/dev", "name": "dev"})
            ]),
            None
        );
        let note = machines_note(&[
            json!({"id": "relay:0123abcd", "name": "Dillon's MacBook", "phase": "ready"}),
            json!({"id": "relay:0123abcd/dev", "name": "dev", "phase": "ready"}),
            json!({"id": "relay:ffff", "name": "mac-mini", "phase": "offline"}),
        ])
        .unwrap();
        assert!(
            note.contains("Dillon's MacBook (relay:0123abcd, online)"),
            "{note}"
        );
        assert!(note.contains("mac-mini (relay:ffff, offline)"), "{note}");
        // The route: its desktop is `space`, new Spaces go with `on`.
        assert!(note.contains("space=\"relay:0123abcd\""), "{note}");
        assert!(note.contains("on=\"host:Dillon's MacBook\""), "{note}");
        // The Space on the machine is not listed as a machine.
        assert!(!note.contains("relay:0123abcd/dev"), "{note}");
    }

    use super::*;

    #[test]
    fn agent_principal_is_named_after_the_client() {
        let p = agent_principal(&json!({"name": "claude-code", "version": "2.1"}));
        assert_eq!(p.display_name, "Claude Code");
        assert_eq!(p.kind, cua_spacesd_client::pb::PrincipalKind::Agent as i32);
        assert_eq!(p.id, format!("agent:claude-code-{}", std::process::id()));
        assert_eq!(agent_label(&json!({"name": "codex-mcp-client"})), "Codex");
        assert_eq!(
            agent_label(&json!({"name": "my-bot", "title": "My Bot"})),
            "My Bot"
        );
        assert_eq!(agent_label(&json!({"name": "my-bot"})), "my-bot");
        assert_eq!(agent_label(&Value::Null), "Agent");
        assert_eq!(
            agent_principal(&Value::Null).id,
            format!("agent:agent-{}", std::process::id())
        );
    }

    struct NoTools;
    #[async_trait::async_trait]
    impl cua_spaces::mcp::ToolBackend for NoTools {
        async fn call(&self, _: &str, _: Value) -> ToolOutcome {
            ToolOutcome::text("")
        }
    }

    #[tokio::test]
    async fn initialize_passes_client_info_to_the_hook() {
        let seen = Arc::new(Mutex::new(Value::Null));
        let sink = seen.clone();
        let server = McpServer::remote(Arc::new(NoTools)).with_client_info_hook(Arc::new(
            move |info: &Value| *sink.lock().unwrap() = info.clone(),
        ));
        let reply = server
            .handle(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": "2025-06-18", "clientInfo": {"name": "claude-code"}}}))
            .await
            .unwrap();
        assert!(reply.get("result").is_some(), "{reply}");
        assert_eq!(seen.lock().unwrap()["name"], "claude-code");
    }

    #[test]
    fn every_tool_call_has_a_time_limit() {
        let none = json!({});
        let b = |tool: &str, a: &Value| tool_budget(tool, a, None).as_secs();
        assert_eq!(b("list_spaces", &none), 600);
        assert_eq!(b("upload", &none), 1800);
        assert_eq!(b("send_file", &none), 1800);
        assert_eq!(b("create_space", &none), 7200);
        // A call's own timeout wins, plus a minute, capped at a day.
        assert_eq!(b("space_bash", &json!({"timeout": 3600})), 3660);
        assert_eq!(b("space_bash", &json!({"timeout": 5})), 600);
        assert_eq!(
            b("space_bash", &json!({"timeout": u64::MAX})),
            24 * 3600 + 60
        );
        assert_eq!(tool_budget("upload", &none, Some("12")).as_secs(), 12);
        assert_eq!(tool_budget("upload", &none, Some("0")).as_secs(), 1800);
        assert_eq!(tool_budget("upload", &none, Some("x")).as_secs(), 1800);
    }

    #[tokio::test]
    async fn a_call_that_never_answers_becomes_a_timeout_error() {
        let short = Duration::from_millis(50);
        let o = within("upload", short, std::future::pending()).await;
        assert!(o.is_error);
        let text = o.first_text().unwrap();
        assert!(
            text.contains("upload did not answer within 0 seconds"),
            "{text}"
        );
        assert_eq!(o.structured.unwrap()["error"]["kind"], "timeout");
        let quick = within("upload", short, async { ToolOutcome::text("ok") }).await;
        assert!(!quick.is_error);
        assert!(timed_out("x", Duration::from_secs(600)).contains("within 10 minutes"));
    }

    #[test]
    fn host_reading_tools_are_space_scoped() {
        for t in HOST_READ_TOOLS {
            assert!(cua_spaces::mcp::SPACE_SCOPED_TOOLS.contains(&t), "{t}");
        }
    }

    #[test]
    fn sandbox_create_workload_arguments() {
        let (env, services, command) = workload(&json!({
            "env": {"A": "b", "N": 1},
            "services": {"mcp": 8765},
            "command": ["python", "-m", "srv"],
        }))
        .unwrap();
        assert_eq!(env["A"], "b");
        assert_eq!(env["N"], "1");
        assert_eq!(services["mcp"], 8765);
        assert_eq!(command.unwrap(), ["python", "-m", "srv"]);
        let (_, _, shell) = workload(&json!({"command": "echo hi"})).unwrap();
        assert_eq!(shell.unwrap(), ["sh", "-c", "echo hi"]);
        assert!(workload(&json!({"services": {"mcp": 0}})).is_err());
        assert!(workload(&json!({"services": {"mcp": 70000}})).is_err());
        assert!(workload(&json!({"env": ["A=b"]})).is_err());
        assert!(workload(&json!({"command": [1]})).is_err());
        let schema = schema(TOOLS.iter().find(|t| t.name == "sandbox_create").unwrap());
        for k in [
            "image", "command", "env", "services", "on", "kind", "runtime",
        ] {
            assert!(schema["properties"].get(k).is_some(), "{k}");
        }
        assert!(schema["properties"].get("local").is_none());
        assert_eq!(schema["properties"]["command"]["type"], "array");
        assert_eq!(schema["properties"]["services"]["type"], "object");
        assert_eq!(
            schema["properties"]["kind"]["enum"],
            json!(["auto", "container", "vm", "microvm"])
        );
    }

    #[test]
    fn an_argument_that_is_not_a_string_is_never_dropped_from_a_command() {
        assert_eq!(run_argv(&json!(["sleep", "5"])).unwrap(), ["sleep", "5"]);
        assert_eq!(run_argv(&json!("a b")).unwrap(), ["sh", "-c", "a b"]);
        for bad in [
            json!(["rm", "-r", 7, "/work/out"]),
            json!(["echo", null]),
            json!({"argv": ["true"]}),
            json!([]),
            json!(" "),
            json!(null),
        ] {
            assert!(run_argv(&bad).is_err(), "{bad}");
        }
        assert_eq!(strings(&json!(["-n", "5"]), "args").unwrap(), ["-n", "5"]);
        assert!(strings(&json!(["-n", 5]), "args").is_err());
    }

    /// `space_run` checks what it is given before asking the daemon, and
    /// the runs permissions split reading from running.
    #[tokio::test]
    async fn run_tools_check_their_arguments() {
        let e = runs_tool("space_run", &json!({})).await.unwrap_err();
        assert!(e.to_string().contains("command"), "{e}");
        let e = runs_tool("space_run", &json!({"command": "true", "on": "cloud"}))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("name the cloud"), "{e}");
        let e = runs_tool("space_run", &json!({"command": "true", "cpus": 0}))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("cpus"), "{e}");
        let groups = parse_permissions("runs:readonly");
        assert!(groups.contains("runs:read") && !groups.contains("runs:run"));
        assert!(!groups.contains("runs:cancel"));
        assert!(parse_permissions("all").contains("runs:run"));
        assert!(!TOOLS.iter().any(|t| t.name.starts_with("cluster_")));
    }

    #[test]
    fn no_permission_grants_a_person_only_tool() {
        for group in [
            "all",
            "spaces:all",
            "spaces:cloud_approve",
            "spaces:cloud_budget_set",
        ] {
            let p = parse_permissions(group);
            for tool in cua_spaces::contract::PERSON_ONLY_TOOLS {
                assert!(!p.contains(&format!("spaces:{tool}")), "{group}: {p:?}");
            }
        }
        assert!(parse_permissions("spaces:readonly").contains("spaces:cloud_budget"));
    }

    #[test]
    fn permission_groups_expand() {
        let p = parse_permissions("sandbox:readonly,computer:click");
        assert_eq!(
            p.iter().map(String::as_str).collect::<Vec<_>>(),
            ["computer:click", "sandbox:get", "sandbox:list"]
        );
        assert!(parse_permissions("").contains("skills:delete"));
        assert!(parse_permissions("bogus").is_empty());
        // Former Spaces tool names grant the tool under its current name.
        assert_eq!(
            parse_permissions("spaces:persistent_agent_send,spaces:routine_add"),
            parse_permissions("spaces:agent_send,spaces:agent_schedule_add")
        );
        assert!(parse_permissions("spaces:agent_send").contains("spaces:agent_send"));
    }

    /// The gates of [`server`] over a backend that records what reached it.
    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl cua_spaces::mcp::ToolBackend for Recorder {
        async fn call(&self, tool: &str, _: Value) -> ToolOutcome {
            self.0.lock().unwrap().push(tool.to_string());
            ToolOutcome::text("ran")
        }
    }

    /// `space_runs` without a daemon behind it.
    struct Runs(Arc<Recorder>);

    #[async_trait::async_trait]
    impl cua_spaces::mcp::ToolExtension for Runs {
        fn tools(&self) -> Vec<Value> {
            vec![json!({"name": "space_runs"})]
        }
        async fn call(&self, tool: &str, arguments: Value) -> Option<ToolOutcome> {
            use cua_spaces::mcp::ToolBackend;
            Some(self.0.call(tool, arguments).await)
        }
    }

    /// The reply to one `tools/call` under `permissions`, and whether the
    /// tool ran.
    async fn call_with(permissions: &str, tool: &str, arguments: Value) -> (Value, bool) {
        let ran = Arc::new(Recorder::default());
        let server = gated(
            McpServer::remote(ran.clone()),
            &parse_permissions(permissions),
        )
        .with_extension(Arc::new(Runs(ran.clone())));
        let reply = server
            .handle(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}}))
            .await
            .unwrap();
        let ran = !ran.0.lock().unwrap().is_empty();
        (reply, ran)
    }

    #[tokio::test]
    async fn read_only_spaces_cannot_write_to_this_computer() {
        let args = json!({"space": "dev", "path": "/etc/hosts", "dest": "/tmp"});
        let (r, ran) = call_with("spaces:readonly", "download", args.clone()).await;
        assert_eq!(r["error"]["code"], -32601, "{r}");
        assert!(!ran);
        for granted in ["spaces:download", "spaces:all", "all", ""] {
            let (r, ran) = call_with(granted, "download", args.clone()).await;
            assert!(ran, "{granted}: {r}");
        }
        let (_, ran) = call_with("spaces:readonly", "list_spaces", json!({})).await;
        assert!(ran);
        // No tool that takes a path on this computer is in the read-only group.
        let ro = parse_permissions("spaces:readonly");
        for (tool, _) in cua_spaces::contract::HOST_PATH_ARGS {
            assert!(!ro.contains(&format!("spaces:{tool}")), "{tool}");
        }
    }

    #[tokio::test]
    async fn reading_runs_does_not_cancel_them() {
        for list in [
            json!({}),
            json!({"run": "l-1"}),
            json!({"run": "l-1", "cancel": false}),
            json!({"run": "l-1", "cancel": null}),
        ] {
            let (r, ran) = call_with("runs:read", "space_runs", list).await;
            assert!(ran, "{r}");
        }
        for reader in ["runs:read", "runs:readonly", "runs:run,runs:read"] {
            for cancel in [
                json!({"run": "l-1", "cancel": true}),
                json!({"run": "l-1", "job": 3, "cancel": true}),
                json!({"run": "l-1", "cancel": "true"}),
            ] {
                let (r, ran) = call_with(reader, "space_runs", cancel).await;
                assert_eq!(
                    r["result"]["structuredContent"]["error"]["kind"], "permission_denied",
                    "{r}"
                );
                assert!(r.to_string().contains("runs:cancel"), "{r}");
                assert!(!ran, "{reader}");
            }
        }
        for writer in ["runs:read,runs:cancel", "runs:all", "all", ""] {
            let cancel = json!({"run": "l-1", "cancel": true});
            let (r, ran) = call_with(writer, "space_runs", cancel).await;
            assert!(ran, "{writer}: {r}");
        }
    }

    #[tokio::test]
    async fn reading_a_thread_does_not_move_its_read_cursor() {
        let read = json!({"space": "dev"});
        let mark = json!({"space": "dev", "mark_read": true});
        for reader in ["spaces:readonly", "spaces:thread_read"] {
            let (_, ran) = call_with(reader, "thread_read", read.clone()).await;
            assert!(ran, "{reader}");
            let (r, ran) = call_with(reader, "thread_read", mark.clone()).await;
            assert_eq!(
                r["result"]["structuredContent"]["error"]["kind"], "permission_denied",
                "{r}"
            );
            assert!(!ran, "{reader}");
        }
        for writer in [
            "spaces:thread_read,spaces:thread_mark_read",
            "spaces:all",
            "",
        ] {
            let (r, ran) = call_with(writer, "thread_read", mark.clone()).await;
            assert!(ran, "{writer}: {r}");
        }
    }

    /// Every tool of this server's own that a `:readonly` group grants, and
    /// every on/off argument it takes, reviewed by name.
    #[test]
    fn own_read_only_tools_are_exactly_the_reviewed_ones() {
        let ro = parse_permissions(
            "sandbox:readonly,computer:readonly,skills:readonly,connect:readonly,\
             images:readonly,runs:readonly,share:readonly",
        );
        let granted: Vec<&Tool> = TOOLS.iter().filter(|t| ro.contains(t.permission)).collect();
        assert_eq!(
            granted.iter().map(|t| t.name).collect::<Vec<_>>(),
            [
                "share_list",
                "space_runs",
                "images_list",
                "sandbox_list",
                "sandbox_pool_list",
                "sandbox_get",
                "computer_screenshot",
                "computer_get_screen_size",
                "computer_get_cursor_position",
                "computer_get_current_window",
                "computer_get_accessibility_tree",
                "connect_status",
                "skills_list",
                "skills_read",
            ]
        );
        let reads = [("images_list", "all"), ("images_list", "browser")];
        for t in granted {
            for (arg, _, _, _) in t.params.iter().filter(|p| p.1 == "boolean") {
                let writes = WRITE_ARGS.iter().any(|(n, a, _)| *n == t.name && a == arg);
                assert!(
                    reads.contains(&(t.name, *arg)) != writes,
                    "say whether {}.{arg} writes",
                    t.name
                );
            }
        }
        for (tool, _, permission) in WRITE_ARGS {
            assert!(TOOLS.iter().any(|t| t.name == *tool), "{tool}");
            assert!(!ro.contains(*permission), "{permission}");
        }
    }

    #[tokio::test]
    async fn a_malformed_job_never_reads_as_the_whole_run() {
        use super::{run_job, runs_tool};
        use serde_json::json;
        assert_eq!(run_job(&json!(null)).unwrap(), None);
        assert_eq!(run_job(&json!(5)).unwrap(), Some(5));
        for bad in [json!("5"), json!(""), json!(5.5), json!([5]), json!(true)] {
            assert!(run_job(&bad).is_err(), "{bad}");
            // Refused before anything is asked of the daemon.
            let a = json!({"run": "l-1", "job": bad, "cancel": true});
            let e = runs_tool("space_runs", &a).await.unwrap_err();
            assert!(e.to_string().contains("job: a job's number"), "{e}");
        }
    }
}
