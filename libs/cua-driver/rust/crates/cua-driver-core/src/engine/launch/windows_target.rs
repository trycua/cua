// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reading a Windows launch target: a path, a command line, or a shell token.

/// Split a `launch_path` round-tripped from `list_apps` into a single
/// ShellExecuteEx `lpFile` token plus a trailing arguments string. Handles
/// three input shapes:
///   - bare path (`C:\Windows\notepad.exe`): returns `(path, "")`
///   - quoted-exe + args (`"C:\Path\chrome.exe" --foo --bar`): returns the
///     unquoted path + the rest
///   - AUMID / shell launch token (`shell:appsFolder\..!..`): returns the
///     whole string as the file token with empty args (the shell resolver
///     handles these directly)
///
/// Args are returned trimmed; their internal quoting is preserved as-is so
/// `--profile-directory="Profile 2"` survives.
pub fn split(s: &str) -> (String, String) {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return (String::new(), String::new());
    }
    // Shell launch tokens go through unchanged. A bare AUMID needs no check of
    // its own: it has no spaces, so it comes back whole below. A `!` alone does
    // not make one, since paths and arguments can contain it too.
    if trimmed.starts_with("shell:") {
        return (trimmed.to_owned(), String::new());
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(close) = rest.find('"') {
            let path = &rest[..close];
            let args = rest[close + 1..].trim_start().to_owned();
            return (path.to_owned(), args);
        }
        // Unterminated quote — fall through and hand the whole thing back.
        return (trimmed.to_owned(), String::new());
    }
    // No quoting: be permissive. If the input contains a space and the
    // first whitespace-separated token names a `.exe`, treat it as
    // `<exe> <args>`. Otherwise hand the string back whole (lets bare paths
    // with embedded spaces still work — most installs put `Program Files`
    // shortcuts through the quoted branch above).
    if let Some(first_space) = trimmed.find(char::is_whitespace) {
        let (first, rest) = trimmed.split_at(first_space);
        if first.to_ascii_lowercase().ends_with(".exe") {
            return (first.to_owned(), rest.trim_start().to_owned());
        }
    }
    (trimmed.to_owned(), String::new())
}

/// Returns `true` when the launch target names a Chromium-based browser
/// — i.e. one whose hidden launch under `SW_SHOWNOACTIVATE` will trigger
/// renderer-occlusion throttling unless we inject the anti-throttling flags
/// below. See #1620.
///
/// Matches the executable basename (case-insensitive, with or without
/// `.exe`). Accepts bare names (the App Paths shortcut, e.g. `"msedge"`),
/// full paths (`"C:\...\msedge.exe"`), and round-tripped launch paths with
/// trailing arguments (`"\"C:\...\chrome.exe\" --foo"` — the first token is
/// matched via `split`).
pub fn is_chromium(target: &str) -> bool {
    let (file, _) = split(target);
    let candidate = if file.is_empty() {
        target
    } else {
        file.as_str()
    };
    let lower = candidate.to_ascii_lowercase();
    let basename = lower
        .rsplit_once('\\')
        .map(|(_, b)| b)
        .or_else(|| lower.rsplit_once('/').map(|(_, b)| b))
        .unwrap_or(lower.as_str());
    let stem = basename.strip_suffix(".exe").unwrap_or(basename);
    // Yandex also installs as the generic browser.exe on Windows.
    stem == "browser"
        || crate::browser::BrowserProduct::identify(stem).is_some_and(|p| p.is_chromium())
}

/// Keep Chromium rendering in a window that never had the foreground.
///
/// Its `CalculateNativeWinOcclusion` takes such a window for covered and
/// suspends the renderer for as long as the tab lives, which leaves only the
/// browser's own controls in the UIA tree and a blank capture (#1620). The two
/// `--disable-*` switches undo the same through process priority and renderer
/// throttling. A flag of the caller stays, and an existing
/// `--disable-features=` list is extended: Chromium does not merge two.
pub fn keep_chromium_awake(extra_args: &mut Vec<String>) {
    const OCCLUSION_FEATURE: &str = "CalculateNativeWinOcclusion";

    // Merge `CalculateNativeWinOcclusion` into any existing
    // `--disable-features=` entry, or insert a fresh one at the front.
    let has_occlusion = extra_args.iter().any(|a| {
        a.strip_prefix("--disable-features=")
            .map(|v| v.split(',').any(|f| f.trim() == OCCLUSION_FEATURE))
            .unwrap_or(false)
    });
    if !has_occlusion {
        if let Some(idx) = extra_args
            .iter()
            .position(|a| a.starts_with("--disable-features="))
        {
            extra_args[idx] = format!("{},{OCCLUSION_FEATURE}", extra_args[idx]);
        } else {
            extra_args.insert(0, format!("--disable-features={OCCLUSION_FEATURE}"));
        }
    }

    // Boolean toggles — insert at front only when not already present.
    for flag in &[
        "--disable-backgrounding-occluded-windows",
        "--disable-renderer-backgrounding",
    ] {
        if !extra_args.iter().any(|a| a == flag) {
            extra_args.insert(0, (*flag).to_string());
        }
    }
}

