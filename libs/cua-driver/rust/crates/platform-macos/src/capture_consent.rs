// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS's one-time direct screen-capture consent (CUA-1792).
//!
//! From macOS 15, the first time an app captures the screen without the
//! system picker, `replayd` shows "<App> is requesting to bypass the system
//! private window picker and directly access your screen and audio". The
//! alert is a `UserNotificationCenter` window: it takes the front and key
//! focus from whatever the user is typing in.
//!
//! Measured on macOS 26.5.2 in a fresh VM with Screen Recording granted:
//! - Every capture path raises it: `SCScreenshotManager`,
//!   `SLSHWCaptureWindowList`, `CGWindowListCreateImage` and the
//!   `screencapture` CLI. Switching APIs does not avoid it.
//! - Listing `SCShareableContent` does not raise it.
//! - `replayd` records the app in
//!   `~/Library/Group Containers/group.com.apple.replayd/ScreenCaptureApprovals.plist`,
//!   keyed by the app bundle's file URL, as soon as the alert is shown. With
//!   an entry present, later captures (also after the entry's hint date)
//!   raise nothing. An entry keyed by the bundle identifier also counts:
//!   that is how a managed or pre-provisioned machine (and the hosted CI
//!   runner) records the approval ahead of time.
//!
//! So the driver surfaces the consent in `cua-driver permissions grant`,
//! where the user expects system prompts (see `check_permissions`), and
//! skips implicit captures while no entry exists, rather than letting the
//! alert pop over the user's window in the middle of background work.
//!
//! A capture that `permissions grant` verified for this bundle also counts as
//! consent when the grant recorded that its probe frame raised the alert for
//! the bundle itself and macOS holds this daemon responsible for itself. On
//! macOS 26.6 a daemon can find no entry for the bundle after that grant
//! (#6831), so the approvals file alone would block every capture the user
//! just allowed.
//!
//! Opening the approvals file can block indefinitely when the host's capture
//! state is wedged (#7596). The read runs on one worker thread with a time
//! bound, so a capture reports the file as unreadable and skips instead of
//! hanging the tool call, and later calls share that one stuck read rather
//! than each leaving another blocked thread behind.
//!
//! `replayd` writes the approvals file under the user's account home
//! directory, the one in the account record, whatever `HOME` the driver runs
//! with. A driver started as a daemon with `HOME` pointed at a private state
//! directory would otherwise look for the file in that directory, never find
//! it, and block every capture the user already allowed. So the file is
//! looked up under the account home from `getpwuid_r` (the same lookup
//! `launch_app` uses for the environment it gives apps), and under `HOME` only
//! when the account record is unavailable. The `permissions grant` record is
//! different: it is the driver's own state, written and read by the driver
//! under its `HOME`, so it stays there.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::permission_observation::DirectCaptureEvidenceStore;
use cua_driver_core::single_flight::SharedCall;

/// Machine-readable code carried in the capture error.
pub const CONSENT_REQUIRED_CODE: &str = "direct_capture_consent_required";

/// Code carried in the capture error when the approvals file did not open in
/// time, so the consent state is not known.
pub const CONSENT_UNREADABLE_CODE: &str = "direct_capture_consent_unreadable";

/// Set to `1` to capture anyway and let macOS show its alert (for unattended
/// machines where nobody is at the screen).
pub const ALLOW_ALERT_ENV: &str = "CUA_DRIVER_ALLOW_CAPTURE_CONSENT_ALERT";

const APPROVALS_RELATIVE_PATH: &str =
    "Library/Group Containers/group.com.apple.replayd/ScreenCaptureApprovals.plist";

/// How long a "no consent yet" answer is reused before the file is read again.
const NEGATIVE_RECHECK: Duration = Duration::from_secs(2);

/// How long a capture waits for the approvals file to be read. A healthy read
/// takes milliseconds; a wedged host can block `open()` forever (#7596).
const APPROVALS_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// The one reader of the approvals file, shared by every capture.
static APPROVALS_READER: SharedCall<PathBuf, FileRead> = SharedCall::new();

