// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background routes through an app's scripting interface (Apple Events).
//!
//! Some commands cannot run in a background app through accessibility or key
//! events. TextEdit keeps File > Save disabled while it is not the active app
//! (AppKit validates Save against the main window, and a background app has
//! none), and background key events never reach a menu's key equivalents.
//! Finder closes an inline rename field when it is not active, and an AXValue
//! write to a file's name cell changes only the list. An Apple Event runs the
//! same command inside the app without activating it, raising a window, or
//! touching the pointer, so these routes keep the user's front app untouched.
//!
//! Apple Events need the user's Automation consent for each target app. The
//! permission is read first without asking. By default, ungranted permission
//! may trigger a consent prompt. With `serve --no-automation-prompts`, only
//! explicitly granted targets may receive scripting actions.

use std::ffi::c_void;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::permissions::panel::host_app_name;

static REFUSE_UNGRANTED_AUTOMATION: AtomicBool = AtomicBool::new(false);

pub fn refuse_ungranted_automation(refuse: bool) {
    REFUSE_UNGRANTED_AUTOMATION.store(refuse, Ordering::Release);
}

/// Whether this process may send Apple Events to an app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutomationPermission {
    Granted,
    /// macOS has not asked the user yet; sending an event may show its prompt.
    NeedsConsent,
    /// The user turned it off in System Settings > Privacy & Security >
    /// Automation.
    Denied,
    /// The target app is not running.
    NotRunning,
    Unknown(i32),
}

#[repr(C)]
struct AeDesc {
    descriptor_type: u32,
    data_handle: *mut c_void,
}

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    fn AECreateDesc(
        type_code: u32,
        data_ptr: *const c_void,
        data_size: isize,
        result: *mut AeDesc,
    ) -> i16;
    fn AEDisposeDesc(desc: *mut AeDesc) -> i16;
    fn AEDeterminePermissionToAutomateTarget(
        target: *const AeDesc,
        event_class: u32,
        event_id: u32,
        ask_user_if_needed: u8,
    ) -> i32;
}

const TYPE_APPLICATION_BUNDLE_ID: u32 = u32::from_be_bytes(*b"bund");
const TYPE_WILDCARD: u32 = u32::from_be_bytes(*b"****");

fn permission_from_status(status: i32) -> AutomationPermission {
    match status {
        0 => AutomationPermission::Granted,
        -1743 => AutomationPermission::Denied,
        -1744 => AutomationPermission::NeedsConsent,
        -600 => AutomationPermission::NotRunning,
        other => AutomationPermission::Unknown(other),
    }
}

/// Read this process's Automation permission for `bundle_id` without asking.
pub fn automation_permission(bundle_id: &str) -> AutomationPermission {
    let mut desc = AeDesc {
        descriptor_type: 0,
        data_handle: std::ptr::null_mut(),
    };
    let bytes = bundle_id.as_bytes();
    let created = unsafe {
        AECreateDesc(
            TYPE_APPLICATION_BUNDLE_ID,
            bytes.as_ptr().cast(),
            bytes.len() as isize,
            &mut desc,
        )
    };
    if created != 0 {
        return AutomationPermission::Unknown(created as i32);
    }
    let status =
        unsafe { AEDeterminePermissionToAutomateTarget(&desc, TYPE_WILDCARD, TYPE_WILDCARD, 0) };
    unsafe { AEDisposeDesc(&mut desc) };
    permission_from_status(status)
}

/// A route that did not run, in words a caller can act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptRefusal {
    pub code: &'static str,
    pub reason: String,
}

