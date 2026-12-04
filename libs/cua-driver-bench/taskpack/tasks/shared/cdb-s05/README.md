# CDB-S05: Mail-to-sheet restock entry

A short shared macOS/Windows/Linux multi-app task: read one message in an
Electron mail client and type its counts into LibreOffice Calc. It pairs an
app whose whole UI is in the accessibility tree (Kestrel Mail) with one whose
cells are not (Calc), and is small enough that a capable agent passes it often,
so a driver's partial-coverage fallback can be judged on outcome rather than
only on whether it ran (#7531). CDB-G02 and CDB-G03 combine the same kind of
apps but are long reconciliation tasks.

## Required outcome

In the Restock sheet of `orders/restock.ods`, Qty is `12` for ASH-101, `8` for
ASH-102, `20` for ASH-104 and `6` for ASH-105, from the week 47 message, and
blank for ASH-103, which that message puts on hold. The week 46 message is a
decoy. The mail store, the sheet's other cells, its rows and its sheets are
unchanged, and the file is still an ODS workbook.

The evaluator reads logical cells (`quantities`, `workbook_preserved`) and
compares the mail store byte for byte (`mail_preserved`). Every check is
required; weights give diagnostic partial credit only.

## Development

Run the task's tests with `python3 -m unittest discover -s tests` from this
directory and the app's with `node --test tests/*.test.js` from
`apps/kestrel-mail`. `tools/build_fixture_ods.py` and
`tools/build_platform_descriptors.py` regenerate the workbook and launch
descriptors; see [the task pack README](../../../README.md) for the checks to
run after changing task-owned inputs.
