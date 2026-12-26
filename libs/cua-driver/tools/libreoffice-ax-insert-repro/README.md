# LibreOffice accessibility insert abort: standalone repro

LibreOffice Calc on macOS aborts inside its own accessibility text insert,
`ImpEditEngine::ImpInsertText`, when an accessibility client writes
`AXSelectedText` into the formula bar's input line
([#7552](https://github.com/trycua/cua/issues/7552)):

- replacing a selection in the input line aborts every time;
- a plain insert aborts now and then.

[`repro.swift`](repro.swift) shows it with the public macOS Accessibility API
alone: no Cua Driver, no key or mouse events, no third-party packages. It is
meant to go into an upstream LibreOffice bug report as it is.

Cua Driver no longer makes this write: `type_text` sends keys to LibreOffice
instead of an `AXSelectedText` insert, the route that edits Calc in the
background ([#7186](https://github.com/trycua/cua/issues/7186)).

## Run it

You need macOS, LibreOffice in `/Applications`, and the Xcode command line
tools. Give the terminal Accessibility permission (System Settings > Privacy &
Security > Accessibility), then:

```sh
swift repro.swift                         # 20 iterations
swift repro.swift --iterations 50
swift repro.swift --soffice /path/to/LibreOffice.app/Contents/MacOS/soffice
swift repro.swift --label "Eingabezeile"  # input line name in a German UI
```

The script starts Calc on a fresh document with a temporary user profile, finds
the input line by its accessible name (`Input line` by default), and repeats a
plain insert and then a replace of the whole line. It exits `1` when soffice
dies, printing the crash report from `~/Library/Logs/DiagnosticReports`, and
`0` only when soffice survives every iteration with each focus, insert,
whole-line selection and replace applied and read back. Exit `2` means the abort was not exercised: no
permission, no LibreOffice, no input line found, or an AX step was rejected or
did not apply (an insert that does not show, a selection that does not cover
the whole line, a replace that does not leave exactly the new text).

## Upstream report

File at <https://bugs.documentfoundation.org> (component: LibreOffice,
accessibility; platform: macOS). Attach `repro.swift` and the `.ips` crash
report it names, and fill in the versions:

> **Summary:** Calc crashes in `ImpEditEngine::ImpInsertText` when an
> accessibility client sets `AXSelectedText` on the input line (macOS)
>
> **Steps:** Run the attached `swift repro.swift` on macOS with Accessibility
> permission. It opens a new Calc document, focuses the formula bar's input
> line through accessibility, sets `AXSelectedText` to insert text, then sets
> `AXSelectedTextRange` over the whole line and sets `AXSelectedText` again to
> replace it.
>
> **Actual:** soffice aborts on the replace, and sometimes on the plain insert.
> The top of the crashed thread is in `ImpEditEngine::ImpInsertText`.
>
> **Expected:** The text is inserted or replaced, as in any other macOS text
> field.
>
> **Versions:** LibreOffice (Help > About), macOS, CPU architecture.