/// Run `script` with `osascript`, passing `args` to its `on run argv`
/// handler. Arguments never become script source, so a file name cannot
/// inject AppleScript. Returns the script's result text. Refuses once the
/// person stopped the agent.
pub fn run_script(script: &str, args: &[&str], timeout: Duration) -> Result<String, ScriptRefusal> {
    if let Err(stopped) = cua_driver_core::desktop_state::Dispatch::current().check_abort() {
        return Err(ScriptRefusal {
            code: "double_escape_abort",
            reason: stopped.to_string(),
        });
    }
    // A script that tells an app which is not running makes LaunchServices
    // start it with osascript's environment; never hand it the driver's.
    let mut child =
        crate::apps::launch_env::isolate_command(&mut Command::new("/usr/bin/osascript"))
            .arg("-")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| ScriptRefusal {
                code: "automation_failed",
                reason: format!("osascript could not start: {error}"),
            })?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(script.as_bytes());
    }
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ScriptRefusal {
                    code: "automation_timeout",
                    reason: format!(
                        "the app did not answer within {} s (a macOS Automation prompt may be \
                         waiting for the user)",
                        timeout.as_secs()
                    ),
                });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(error) => {
                return Err(ScriptRefusal {
                    code: "automation_failed",
                    reason: format!("osascript wait failed: {error}"),
                })
            }
        }
    }
    let output = child.wait_with_output().map_err(|error| ScriptRefusal {
        code: "automation_failed",
        reason: format!("osascript output could not be read: {error}"),
    })?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(script_error_refusal(&stderr, host_app_name))
}

/// Map an osascript error line ("... (-1743)") to a refusal.
fn script_error_refusal(stderr: &str, host_app: impl FnOnce() -> String) -> ScriptRefusal {
    if stderr.contains("(-1743)") {
        ScriptRefusal {
            code: "automation_denied",
            reason: format!(
                "macOS does not allow {} to control this app (System Settings > \
                 Privacy & Security > Automation)",
                host_app()
            ),
        }
    } else {
        // osascript prints "<offset>: execution error: <message> (<code>)".
        let message = stderr
            .split_once("execution error: ")
            .map(|(_, rest)| rest)
            .unwrap_or(stderr);
        ScriptRefusal {
            code: "automation_failed",
            reason: message.to_owned(),
        }
    }
}

pub(crate) fn ensure_permitted(bundle_id: &str, app_name: &str) -> Result<(), ScriptRefusal> {
    check_permission(
        automation_permission(bundle_id),
        REFUSE_UNGRANTED_AUTOMATION.load(Ordering::Acquire),
        bundle_id,
        app_name,
        host_app_name,
    )
}

fn check_permission(
    permission: AutomationPermission,
    refuse_ungranted: bool,
    bundle_id: &str,
    app_name: &str,
    host_app: impl FnOnce() -> String,
) -> Result<(), ScriptRefusal> {
    match permission {
        AutomationPermission::Denied => Err(ScriptRefusal {
            code: "automation_denied",
            reason: format!(
                "macOS does not allow {} to control {app_name}. The user can allow it in \
                 System Settings > Privacy & Security > Automation",
                host_app()
            ),
        }),
        AutomationPermission::NotRunning => Err(ScriptRefusal {
            code: "automation_failed",
            reason: format!("{app_name} is not running"),
        }),
        AutomationPermission::NeedsConsent | AutomationPermission::Unknown(_)
            if refuse_ungranted =>
        {
            let detail = match permission {
                AutomationPermission::Unknown(status) => {
                    format!(" (permission status {status}; consent has not been established)")
                }
                _ => String::new(),
            };
            Err(ScriptRefusal {
                code: "automation_consent_required",
                reason: format!(
                    "Automation permission for {app_name} ({bundle_id}) is not granted{detail}. \
                     No scripting action was sent. Grant access in System Settings > Privacy & Security > Automation."
                ),
            })
        }
        _ => Ok(()),
    }
}

const FINDER_BUNDLE_ID: &str = "com.apple.finder";

const FINDER_RENAME_SCRIPT: &str = r#"on run argv
	set theItem to (POSIX file (item 1 of argv)) as alias
	tell application id "com.apple.finder"
		set name of theItem to (item 2 of argv)
	end tell
	return "ok"
end run
"#;

/// Whether `name` can be a single file name (no path separators, not empty
/// or a dot entry).
pub fn valid_file_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\0')
}

