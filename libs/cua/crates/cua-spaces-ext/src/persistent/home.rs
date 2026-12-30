// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Moving an agent home between the Cua Volume and a Space.
//!
//! Restore (before a run starts) pulls `agents/<name>/` from the drive and
//! unpacks what differs into `~/cua-volume/agents/<name>` in the guest.
//! Save (after each turn, and on stop and pause) hashes the guest copy,
//! packs only the files whose SHA-256 differs from the drive's manifest,
//! and pushes them. Both move one tar archive over the Space's spacesd
//! channel, so a home of many small files costs one round trip, not one per
//! file. Both run as the agent (`agent:<name>` in its Space), so the drive's
//! access rules and secret scanner apply to what the agent wrote.
//!
//! A save deletes a stored file only when the run being saved is known to
//! have held it ([`Restored`]), so a folder that was never filled, or is not
//! there, can never empty the home.

use crate::DriveResult as _;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cua_spacesd_client::{Command, DownloadOptions, SpacesdClient, UploadOptions, pb};
use cua_volume::sync::{self, FileState};
use serde::{Deserialize, Serialize};

use cua_spaces::agents::quote;
use cua_spaces::{Error, Result};

/// Directories the guest never hashes (the drive ignores them anyway).
const PRUNE: &[&str] = &[
    "node_modules",
    ".git",
    "sessions",
    "log",
    "logs",
    "cache",
    ".cache",
    "credentials",
    "vault",
];

/// Separates the two listings in the guest manifest output.
const RS: &str = "--cua-manifest-hashes--";

/// The last line of the guest manifest output: without it, the listing was
/// cut short and says nothing about the files it lacks.
const END: &str = "--cua-manifest-end--";

/// Largest home moved in one transfer.
pub const MAX_HOME_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Where a run of session 1 keeps the home, decided when it starts. Its
/// saves go the same way, whatever the volume's state is by then.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HomeRoute {
    /// The agent's folder on the Space's mounted Cua Volume.
    Volume,
    /// A folder in the Space, copied in and out. `restored` is the id of the
    /// [`Restored`] list of the files this run holds.
    Copy { restored: String },
}

/// The files a copied home is known to have held: what its restore put
/// there, then what each save found. The only ones a save may delete from
/// the drive. Kept on this computer, one list per agent.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Restored {
    id: String,
    files: BTreeSet<String>,
}

impl Restored {
    pub(super) fn path(dir: &Path, name: &str) -> PathBuf {
        dir.join("homes").join(format!("{name}.json"))
    }

    /// The files list `id` holds. Empty (a save then deletes nothing) when
    /// the agent's list is another run's, or cannot be read.
    pub(crate) fn files(dir: &Path, name: &str, id: &str) -> BTreeSet<String> {
        std::fs::read(Self::path(dir, name))
            .ok()
            .and_then(|b| serde_json::from_slice::<Restored>(&b).ok())
            .filter(|r| r.id == id)
            .map(|r| r.files)
            .unwrap_or_default()
    }

    pub(crate) fn write(dir: &Path, name: &str, id: &str, files: BTreeSet<String>) -> Result<()> {
        let path = Self::path(dir, name);
        cua_home::guard_write(&path)?;
        if let Some(parent) = path.parent() {
            cua_home::create_private_dir(parent)?;
        }
        let list = Restored {
            id: id.to_string(),
            files,
        };
        cua_home::write_private(&path, &serde_json::to_vec(&list)?)?;
        Ok(())
    }

    pub(crate) fn forget(dir: &Path, name: &str) -> Result<()> {
        let path = Self::path(dir, name);
        cua_home::guard_write(&path)?;
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
}

/// What one restore or save moved.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Transfer {
    pub files: usize,
    pub bytes: u64,
    /// Files present and unchanged.
    pub unchanged: usize,
    /// Files removed on the destination.
    pub removed: usize,
    /// Files the secret scanner kept out of the drive: `(path, kind)`.
    pub blocked: Vec<(String, String)>,
    pub millis: u64,
    /// The home is the agent's folder on the Space's mounted Cua Volume:
    /// nothing was copied, and writes land as the agent makes them.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub mounted: bool,
    /// Cua Volume was not ready (sync stalled, the mount not answering):
    /// the run works in a folder of its own on this computer, starts
    /// without the home's files, and is never saved over the home.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub offline: bool,
}

impl Transfer {
    /// A run that started without Cua Volume.
    pub fn offline(millis: u64) -> Transfer {
        Transfer {
            offline: true,
            millis,
            ..Default::default()
        }
    }

    /// A home that lives on the mounted volume.
    pub fn mounted(millis: u64) -> Transfer {
        Transfer {
            mounted: true,
            millis,
            ..Default::default()
        }
    }
}

