// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The environment handed to apps that `launch_app` starts.
//!
//! When `NSWorkspaceOpenConfiguration.environment` is left unset,
//! LaunchServices starts the app with the launching process's own
//! environment. For an interactive `cua-driver` that is harmless, but a
//! driver that runs as a daemon, or with a private `HOME` for its own state,
//! hands that `HOME` and its short service `PATH` to every app it launches.
//! Apps then look for the user's data in the driver's directory: Safari
//! opens, but its WebKit helper processes cannot reach the user's real home
//! and the page never loads.
//!
//! So every launch carries an explicit environment built the way a Finder
//! launch gets one: identity and home from the user's account record, the
//! standard system `PATH`, and the per-user temporary directory. A few
//! locale variables are kept from the driver. Variables the caller passes
//! to `launch_app` are applied last and always win.
//!
//! Setting `NSWorkspaceOpenConfiguration.environment` is not enough on its
//! own: LaunchServices merges it over the environment of the process that
//! makes the call and cannot remove a variable. The call is therefore made
//! by `launch_helper`, a child started with this environment and nothing
//! else, so the app's environment is exactly this one. Other children that
//! can start apps (`osascript`, `open`) get the same treatment through
//! [`isolate_command`].

use std::collections::HashMap;
use std::ffi::CStr;

/// The `PATH` launchd gives GUI apps started from Finder or the Dock.
pub(crate) const STANDARD_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Locale variables copied from the driver's own environment when set.
/// They carry no secrets or paths, and an app expects the same language
/// and time zone as the session that launched it.
const INHERITED_LOCALE_VARS: &[&str] = &["LANG", "LC_ALL", "LC_CTYPE", "TZ"];

/// Upper bound for the `getpwuid_r` buffer. Real account records are a few
/// hundred bytes; this only stops an endless `ERANGE` loop.
const MAX_PASSWD_BUFFER: usize = 1 << 20;

/// Upper bound for the `confstr` buffer. A temp directory path is well
/// under `PATH_MAX`; this rejects a nonsensical size report.
const MAX_CONFSTR_BUFFER: usize = 1 << 16;

/// How many times `getpwuid_r` is retried when a signal interrupts it.
const MAX_EINTR_RETRIES: u32 = 8;

/// The fields of a passwd record the launch environment needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UserAccount {
    pub name: String,
    pub home: String,
    pub shell: String,
}

/// Build the environment for an app launched by the driver.
///
/// * `account`: the user's account record, or `None` when the lookup
///   failed. Without it the identity variables are left out rather than
///   guessed.
/// * `temp_dir`: the user's private temporary directory, if known.
/// * `inherited`: reads a variable from the driver's own environment. Only
///   the locale variables are read through it.
/// * `overrides`: variables the caller asked for explicitly. They replace
///   any default with the same name.
///
/// Entries that cannot be represented in a process environment (an empty
/// name, a name containing `=`, or a NUL byte anywhere) are dropped before
/// they are inserted, so an invalid override never removes a default.
pub(crate) fn launch_environment(
    account: Option<&UserAccount>,
    temp_dir: Option<&str>,
    inherited: impl Fn(&str) -> Option<String>,
    overrides: &HashMap<String, String>,
) -> HashMap<String, String> {
    let mut env = HashMap::new();

    if let Some(account) = account {
        insert_valid(&mut env, "HOME", &account.home);
        insert_valid(&mut env, "USER", &account.name);
        insert_valid(&mut env, "LOGNAME", &account.name);
        if !account.shell.is_empty() {
            insert_valid(&mut env, "SHELL", &account.shell);
        }
    }
    insert_valid(&mut env, "PATH", STANDARD_PATH);
    if let Some(temp_dir) = temp_dir.filter(|dir| !dir.is_empty()) {
        insert_valid(&mut env, "TMPDIR", temp_dir);
    }
    for name in INHERITED_LOCALE_VARS {
        if let Some(value) = inherited(name).filter(|value| !value.is_empty()) {
            insert_valid(&mut env, name, &value);
        }
    }

    for (name, value) in overrides {
        insert_valid(&mut env, name, value);
    }
    env
}

