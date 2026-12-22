# Opt-in website task tools

This caller-side recipe lets an agent run an external, site-specific task tool,
such as an integration minted by [Pomerado](https://github.com/Pomerado/pomerado)
and served over MCP, in place of its ordinary Cua Driver steps. It is off by
default. Nothing changes in Cua Driver: no new tool, routing, cache, or
dependency. `task_tools.py` is a standard-library gate the caller copies or
adapts; it never imports or installs Pomerado.

No Pomerado integration has been minted or benchmarked for this example. It
makes no speed claim. Any claim needs a whole-task comparison against Driver's
own `run_steps` or `run_script` on the same resettable fixture, checked by an
independent oracle, with every fallback and failure counted.

## The boundary

- **External execution.** The task tool runs in another MCP host with its own
  browser. Driver sessions, element refs, browser profiles, and action
  permissions do not transfer to it. Grant the external tool its own
  credentials separately.
- **Exact grants.** Each grant names one origin (`scheme://host[:port]`, no
  subdomains), one task, one external MCP tool, and `read` or `write`
  authority. A read grant never covers a write. With no grants, every request
  takes the Driver path and the external tool is never called.
- **Driver stays the fallback.** The caller decides from its own fresh Driver
  observation which URL it is on before it asks the gate.
- **One call, no blind retry.** The gate calls the external tool at most once
  per request.

## Outcomes

`TaskToolGate.dispatch` returns an `Outcome` with `kind`, `code`, `route`
(`external:<tool>` or `cua-driver`), the grant, and the raw receipt.

| `kind` | When | What the caller does |
|---|---|---|
| `completed` | Receipt status `ok`, final origin is the granted origin, task matches, a read declared no effects | Use the result. Verify it with the caller's own oracle as usual. |
| `fallback` | No grant (`not_granted`, `authority_not_granted`), or a **read** that refused (`site_changed`, `ambiguous_target`, `invalid_parameters`, `auth_required`, `stale_procedure`), redirected (`unexpected_origin`), timed out, failed, or returned a malformed receipt (`invalid_receipt`) | Take the ordinary Driver path. |
| `reconcile` | A read reported effects or omitted its effect list (`unknown_write_effect`), or a **write** did anything but complete cleanly (`possibly_committed` on timeout or error, or any refusal code) | Observe the site independently, through Driver or the site's own state, before deciding anything. Do not retry the external tool. |

## Receipt shape

The adapter maps the external tool's result onto this shape. Pomerado's own
result format is not assumed; map whatever the minted integration returns.

```json
{
  "origin": "https://shop.example/orders/7",
  "task": "order_status",
  "status": "ok",
  "effects": []
}
```

`origin` is where the external browser ended. `effects` lists what the tool
changed; a read must return an empty list.

## Use

```python
from mcp import ClientSession

from task_tools import TaskGrant, TaskRequest, TaskToolGate

gate = TaskToolGate([
    TaskGrant("https://shop.example", "order_status", "order_status", "read"),
])

async def call_tool(name, arguments):
    result = await session.call_tool(name, arguments)  # the external MCP host
    return result.structuredContent

outcome = await gate.dispatch(
    TaskRequest(current_url, "order_status", "read", {"order": "7"}),
    call_tool,
    timeout_s=30,
)
if outcome.kind == "fallback":
    ...  # ordinary Driver steps
elif outcome.kind == "reconcile":
    ...  # fresh independent observation before anything else
```

Start with read-only tasks. Use a write grant only for a reversible synthetic
write that has its own consent and security tests.

## Test

```bash
python3 -m unittest discover -s libs/cua-driver/examples/website-task-tools -p 'test_*.py' -v
```