/// Rename the file or folder at `path` to `new_name` through Finder, then
/// read the folder back. Returns the new path once it exists and the old
/// name is gone.
pub fn finder_rename(path: &Path, new_name: &str) -> Result<std::path::PathBuf, ScriptRefusal> {
    if !valid_file_name(new_name) {
        return Err(ScriptRefusal {
            code: "invalid_file_name",
            reason: format!("\"{new_name}\" is not a single file name"),
        });
    }
    let parent = path.parent().ok_or_else(|| ScriptRefusal {
        code: "automation_failed",
        reason: "the item has no parent folder".into(),
    })?;
    let target = parent.join(new_name);
    let same_item = path.file_name().and_then(|n| n.to_str()) == Some(new_name);
    if same_item {
        return Ok(target);
    }
    // A name that differs only in case is the same entry on a case-
    // insensitive volume; anything else must not exist yet.
    let case_only = path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|old| old.eq_ignore_ascii_case(new_name));
    if !case_only && target.exists() {
        return Err(ScriptRefusal {
            code: "name_taken",
            reason: format!(
                "\"{new_name}\" already exists in {}; nothing was renamed",
                parent.display()
            ),
        });
    }
    ensure_permitted(FINDER_BUNDLE_ID, "Finder")?;
    let path_text = path.to_string_lossy();
    run_script(
        FINDER_RENAME_SCRIPT,
        &[&path_text, new_name],
        Duration::from_secs(30),
    )?;
    // Read the folder back: the new name is listed and the old one is gone.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if folder_lists(parent, new_name) && (case_only || !path.exists()) {
            return Ok(target);
        }
        if Instant::now() >= deadline {
            return Err(ScriptRefusal {
                code: "rename_unconfirmed",
                reason: format!(
                    "Finder accepted the rename, but {} does not list \"{new_name}\"",
                    parent.display()
                ),
            });
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn folder_lists(folder: &Path, name: &str) -> bool {
    std::fs::read_dir(folder).is_ok_and(|entries| {
        entries
            .flatten()
            .any(|entry| entry.file_name().to_str() == Some(name))
    })
}

/// Save the open document whose file is `path` in the app `bundle_id`
/// through the Cocoa Standard Suite `save` command, then read its modified
/// flag back. Raw codes keep the script independent of the app's
/// terminology: `docu` document, `ppth` its path (TextEdit) or `file` its
/// file (the Standard Suite), `imod` modified, `core/save` save. Returns `false` when the app still reports unsaved
/// changes.
const SAVE_DOCUMENT_SCRIPT: &str = r#"on run argv
	set thePath to item 1 of argv
	tell application id (item 2 of argv)
		repeat with theDocument in (every «class docu»)
			set theDocumentPath to missing value
			try
				set theDocumentPath to «property ppth» of theDocument
			end try
			if theDocumentPath is missing value then
				try
					set theDocumentPath to POSIX path of ((«property file» of theDocument) as alias)
				end try
			end if
			if theDocumentPath is thePath then
				«event coresave» theDocument
				try
					return («property imod» of theDocument) as text
				on error
					return "saved-unread"
				end try
			end if
		end repeat
	end tell
	return "no-document"
end run
"#;

/// Read the modified flag of the open document whose file is `path`, the
/// same document lookup as [`SAVE_DOCUMENT_SCRIPT`] without saving.
const DOCUMENT_MODIFIED_SCRIPT: &str = r#"on run argv
	set thePath to item 1 of argv
	tell application id (item 2 of argv)
		repeat with theDocument in (every «class docu»)
			set theDocumentPath to missing value
			try
				set theDocumentPath to «property ppth» of theDocument
			end try
			if theDocumentPath is missing value then
				try
					set theDocumentPath to POSIX path of ((«property file» of theDocument) as alias)
				end try
			end if
			if theDocumentPath is thePath then
				return («property imod» of theDocument) as text
			end if
		end repeat
	end tell
	return "no-document"
end run
"#;

/// Whether the app reports unsaved changes in the document at `path`.
/// Only reads when Automation is already granted, so a readback never shows
/// the consent prompt; `None` when it cannot tell.
pub fn document_modified(bundle_id: &str, path: &Path) -> Option<bool> {
    if automation_permission(bundle_id) != AutomationPermission::Granted {
        return None;
    }
    let path_text = path.to_string_lossy();
    match run_script(
        DOCUMENT_MODIFIED_SCRIPT,
        &[&path_text, bundle_id],
        Duration::from_secs(5),
    )
    .ok()?
    .as_str()
    {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Outcome of a background save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedDocument {
    /// The file's modification time moved during the save.
    pub file_written: bool,
}

pub fn save_document(
    bundle_id: &str,
    app_name: &str,
    path: &Path,
) -> Result<SavedDocument, ScriptRefusal> {
    let permission = automation_permission(bundle_id);
    check_permission(
        permission,
        REFUSE_UNGRANTED_AUTOMATION.load(Ordering::Acquire),
        bundle_id,
        app_name,
        host_app_name,
    )?;
    let before = modified_time(path);
    let path_text = path.to_string_lossy();
    let result = run_script(
        SAVE_DOCUMENT_SCRIPT,
        &[&path_text, bundle_id],
        Duration::from_secs(30),
    );
    save_result(
        result,
        permission,
        || automation_permission(bundle_id),
        app_name,
        path,
    )?;
    let file_written = wait_for_new_mtime(path, before, Duration::from_millis(1500));
    Ok(SavedDocument { file_written })
}

pub(crate) fn save_result(
    result: Result<String, ScriptRefusal>,
    before: AutomationPermission,
    after: impl FnOnce() -> AutomationPermission,
    app_name: &str,
    path: &Path,
) -> Result<(), ScriptRefusal> {
    let answer = match result {
        Err(refusal) if refusal.code == "automation_timeout" => {
            let after = (before == AutomationPermission::NeedsConsent).then(after);
            return Err(match after {
                Some(AutomationPermission::NeedsConsent) => ScriptRefusal {
                    code: "automation_consent_pending",
                    reason: format!(
                        "Cua Driver still has no Automation permission for {app_name} (a macOS \
                         consent prompt may be waiting for the user), so no save reached it"
                    ),
                },
                Some(AutomationPermission::Denied) => ScriptRefusal {
                    code: "automation_consent_declined",
                    reason: format!(
                        "the user declined Automation for {app_name}, so no save reached it"
                    ),
                },
                _ => ScriptRefusal {
                    code: refusal.code,
                    reason: format!("{app_name} did not answer within 30 s"),
                },
            });
        }
        result => result?,
    };
    match answer.as_str() {
        "false" => Ok(()),
        "true" => Err(ScriptRefusal {
            code: "save_unconfirmed",
            reason: format!(
                "{app_name} accepted the save, but still reports unsaved changes in {}",
                path.display()
            ),
        }),
        "no-document" => Err(ScriptRefusal {
            code: "automation_failed",
            reason: format!("{app_name} lists no open document for {}", path.display()),
        }),
        other => Err(ScriptRefusal {
            code: "save_unconfirmed",
            reason: format!("{app_name} answered \"{other}\" to the save"),
        }),
    }
}

pub fn modified_time(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Wait up to `timeout` for `path`'s modification time to move past
/// `before`.
pub fn wait_for_new_mtime(
    path: &Path,
    before: Option<std::time::SystemTime>,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let now = modified_time(path);
        if now.is_some() && now != before {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The file path of a `file://` URL string, as `AXDocument` and `AXURL`
/// report them.
pub fn file_url_to_path(url: &str) -> Option<std::path::PathBuf> {
    use core_foundation::{base::TCFType, string::CFString, url::CFURL};
    if !url.starts_with("file://") {
        return None;
    }
    let text = CFString::new(url);
    let raw = unsafe {
        core_foundation::url::CFURLCreateWithString(
            std::ptr::null(),
            text.as_concrete_TypeRef(),
            std::ptr::null(),
        )
    };
    if raw.is_null() {
        return None;
    }
    let url = unsafe { CFURL::wrap_under_create_rule(raw) };
    url.to_path()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_save_whose_modified_flag_cannot_be_read_is_unconfirmed() {
        let path = Path::new("/tmp/a.txt");
        let granted = AutomationPermission::Granted;
        let after = || AutomationPermission::Granted;
        let unread = save_result(Ok("saved-unread".into()), granted, after, "TextEdit", path)
            .expect_err("an unread flag does not confirm the save");
        assert_eq!(unread.code, "save_unconfirmed");
        assert_eq!(
            save_result(Ok("false".into()), granted, after, "TextEdit", path),
            Ok(())
        );
        let failed = ScriptRefusal {
            code: "automation_failed",
            reason: "the save raised".into(),
        };
        assert_eq!(
            save_result(Err(failed.clone()), granted, after, "TextEdit", path),
            Err(failed)
        );
    }

    #[test]
    fn permission_codes_map_to_states() {
        assert_eq!(permission_from_status(0), AutomationPermission::Granted);
        assert_eq!(permission_from_status(-1743), AutomationPermission::Denied);
        assert_eq!(
            permission_from_status(-1744),
            AutomationPermission::NeedsConsent
        );
        assert_eq!(
            permission_from_status(-600),
            AutomationPermission::NotRunning
        );
        assert_eq!(
            permission_from_status(-50),
            AutomationPermission::Unknown(-50)
        );
    }

    #[test]
    fn unattended_actions_require_explicit_automation_consent() {
        for refuse in [false, true] {
            for (permission, expected) in [
                (AutomationPermission::Granted, None),
                (AutomationPermission::Denied, Some("automation_denied")),
                (AutomationPermission::NotRunning, Some("automation_failed")),
                (
                    AutomationPermission::NeedsConsent,
                    refuse.then_some("automation_consent_required"),
                ),
                (
                    AutomationPermission::Unknown(-50),
                    refuse.then_some("automation_consent_required"),
                ),
            ] {
                let result =
                    check_permission(permission, refuse, "com.apple.TextEdit", "TextEdit", || {
                        assert_eq!(permission, AutomationPermission::Denied);
                        "Example Host".into()
                    });
                assert_eq!(result.as_ref().err().map(|r| r.code), expected);
                if expected == Some("automation_denied") {
                    let reason = &result.as_ref().unwrap_err().reason;
                    assert!(
                        reason.contains("allow Example Host to control TextEdit"),
                        "{reason}"
                    );
                }
                if expected == Some("automation_consent_required") {
                    let reason = result.unwrap_err().reason;
                    for text in [
                        "TextEdit",
                        "com.apple.TextEdit",
                        "System Settings > Privacy & Security > Automation",
                    ] {
                        assert!(reason.contains(text), "{reason}");
                    }
                    if let AutomationPermission::Unknown(status) = permission {
                        assert!(reason.contains(&status.to_string()));
                    }
                }
            }
        }
    }

    #[test]
    fn script_errors_name_a_denied_permission() {
        let denied = script_error_refusal(
            "0:120: execution error: Not authorized to send Apple events to Finder. (-1743)",
            || "Example Host".into(),
        );
        assert_eq!(denied.code, "automation_denied");
        assert!(
            denied.reason.contains("allow Example Host to control"),
            "{}",
            denied.reason
        );
        let other = script_error_refusal(
            "0:98: execution error: Finder got an error: The name \"b.txt\" is already taken. (-48)",
            || panic!("unrelated script errors should not look up the host"),
        );
        assert_eq!(other.code, "automation_failed");
        assert!(other.reason.starts_with("Finder got an error"));
    }

    #[test]
    fn file_names_are_single_path_components() {
        assert!(valid_file_name("renamed.txt"));
        assert!(valid_file_name("with space é.md"));
        for bad in ["", ".", "..", "a/b", "x\0y"] {
            assert!(!valid_file_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn file_urls_decode_to_paths() {
        assert_eq!(
            file_url_to_path("file:///Users/lume/xfb/te/a%20main.txt"),
            Some("/Users/lume/xfb/te/a main.txt".into())
        );
        assert_eq!(file_url_to_path("https://example.com/a"), None);
    }

    #[test]
    fn a_rename_onto_an_existing_name_is_refused_before_any_event() {
        let dir = std::env::temp_dir().join(format!("cua-ae-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        let refused = finder_rename(&dir.join("a.txt"), "b.txt").unwrap_err();
        assert_eq!(refused.code, "name_taken");
        assert_eq!(
            finder_rename(&dir.join("a.txt"), "x/y").unwrap_err().code,
            "invalid_file_name"
        );
        // Renaming to the current name is already done; nothing is sent.
        assert_eq!(
            finder_rename(&dir.join("a.txt"), "a.txt").unwrap(),
            dir.join("a.txt")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scripts_pass_values_as_arguments_only() {
        // Values reach the scripts through argv, never through the source.
        assert!(FINDER_RENAME_SCRIPT.contains("item 1 of argv"));
        assert!(SAVE_DOCUMENT_SCRIPT.contains("item 2 of argv"));
        assert!(!FINDER_RENAME_SCRIPT.contains('{'));
    }
}