/// Insert `name=value` only if a process environment can hold it. An
/// invalid entry is logged and skipped, leaving any earlier value in place.
fn insert_valid(env: &mut HashMap<String, String>, name: &str, value: &str) {
    if is_valid_name(name) && !value.contains('\0') {
        env.insert(name.to_owned(), value.to_owned());
    } else {
        tracing::warn!(target: "platform_macos::apps::launch_env",
            name = %name.escape_debug(),
            "skipping a launch environment variable that a process environment cannot hold");
    }
}

/// The launch environment for the current user.
pub(crate) fn current_user_launch_environment(
    overrides: &HashMap<String, String>,
) -> HashMap<String, String> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    let account = user_account(uid);
    if account.is_none() {
        tracing::warn!(target: "platform_macos::apps::launch_env",
            uid, "no usable account record; launching without HOME/USER/LOGNAME/SHELL defaults");
    }
    let temp_dir = user_temp_dir();
    launch_environment(
        account.as_ref(),
        temp_dir.as_deref(),
        |name| std::env::var(name).ok(),
        overrides,
    )
}

/// Give `command` the launch environment instead of the driver's own.
///
/// For a child of the driver that can start an app through LaunchServices
/// (`osascript` telling an app that is not running, `open`): LaunchServices
/// hands such an app the child's environment, so the child must not carry
/// the driver's settings, tokens or API keys.
pub(crate) fn isolate_command(command: &mut std::process::Command) -> &mut std::process::Command {
    command
        .env_clear()
        .envs(current_user_launch_environment(&HashMap::new()))
}

/// [`isolate_command`] for a tokio command.
pub(crate) fn isolate_async_command(
    command: &mut tokio::process::Command,
) -> &mut tokio::process::Command {
    command
        .env_clear()
        .envs(current_user_launch_environment(&HashMap::new()))
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('=') && !name.contains('\0')
}

/// Look up `uid` in the account database with the reentrant
/// `getpwuid_r`, growing the buffer on `ERANGE`.
///
/// Returns `None` when there is no record, the lookup fails, the home
/// directory is not an absolute path, or the name or home is not UTF-8.
pub(crate) fn user_account(uid: libc::uid_t) -> Option<UserAccount> {
    // SAFETY: sysconf has no preconditions.
    let hint = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
    let len = usize::try_from(hint)
        .ok()
        .filter(|&n| n > 0)
        .unwrap_or(1024);
    user_account_with_buffer(uid, len)
}

/// [`user_account`] starting from a buffer of `initial_len` bytes, so tests
/// can exercise the `ERANGE` growth path with a buffer that is too small.
fn user_account_with_buffer(uid: libc::uid_t, initial_len: usize) -> Option<UserAccount> {
    let mut len = initial_len.clamp(1, MAX_PASSWD_BUFFER);

    let mut interrupted = 0;
    loop {
        let mut buf = vec![0 as libc::c_char; len];
        // SAFETY: passwd is plain old data; getpwuid_r fills it in.
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: every pointer is valid for the call, and `buf` is `len`
        // bytes long.
        let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), len, &mut result) };
        if rc == libc::ERANGE && len < MAX_PASSWD_BUFFER {
            len = len.saturating_mul(2).min(MAX_PASSWD_BUFFER);
            continue;
        }
        if rc == libc::EINTR && interrupted < MAX_EINTR_RETRIES {
            interrupted += 1;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        // SAFETY: on success the record's strings point into `buf`, which
        // is alive until the end of this iteration.
        let name = unsafe { c_field(pwd.pw_name) }?;
        let home = unsafe { c_field(pwd.pw_dir) }?;
        let shell = unsafe { c_field(pwd.pw_shell) }.unwrap_or_default();
        if name.is_empty() || !home.starts_with('/') {
            return None;
        }
        return Some(UserAccount { name, home, shell });
    }
}

