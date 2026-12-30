// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Built-in [`crate::ImportProvider`] implementations, one per app of the
//! shared layout table ([`cua_teleport_bundle::layout`]).

pub mod chrome;
pub mod claude_code;
pub mod electron;
pub mod firefox;
pub mod steam;
pub mod whatsapp;

use std::path::Path;

use cua_teleport_bundle::bundle::VerifiedEntry;

use crate::host::HostEffects;
#[cfg(unix)]
use crate::host::{EffectKind, HostCommand};
use crate::ledger::ImportRecord;
use crate::Result;

/// One process `ps` listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Process<'a> {
    pid: u32,
    uid: u32,
    /// The executable: its whole path on macOS, its name on Linux.
    pub executable: &'a str,
}

/// Parses one line of `ps -o pid=,uid=,stat=,comm=`; `None` for a zombie, which
/// has already exited.
#[cfg(any(unix, test))]
fn parse_process(line: &str) -> Option<Process<'_>> {
    fn field(text: &str) -> Option<(&str, &str)> {
        text.trim_start().split_once(char::is_whitespace)
    }
    let (pid, rest) = field(line)?;
    let (uid, rest) = field(rest)?;
    let (state, executable) = field(rest)?;
    if state.starts_with('Z') {
        return None;
    }
    Some(Process {
        pid: pid.parse().ok()?,
        // Printed as a signed number by some.
        uid: uid.parse::<i64>().ok()? as u32,
        executable: executable.trim(),
    })
}

/// Whether `executable`, as macOS `ps` names it, is a program inside the
/// bundle `<app>.app`.
pub(crate) fn in_macos_bundle(executable: &str, app: &str) -> bool {
    executable.contains(&format!("/{app}.app/Contents/MacOS/"))
}

/// The users whose processes may be stopped for an import into `dest_home`:
/// spacesd's own, and the one the home belongs to.
#[cfg(unix)]
fn profile_owners(dest_home: &Path) -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let mut owners = vec![unsafe { libc::geteuid() }];
    owners.extend(std::fs::metadata(dest_home).map(|home| home.uid()));
    owners
}

