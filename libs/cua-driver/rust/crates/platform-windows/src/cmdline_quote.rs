// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform: quote one argv element for a Windows command line.
//!
//! Lives outside the Windows-only `tools::launch_app` module so the unit tests
//! run on any host. `launch_app` hands `ShellExecuteExW` a single
//! `lpParameters` string, which the target process re-splits with the
//! `CommandLineToArgvW` rules; each `additional_arguments` element therefore
//! has to be quoted so it comes back as exactly one argv token.

/// Quote `arg` so `CommandLineToArgvW` parses it back as a single argument.
///
/// Elements without whitespace or quotes are returned unchanged, so existing
/// flags such as `--disable-features=Foo` keep their current form.
pub fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, then the quote is escaped.
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    // Trailing backslashes precede the closing quote, so they must be doubled.
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// Join `args` into one command-line tail, quoting each element.
pub fn join_windows_args<S: AsRef<str>>(args: &[S]) -> String {
    args.iter()
        .map(|a| quote_windows_arg(a.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::{join_windows_args, quote_windows_arg};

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
}
