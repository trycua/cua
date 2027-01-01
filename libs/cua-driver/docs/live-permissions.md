# Live permissions

Use one local daemon for multiple clients. The daemon evaluates policy, checks
the native target and owns grants. An application can supply its own prompt
and onboarding screens through the SDK. Neither interface adds an MCP tool.

## Connect a client

Install a policy before the first tool call when the client must start
restricted. This Python example asks about a background click in one window.
The application supplies `confirm`, an async function that displays the request
and returns a boolean.

```python
from cua_driver import AskReply, CuaDriver, Delivery, PermissionUI, Policy, PolicyDecision, PolicyRule


async def connect_window(socket_path, pid, window_id, confirm):
    class Prompts(PermissionUI):
        async def show_prompt(self, request):
            if await confirm(request):
                return AskReply.ALLOW_ONCE()
            return AskReply.DENY()

    driver = CuaDriver.connect_with_permission_ui(socket_path, Prompts())
    try:
        await driver.set_policy(Policy(rules=[PolicyRule(
            tool="click", pid=pid, window_id=window_id,
            delivery=Delivery.BACKGROUND, decision=PolicyDecision.ASK,
        )], ttl_ms=600_000, idle_timeout_ms=60_000))
        return driver, await driver.daemon_status()
    except BaseException:
        await driver.shutdown()
        raise
```

To switch to automatic approval for that window, submit the same rule with
`PolicyDecision.ALLOW`. To stop all new tool calls, submit `Policy()`. Always
`await driver.shutdown()` when done. Rust exposes the same methods. TypeScript
uses `connectWithPermissionUi`, `setPolicy`, `daemonStatus` and `showPrompt`.
Embedded hosts can use `create_with_permission_ui`. Remote channels and private
workers return a configuration error for the new local controls.

`daemon_status()` reads the process performing the work. On macOS it reports
Accessibility and Screen Recording independently. The state remains
`NeedsTcc` while either grant is absent or the daemon is waiting for the OS
permission gate to settle. A status query never requests a grant. Hosts can
opt into `show_onboarding_if_needed(hook)` with the separate
`PermissionOnboarding.show_onboarding` callback. On other platforms both
macOS checks are inapplicable and return true. Ready does not guarantee
that a particular compositor or desktop operation is available.

## How the daemon decides

Each live policy uses its first matching rule. All predicates on a rule
must match. Fallthrough denies the call. An invalid replacement revokes
the previous permissions and reports an error. Use positive millisecond
lifetimes and keep the idle timeout at or below the total lifetime.

| Rule field | Meaning |
| --- | --- |
| `tool`, `decision` | A tool name or `*` and one of `allow`, `ask`, `deny` |
| `pid`, `window_id` | The target process and window, including a resolved element target |
| `app`, `bundle_id` | An application name or bundle identifier |
| `delivery` | `background` or `foreground`. Desktop input counts as foreground. Omit for tools without a delivery mode |
| `browser`, `tab_id` | The browser target and tab reference used by the addressed tool |
| `origin` | Live HTTP or HTTPS origin without a path. Navigation must stay on the origin |
| `constraints` | Argument constraints in the [file format](../rust/README.md#permission-policies). SDK rules take this object as `constraints_json` |

The most restrictive decision wins across the managed floor, user floor
and client policy, in the order `allow < ask < deny`. The startup mode,
approved capability manifest and trusted host restrictions continue to
apply. An omitted optional policy preserves legacy behavior. A configured
policy that is empty, missing or malformed fails closed.

Set `CUA_DRIVER_MANAGED_POLICY_FILE` and `CUA_DRIVER_POLICY_FILE` at startup.
Only the latter follows disk changes. Replace its contents atomically to
avoid a temporary denial during a partial write. The daemon checks the file
at admission and after a prompt. It also polls every 250 ms while idle.
Changes to `excluded_apps` apply to clients that are already connected.
No socket operation can replace either floor.

## Prompts and cleanup

`AskRequest` contains `tool`, `summary`, `target` (local resource JSON), and
optional `delivery`. Keep the target private. A reply may allow one call,
allow the same operation and target for 1 to 86,400,000 ms, or deny.
An unanswered prompt expires after two minutes. Absent UI leaves a client
`ask` denied. A socket UI cannot approve a machine restriction or elevate
access to an existing browser profile. The existing trusted
`DriverAuthorizationHost` and operator `cua-driver grant` flows still apply.

Replacing the client policy, even with an identical one, revokes its cached
answers. A floor change invalidates affected sessions' answers. A pending
reply must pass fresh checks of the session, policy revision and target.
On socket EOF the daemon closes admission, revokes grants and drains
already admitted work. A broken policy connection never retries a tool on
an unbound connection.

## Local socket protocol

Use newline-delimited JSON on the same authenticated connection for all
requests. The SDK handles the metadata handshake and these messages.

```json
{"method":"status"}
```

The response's `result` contains `status` (`permissions_pending` or `ready`),
`permissions_pending`, `accessibility`, `screen_recording`, `driver_version`,
`bundle_id` and `pid`. Existing `authorization_status` still reports startup
policy and operator grants.

```json
{"method":"set_policy","args":{"policy":{"rules":[{"tool":"click","pid":42,"window_id":7,"delivery":"background","decision":"ask"}]},"permission_ui":true}}
```

The first successful update binds the connection to a daemon-assigned
owner. Omit `session_id`. Without UI, `args` can be the policy object directly.
A `call` that needs approval returns `permission_prompt` and `request_id`
inside `result`. Use the returned ID once on this connection.

```json
{"method":"answer_prompt","args":{"request_id":"<returned ID>","reply":"allow_once"}}
```

Other replies are `"deny"` and `{"allow_for":{"ttl_ms":30000}}`. The daemon
retains the original call. Do not resubmit it. A client can still query
status or replace its policy while the UI is open.
