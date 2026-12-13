// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows argument quoting shared by browser launches and `launch_app`.

const BACKSLASH: u16 = b'\\' as u16;
const QUOTE: u16 = b'"' as u16;

pub(crate) fn append_quoted_argument(line: &mut Vec<u16>, arg: &[u16]) {
    let needs_quotes = arg.is_empty()
        || arg
            .iter()
            .any(|&unit| matches!(unit, 0x20 | 0x09 | 0x0a | 0x0b) || unit == QUOTE);
    if needs_quotes {
        line.push(QUOTE);
    }
    let mut backslashes = 0usize;
    for &unit in arg {
        if unit == BACKSLASH {
            backslashes += 1;
        } else {
            if unit == QUOTE {
                // Double the preceding backslashes and escape the quote.
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    if needs_quotes {
        // Trailing backslashes before the closing quote must be doubled.
        line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        line.push(QUOTE);
    }
}

/// Encode only the additional argv elements. A shortcut's existing tail is already quoted.
pub(crate) fn join_windows_args<S: AsRef<str>>(args: &[S]) -> String {
    let mut line = Vec::new();
    for (index, arg) in args.iter().enumerate() {
        if index != 0 {
            line.push(b' ' as u16);
        }
        append_quoted_argument(&mut line, &arg.as_ref().encode_utf16().collect::<Vec<_>>());
    }
    String::from_utf16(&line).expect("quoting inserts only ASCII into valid UTF-16")
}

#[cfg(test)]
mod tests {
    use super::join_windows_args;

    fn quote_windows_arg(arg: &str) -> String {
        join_windows_args(&[arg])
    }

    #[test]
    fn plain_args_are_unchanged() {
        assert_eq!(quote_windows_arg("--new-window"), "--new-window");
        assert_eq!(
            quote_windows_arg("https://example.com/a?b=1"),
            "https://example.com/a?b=1"
        );
        assert_eq!(quote_windows_arg(r"C:\dir\file.txt"), r"C:\dir\file.txt");
    }

    #[test]
    fn space_containing_arg_becomes_one_token() {
        assert_eq!(
            quote_windows_arg("--profile-directory=Profile 17"),
            r#""--profile-directory=Profile 17""#
        );
        assert_eq!(
            join_windows_args(&["--profile-directory=Profile 17", "https://example.com"]),
            r#""--profile-directory=Profile 17" https://example.com"#
        );
    }

    #[test]
    fn empty_arg_is_preserved() {
        assert_eq!(quote_windows_arg(""), r#""""#);
    }

    #[test]
    fn quotes_and_backslashes_follow_commandlinetoargvw() {
        assert_eq!(quote_windows_arg(r#"a "b" c"#), r#""a \"b\" c""#);
        // Trailing backslashes are doubled before the closing quote.
        assert_eq!(quote_windows_arg(r"C:\My Dir\"), r#""C:\My Dir\\""#);
        // Backslashes before an embedded quote are doubled plus one escape.
        assert_eq!(quote_windows_arg(r#"x\"y z"#), r#""x\\\"y z""#);
    }

    #[test]
    fn empty_list_joins_to_empty_string() {
        assert_eq!(join_windows_args::<&str>(&[]), "");
    }

    #[cfg(windows)]
    #[test]
    fn windows_parses_each_additional_argument_as_one_token() {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::UI::Shell::CommandLineToArgvW;

        let args = [
            "--profile-directory=Profile 17",
            "https://example.com",
            "",
            "a\tb",
            r#"x\"y z"#,
            r"C:\My Dir\",
            "東京",
        ];
        let line: Vec<u16> = format!("app.exe {}\0", join_windows_args(&args))
            .encode_utf16()
            .collect();
        let mut count = 0;
        // SAFETY: line is NUL-terminated. The parser returns count pointers in
        // one allocation, which we free after copying the strings.
        let parsed = unsafe {
            let argv = CommandLineToArgvW(PCWSTR(line.as_ptr()), &mut count);
            assert!(!argv.is_null());
            let parsed = std::slice::from_raw_parts(argv, count as usize)
                .iter()
                .map(|arg| arg.to_string().unwrap())
                .collect::<Vec<_>>();
            let _ = LocalFree(Some(HLOCAL(argv.cast())));
            parsed
        };
        assert_eq!(&parsed[1..], args);
    }
}
