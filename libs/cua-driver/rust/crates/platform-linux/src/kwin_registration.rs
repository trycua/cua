// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure diagnostics for KWin's per-executable desktop-entry registration.
//!
//! On KWin 6.7 and older with permission checks enabled, KWin advertises
//! `org_kde_plasma_window_management` and permits `org.kde.KWin.ScreenShot2`
//! only to a client whose executable matches a `.desktop` entry's `Exec`
//! program (after resolving symlinks) declaring the corresponding interface.
//! KWin 6.8 and newer removed both checks.

/// First KWin `(major, minor)` release that does not gate Plasma window
/// management or `ScreenShot2` on a matching desktop entry.
pub const FIRST_UNRESTRICTED_RELEASE: (u32, u32) = (6, 8);

/// Whether `release` requires a matching desktop entry for Plasma window
/// management and `ScreenShot2`. An unknown release (`None`) fails closed so
/// diagnostics still point at `kwin-capture status` / `kwin-capture on`.
pub fn requires_desktop_entry(release: Option<(u32, u32)>) -> bool {
    release.is_none_or(|release| release < FIRST_UNRESTRICTED_RELEASE)
}

/// What the desktop entry KWin 6.7 and older grant from says about this executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KwinEntry {
    Current,
    Missing,
    Other(String),
    Ungranted(String),
}

/// Call-site context for a desktop-entry registration hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HintContext {
    EnumerationFallback,
    InputRefusal,
}

/// Plain-language clause describing why `entry` will not grant this executable
/// on KWin 6.7 and older, or `None` when the entry already matches.
pub(crate) fn registration_problem(entry: &KwinEntry) -> Option<String> {
    match entry {
        KwinEntry::Current => None,
        KwinEntry::Missing => Some("There is no desktop entry for it".to_owned()),
        KwinEntry::Other(path) => {
            Some(format!("The desktop entry {path} names another executable"))
        }
        KwinEntry::Ungranted(path) => Some(format!(
            "The desktop entry {path} doesn't grant window management and ScreenShot2"
        )),
    }
}

/// Actionable remediation hint when `entry` explains why KWin 6.7 and older
/// withhold `org_kde_plasma_window_management` from the running binary.
///
/// Returns `None` on KWin 6.8+, when `entry` already matches this binary, or
/// when `entry` is absent while `kwin-capture` is off/kept off (`!setting_on`).
/// A present entry that names another executable or lacks the required grants
/// is always a confirmed mismatch on KWin 6.7 and older.
pub(crate) fn registration_hint(
    entry: &KwinEntry,
    setting_on: bool,
    kwin_release: Option<(u32, u32)>,
    context: HintContext,
) -> Option<String> {
    if !requires_desktop_entry(kwin_release) {
        return None;
    }
    if matches!(entry, KwinEntry::Missing) && !setting_on {
        return None;
    }
    let problem = registration_problem(entry)?;
    let verb = match entry {
        KwinEntry::Missing => "run",
        KwinEntry::Other(_) | KwinEntry::Ungranted(_) => "rerun",
        KwinEntry::Current => return None,
    };
    let tail = match context {
        HintContext::EnumerationFallback => ".",
        HintContext::InputRefusal => ", then list windows again.",
    };
    Some(format!(
        "{problem}, so KWin 6.7 and older withhold Plasma window management from this binary; \
         run `cua-driver kwin-capture status` and {verb} `cua-driver kwin-capture on` with this \
         binary{tail}"
    ))
}

/// Text-only note appended to `list_windows` when native KWin enumeration falls
/// back to the read-only KWin helper because of a desktop-entry mismatch.
pub(crate) fn helper_fallback_note(hint: &str) -> String {
    format!(
        "Note: native KWin window listing was unavailable (returned helper window IDs only). \
         {hint}"
    )
}

