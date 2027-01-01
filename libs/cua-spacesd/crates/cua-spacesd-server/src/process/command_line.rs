// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows command lines. A Windows process gets one string, not an argv, and
//! most programs split it by the C runtime's rules, where `\"` is a quote.
//! `cmd.exe` does not: the line after its `/c` or `/k` is its own syntax, and
//! a backslash there is an ordinary character.

/// Capability feature: the line a client passes after `cmd.exe /c` (or `/k`)
/// reaches `cmd.exe` as typed. Without it each `"` arrives as `\"`.
pub const FEATURE: &str = "process.cmd_line";

/// For `cmd.exe [switches] /c LINE` (or `/k LINE`): the arguments up to the
/// `/c`, and LINE as the raw end of the command line. `cmd.exe` strips the
/// outer quotes added here and keeps the rest of LINE, with `/s` and without.
///
/// `None` for any other program, and when several arguments follow the `/c`:
/// those are an argv, not a line.
pub fn split_shell_line<'a>(command: &str, args: &'a [String]) -> Option<(&'a [String], String)> {
    let name = command.rsplit(['\\', '/']).next().unwrap_or(command);
    if !["cmd", "cmd.exe"]
        .iter()
        .any(|n| name.eq_ignore_ascii_case(n))
    {
        return None;
    }
    let (line, head) = args.split_last()?;
    let (run, switches) = head.split_last()?;
    let runs = |s: &str| s.eq_ignore_ascii_case("/c") || s.eq_ignore_ascii_case("/k");
    (runs(run) && switches.iter().all(|s| s.starts_with('/') && !runs(s)))
        .then(|| (head, format!("\"{line}\"")))
}

/// The whole command line that starts `program` with `args`, where `command`
/// is the name the client gave for it.
#[cfg(any(windows, test))]
pub fn command_line(program: &str, command: &str, args: &[String]) -> String {
    let (args, raw) = match split_shell_line(command, args) {
        Some((head, line)) => (head, Some(line)),
        None => (args, None),
    };
    let mut out = String::new();
    push_quoted(&mut out, program);
    for arg in args {
        out.push(' ');
        push_quoted(&mut out, arg);
    }
    if let Some(raw) = raw {
        out.push(' ');
        out.push_str(&raw);
    }
    out
}

/// Appends `arg` so that the C runtime (`CommandLineToArgvW`) reads it back.
#[cfg(any(windows, test))]
fn push_quoted(out: &mut String, arg: &str) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            // Backslashes count only in front of a quote: double them there.
            '"' => {
                out.extend(std::iter::repeat_n('\\', backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        out.push(c);
    }
    out.extend(std::iter::repeat_n('\\', backslashes));
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    /// What `cmd.exe` runs of the text after its `/c`, by the second rule of
    /// `cmd /?`: the first quote and the last one are stripped. That rule
    /// applies with `/s`, and without it to any line that has its own quotes.
    fn cmd_runs(command_line: &str) -> String {
        let (_, line) = command_line.split_once("/c ").unwrap();
        let line = line.strip_prefix('"').unwrap();
        let last = line.rfind('"').unwrap();
        format!("{}{}", &line[..last], &line[last + 1..])
    }

    #[test]
    fn a_cmd_line_arrives_as_typed() {
        for line in [
            r#"echo "a b""#,
            r#"powershell -NoProfile -Command "[Console]::Error.WriteLine(12345); exit 7""#,
            r#"powershell -NoProfile -Command "throw 12345""#,
            r#"type "C:\Program Files\x.txt" | find "x""#,
            r#""C:\Program Files\app\x.exe" "a b" & echo done"#,
            r#"python -c "print(\"a b\")""#,
            r"dir C:\my dir\",
            r#"if "%X%"=="" echo unset ^& gone"#,
            r#"echo 5" disk"#,
            "ver",
            "",
        ] {
            for args in [v(&["/d", "/s", "/c", line]), v(&["/c", line])] {
                let whole = command_line("cmd.exe", "cmd.exe", &args);
                assert_eq!(cmd_runs(&whole), line, "{whole}");
            }
        }
        assert_eq!(
            command_line(
                r"C:\Windows\System32\cmd.exe",
                "cmd.exe",
                &v(&["/d", "/s", "/c", r#"echo "a b""#])
            ),
            r#"C:\Windows\System32\cmd.exe /d /s /c "echo "a b"""#
        );
    }

    #[test]
    fn only_the_one_argument_after_c_or_k_is_a_line() {
        let line = |command: &str, args: &[&str]| {
            split_shell_line(command, &v(args)).map(|(head, line)| (head.len(), line))
        };
        let got = Some((1, r#""a "b"""#.to_string()));
        for command in ["cmd", "CMD.EXE", r"C:\Windows\System32\cmd.exe"] {
            assert_eq!(line(command, &["/c", r#"a "b""#]), got, "{command}");
        }
        assert_eq!(line("cmd", &["/K", r#"a "b""#]), got);
        // An argv after the /c, no /c, or no line.
        assert_eq!(line("cmd", &["/c", "type", "a b"]), None);
        assert_eq!(line("cmd", &["/c", "/c", "x"]), None);
        assert_eq!(line("cmd", &["echo", "/c", "x"]), None);
        assert_eq!(line("cmd", &["/d", "x"]), None);
        assert_eq!(line("cmd", &["/c"]), None);
        assert_eq!(line("cmd", &[]), None);
        // Every other program reads its command line as the C runtime does.
        for command in ["powershell.exe", "notcmd.exe", r"C:\cmd.exe\sh.exe"] {
            assert_eq!(line(command, &["/c", r#"a "b""#]), None, "{command}");
        }
    }

    #[test]
    fn other_programs_get_their_arguments_quoted() {
        assert_eq!(
            command_line(
                r"C:\Program Files\x.exe",
                "x.exe",
                &v(&[
                    "plain",
                    "a b",
                    "",
                    r#"say "hi""#,
                    r"C:\my dir\",
                    r#"\"#,
                    r#"a\\"b"#
                ])
            ),
            r#""C:\Program Files\x.exe" plain "a b" "" "say \"hi\"" "C:\my dir\\" \ "a\\\\\"b""#
        );
    }
}