async fn sh(guest: &SpacesdClient, script: &str, timeout: Duration) -> Result<Vec<u8>> {
    let out = guest
        .run(Command::shell(script).timeout(timeout))
        .await
        .map_err(Error::Env)?;
    if !out.status.success() {
        return Err(Error::Agent(
            cua_spaces::agents::runs::guest_command_failed(
                &out.status,
                &String::from_utf8_lossy(&out.stderr),
                timeout,
            ),
        ));
    }
    whole_output(out)
}

/// The command's stdout, unless some of its output never arrived.
fn whole_output(out: cua_spacesd_client::Output) -> Result<Vec<u8>> {
    if out.dropped_bytes > 0 {
        return Err(Error::Transfer(format!(
            "{} bytes of the Space's answer were lost on the way",
            out.dropped_bytes
        )));
    }
    Ok(out.stdout)
}

/// Checks that the agent's folder `dir` on the guest's mounted Cua Volume
/// answers: creates it and its `work` folder within `timeout`. A volume
/// whose sync has stalled fails here in seconds, before the start waits on
/// it.
pub async fn probe_mounted(guest: &SpacesdClient, dir: &str, timeout: Duration) -> Result<()> {
    let script = format!(
        "umask 077; mkdir -p {d}/work && test -w {d}",
        d = quote(dir)
    );
    let probe = sh(guest, &script, timeout);
    match tokio::time::timeout(timeout + Duration::from_secs(2), probe).await {
        Ok(r) => r.map(|_| ()),
        Err(_) => Err(Error::Agent(format!(
            "the folder did not answer within {} s",
            timeout.as_secs()
        ))),
    }
}

/// What the files of `m` add up to. The sizes are the Space's word: a sum past
/// the end of a `u64` stays there instead of wrapping to a small one.
fn total_size(m: &BTreeMap<String, FileState>) -> u64 {
    m.values().fold(0, |n, s| n.saturating_add(s.size))
}

/// Every file under `dir` in the guest with its SHA-256 and size (relative
/// `/` paths; ignored files left out). A `dir` that is not there is an
/// error, never an empty home.
pub async fn guest_manifest(
    guest: &SpacesdClient,
    dir: &str,
) -> Result<BTreeMap<String, FileState>> {
    let out = sh(guest, &manifest_script(dir), Duration::from_secs(300)).await?;
    parse_manifest(&out)
}

fn manifest_script(dir: &str) -> String {
    let prune = PRUNE
        .iter()
        .map(|p| format!("-name {}", quote(p)))
        .collect::<Vec<_>>()
        .join(" -o ");
    // Both listings batch their arguments; BSD find/stat and shasum are
    // available on macOS, GNU stat and sha256sum on Linux. find -exec ... +
    // also avoids invoking a hash tool on stdin for an empty home.
    let find = format!("find . \\( {prune} \\) -prune -o -type f");
    format!(
        r#"[ -d {d} ] || {{ echo "the home folder is missing: "{d} >&2; exit 66; }}
cd -- {d} || exit
if stat -c '%s' . >/dev/null 2>&1; then
    {find} -exec stat -c "$(printf '%s\t%s' '%s' '%n')" {{}} +
else
    {find} -exec stat -f '%z%t%N' {{}} +
fi || exit
echo {RS}
if command -v sha256sum >/dev/null 2>&1; then
    {find} -exec sha256sum {{}} +
else
    {find} -exec shasum -a 256 {{}} +
fi || exit
echo {END}"#,
        d = quote(dir),
    )
}

fn parse_manifest(out: &[u8]) -> Result<BTreeMap<String, FileState>> {
    let text = String::from_utf8_lossy(out);
    // The end counts only as the last line, never inside a file's name.
    let (sizes, hashes) = text
        .strip_suffix(&format!("\n{END}\n"))
        .and_then(|t| t.split_once(RS))
        .ok_or_else(|| Error::Transfer("the list of the home's files is incomplete".into()))?;
    let mut size_of = std::collections::HashMap::new();
    for line in sizes.lines() {
        if let Some((s, p)) = line.split_once('\t') {
            size_of.insert(
                p.trim_start_matches("./").to_string(),
                s.trim().parse::<u64>().unwrap_or(0),
            );
        }
    }
    let mut m = BTreeMap::new();
    for line in hashes.lines() {
        if line.starts_with('\\') || line.len() < 67 {
            continue;
        }
        // The Space wrote this: byte 64 may be inside a character.
        let Some((h, p)) = line.split_at_checked(64) else {
            continue;
        };
        let rel = p
            .trim_start_matches(' ')
            .trim_start_matches('*')
            .trim_start_matches("./")
            .to_string();
        if rel.is_empty() || sync::ignored(&rel) || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let size = size_of.get(&rel).copied().unwrap_or(0);
        m.insert(
            rel,
            FileState {
                sha256: h.to_string(),
                size,
            },
        );
    }
    Ok(m)
}

