# Runtime, ownership, and authorization

## Preflight and transport

```bash
cua-driver --version
cua-driver status
cua-driver doctor
cua-driver list-tools
cua-driver describe get_window_state
cua-driver describe click
```

Check the resolved executable as well as the version; an installation may have intentional wrappers or multiple products. Preserve them. The client's version alone does not identify an already-running daemon. If the service is mismatched or missing, inspect its existing owner before starting or restarting anything.

Use the advertised `tools/list` contract over MCP. Tool names are `snake_case`; CLI management commands are `kebab-case`. Inspect only unfamiliar tools instead of loading every schema. Descriptions may lag implementation: capability discovery proves advertised shape, while fresh application state proves behavior.

| Client                                     | State ownership                                                                      |
| ------------------------------------------ | ------------------------------------------------------------------------------------ |
| CLI with `--session`, `"session"` in the JSON or `CUA_DRIVER_SESSION` | Calls to the same daemon share the named CLI lifecycle until `end_session` or expiry |
| CLI without a name, in a macOS or Linux terminal | The terminal's own named session, `terminal-<id>`, with the same lifecycle |
| CLI without a name or a terminal, and every unnamed call on Windows | Disposable implicit lease, cleaned up after the response |
| Persistent MCP/SDK connection              | One private transport lifecycle; implicit or explicitly named runs live within it    |

Use the CLI by default when a shell is available, or the existing MCP connection when the caller provides one. An agent must pass the same `--session <name>` on every CLI call, or set `CUA_DRIVER_SESSION` once if its shell keeps environment variables between commands. Tools without a public session parameter, particularly recording controls, need one persistent MCP connection for a coherent lifecycle.