/// What this process already worked out about the alert.
struct Answers {
    /// Captures may run: consent is recorded, or the check cannot tell.
    allowed: bool,
    /// Captures are known not to raise the alert.
    consented: bool,
    /// The last refusal, reused for [`NEGATIVE_RECHECK`].
    refused: Option<(Instant, String)>,
}

fn answers() -> MutexGuard<'static, Answers> {
    static ANSWERS: Mutex<Answers> = Mutex::new(Answers {
        allowed: false,
        consented: false,
        refused: None,
    });
    ANSWERS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Error when an implicit capture would raise the consent alert, `None` when
/// the capture may run.
pub fn capture_blocked_reason() -> Option<String> {
    capture_blocked_reason_within(APPROVALS_READ_TIMEOUT)
}

/// Like [`capture_blocked_reason`], capping the approvals-file read to
/// `timeout` (at most `APPROVALS_READ_TIMEOUT`) so a caller's unified capture
/// deadline cannot be overrun.
pub fn capture_blocked_reason_within(timeout: Duration) -> Option<String> {
    if answers().allowed {
        return None;
    }
    if std::env::var(ALLOW_ALERT_ENV).is_ok_and(|value| value == "1") {
        return None;
    }
    let Some(bundle) = own_app_bundle() else {
        // A bare binary is not the responsible app; its alert names the
        // terminal or host, which this check cannot look up.
        return None;
    };
    if !macos_has_direct_capture_consent() {
        answers().allowed = true;
        return None;
    }
    if let Some((at, message)) = &answers().refused {
        if at.elapsed() < NEGATIVE_RECHECK {
            return Some(message.clone());
        }
    }
    let read_timeout = timeout.min(APPROVALS_READ_TIMEOUT);
    if read_timeout.is_zero() {
        return Some(unreadable_message_for(read_timeout));
    }
    let approvals = approvals_path()?;
    let bundle_id = crate::health_report::current_bundle_identifier();
    let evidence = crate::permissions::report::driver_daemon_direct_capture_evidence_store();
    let message = match consent_state_within(
        &approvals,
        &bundle,
        bundle_id.as_deref(),
        evidence.as_ref(),
        read_timeout,
    ) {
        ConsentState::Recorded | ConsentState::Unknown | ConsentState::AccessDenied => {
            answers().allowed = true;
            return None;
        }
        ConsentState::Missing => blocked_message(&bundle),
        // Not latched: the next capture after the recheck window reads again,
        // sharing the read still in flight if the file has not opened yet.
        ConsentState::TimedOut => unreadable_message_for(read_timeout),
    };
    answers().refused = Some((Instant::now(), message.clone()));
    Some(message)
}

/// Whether a capture is known not to raise the consent alert: this macOS is
/// older than 15, which has no such alert, or it recorded this app bundle's
/// approval. Unlike [`capture_blocked_reason`], an answer it cannot work out
/// (an unknown macOS version, a bare binary, an unreadable approvals file,
/// the alert override) is no, for optional captures the user never asked for.
pub fn direct_capture_consented() -> bool {
    direct_capture_state() == ConsentState::Recorded
}

pub(crate) fn window_stream_consented(verified_preview: impl FnOnce() -> bool) -> bool {
    direct_capture_state().allows_window_stream(
        crate::permissions::report::embedded_host_is_responsible(),
        verified_preview,
    )
}

fn direct_capture_state() -> ConsentState {
    if answers().consented {
        return ConsentState::Recorded;
    }
    let before_alert = crate::health_report::sw_vers_product_version()
        .and_then(|version| version.split('.').next()?.parse::<u32>().ok())
        .is_some_and(|major| major < 15);
    let state = if before_alert {
        ConsentState::Recorded
    } else if let Some((bundle, approvals)) = own_app_bundle().zip(approvals_path()) {
        consent_state(
            &approvals,
            &bundle,
            crate::health_report::current_bundle_identifier().as_deref(),
            crate::permissions::report::driver_daemon_direct_capture_evidence_store().as_ref(),
        )
    } else {
        ConsentState::Unknown
    };
    if state == ConsentState::Recorded {
        let mut guard = answers();
        guard.consented = true;
        guard.allowed = true;
        guard.refused = None;
    }
    state
}

