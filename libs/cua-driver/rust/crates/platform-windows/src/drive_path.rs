// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure conversion and comparison of absolute Windows paths.

/// Convert a Windows path to its plain Win32 form.
///
/// `\\?\C:\x` becomes `C:\x`, `\\?\UNC\server\share\x` becomes
/// `\\server\share\x`, and the NT form `\??\C:\x` becomes `C:\x`. A path
/// without a verbatim prefix is returned unchanged. Verbatim forms with no
/// plain equivalent, such as `\\?\Volume{...}\` or `\\?\GLOBALROOT\`, return
/// `None` so callers fail closed.
pub(crate) fn plain_windows_path(path: &str) -> Option<String> {
    let verbatim = path
        .strip_prefix(r"\\?\")
        .or_else(|| path.strip_prefix(r"\??\"));
    let Some(rest) = verbatim else {
        return Some(path.to_owned());
    };
    // Verbatim paths are passed to the filesystem without normalization, so
    // `/` is an ordinary character there; such a path has no plain form.
    if rest.contains('/') {
        return None;
    }
    if let Some(unc) = strip_prefix_ignore_ascii_case(rest, r"UNC\") {
        let mut parts = unc.splitn(3, '\\');
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        if server.is_empty() || share.is_empty() {
            return None;
        }
        return Some(format!(r"\\{unc}"));
    }
    let bytes = rest.as_bytes();
    let is_drive = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'\\');
    is_drive.then(|| rest.to_owned())
}

/// The form of a canonical path that File Explorer and other shell programs
/// accept.
///
/// `std::fs::canonicalize` returns `\\?\` paths, which the shell rejects, for
/// example in the `CF_HDROP` list of a pasted file. Win32 also rewrites plain
/// paths (it drops a trailing dot or space), so the plain form is returned only
/// if `is_same_file` confirms it still names the canonical file.
pub(crate) fn shell_path(
    canonical: &str,
    is_same_file: impl FnOnce(&str) -> bool,
) -> Option<String> {
    let plain = plain_windows_path(canonical)?;
    is_same_file(&plain).then_some(plain)
}

fn strip_prefix_ignore_ascii_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

/// Split an absolute local drive path into `["C:", component, ...]`.
///
/// Network, device, volume-GUID, relative, and drive-relative paths return
/// `None`, as do paths with `.` or `..` components, so a redirect can never
/// leave the local drive namespace or escape its claimed layout.
pub(crate) fn drive_components(path: &str) -> Option<Vec<String>> {
    let plain = plain_windows_path(path)?;
    let bytes = plain.as_bytes();
    if bytes.len() < 3
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || !matches!(bytes[2], b'\\' | b'/')
    {
        return None;
    }
    let mut components = vec![plain[..2].to_ascii_uppercase()];
    let mut parts = plain[3..].split(['\\', '/']).peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() {
            // Only a single trailing separator is tolerated.
            if parts.peek().is_none() {
                break;
            }
            return None;
        }
        if part == "." || part == ".." {
            return None;
        }
        components.push(part.to_owned());
    }
    Some(components)
}

fn same_component(left: &str, right: &str) -> bool {
    left == right || left.to_lowercase() == right.to_lowercase()
}

pub(crate) fn same_components(left: &[String], right: &[String]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| same_component(left, right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_windows_path_strips_verbatim_prefixes() {
        assert_eq!(
            plain_windows_path(r"\\?\C:\Program Files\Google\Chrome\Application\chrome.exe")
                .as_deref(),
            Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe")
        );
        assert_eq!(
            plain_windows_path(r"\\?\UNC\server\share\Chrome\chrome.exe").as_deref(),
            Some(r"\\server\share\Chrome\chrome.exe")
        );
        assert_eq!(
            plain_windows_path(r"\\?\unc\server\share").as_deref(),
            Some(r"\\server\share")
        );
        assert_eq!(
            plain_windows_path(r"\??\E:\Program Files\Google").as_deref(),
            Some(r"E:\Program Files\Google")
        );
        assert_eq!(plain_windows_path(r"\\?\D:").as_deref(), Some(r"D:"));
        assert_eq!(
            plain_windows_path(r"C:\Program Files").as_deref(),
            Some(r"C:\Program Files")
        );
    }

    #[test]
    fn plain_windows_path_refuses_verbatim_forms_without_a_plain_equivalent() {
        for path in [
            r"\\?\Volume{0b1f7c33-5a3c-4c1e-9d7a-3f1d2a6b8c11}\Program Files",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\Program Files",
            r"\\?\UNC\server",
            r"\\?\UNC\\share",
            r"\\?\C:/Program Files",
            r"\\?\CC:\x",
        ] {
            assert_eq!(plain_windows_path(path), None, "{path}");
        }
    }

    #[test]
    fn shell_path_drops_the_verbatim_prefix_of_a_canonical_path() {
        for (canonical, plain) in [
            (r"\\?\C:\Users\me\report.pdf", r"C:\Users\me\report.pdf"),
            (
                r"\\?\UNC\server\share\report.pdf",
                r"\\server\share\report.pdf",
            ),
        ] {
            let shell = shell_path(canonical, |path| path == plain);
            assert_eq!(shell.as_deref(), Some(plain), "{canonical}");
        }
    }

    #[test]
    fn shell_path_refuses_a_file_without_an_equivalent_plain_path() {
        // Win32 opens `C:\x\report` for the plain `C:\x\report.`.
        assert_eq!(shell_path(r"\\?\C:\x\report.", |_| false), None);
        let volume = r"\\?\Volume{0b1f7c33-5a3c-4c1e-9d7a-3f1d2a6b8c11}\report.pdf";
        assert_eq!(shell_path(volume, |_| true), None);
    }

    #[test]
    fn drive_components_accepts_only_absolute_local_drive_paths() {
        assert_eq!(
            drive_components(r"\\?\c:\Program Files\"),
            Some(vec!["C:".to_owned(), "Program Files".to_owned()])
        );
        assert_eq!(
            drive_components(r"E:/Program Files/Google"),
            Some(vec![
                "E:".to_owned(),
                "Program Files".to_owned(),
                "Google".to_owned()
            ])
        );
        for path in [
            r"\\server\share\Program Files",
            r"\\?\UNC\server\share\Program Files",
            r"Program Files\Google",
            r"C:Program Files",
            r"C:\Program Files\..\Users",
            r"C:\Program Files\.\Google",
            r"C:\Program Files\\Google",
            r"\\.\C:\Program Files",
        ] {
            assert_eq!(drive_components(path), None, "{path}");
        }
    }
}
