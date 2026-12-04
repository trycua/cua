# Provenance: CDB-S05 (bench task CDB-G05)

CDB-S05 is an original Cua task, written on 2026-12-02 for #7531 in this
repository. The bench runs it as CDB-G05, GUI-only: no coding tools are
offered to the agent.

The Ashgrove Pantry scenario, Kestrel Mail, Marlow Supply, the `ASH-*` and
`KM-*` identifiers, the fixture data, workbook, evaluator, oracle, UI copy and
tests are original. Its layout (manifest, reset, launch descriptors, the
logical-cell ODS reader) follows CDB-S02 in this pack. Copying values from a
message into a spreadsheet is a common desktop-agent task shape; no task text,
data or code from another benchmark was used. LibreOffice is a runtime
prerequisite, not a distributed dependency.

## Licence

Copyright (c) 2026 Cua AI, Inc. Released under the Functional Source License,
Version 1.1, MIT Future License (FSL-1.1-MIT) as part of the public Cua Driver
Bench task set (see [the task pack README](../../../README.md) and the
[bench LICENSE](../../../../LICENSE)). Electron and its lockfile-pinned
dependencies are external and not vendored (see
[THIRD_PARTY_NOTICES.md](../../../THIRD_PARTY_NOTICES.md)).