/// Where `replayd` keeps its approvals for this user, or `None` when neither
/// the account record nor `HOME` names a home directory.
fn approvals_path() -> Option<PathBuf> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let account_home = crate::apps::launch_env::user_account(uid).map(|account| account.home);
    let home = resolve_account_home(account_home.as_deref(), std::env::var_os("HOME"))?;
    Some(home.join(APPROVALS_RELATIVE_PATH))
}

/// The user's home directory as `replayd` sees it: the account record's home
/// (`account_home`, from `getpwuid_r`), or the process's `HOME` (`env_home`)
/// only when there is no usable account record.
fn resolve_account_home(account_home: Option<&str>, env_home: Option<OsString>) -> Option<PathBuf> {
    if let Some(home) = account_home.filter(|home| home.starts_with('/')) {
        return Some(PathBuf::from(home));
    }
    env_home.filter(|home| !home.is_empty()).map(PathBuf::from)
}

fn blocked_message(bundle: &Path) -> String {
    format!(
        "{CONSENT_REQUIRED_CODE}: screen capture skipped. macOS has not yet asked whether {} \
         may capture the screen directly, and the first capture would show that system alert \
         over the user's window and take their keyboard focus. Ask the user to run \
         `cua-driver permissions grant` and choose Allow once; captures then work. The \
         accessibility tree is unaffected. Set {ALLOW_ALERT_ENV}=1 on the daemon to capture \
         anyway on a machine where nobody is at the screen.",
        bundle
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Cua Driver")
    )
}