/// Copy a C string field of a passwd record. `None` for a null pointer or
/// text that is not UTF-8.
///
/// # Safety
/// `ptr` must be null or point to a NUL-terminated string.
unsafe fn c_field(ptr: *const libc::c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

/// The per-user temporary directory macOS assigns to this user, the value
/// launchd puts in `TMPDIR` for a Finder launch.
pub(crate) fn user_temp_dir() -> Option<String> {
    // SAFETY: with a null buffer and zero length confstr only reports the
    // size it needs, including the terminating NUL.
    let needed = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, std::ptr::null_mut(), 0) };
    if needed == 0 || needed > MAX_CONFSTR_BUFFER {
        return None;
    }
    let mut buf = vec![0 as libc::c_char; needed];
    // SAFETY: `buf` is `needed` bytes long.
    let written =
        unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, buf.as_mut_ptr(), needed) };
    if written == 0 || written > needed {
        return None;
    }
    // SAFETY: confstr NUL-terminates within `needed` bytes.
    let dir = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_str().ok()?;
    dir.starts_with('/').then(|| dir.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> UserAccount {
        UserAccount {
            name: "alice".to_owned(),
            home: "/Users/alice".to_owned(),
            shell: "/bin/zsh".to_owned(),
        }
    }

    /// The driver's own environment when it runs as a service with a
    /// private home and a short service PATH.
    fn isolated_driver_env(name: &str) -> Option<String> {
        match name {
            "HOME" => Some("/var/run/driver-state/home".to_owned()),
            "PATH" => Some("/opt/driver/bin".to_owned()),
            "USER" => Some("_driver".to_owned()),
            "API_TOKEN" => Some("secret".to_owned()),
            "LANG" => Some("de_DE.UTF-8".to_owned()),
            _ => None,
        }
    }

    #[test]
    fn isolated_driver_home_is_replaced_by_account_home() {
        let env = launch_environment(
            Some(&account()),
            Some("/var/folders/xy/T/"),
            isolated_driver_env,
            &HashMap::new(),
        );
        assert_eq!(env["HOME"], "/Users/alice");
        assert_eq!(env["PATH"], STANDARD_PATH);
        assert_eq!(env["USER"], "alice");
        assert_eq!(env["LOGNAME"], "alice");
        assert_eq!(env["SHELL"], "/bin/zsh");
        assert_eq!(env["TMPDIR"], "/var/folders/xy/T/");
        assert_eq!(env["LANG"], "de_DE.UTF-8");
        assert!(!env.contains_key("API_TOKEN"));
        assert!(env.values().all(|v| !v.contains("driver")));
    }

    #[test]
    fn caller_overrides_win_over_defaults() {
        let overrides = HashMap::from([
            ("HOME".to_owned(), "/tmp/custom-home".to_owned()),
            ("PATH".to_owned(), "/custom/bin:/usr/bin".to_owned()),
            ("LANG".to_owned(), "fr_FR.UTF-8".to_owned()),
            ("MY_FLAG".to_owned(), "1".to_owned()),
        ]);
        let env = launch_environment(Some(&account()), None, isolated_driver_env, &overrides);
        assert_eq!(env["HOME"], "/tmp/custom-home");
        assert_eq!(env["PATH"], "/custom/bin:/usr/bin");
        assert_eq!(env["LANG"], "fr_FR.UTF-8");
        assert_eq!(env["MY_FLAG"], "1");
        assert_eq!(env["USER"], "alice");
    }

    #[test]
    fn failed_account_lookup_omits_identity_but_keeps_clean_path() {
        let env = launch_environment(None, None, isolated_driver_env, &HashMap::new());
        for name in ["HOME", "USER", "LOGNAME", "SHELL", "TMPDIR"] {
            assert!(!env.contains_key(name), "{name} should be absent");
        }
        assert_eq!(env["PATH"], STANDARD_PATH);
    }

    #[test]
    fn empty_shell_and_empty_locale_are_not_set() {
        let mut account = account();
        account.shell.clear();
        let env = launch_environment(
            Some(&account),
            Some(""),
            |name| (name == "TZ").then(String::new),
            &HashMap::new(),
        );
        assert!(!env.contains_key("SHELL"));
        assert!(!env.contains_key("TZ"));
        assert!(!env.contains_key("TMPDIR"));
    }

    #[test]
    fn entries_a_process_environment_cannot_hold_are_dropped() {
        let overrides = HashMap::from([
            (String::new(), "x".to_owned()),
            ("A=B".to_owned(), "x".to_owned()),
            ("NUL\0NAME".to_owned(), "x".to_owned()),
            ("NUL_VALUE".to_owned(), "a\0b".to_owned()),
            ("OK".to_owned(), "fine".to_owned()),
        ]);
        let env = launch_environment(Some(&account()), None, |_| None, &overrides);
        assert_eq!(env["OK"], "fine");
        assert!(!env.contains_key(""));
        assert!(!env.contains_key("A=B"));
        assert!(!env.contains_key("NUL\0NAME"));
        assert!(!env.contains_key("NUL_VALUE"));
    }

    #[test]
    fn invalid_overrides_do_not_remove_safe_defaults() {
        let overrides = HashMap::from([
            ("HOME".to_owned(), "a\0b".to_owned()),
            ("PATH".to_owned(), "c\0d".to_owned()),
        ]);
        let env = launch_environment(Some(&account()), None, |_| None, &overrides);
        assert_eq!(env["HOME"], "/Users/alice");
        assert_eq!(env["PATH"], STANDARD_PATH);
    }

    #[test]
    fn invalid_inherited_locale_is_skipped() {
        let env = launch_environment(
            Some(&account()),
            None,
            |name| (name == "LANG").then(|| "en\0US".to_owned()),
            &HashMap::new(),
        );
        assert!(!env.contains_key("LANG"));
        assert_eq!(env["HOME"], "/Users/alice");
    }

    #[test]
    fn current_user_record_resolves_to_an_absolute_home() {
        let uid = unsafe { libc::geteuid() };
        let account = user_account(uid).expect("the test user has an account record");
        assert!(account.home.starts_with('/'));
        assert!(!account.name.is_empty());
    }

    #[test]
    fn current_user_environment_uses_the_account_record() {
        let uid = unsafe { libc::geteuid() };
        let account = user_account(uid).expect("the test user has an account record");
        let env = current_user_launch_environment(&HashMap::new());
        assert_eq!(env["HOME"], account.home);
        assert_eq!(env["USER"], account.name);
        assert_eq!(env["PATH"], STANDARD_PATH);
    }

    #[test]
    fn a_too_small_buffer_grows_on_erange() {
        let uid = unsafe { libc::geteuid() };
        let expected = user_account(uid).expect("the test user has an account record");
        assert_eq!(user_account_with_buffer(uid, 1), Some(expected.clone()));
        assert_eq!(user_account_with_buffer(uid, 0), Some(expected));
    }

    #[test]
    fn unknown_uid_has_no_account() {
        assert_eq!(user_account(3_999_999_999), None);
    }

    #[test]
    fn isolated_command_runs_with_only_the_launch_environment() {
        let mut command = std::process::Command::new("/usr/bin/env");
        // Stand-ins for driver secrets in the environment the command would
        // otherwise inherit.
        command
            .env("CUA_API_KEY", "sk-cua-test")
            .env("SECRET_TOKEN_TEST", "do-not-leak");
        isolate_command(&mut command);
        let output = command.output().unwrap();
        let env: HashMap<String, String> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        assert!(!env.contains_key("CUA_API_KEY"));
        assert!(!env.contains_key("SECRET_TOKEN_TEST"));
        assert!(!env.keys().any(|k| k.starts_with("CARGO_")));
        let mut expected = current_user_launch_environment(&HashMap::new());
        expected.extend(
            env.get("__CF_USER_TEXT_ENCODING")
                .map(|v| ("__CF_USER_TEXT_ENCODING".to_owned(), v.clone())),
        );
        assert_eq!(env, expected);
    }

    #[test]
    fn user_temp_dir_is_absolute_when_available() {
        if let Some(dir) = user_temp_dir() {
            assert!(dir.starts_with('/'));
        }
    }
}
