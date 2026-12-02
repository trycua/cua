# Platform launch descriptors

The three descriptors share an identical `semantics` block: task identity,
brief, workspace layout, lifecycle commands, and required application roles.
Only executable paths, prerequisites, and window placement vary by operating
system. `tools/build_platform_descriptors.py` generates them; run it with
`--check` to confirm they are current.

`${workspace}`, `${bundle}`, `${artifacts}`, `${result}`,
`${agent_exit_code}`, and `${python}` are resolved by the environment harness.
`${workspace_uri}` is the absolute workspace encoded as a platform-correct
`file://` URI (including `file:///C:/...` on Windows).
The harness starts the Kestrel Mail Electron app and LibreOffice Calc on the
ODS workbook, side by side.

A certifying harness exposes the brief, fixture inputs, launch assets, and
application package to the agent. `evaluator/`, its oracle, and evaluator-only
inputs exist only in the evaluator view.