fn unreadable_message_for(timeout: Duration) -> String {
    format!(
        "{CONSENT_UNREADABLE_CODE}: screen capture skipped. macOS's screen-capture approvals \
         file ({APPROVALS_RELATIVE_PATH}) could not be read within {} ms, so whether this capture \
         would show the direct-capture consent alert is unknown; the host's screen capture \
         state may be stuck. The accessibility tree is unaffected. Retry the capture later, \
         or set {ALLOW_ALERT_ENV}=1 on the daemon to capture without this check.",
        timeout.as_millis()
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConsentState {
    Recorded,
    Missing,
    AccessDenied,
    /// The file exists but could not be read or parsed: do not block on a
    /// format this code does not understand.
    Unknown,
    /// The file was not read in time (#7596), or the read could not be
    /// started: not latched, so a later capture tries again.
    TimedOut,
}

impl ConsentState {
    fn allows_window_stream(
        self,
        embedded_host: bool,
        verified_preview: impl FnOnce() -> bool,
    ) -> bool {
        self == Self::Recorded
            || (self == Self::AccessDenied && embedded_host && verified_preview())
    }
}

/// Outcome of one read of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FileRead {
    Bytes(Vec<u8>),
    NotFound,
    AccessDenied,
    Failed,
}

fn read_file(path: &Path) -> FileRead {
    match std::fs::read(path) {
        Ok(bytes) => FileRead::Bytes(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => FileRead::NotFound,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            FileRead::AccessDenied
        }
        Err(_) => FileRead::Failed,
    }
}

/// Read `path` on a worker thread shared by every capture that asks while it
/// runs. `None`: not read within `timeout`, or the read could not be started.
/// Neither says anything about the file, so the caller must not treat it as an
/// unparseable approvals file and latch capture on.
fn read_within(
    reader: &'static SharedCall<PathBuf, FileRead>,
    path: &Path,
    timeout: Duration,
) -> Option<FileRead> {
    let file = path.to_path_buf();
    reader.ask(
        file.clone(),
        "cua-capture-approvals-read",
        timeout,
        move || read_file(&file),
    )
}

fn consent_state(
    approvals: &Path,
    bundle: &Path,
    bundle_id: Option<&str>,
    evidence: Option<&DirectCaptureEvidenceStore>,
) -> ConsentState {
    consent_state_within(
        approvals,
        bundle,
        bundle_id,
        evidence,
        APPROVALS_READ_TIMEOUT,
    )
}

fn consent_state_within(
    approvals: &Path,
    bundle: &Path,
    bundle_id: Option<&str>,
    evidence: Option<&DirectCaptureEvidenceStore>,
    timeout: Duration,
) -> ConsentState {
    if evidence.is_some_and(DirectCaptureEvidenceStore::records_consent_alert) {
        return ConsentState::Recorded;
    }
    let bytes = match read_within(&APPROVALS_READER, approvals, timeout) {
        Some(FileRead::Bytes(bytes)) => bytes,
        Some(FileRead::NotFound) => return ConsentState::Missing,
        Some(FileRead::AccessDenied) => return ConsentState::AccessDenied,
        Some(FileRead::Failed) => return ConsentState::Unknown,
        None => return ConsentState::TimedOut,
    };
    match approval_keys(&bytes) {
        Some(keys) if keys.iter().any(|key| key_names_app(key, bundle, bundle_id)) => {
            ConsentState::Recorded
        }
        Some(_) => ConsentState::Missing,
        None => ConsentState::Unknown,
    }
}

/// Top-level keys of the approvals property list (binary or XML).
fn approval_keys(bytes: &[u8]) -> Option<Vec<String>> {
    use core_foundation::base::TCFType;
    use core_foundation::data::CFData;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::propertylist::{
        create_with_data, kCFPropertyListImmutable, CFPropertyList,
    };
    use core_foundation::string::CFString;

    let (plist, _) = create_with_data(CFData::from_buffer(bytes), kCFPropertyListImmutable).ok()?;
    // SAFETY: `create_with_data` returns a +1 property list on success.
    let plist = unsafe { CFPropertyList::wrap_under_create_rule(plist.cast()) };
    let dictionary = plist.downcast_into::<CFDictionary>()?;
    let (keys, _) = dictionary.get_keys_and_values();
    Some(
        keys.into_iter()
            .filter_map(|key| {
                // SAFETY: `key` is a borrowed CF object owned by `dictionary`;
                // `wrap_under_get_rule` retains it for the CFString wrapper.
                let key = unsafe { core_foundation::base::CFType::wrap_under_get_rule(key) };
                key.downcast::<CFString>().map(|key| key.to_string())
            })
            .collect(),
    )
}

/// Whether an approvals key names this app: its bundle file URL, as replayd
/// writes it, or its bundle identifier, as a pre-provisioned approval does.
fn key_names_app(key: &str, bundle: &Path, bundle_id: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| !id.is_empty() && key == id) || key_names_bundle(key, bundle)
}