Bare MCP owns a runtime on Windows/Linux and upgrades through the signed `CuaDriver.app` service identity on macOS. Across all three OSes, bare `cua-driver mcp` and `cua-driver mcp --socket <endpoint>` serve the [packed tools](SKILL.md#packed-mcp-tools) (`apps`, `computer` and, when allowed, `browser`) by default. `--legacy-mcp`, `--text-only`, and embedded hosts serve the full tool list, including the individual recording controls. `cua-driver mcp --socket <endpoint>` explicitly selects a service; pass `--legacy-mcp` alongside `--socket` for the full tool list. One-shot CLI calls are service-backed. Starting a process that serves MCP is not the same as connecting a client: use the harness's MCP integration, not independent shell writes to a dead stdin.

For missing software, use the installation instructions in [README.md](README.md) with user approval. `check-update` is read-only; `update --apply` installs software. After an approved update, check both the executable and daemon. Do not interpret a nonzero updater exit as proof that nothing changed. On macOS, [MACOS.md](MACOS.md#install-and-approve-permissions) covers approving Cua Driver's own Accessibility and Screen Recording prompts, including when an owner may authorize you to do it.

`skills update` replaces the installed pack. Back up personal edits before refreshing. `skills install --from main` is for source validation, not proof of compatibility with a release binary. Other platform guides are installed only with `--all-platforms`.

## Session lifecycle

For multi-call work, prefer a short public label and pass the same label on every call that accepts it. Passing it once is not sticky: omission uses the transport's implicit session. Named CLI state is shared only within the daemon's CLI namespace, not with arbitrary MCP connections or a new daemon generation.

`start_session` is optional: actions can establish the run. Use it to set the initial cursor badge or revive a name after `end_session`. The default idle TTL is five minutes. After an idle end, the next action or window read with the same label (or none) starts the session again, but its old snapshots and element tokens stay retired, so re-read the window state after a long wait. Only `end_session` makes a label refuse until `start_session`.

```bash
cua-driver get_window_state '{"pid":844,"window_id":10725}' --session run-1
cua-driver click '{"pid":844,"element_token":"s0000002a:14"}' --session run-1
cua-driver sessions end --session run-1
```

The CLI takes the name from `--session`, then `session` in the JSON, then `CUA_DRIVER_SESSION`, then the controlling terminal. `cua-driver sessions start` without `--session` prints a new name. `sessions get`, `list` and `end` inspect and end sessions.

Do not rely on the terminal's session. Agent shells usually have no terminal, or a new one for each command, and agents that do share a terminal would share its session and each other's snapshots. A Windows console cannot be told apart from another reliably, so Windows always needs a name. Without a shared session, a pixel click is refused with `screenshot_context_missing`, and in standard mode `kill_app` is refused for an app an earlier call launched.

Unnamed calls in a terminal no longer clean up after each response. An isolated browser or a held button they started stays until `cua-driver sessions end` or five idle minutes, and an app they launched stays killable with `kill_app` for as long.

Choose a window or desktop on each action and use `get_session` for session state. The transport owns reserved fields such as `_session_id`.

Keep one controller per shared desktop. Separate sessions/cursors do not isolate global keyboard focus, physical input, a single-instance application, or another observer's snapshot cache. `creates_new_application_instance:true` requests a separate instance where supported; verify distinct processes/windows before concurrent work. For independent MCP work, use independent connections as well.

## Foreground boundary

`delivery_mode:"foreground"` is a user-visible takeover boundary, not an automatic retry. Use it only when the user already authorized visible control for this workflow or after asking. It can change focus, workspace, or the physical cursor; restoration is best-effort and adapter-dependent.

If foreground control is not authorized, stop with the driver's refusal instead of silently escalating. Refresh state and do not retry automatically. An authorized desktop target intentionally uses system input, but it still requires the exact display resource to be admitted. A failed window capture is not desktop permission.

Use Cua's tools rather than shell activation/input shims. `bring_to_front` is reserved for requested persistent foreground state or a focus-proxy surface that must remain active across calls. A native menu operation can also activate temporarily; prefer an in-window control when background posture matters.

## Keep authorization separate from sessions

This section is about Cua Driver's authorization profile. It is separate from the macOS privacy approvals (TCC) that the app itself needs; see [MACOS.md](MACOS.md#install-and-approve-permissions).

The trusted host selects one permission profile at startup. `standard` keeps
the normal profile behavior and residual approval requirements, `bounded`
requires a reviewed capability manifest and has no runtime approval path, and
`unrestricted` bypasses Cua approval prompts after explicit risk acceptance.
Hard invariants plus managed and user policy remain binding in every profile.

An optional capability manifest is a deny-by-default ceiling in `standard` and
`unrestricted`; `bounded` requires one. It can remove tools or typed resources
from the selected profile, but it cannot grant a tool, resource, or approval
bypass that another authorization layer denies. Approval is considered only
after the tool and every adapter-attested resource are inside manifest scope.

Use the canonical startup pair together:

```bash
cua-driver mcp \
  --permission-mode standard \
  --capability-manifest ./capabilities.yaml \
  --approve-capability-manifest
```

Capability manifest v3 omits file-level `mode` and `ask.tools`. Its
`allow.tools` list is nonempty. Lifetime fields are optional in `standard` and
`unrestricted`; `bounded` requires both `expires_after` and `idle_timeout`.

Starting, ending, naming, reconnecting, or omitting a session never changes
permission authority. A public session label is lifecycle metadata, never a
grant, caller identity, or bearer credential.

## Cursor feedback

Keep the agent overlay visible while controlling pointer or keyboard input. Cursor-bearing and keyboard actions re-show it automatically. The overlay indicates activity, not proof that input landed.

On Linux, ordinary `hover({x,y})` moves only this synthetic cursor. The explicit desktop-pointer escape hatch must not be used unless the user asked for real-pointer control. Check `describe hover` for the supported target form.

A pixel click already animates the cursor. Use `hover` to indicate a location without pressing a button.

The cursor is a session-colored arrow. It glides straight to each target in about 140 ms, shows a ring where it clicks, and fades out after a while without activity. Actions never wait for the glide. Named sessions have stable palette colors, and cursor state is scoped to the private lifecycle.

Use `set_agent_cursor` with a session label to change `enabled`, `badge` or both. For example, `{"session":"run-1","enabled":true,"badge":{"show_session_label":false}}`. Read the result with `get_agent_cursor_state`.

Overlay operations need a suitable UI event loop. macOS direct SDK/MCP runtimes without a certified host main-thread adapter can return `facility_unavailable`; do not report that as a successful move. See [EMBEDDING.md](EMBEDDING.md).

## Cleanup and evidence

Finish the owned recording, inspect its result, then end the run. Ending it also closes browsers the driver launched for it.

Do not stop a shared daemon or close the user's app merely because the task ended. Close an application only when requested, using its normal UI and handling unsaved-work prompts without discarding data.

Preserve raw screenshots and action results in a run-specific directory. Report the observed postcondition, relevant version/platform, and any remaining limitation. Review captures for private content before attaching them to a public issue or PR.