/// Pulls the drive's copy of `name`'s home into `dir` in the guest. Also
/// returns every file `dir` then holds: the first [`save`]'s `restored`.
pub async fn restore(
    guest: &SpacesdClient,
    session: &cua_volume::Session,
    name: &str,
    dir: &str,
) -> Result<(Transfer, BTreeSet<String>)> {
    let t0 = Instant::now();
    let prefix = cua_volume::path::agent_home(name).drive()?;
    sh(
        guest,
        &format!("umask 077; mkdir -p {}", quote(dir)),
        Duration::from_secs(30),
    )
    .await?;
    let have = guest_manifest(guest, dir).await?;
    let pulled = sync::pull(session, &prefix, &have).await.drive()?;
    let mut report = Transfer {
        files: pulled.files.len(),
        bytes: pulled.bytes,
        unchanged: have.len().saturating_sub(pulled.removed.len()),
        removed: pulled.removed.len(),
        ..Default::default()
    };
    if report.bytes > MAX_HOME_BYTES {
        return Err(Error::invalid(format!(
            "agent home {name} is {} bytes; the limit per transfer is {MAX_HOME_BYTES}",
            report.bytes
        )));
    }
    if !pulled.files.is_empty() {
        let mut ar = tar::Builder::new(Vec::new());
        for (rel, bytes) in &pulled.files {
            let mut h = tar::Header::new_gnu();
            h.set_size(bytes.len() as u64);
            h.set_mode(0o600);
            h.set_mtime(cua_volume::now_ms() / 1000);
            ar.append_data(&mut h, rel, bytes.as_slice())
                .map_err(|e| Error::Transfer(format!("pack home: {e}")))?;
        }
        let tarball = ar
            .into_inner()
            .map_err(|e| Error::Transfer(format!("pack home: {e}")))?;
        let tmp = format!("{dir}/.cua-restore-{}.tar", cua_volume::new_id());
        guest
            .upload(
                &tmp,
                tarball,
                UploadOptions {
                    mode: pb::WriteMode::Overwrite,
                    create_parents: true,
                    permissions: 0o600,
                    ..Default::default()
                },
            )
            .await
            .map_err(Error::Env)?;
        sh(
            guest,
            &format!(
                "cd -- {d} && tar -xf {t} && rm -f -- {t}",
                d = quote(dir),
                t = quote(&tmp)
            ),
            Duration::from_secs(300),
        )
        .await?;
    }
    if !pulled.removed.is_empty() {
        let list = pulled
            .removed
            .iter()
            .map(|r| quote(r))
            .collect::<Vec<_>>()
            .join(" ");
        sh(
            guest,
            &format!("cd -- {} && rm -f -- {list}", quote(dir)),
            Duration::from_secs(60),
        )
        .await?;
    }
    report.millis = t0.elapsed().as_millis() as u64;
    Ok((report, pulled.held))
}