/// Append an optional hint to `message` without altering its leading error code.
pub(crate) fn append_hint(message: &str, hint: Option<&str>) -> String {
    match hint {
        Some(hint) if message.ends_with('.') => format!("{message} {hint}"),
        Some(hint) => format!("{message}. {hint}"),
        None => message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTRY_PATH: &str = "/home/u/.local/share/applications/ai.cua.driver.desktop";

    #[test]
    fn desktop_entry_is_required_through_kwin_6_7_and_when_unknown() {
        for release in [None, Some((6, 3)), Some((6, 6)), Some((6, 7))] {
            assert!(requires_desktop_entry(release), "{release:?}");
        }
        for release in [Some((6, 8)), Some((6, 9)), Some((7, 0))] {
            assert!(!requires_desktop_entry(release), "{release:?}");
        }
    }

    #[test]
    fn matching_entry_emits_no_hint() {
        for (setting_on, release, ctx) in [
            (true, Some((6, 6)), HintContext::EnumerationFallback),
            (true, Some((6, 7)), HintContext::InputRefusal),
            (false, None, HintContext::InputRefusal),
        ] {
            assert_eq!(
                registration_hint(&KwinEntry::Current, setting_on, release, ctx),
                None
            );
        }
    }

    #[test]
    fn stale_entry_emits_remediation_for_enumeration_and_input_refusal() {
        let entry = KwinEntry::Other(ENTRY_PATH.into());
        let enum_hint =
            registration_hint(&entry, true, Some((6, 6)), HintContext::EnumerationFallback)
                .unwrap();
        assert!(enum_hint.contains(ENTRY_PATH), "{enum_hint}");
        assert!(
            enum_hint.contains("names another executable"),
            "{enum_hint}"
        );
        assert!(
            enum_hint.contains("`cua-driver kwin-capture status`"),
            "{enum_hint}"
        );
        assert!(
            enum_hint.contains("rerun `cua-driver kwin-capture on` with this binary."),
            "{enum_hint}"
        );

        let input_hint = registration_hint(&entry, false, None, HintContext::InputRefusal).unwrap();
        assert!(
            input_hint.ends_with(
                "rerun `cua-driver kwin-capture on` with this binary, then list windows again."
            ),
            "{input_hint}"
        );
    }

    #[test]
    fn missing_entry_warns_only_when_kwin_capture_is_on() {
        assert_eq!(
            registration_hint(
                &KwinEntry::Missing,
                false,
                Some((6, 6)),
                HintContext::InputRefusal,
            ),
            None
        );
        let hint = registration_hint(
            &KwinEntry::Missing,
            true,
            Some((6, 6)),
            HintContext::EnumerationFallback,
        )
        .unwrap();
        assert!(hint.contains("no desktop entry"), "{hint}");
        assert!(
            hint.contains("and run `cua-driver kwin-capture on` with this binary."),
            "{hint}"
        );
    }

    #[test]
    fn ungranted_entry_reports_missing_interfaces() {
        let hint = registration_hint(
            &KwinEntry::Ungranted(ENTRY_PATH.into()),
            true,
            Some((6, 7)),
            HintContext::EnumerationFallback,
        )
        .unwrap();
        assert!(
            hint.contains("doesn't grant window management and ScreenShot2"),
            "{hint}"
        );
        assert!(
            hint.contains("rerun `cua-driver kwin-capture on` with this binary."),
            "{hint}"
        );
    }

    #[test]
    fn kwin_6_8_and_newer_never_emit_desktop_entry_hint() {
        for entry in [
            KwinEntry::Missing,
            KwinEntry::Other(ENTRY_PATH.into()),
            KwinEntry::Ungranted(ENTRY_PATH.into()),
        ] {
            for ctx in [HintContext::EnumerationFallback, HintContext::InputRefusal] {
                assert_eq!(
                    registration_hint(&entry, true, Some((6, 8)), ctx),
                    None,
                    "{entry:?} {ctx:?}"
                );
            }
        }
    }

    #[test]
    fn append_hint_preserves_error_prefix_and_helper_note_names_fallback() {
        let base = "foreground_unavailable: this compositor offers only focus-bound input";
        assert_eq!(append_hint(base, None), base);
        assert_eq!(
            append_hint(base, Some("Check status.")),
            format!("{base}. Check status.")
        );
        assert_eq!(
            append_hint("Already punctuated.", Some("Check status.")),
            "Already punctuated. Check status."
        );
        let note = helper_fallback_note("Check status.");
        assert!(note.contains("helper window IDs only"), "{note}");
        assert!(note.ends_with("Check status."), "{note}");
    }
}