/// Whether an approvals key (`file:///…/CuaDriver.app/`) names `bundle`.
fn key_names_bundle(key: &str, bundle: &Path) -> bool {
    let Some(path) = key.strip_prefix("file://") else {
        return false;
    };
    let Some(decoded) = percent_decode(path) else {
        return false;
    };
    let decoded = decoded.trim_end_matches('/');
    let wanted = bundle.to_string_lossy();
    if decoded == wanted.trim_end_matches('/') {
        return true;
    }
    std::fs::canonicalize(decoded).is_ok_and(|resolved| resolved == bundle)
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The `.app` bundle this process runs from, canonicalized.
fn own_app_bundle() -> Option<PathBuf> {
    let executable = std::fs::canonicalize(std::env::current_exe().ok()?).ok()?;
    app_bundle_of(&executable)
}

pub(crate) fn app_bundle_of(executable: &Path) -> Option<PathBuf> {
    let macos = executable.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    let is_bundle = macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension()? == "app";
    is_bundle.then(|| bundle.to_path_buf())
}

/// macOS 15 introduced the direct-capture consent.
pub(crate) fn macos_has_direct_capture_consent() -> bool {
    crate::health_report::sw_vers_product_version()
        .and_then(|version| version.split('.').next()?.parse::<u32>().ok())
        .is_some_and(|major| major >= 15)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verified_host_preview_only_covers_a_denied_approvals_read() {
        use ConsentState::*;
        assert!(AccessDenied.allows_window_stream(true, || true));
        assert!(!AccessDenied.allows_window_stream(true, || false));
        assert!(!AccessDenied.allows_window_stream(false, || panic!("no host")));
        assert!(Recorded.allows_window_stream(false, || panic!("already recorded")));
        for state in [Missing, Unknown, TimedOut] {
            assert!(!state.allows_window_stream(true, || panic!("no fallback")));
        }
    }

    #[test]
    fn app_bundle_is_found_only_for_bundled_executables() {
        assert_eq!(
            app_bundle_of(Path::new(
                "/Applications/CuaDriver.app/Contents/MacOS/cua-driver"
            )),
            Some(PathBuf::from("/Applications/CuaDriver.app"))
        );
        assert_eq!(app_bundle_of(Path::new("/usr/local/bin/cua-driver")), None);
        assert_eq!(
            app_bundle_of(Path::new("/tmp/CuaDriver/Contents/MacOS/cua-driver")),
            None
        );
    }

    #[test]
    fn approval_key_matches_the_bundle_url() {
        let bundle = Path::new("/Users/lume/My Apps/CuaDriver.app");
        assert!(key_names_bundle(
            "file:///Users/lume/My%20Apps/CuaDriver.app/",
            bundle
        ));
        assert!(!key_names_bundle(
            "file:///Users/lume/Other/CuaDriver.app/",
            bundle
        ));
        assert!(!key_names_bundle(
            "/Users/lume/My Apps/CuaDriver.app",
            bundle
        ));
    }

    fn write_plist(path: &Path, xml_keys: &[&str]) {
        let entries: String = xml_keys
            .iter()
            .map(|key| {
                format!(
                    "<key>{key}</key><dict><key>kScreenCapturePrivacyHintPolicy</key>\
                     <integer>2592000</integer></dict>"
                )
            })
            .collect();
        std::fs::write(
            path,
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\">\
                 <dict>{entries}</dict></plist>"
            ),
        )
        .unwrap();
    }

    #[test]
    fn consent_state_reads_the_approvals_file() {
        let dir = std::env::temp_dir().join(format!("cua-consent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("ScreenCaptureApprovals.plist");
        let bundle = Path::new("/Applications/CuaDriver.app");
        let id = Some("com.trycua.driver");

        let _ = std::fs::remove_file(&file);
        assert_eq!(
            consent_state(&file, bundle, id, None),
            ConsentState::Missing
        );

        write_plist(&file, &["file:///Applications/Other.app/"]);
        assert_eq!(
            consent_state(&file, bundle, id, None),
            ConsentState::Missing
        );

        write_plist(&file, &["com.trycua.driver"]);
        assert_eq!(
            consent_state(&file, bundle, id, None),
            ConsentState::Recorded
        );
        assert_eq!(
            consent_state(&file, bundle, None, None),
            ConsentState::Missing
        );
        assert_eq!(
            consent_state(&file, bundle, Some("com.trycua.driver.local"), None),
            ConsentState::Missing
        );

        write_plist(
            &file,
            &[
                "file:///Applications/Other.app/",
                "file:///Applications/CuaDriver.app/",
            ],
        );
        assert_eq!(
            consent_state(&file, bundle, id, None),
            ConsentState::Recorded
        );

        std::fs::write(&file, b"not a plist").unwrap();
        assert_eq!(
            consent_state(&file, bundle, id, None),
            ConsentState::Unknown
        );
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(
                consent_state(&file, bundle, id, None),
                ConsentState::AccessDenied
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_blocked_approvals_open_times_out_and_recovers() {
        static READER: SharedCall<PathBuf, FileRead> = SharedCall::new();
        let dir = tempfile::tempdir().expect("tempdir");
        // Opening a FIFO for reading blocks until a writer opens it: the same
        // never-returning `open()` a wedged replayd leaves behind (#7596).
        let fifo = dir.path().join("ScreenCaptureApprovals.plist");
        let c_path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

        let timeout = Duration::from_millis(200);
        let started = Instant::now();
        assert_eq!(read_within(&READER, &fifo, timeout), None);
        assert!(started.elapsed() < Duration::from_secs(5));

        // A second caller waits on the same read, which answers both once the
        // file opens.
        let waiter = {
            let fifo = fifo.clone();
            std::thread::spawn(move || read_within(&READER, &fifo, Duration::from_secs(5)))
        };
        std::thread::sleep(Duration::from_millis(50));
        std::fs::write(&fifo, b"late").expect("unblock the reader");
        assert_eq!(
            waiter.join().unwrap(),
            Some(FileRead::Bytes(b"late".to_vec()))
        );

        let long = Duration::from_secs(5);
        let plain = dir.path().join("plain.plist");
        assert_eq!(read_within(&READER, &plain, long), Some(FileRead::NotFound));
        std::fs::write(&plain, b"ok").unwrap();
        assert_eq!(
            read_within(&READER, &plain, long),
            Some(FileRead::Bytes(b"ok".to_vec()))
        );
    }

    #[test]
    fn account_home_wins_over_a_private_home() {
        assert_eq!(
            resolve_account_home(
                Some("/Users/alice"),
                Some(OsString::from("/tmp/driver-state"))
            ),
            Some(PathBuf::from("/Users/alice"))
        );
    }

    #[test]
    fn home_is_used_only_without_a_usable_account_record() {
        let env_home = || Some(OsString::from("/tmp/driver-state"));
        assert_eq!(
            resolve_account_home(None, env_home()),
            Some(PathBuf::from("/tmp/driver-state"))
        );
        // A record whose home is not an absolute path is not usable.
        assert_eq!(
            resolve_account_home(Some(""), env_home()),
            Some(PathBuf::from("/tmp/driver-state"))
        );
        assert_eq!(
            resolve_account_home(Some("relative/home"), env_home()),
            Some(PathBuf::from("/tmp/driver-state"))
        );
        assert_eq!(resolve_account_home(None, Some(OsString::new())), None);
        assert_eq!(resolve_account_home(None, None), None);
    }

    #[test]
    fn approvals_path_uses_the_current_account_home() {
        let uid = unsafe { libc::geteuid() };
        let account = crate::apps::launch_env::user_account(uid)
            .expect("the test user has an account record");
        assert_eq!(
            approvals_path(),
            Some(Path::new(&account.home).join(APPROVALS_RELATIVE_PATH))
        );
    }

    /// A daemon whose `HOME` is a private state directory still finds the
    /// approval `replayd` wrote under the account home, and does not take a
    /// stray file under the private `HOME` as consent.
    #[test]
    fn daemon_with_private_home_reads_approvals_from_the_account_home() {
        let account_home = tempfile::tempdir().expect("tempdir");
        let private_home = tempfile::tempdir().expect("tempdir");
        let bundle = Path::new("/Applications/CuaDriver.app");
        let id = Some("com.trycua.driver");
        let approvals_in = |home: &Path| {
            let file = home.join(APPROVALS_RELATIVE_PATH);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            file
        };
        let resolved = |account: &Path| {
            resolve_account_home(
                account.to_str(),
                Some(private_home.path().as_os_str().to_owned()),
            )
            .unwrap()
            .join(APPROVALS_RELATIVE_PATH)
        };

        // The approval lives under the account home only.
        write_plist(
            &approvals_in(account_home.path()),
            &["file:///Applications/CuaDriver.app/"],
        );
        let path = resolved(account_home.path());
        assert!(path.starts_with(account_home.path()));
        assert_eq!(
            consent_state(&path, bundle, id, None),
            ConsentState::Recorded
        );
        write_plist(&approvals_in(account_home.path()), &["com.trycua.driver"]);
        assert_eq!(
            consent_state(&path, bundle, id, None),
            ConsentState::Recorded
        );

        // No approval for this app in the account home: still Missing, even
        // though the private HOME holds a file naming the app.
        write_plist(
            &approvals_in(account_home.path()),
            &["file:///Applications/Other.app/"],
        );
        write_plist(
            &approvals_in(private_home.path()),
            &["file:///Applications/CuaDriver.app/", "com.trycua.driver"],
        );
        assert_eq!(
            consent_state(&path, bundle, id, None),
            ConsentState::Missing
        );
        std::fs::remove_file(account_home.path().join(APPROVALS_RELATIVE_PATH)).unwrap();
        assert_eq!(
            consent_state(&path, bundle, id, None),
            ConsentState::Missing
        );
    }

    #[test]
    fn a_verified_grant_counts_as_consent_without_an_approvals_entry() {
        use crate::permissions::answer::TccIdentity;
        let home = tempfile::tempdir().expect("tempdir");
        let file = home.path().join("ScreenCaptureApprovals.plist");
        let bundle = Path::new("/Applications/CuaDriver.app");
        let id = Some("com.trycua.driver");
        let release = "/Applications/CuaDriver.app/Contents/MacOS/cua-driver";
        let daemon = TccIdentity::DriverDaemon("com.trycua.driver");
        let evidence_for = |executable: &str, identity: &TccIdentity| {
            crate::permissions::report::consent_evidence_store_for_identity(
                executable,
                home.path(),
                identity,
                true,
            )
        };
        let evidence = evidence_for(release, &daemon).expect("release evidence store");

        assert_eq!(
            consent_state(&file, bundle, id, Some(&evidence)),
            ConsentState::Missing
        );
        write_plist(&file, &["file:///Applications/Other.app/"]);
        assert_eq!(
            consent_state(&file, bundle, id, Some(&evidence)),
            ConsentState::Missing
        );

        // A grant on macOS 14, or by a process answering to another app,
        // never raised this bundle's alert.
        evidence
            .record_now(false)
            .expect("record grant verification");
        assert_eq!(
            consent_state(&file, bundle, id, Some(&evidence)),
            ConsentState::Missing
        );

        evidence
            .record_now(true)
            .expect("record grant verification");
        assert_eq!(
            consent_state(&file, bundle, id, Some(&evidence)),
            ConsentState::Recorded
        );
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            consent_state(&file, bundle, id, Some(&evidence)),
            ConsentState::Recorded
        );

        let local = evidence_for(
            "/Applications/CuaDriverLocal.app/Contents/MacOS/cua-driver-local",
            &daemon,
        )
        .expect("local evidence store");
        assert_eq!(
            consent_state(&file, bundle, id, Some(&local)),
            ConsentState::Missing
        );

        // Embedded in a host, or launched by a caller, the alert names that
        // app, so the driver's own grant does not count.
        let host = TccIdentity::Host {
            bundle_id: String::new(),
            embedded: true,
        };
        for identity in [host, TccIdentity::ResponsibleApp(42), TccIdentity::Unknown] {
            assert_eq!(
                consent_state(&file, bundle, id, evidence_for(release, &identity).as_ref()),
                ConsentState::Missing
            );
        }
        // A daemon macOS does not hold responsible for itself raises the
        // alert for whichever app it answers to.
        let reparented = crate::permissions::report::consent_evidence_store_for_identity(
            release,
            home.path(),
            &daemon,
            false,
        );
        assert_eq!(
            consent_state(&file, bundle, id, reparented.as_ref()),
            ConsentState::Missing
        );
    }
}