/// The list `tar -T` reads. GNU tar takes a line that starts with `-` as an
/// option, so every path starts with `./`.
fn archive_list(paths: &[String]) -> String {
    paths
        .iter()
        .map(|p| format!("./{p}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The most the archive of `paths` may weigh: a home's worth of bytes, and
/// for each file its headers (a long name has some of its own) and padding.
fn archive_limit(paths: &[String]) -> u64 {
    paths.iter().fold(MAX_HOME_BYTES + 64 * 1024, |n, p| {
        n + 4096 + 2 * p.len() as u64
    })
}

/// Reads the archive at `path` in the guest, at most `limit` bytes: how big it
/// is depends on what the Space made of the list, not on the sizes it gave.
async fn download_archive(guest: &SpacesdClient, path: &str, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let opts = DownloadOptions {
        // One byte over: enough to know it is too big.
        length: limit + 1,
        ..Default::default()
    };
    guest
        .download_with(path, opts, &mut bytes)
        .await
        .map_err(Error::Env)?;
    if bytes.len() as u64 > limit {
        return Err(Error::Transfer(format!(
            "the home was not saved: its archive is over {limit} bytes"
        )));
    }
    Ok(bytes)
}

/// The files `wanted` in the archive `tarball`. All of them, whole: an
/// archive cut short at a block boundary still reads as a valid one, and a
/// file recorded as saved without its bytes is lost.
fn unpack(tarball: &[u8], wanted: &[String]) -> Result<BTreeMap<String, Vec<u8>>> {
    unpack_within(tarball, wanted, MAX_HOME_BYTES)
}

/// [`unpack`], holding at most `limit` bytes: a link in the archive is a few
/// bytes that stand for a whole copy of its file.
fn unpack_within(
    tarball: &[u8],
    wanted: &[String],
    limit: u64,
) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut left = limit;
    let mut hold = |bytes: &[u8]| match left.checked_sub(bytes.len() as u64) {
        Some(n) => {
            left = n;
            Ok(())
        }
        None => Err(Error::Transfer(format!(
            "the home was not saved: its files are over {limit} bytes"
        ))),
    };
    let bad = |e: std::io::Error| Error::Transfer(format!("read home archive: {e}"));
    let name = |p: &Path| p.to_string_lossy().trim_start_matches("./").to_string();
    let wanted: BTreeSet<&str> = wanted.iter().map(String::as_str).collect();
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for entry in tar::Archive::new(tarball).entries().map_err(bad)? {
        let mut entry = entry.map_err(bad)?;
        let rel = name(&entry.path().map_err(bad)?);
        if !wanted.contains(rel.as_str()) {
            continue;
        }
        let kind = entry.header().entry_type();
        if kind.is_hard_link() {
            // A second name of a file archived before it.
            let first = entry.link_name().map_err(bad)?.map(|p| name(&p));
            if let Some(bytes) = first.and_then(|f| files.get(&f)) {
                hold(bytes)?;
                files.insert(rel, bytes.clone());
            }
        } else if kind.is_file() {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).map_err(bad)?;
            if buf.len() as u64 == entry.size() {
                hold(&buf)?;
                files.insert(rel, buf);
            }
        }
    }
    match wanted.iter().find(|w| !files.contains_key(**w)) {
        Some(missing) => Err(Error::Transfer(format!(
            "the home was not saved: its archive is incomplete ({missing} is missing)"
        ))),
        None => Ok(files),
    }
}

/// Pushes what changed in `dir` in the guest into the drive's copy of
/// `name`'s home. A stored file missing from `dir` is deleted only when it
/// is in `restored`, the files this copy is known to have held; also returns
/// that list for the next save.
pub async fn save(
    guest: &SpacesdClient,
    session: &cua_volume::Session,
    name: &str,
    dir: &str,
    restored: &BTreeSet<String>,
) -> Result<(Transfer, BTreeSet<String>)> {
    let t0 = Instant::now();
    let prefix = cua_volume::path::agent_home(name).drive()?;
    let local = guest_manifest(guest, dir).await?;
    let total = total_size(&local);
    if total > MAX_HOME_BYTES {
        return Err(Error::invalid(format!(
            "agent home {name} is {total} bytes; the limit per transfer is {MAX_HOME_BYTES}"
        )));
    }
    let remote = sync::manifest(session, &prefix).await.drive()?;
    let changed = sync::changed(&local, &remote);
    let mut files = BTreeMap::new();
    if !changed.is_empty() {
        let id = cua_volume::new_id();
        let list = format!("{dir}/.cua-save-{id}.list");
        let tarball = format!("{dir}/.cua-save-{id}.tar");
        guest
            .upload(
                &list,
                archive_list(&changed).into_bytes(),
                UploadOptions {
                    mode: pb::WriteMode::Overwrite,
                    create_parents: true,
                    permissions: 0o600,
                    ..Default::default()
                },
            )
            .await
            .map_err(Error::Env)?;
        sh(
            guest,
            &format!(
                "cd -- {d} && tar -cf {t} -T {l}",
                d = quote(dir),
                t = quote(&tarball),
                l = quote(&list)
            ),
            Duration::from_secs(300),
        )
        .await?;
        let bytes = download_archive(guest, &tarball, archive_limit(&changed)).await;
        let _ = sh(
            guest,
            &format!("rm -f -- {} {}", quote(&tarball), quote(&list)),
            Duration::from_secs(30),
        )
        .await;
        let bytes = bytes?;
        files = unpack(&bytes, &changed)?;
    }
    let files = files.into_iter().collect();
    let pushed = sync::push(session, &prefix, &local, files, restored)
        .await
        .drive()?;
    let moved = Transfer {
        files: pushed.uploaded.len(),
        bytes: pushed.bytes,
        unchanged: pushed.unchanged,
        removed: pushed.deleted.len(),
        blocked: pushed.blocked,
        millis: t0.elapsed().as_millis() as u64,
        ..Default::default()
    };
    Ok((moved, pushed.held))
}

#[cfg(all(test, unix))]
#[path = "home_tests.rs"]
mod tests;