/// Stop a running instance of the app so an import is not racing it and the
/// following launch really starts it fresh. Best-effort: if nothing is running
/// this is a no-op. Bounded: at most ~10 s of polling.
///
/// A process is only ever signalled by its PID, taken from a listing made just
/// before, and only when `is_app` recognizes its executable and it belongs to
/// a user of this profile. A command line is never looked at: it can mention
/// any app, as an editor, a shell or an agent working on one does.
#[cfg(unix)]
pub(crate) fn terminate_running(
    host: &dyn HostEffects,
    dest_home: &Path,
    is_app: &dyn Fn(&Process<'_>) -> bool,
) {
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
    let owners = profile_owners(dest_home);
    let running = || -> Vec<String> {
        let listing = host.run(
            &HostCommand::new(EffectKind::ProcessLookup, "ps")
                .args(["-A", "-ww", "-o", "pid=,uid=,stat=,comm="])
                .timeout(TIMEOUT),
        );
        let Ok(listing) = listing else {
            return Vec::new();
        };
        String::from_utf8_lossy(&listing.stdout)
            .lines()
            .filter_map(parse_process)
            .filter(|p| p.pid > 1 && p.pid != std::process::id() && owners.contains(&p.uid))
            .filter(|p| is_app(p))
            .map(|p| p.pid.to_string())
            .collect()
    };
    let kill = |signal: &str, pids: Vec<String>| {
        let _ = host.run(
            &HostCommand::new(EffectKind::ProcessTerminate, "kill")
                .arg(signal)
                .args(pids)
                .timeout(TIMEOUT),
        );
    };

    let found = running();
    if found.is_empty() {
        return;
    }
    // Ask politely, then WAIT for the process to actually be gone: an Electron
    // app shutting down gracefully writes its profile out as the last thing it
    // does, so an import that starts too early is overwritten by that flush.
    kill("-TERM", found);
    let mut left = Vec::new();
    for _ in 0..40 {
        std::thread::sleep(std::time::Duration::from_millis(250));
        left = running();
        if left.is_empty() {
            return;
        }
    }
    // Refused to go quietly — take it down hard and let the filesystem settle.
    kill("-KILL", left);
    std::thread::sleep(std::time::Duration::from_millis(500));
}

/// Nothing to list processes with here.
#[cfg(not(unix))]
pub(crate) fn terminate_running(
    _host: &dyn HostEffects,
    _dest_home: &Path,
    _is_app: &dyn Fn(&Process<'_>) -> bool,
) {
}

/// Most tabs one import reopens.
const MAX_TABS: usize = 500;
/// Most bytes of URLs one launch carries: below what any platform but Windows
/// allows a command line to be.
const MAX_TAB_BYTES: usize = 128 * 1024;
/// What a reopened tab may show. `javascript:` and `data:` are not here: a
/// page can have put them in a tab, and from a command line they would run.
const TAB_SCHEMES: &[&str] = &[
    "http",
    "https",
    "file",
    "about",
    "chrome",
    "edge",
    "chrome-extension",
    "moz-extension",
    "view-source",
];

fn is_tab_url(url: &str) -> bool {
    let scheme = url.split_once(':').map(|(scheme, _)| scheme);
    scheme.is_some_and(|s| {
        TAB_SCHEMES
            .iter()
            .any(|known| known.eq_ignore_ascii_case(s))
    }) && !url.contains(char::is_control)
}

/// The tabs a bundle's tab list reopens. They become arguments of the browser,
/// which takes one that is not a URL as an option (`--gpu-launcher=...` runs a
/// program), so only URLs are kept. What is left out is reported in `record`.
pub(crate) fn tab_urls(tabs_json: &[u8], record: &mut ImportRecord) -> Vec<String> {
    let listed: Vec<String> = serde_json::from_slice(tabs_json).unwrap_or_default();
    let count = listed.len();
    let mut kept = Vec::new();
    let mut bytes = 0;
    for url in listed.into_iter().filter(|url| is_tab_url(url)) {
        bytes += url.len();
        if kept.len() == MAX_TABS || bytes > MAX_TAB_BYTES {
            break;
        }
        kept.push(url);
    }
    if kept.len() < count {
        record.notices.push(format!(
            "{} of {count} open tabs were not reopened: not a web address, or too many.",
            count - kept.len()
        ));
    }
    kept
}

/// Write one verified bundle entry to `dest` (see
/// [`ImportRecord::write_file`]). Everything in a bundle is somebody's
/// signed-in session, so it is only ever for its owner, whatever permissions
/// the entry names; of those just the owner's execute bit is kept.
pub(crate) fn write_entry(
    dest: &Path,
    entry: &VerifiedEntry,
    record: &mut ImportRecord,
) -> Result<()> {
    let mode = 0o600 | (entry.mode & 0o100);
    Ok(record.write_file(dest, mode, &entry.bytes)?)
}

/// Reports the `count` bundle entries an importer left out because the app's
/// layout has no landing place for them ([`cua_teleport_bundle::layout`]).
pub(crate) fn note_left_out(count: usize, record: &mut ImportRecord) {
    if count > 0 {
        record.notices.push(format!(
            "{count} files were left out: they are not part of this app's session."
        ));
    }
}

/// Test fixtures: bundles written with the shared [`BundleWriter`], exactly
/// as the sender lays them out, so importer tests never need the sender.
///
/// [`BundleWriter`]: cua_teleport_bundle::bundle::BundleWriter
#[cfg(test)]
pub(crate) mod fixtures {
    use cua_teleport_bundle::bundle::BundleWriter;
    use cua_teleport_bundle::TransferScope;

    /// A host on which `executables` run, as this user and with PIDs from
    /// 4001 on, until they are told to stop.
    #[cfg(unix)]
    pub fn host_running(executables: &[&str]) -> std::sync::Arc<crate::host::FakeHost> {
        use crate::host::{EffectKind, FakeHost, HostOutput};
        use std::sync::atomic::{AtomicBool, Ordering};
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        let listing: Vec<String> = (4001..)
            .zip(executables)
            .map(|(pid, executable)| format!("{pid} {me} S {executable}"))
            .collect();
        let listing = listing.join("\n");
        let stopped = AtomicBool::new(false);
        std::sync::Arc::new(FakeHost::new().with_responder(move |command| {
            Ok(match command.kind {
                EffectKind::ProcessLookup if !stopped.load(Ordering::SeqCst) => {
                    HostOutput::ok(listing.clone())
                }
                EffectKind::ProcessTerminate => {
                    stopped.store(true, Ordering::SeqCst);
                    HostOutput::ok("")
                }
                _ => HostOutput::ok(""),
            })
        }))
    }

    /// The arguments of every `kill` that `host` was asked for.
    #[cfg(unix)]
    pub fn kills(host: &crate::host::FakeHost) -> Vec<Vec<String>> {
        host.calls_of(crate::host::EffectKind::ProcessTerminate)
            .into_iter()
            .map(|command| command.args)
            .collect()
    }

    /// A bundle for `provider_id` holding `entries` (`rel_path`, mode, bytes).
    pub fn bundle(provider_id: &str, entries: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let mut writer = BundleWriter::new(
            Vec::new(),
            provider_id,
            provider_id,
            TransferScope::FullProfile,
        );
        for (rel, mode, bytes) in entries {
            writer.add_bytes(*rel, *mode, bytes).unwrap();
        }
        writer.finish().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn processes_are_read_by_pid_owner_and_executable() {
        let app = "/Applications/My App.app/Contents/MacOS/My App";
        let line = format!("  412   501 Ss   {app}");
        let expected = Process {
            pid: 412,
            uid: 501,
            executable: app,
        };
        assert_eq!(parse_process(&line), Some(expected));
        assert_eq!(parse_process("7 -2 S x").unwrap().uid, u32::MAX - 1);
        for gone in ["9 501 Z+ slack", "", "501", "x 501 S slack"] {
            assert_eq!(parse_process(gone), None, "{gone:?}");
        }
    }

    #[test]
    fn only_urls_become_tabs_and_only_so_many() {
        let mut record = ImportRecord::default();
        let json = br#"["https://a.example/", "--gpu-launcher=/bin/sh", "-P", "/etc/passwd",
            "javascript:alert(1)", "HTTP://b.example", "about:blank", "https://x/\u0000", ""]"#;
        assert_eq!(
            tab_urls(json, &mut record),
            ["https://a.example/", "HTTP://b.example", "about:blank"]
        );
        let notice = &record.notices[0];
        assert!(notice.starts_with("6 of 9 "), "{notice}");

        let many = serde_json::to_vec(&vec!["https://a.example/"; MAX_TABS + 1]).unwrap();
        assert_eq!(tab_urls(&many, &mut record).len(), MAX_TABS);
        let long = format!("https://a.example/{}", "x".repeat(MAX_TAB_BYTES / 2));
        let long = serde_json::to_vec(&vec![long; 3]).unwrap();
        assert_eq!(tab_urls(&long, &mut record).len(), 1);
        let mut none = ImportRecord::default();
        assert!(tab_urls(b"[]", &mut none).is_empty() && none.notices.is_empty());
    }
}