/// Whether this opens a window of the running File Explorer.
pub fn is_explorer(target: &str) -> bool {
    let trimmed = target.trim().trim_matches('"');
    if trimmed
        .replace('/', "\\")
        .to_ascii_lowercase()
        .starts_with(r"shell:appsfolder\microsoft.windows.explorer")
    {
        return true;
    }
    let file = trimmed.rsplit(['\\', '/']).next().unwrap_or("");
    file.eq_ignore_ascii_case("explorer") || file.eq_ignore_ascii_case("explorer.exe")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_bare_browser_names() {
        for name in [
            "msedge", "chrome", "brave", "opera", "vivaldi", "chromium", "thorium", "iridium",
            "browser", "arc",
        ] {
            assert!(is_chromium(name), "{name} should match");
            assert!(
                is_chromium(&format!("{name}.exe")),
                "{name}.exe should match"
            );
            // Case-insensitive.
            assert!(
                is_chromium(&name.to_uppercase()),
                "uppercase {name} should match"
            );
        }
    }

    #[test]
    fn detects_full_paths() {
        assert!(is_chromium(
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
        ));
        assert!(is_chromium(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe"
        ));
        // Forward slashes too (some shells write paths that way).
        assert!(is_chromium(
            r"C:/Program Files/Google/Chrome/Application/chrome.exe"
        ));
    }

    #[test]
    fn detects_launch_path_with_trailing_args() {
        // Round-tripped launch_path from list_apps with shortcut arguments.
        assert!(is_chromium(
            r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory="Profile 2""#
        ));
    }

    #[test]
    fn splits_launch_paths_whose_path_or_arguments_contain_an_exclamation_mark() {
        for (target, file, arguments) in [
            (
                r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory="Work!""#,
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                r#"--profile-directory="Work!""#,
            ),
            (
                r#""C:\Program Files\Yahoo!\app.exe" --foo"#,
                r"C:\Program Files\Yahoo!\app.exe",
                "--foo",
            ),
            (
                r"C:\Windows\notepad.exe C:\todo!.txt",
                r"C:\Windows\notepad.exe",
                r"C:\todo!.txt",
            ),
        ] {
            assert_eq!(
                split(target),
                (file.to_owned(), arguments.to_owned()),
                "{target}"
            );
        }
        assert!(is_chromium(
            r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory="Work!""#
        ));
    }

    #[test]
    fn packaged_app_tokens_and_bare_paths_stay_whole() {
        for target in [
            r"shell:appsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App",
            r"C:\Program Files\Yahoo!\app.exe",
        ] {
            assert_eq!(split(target), (target.to_owned(), String::new()));
        }
    }

    #[test]
    fn does_not_match_non_chromium_apps() {
        for name in ["firefox", "notepad", "explorer", "code", "soffice"] {
            assert!(!is_chromium(name), "{name} should NOT match");
            assert!(
                !is_chromium(&format!("{name}.exe")),
                "{name}.exe should NOT match"
            );
        }
        // Empty target.
        assert!(!is_chromium(""));
    }

    #[test]
    fn merges_into_existing_disable_features_list() {
        let mut args = vec!["--disable-features=Foo,Bar".to_string()];
        keep_chromium_awake(&mut args);
        // Should NOT have two --disable-features= entries.
        let dfe: Vec<_> = args
            .iter()
            .filter(|a| a.starts_with("--disable-features="))
            .collect();
        assert_eq!(dfe.len(), 1);
        assert!(dfe[0].contains("CalculateNativeWinOcclusion"));
        assert!(dfe[0].contains("Foo"));
        assert!(dfe[0].contains("Bar"));
    }

    #[test]
    fn idempotent_when_all_flags_already_present() {
        let mut args = vec![
            "--disable-features=CalculateNativeWinOcclusion".to_string(),
            "--disable-backgrounding-occluded-windows".to_string(),
            "--disable-renderer-backgrounding".to_string(),
        ];
        let before = args.clone();
        keep_chromium_awake(&mut args);
        assert_eq!(args, before, "must not duplicate flags");
    }

    #[test]
    fn preserves_user_url_argument_after_flags() {
        let mut args = vec!["file:///C:/test_page.html".to_string()];
        keep_chromium_awake(&mut args);
        // URL must still be present.
        assert!(args.iter().any(|a| a == "file:///C:/test_page.html"));
        // All three flags now in args.
        assert!(args
            .iter()
            .any(|a| a == "--disable-features=CalculateNativeWinOcclusion"));
        assert!(args
            .iter()
            .any(|a| a == "--disable-backgrounding-occluded-windows"));
        assert!(args.iter().any(|a| a == "--disable-renderer-backgrounding"));
    }

    #[test]
    fn detects_explorer_launch_targets() {
        for target in [
            "explorer",
            "Explorer.EXE",
            r"C:\Windows\explorer.exe",
            "C:/Windows/explorer.exe",
            r#""C:\Windows\explorer.exe""#,
            r"shell:AppsFolder\Microsoft.Windows.Explorer",
            r"shell:appsFolder\Microsoft.Windows.Explorer_cw5n1h2txyewy!App",
        ] {
            assert!(is_explorer(target), "{target} should match");
        }
        for target in ["", "notepad.exe", "iexplorer.exe", r"C:\explorer\app.exe"] {
            assert!(!is_explorer(target), "{target} should not match");
        }
    }
}
