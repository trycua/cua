//! Moving files between this host and a Space.
//!
//! - [`Space::upload`] / [`Space::download`]: arbitrary paths, through
//!   `FilesystemService` (chunked, resumable, SHA-256 verified).
//! - [`Space::send_file`]: the Teleport drop-zone transfer, through
//!   `TeleportService.BeginReceiveFiles` / `ReceiveFilesChunk` /
//!   `CommitReceiveFiles`. Files land in the Space user's `~/Downloads`, every
//!   file is verified by SHA-256 on the guest before the transfer is
//!   published, and folders honor ignore files ([`crate::walk`]).
//!
//! None of these has the old 25 MiB cap: nothing is base64'd into a shell.

use crate::error::{Error, Result};
use crate::space::Space;
use crate::walk::{self, WalkEntry};
use cua_spacesd_client::{
    DownloadOptions, UploadOptions, check_host_component, check_host_relative_path,
    create_host_dir_under, pb,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// Largest chunk sent to `ReceiveFilesChunk` regardless of what the driver
/// allows (bounds memory per in-flight chunk).
pub const MAX_SEND_CHUNK: usize = 4 * 1024 * 1024;
/// Chunk used when the driver does not say.
pub const DEFAULT_SEND_CHUNK: usize = 1024 * 1024;

/// What happens when a sent file already exists in the Space.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Conflict {
    /// Replace it. Opt-in: nothing is overwritten unless asked.
    Overwrite,
    /// Keep both: the new file becomes `name (1).ext` (the default).
    #[default]
    Rename,
    /// Keep the existing file.
    Skip,
}

impl Conflict {
    fn to_pb(self) -> pb::ConflictPolicy {
        match self {
            Conflict::Overwrite => pb::ConflictPolicy::Overwrite,
            Conflict::Rename => pb::ConflictPolicy::Rename,
            Conflict::Skip => pb::ConflictPolicy::Skip,
        }
    }
}

/// Options for [`Space::send_file`].
#[derive(Clone, Debug)]
pub struct SendFileOptions {
    /// Subdirectory of `~/Downloads` (`""` = Downloads itself), relative and
    /// `/`-separated on every guest OS. One with a `.` or `..` segment, a `\`
    /// or a NUL is refused before anything is read.
    pub subdir: String,
    /// Honor ignore files when sending a folder. Default true.
    pub respect_ignore_files: bool,
    /// Existing-file policy.
    pub conflict: Conflict,
    /// Host paths left out of a folder's transfer, with everything beneath
    /// them. Only paths strictly inside the sent folder have an effect.
    pub exclude: Vec<PathBuf>,
}

impl Default for SendFileOptions {
    fn default() -> Self {
        Self {
            subdir: String::new(),
            respect_ignore_files: true,
            conflict: Conflict::default(),
            exclude: vec![],
        }
    }
}

/// One file placed by [`Space::send_file`].
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SentFile {
    /// Final absolute guest path.
    pub path: String,
    /// Bytes.
    pub size: u64,
    /// SHA-256, verified by the guest and matched against this host's.
    pub sha256: String,
}

/// The result of [`Space::send_file`].
#[derive(Clone, Debug, serde::Serialize)]
pub struct SendFileReport {
    /// Host source.
    pub source: String,
    /// Absolute guest path of the transfer root (`~/Downloads[/subdir]`).
    pub destination: String,
    /// Where the file or folder itself landed.
    pub dest: String,
    /// `file` or `folder`.
    pub kind: &'static str,
    /// Files placed.
    pub files: Vec<SentFile>,
    /// Total bytes.
    pub bytes: u64,
    /// Whether ignore files were honored (folders only).
    pub respect_ignorefiles: bool,
    /// Paths left out by ignore rules (first 200).
    pub skipped_by_ignorefiles: Vec<String>,
    /// How many were left out.
    pub skipped_count: usize,
    /// Paths the guest skipped (conflict policy `skip`).
    pub skipped_by_guest: Vec<String>,
    /// Every file's guest SHA-256 matched this host's.
    pub verified: bool,
}

/// The result of [`Space::upload`].
#[derive(Clone, Debug, serde::Serialize)]
pub struct UploadReport {
    /// Host source.
    pub source: String,
    /// Guest destination.
    pub dest: String,
    /// `file` or `folder`.
    pub kind: &'static str,
    /// Files written.
    pub files: usize,
    /// Directories created.
    pub directories: usize,
    /// Total bytes.
    pub bytes: u64,
    /// SHA-256 of the file (single-file uploads).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Every file verified by SHA-256 against the driver's.
    pub verified: bool,
}

/// The result of [`Space::download`].
#[derive(Clone, Debug, serde::Serialize)]
pub struct DownloadReport {
    /// Guest source.
    pub source: String,
    /// Host destination.
    pub dest: String,
    /// `file` or `folder`.
    pub kind: &'static str,
    /// Files written.
    pub files: usize,
    /// Total bytes.
    pub bytes: u64,
    /// SHA-256 of the file (single-file downloads).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Every segment verified by SHA-256 against the driver's.
    pub verified: bool,
    /// Files marked as downloaded from elsewhere (`com.apple.quarantine` on
    /// macOS, the internet zone on Windows), so the system asks before it
    /// opens them. 0 where the platform has no such mark.
    pub quarantined: usize,
}

/// How long opening a host file or folder may take before a transfer gives
/// up on it. A read macOS is holding for a privacy (TCC) decision blocks
/// forever when no prompt can be shown; a healthy open takes milliseconds.
pub const HOST_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The macOS privacy-protected location `path` is in, named for people
/// ("Documents folder"), or `None`. `home` is the user's home directory.
/// Pure: callers decide whether the host is a Mac.
pub fn protected_folder(path: &Path, home: Option<&Path>) -> Option<&'static str> {
    if path.starts_with("/Volumes") {
        return Some("removable and network volumes");
    }
    let rest = path.strip_prefix(home?).ok()?;
    let mut parts = rest.components().map(|c| c.as_os_str().to_string_lossy());
    match parts.next()?.as_ref() {
        "Documents" => Some("Documents folder"),
        "Desktop" => Some("Desktop folder"),
        "Downloads" => Some("Downloads folder"),
        "Library" => match parts.next()?.as_ref() {
            "Mobile Documents" => Some("iCloud Drive"),
            "CloudStorage" => Some("cloud storage folders"),
            _ => None,
        },
        _ => None,
    }
}

/// Why a host path could not be opened.
#[derive(Debug)]
enum OpenFailure {
    /// The open did not return within the timeout.
    Hung(std::time::Duration),
    /// The OS refused it.
    Io(std::io::Error),
}

/// The error a transfer reports for `path`. `folder` is
/// [`protected_folder`] on a Mac, `None` elsewhere.
fn unreadable(path: &Path, folder: Option<&str>, failure: OpenFailure) -> Error {
    let shown = path.display();
    let tcc = |folder: &str, pending: bool| {
        let prompt = if pending {
            " (a macOS permission prompt may be waiting on screen, possibly behind other windows)"
        } else {
            ""
        };
        Error::extension(
            "host_capability_missing",
            format!(
                "Cua can't read {shown}: macOS hasn't given Cua Spaces access to your \
                 {folder}{prompt}. Allow it in System Settings > Privacy & Security > Files \
                 and Folders, or move the file to another folder."
            ),
        )
    };
    match failure {
        OpenFailure::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied => match folder {
            Some(f) => tcc(f, false),
            None => Error::invalid(format!("Cua can't read {shown}: {e}")),
        },
        OpenFailure::Io(e) => Error::invalid(format!("host path {shown}: {e}")),
        OpenFailure::Hung(after) => match folder {
            Some(f) => tcc(f, true),
            None => Error::Timeout(format!(
                "Cua can't read {shown}: opening it took longer than {}s (is the disk or \
                 network share responding?)",
                after.as_secs()
            )),
        },
    }
}

/// Opens `path` the way a transfer will (a file: open and read a byte; a
/// folder: list it). Blocking.
fn probe_open(path: &Path) -> std::io::Result<()> {
    use std::io::Read;
    if std::fs::metadata(path)?.is_dir() {
        std::fs::read_dir(path)?.next().transpose()?;
    } else {
        let _ = std::fs::File::open(path)?.read(&mut [0u8; 1])?;
    }
    Ok(())
}

/// Proves this process can read `path` before a transfer starts, within
/// [`HOST_OPEN_TIMEOUT`]. On a Mac, a read the privacy system blocks or
/// refuses becomes an error that says which folder and how to allow it,
/// instead of a call that never returns.
pub async fn check_host_readable(path: &Path) -> Result<()> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let folder = if cfg!(target_os = "macos") {
        protected_folder(path, home.as_deref())
    } else {
        None
    };
    check_readable_with(path, folder, HOST_OPEN_TIMEOUT, probe_open).await
}

async fn check_readable_with(
    path: &Path,
    folder: Option<&str>,
    timeout: std::time::Duration,
    probe: fn(&Path) -> std::io::Result<()>,
) -> Result<()> {
    let owned = path.to_path_buf();
    // A hung open keeps its blocking thread; the caller gets its answer.
    let task = tokio::task::spawn_blocking(move || probe(&owned));
    let failure = match tokio::time::timeout(timeout, task).await {
        Ok(Ok(Ok(()))) => return Ok(()),
        Ok(Ok(Err(e))) => OpenFailure::Io(e),
        Ok(Err(join)) => OpenFailure::Io(std::io::Error::other(join.to_string())),
        Err(_) => OpenFailure::Hung(timeout),
    };
    if let Some(f) = folder {
        tracing::warn!(path = %path.display(), folder = f, failure = ?failure, "host path is not readable");
    }
    Err(unreadable(path, folder, failure))
}

async fn sha256_file(path: &Path) -> Result<String> {
    let mut f = tokio::fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Drops the `exclude`d host paths, and everything beneath them, from the
/// walk of `root`. Paths are compared resolved, so another spelling of the
/// same file (a symlinked parent) is still left out.
fn leave_out(root: &Path, exclude: &[PathBuf], walked: &mut walk::Walk) -> Result<()> {
    if exclude.is_empty() {
        return Ok(());
    }
    let root = std::fs::canonicalize(root)?;
    let mut inside = vec![];
    for x in exclude {
        match std::fs::canonicalize(x) {
            Ok(p) if p != root && p.starts_with(&root) => inside.push(p),
            Ok(_) => {}
            // Gone, so there is nothing to send.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(Error::invalid(format!(
                    "cannot leave out {}: {e}",
                    x.display()
                )));
            }
        }
    }
    let skipped = &mut walked.skipped;
    walked.entries.retain(|e| {
        let path = root.join(&e.rel);
        let out = inside.iter().any(|x| path.starts_with(x));
        if out {
            skipped.push(e.rel.clone());
        }
        !out
    });
    Ok(())
}

fn file_name(path: &Path) -> Result<String> {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| Error::invalid(format!("{} has no file name", path.display())))
}

fn timestamp(t: Option<std::time::SystemTime>) -> Option<pbjson_types::Timestamp> {
    let d = t?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(pbjson_types::Timestamp {
        seconds: d.as_secs() as i64,
        nanos: d.subsec_nanos() as i32,
    })
}

/// Normalizes a `send_file` target to a Downloads subdirectory: accepts
/// `None`/`""`, `~/Downloads[/sub]`, `<home>/Downloads[/sub]` (when `home` is
/// known) and a relative `sub/dir`. Anything else is refused: `send_file`
/// only ever writes under Downloads (use `upload` for arbitrary paths).
pub fn downloads_subdir(target: Option<&str>, home: Option<&str>) -> Result<String> {
    let t = target.unwrap_or("").trim().trim_end_matches('/');
    let rest = if t.is_empty() {
        ""
    } else if let Some(r) = t.strip_prefix("~/Downloads") {
        if !r.is_empty() && !r.starts_with('/') {
            return Err(outside(t));
        }
        r.trim_start_matches('/')
    } else if let Some(r) = home
        .map(|h| format!("{}/Downloads", h.trim_end_matches('/')))
        .and_then(|d| t.strip_prefix(&d).map(str::to_string))
    {
        if !r.is_empty() && !r.starts_with('/') {
            return Err(outside(t));
        }
        return check_relative(r.trim_start_matches('/'), t);
    } else if t.starts_with('/') || t.starts_with('~') || t.contains(':') || t.starts_with('\\') {
        return Err(outside(t));
    } else {
        t
    };
    check_relative(rest, t)
}

fn check_relative(rest: &str, original: &str) -> Result<String> {
    let refused = |why: &str| {
        Err(Error::invalid(format!(
            "target_directory {original:?} must {why}"
        )))
    };
    if rest.starts_with('/') {
        return refused("be relative to ~/Downloads");
    }
    // `\` splits here only so that `..\x` gets the `..` message.
    if rest.split(['/', '\\']).any(|seg| seg == ".." || seg == ".") {
        return refused("not contain `.` or `..`");
    }
    // Every guest refuses these, whatever its OS.
    if rest.contains('\\') {
        return refused("separate folders with `/`, not `\\`");
    }
    if rest.contains('\0') {
        return refused("not contain a NUL character");
    }
    Ok(rest.to_string())
}

fn outside(t: &str) -> Error {
    Error::invalid(format!(
        "send_file lands in the Space user's ~/Downloads; {t:?} is outside it. Pass a \
         subdirectory (for example \"inbox\"), or use `upload` with `dest` for an arbitrary path"
    ))
}

/// A path separator in a guest path: `/`, and on a Windows Space also `\\`
/// (a Linux or macOS file name may contain a backslash).
fn is_guest_sep(c: char, windows: bool) -> bool {
    c == '/' || (windows && c == '\\')
}

/// The last component of a guest path, the name a download takes on the
/// host; `root` for a filesystem or drive root.
fn guest_file_name(remote: &str, windows: bool) -> &str {
    remote
        .rsplit(|c| is_guest_sep(c, windows))
        .next()
        .filter(|n| !n.is_empty() && !(windows && n.ends_with(':')))
        .unwrap_or("root")
}

/// `path` relative to the guest folder `base` (`/` and `C:\\` included), or
/// `None` when it is not below it.
fn guest_relative<'a>(path: &'a str, base: &str, windows: bool) -> Option<&'a str> {
    path.strip_prefix(base.trim_end_matches(|c| is_guest_sep(c, windows)))?
        .strip_prefix(|c| is_guest_sep(c, windows))
        .filter(|rel| !rel.is_empty())
}

impl Space {
    /// Sends a host file or folder into `~/Downloads[/subdir]` through
    /// TeleportService, verified file by file.
    pub async fn send_file(
        &self,
        local: &Path,
        options: SendFileOptions,
    ) -> Result<SendFileReport> {
        // The guest checks this too, but only once every file has been hashed.
        check_relative(&options.subdir, &options.subdir)?;
        check_host_readable(local).await?;
        let meta = tokio::fs::metadata(local)
            .await
            .map_err(|e| Error::invalid(format!("host path {}: {e}", local.display())))?;
        let name = file_name(local)?;
        let (entries, skipped, kind) = if meta.is_dir() {
            let root = local.to_path_buf();
            let respect = options.respect_ignore_files;
            let exclude = options.exclude.clone();
            let walked = tokio::task::spawn_blocking(move || {
                let mut walked = walk::walk(&root, respect)?;
                leave_out(&root, &exclude, &mut walked)?;
                Ok::<_, Error>(walked)
            })
            .await
            .map_err(|e| Error::Transfer(e.to_string()))??;
            let mut entries = vec![WalkEntry {
                path: local.to_path_buf(),
                rel: name.clone(),
                is_dir: true,
                size: 0,
                mode: 0,
                modified: None,
            }];
            entries.extend(walked.entries.into_iter().map(|mut e| {
                e.rel = format!("{name}/{}", e.rel);
                e
            }));
            (entries, walked.skipped, "folder")
        } else {
            (vec![walk::single(local, &name)?], vec![], "file")
        };

        // Host digests first: the guest checks every file against them.
        let mut declared = Vec::with_capacity(entries.len());
        let mut host_sha = HashMap::new();
        for e in &entries {
            let sha = if e.is_dir {
                String::new()
            } else {
                let s = sha256_file(&e.path).await?;
                host_sha.insert(e.rel.clone(), s.clone());
                s
            };
            declared.push(pb::TransferEntry {
                relative_path: e.rel.clone(),
                directory: e.is_dir,
                size: e.size,
                sha256: sha,
                mode: e.mode & 0o777,
                modified_at: timestamp(e.modified),
            });
        }

        let transfer_id = format!("cua-send-{:016x}", rand::random::<u64>());
        let mut teleport = self.spacesd()?.teleport();
        let begun = teleport
            .begin_receive_files(pb::BeginReceiveFilesRequest {
                transfer_id: transfer_id.clone(),
                destination_subdir: options.subdir.clone(),
                entries: declared,
                ignore_patterns: vec![],
                honor_gitignore: false,
                conflict_policy: options.conflict.to_pb() as i32,
                ttl: None,
            })
            .await
            .map_err(cua_spacesd_client::Error::from)?
            .into_inner();
        let result = self.send_accepted(&transfer_id, &begun, &entries).await;
        if let Err(e) = result {
            let _ = teleport
                .abort_receive_files(pb::AbortReceiveFilesRequest {
                    transfer_id: transfer_id.clone(),
                })
                .await;
            return Err(e);
        }
        let committed = match teleport
            .commit_receive_files(pb::CommitReceiveFilesRequest {
                transfer_id: transfer_id.clone(),
            })
            .await
        {
            Ok(r) => r.into_inner(),
            Err(status) => {
                let _ = teleport
                    .abort_receive_files(pb::AbortReceiveFilesRequest { transfer_id })
                    .await;
                return Err(Error::Transfer(format!(
                    "the Space refused to commit the transfer: {}",
                    cua_spacesd_client::Error::from(status)
                )));
            }
        };

        let files = landed(&begun.accepted, &host_sha, &committed)?;
        let bytes = files.iter().map(|f| f.size).sum();
        let mut all_skipped = skipped;
        all_skipped.extend(begun.ignored.iter().cloned());
        let dest = format!("{}/{}", committed.destination.trim_end_matches('/'), name);
        Ok(SendFileReport {
            source: local.display().to_string(),
            destination: committed.destination,
            dest: if kind == "file" {
                files.first().map(|f| f.path.clone()).unwrap_or(dest)
            } else {
                dest
            },
            kind,
            files,
            bytes,
            respect_ignorefiles: options.respect_ignore_files,
            skipped_count: all_skipped.len(),
            skipped_by_ignorefiles: all_skipped.into_iter().take(200).collect(),
            skipped_by_guest: committed.skipped,
            verified: true,
        })
    }

    async fn send_accepted(
        &self,
        transfer_id: &str,
        begun: &pb::BeginReceiveFilesResponse,
        entries: &[WalkEntry],
    ) -> Result<()> {
        let chunk = match begun.max_chunk_bytes as usize {
            0 => DEFAULT_SEND_CHUNK,
            n => n.min(MAX_SEND_CHUNK),
        };
        let sources: HashMap<&str, &WalkEntry> =
            entries.iter().map(|e| (e.rel.as_str(), e)).collect();
        let progress: HashMap<usize, u64> = begun
            .progress
            .iter()
            .map(|p| (p.index as usize, p.received_bytes))
            .collect();
        let mut teleport = self.spacesd()?.teleport();
        for (index, accepted) in begun.accepted.iter().enumerate() {
            if accepted.directory || accepted.size == 0 {
                continue;
            }
            let source = sources
                .get(accepted.relative_path.as_str())
                .ok_or_else(|| {
                    Error::Transfer(format!(
                        "the Space accepted {:?}, which was never declared",
                        accepted.relative_path
                    ))
                })?;
            let mut offset = progress.get(&index).copied().unwrap_or(0);
            let mut file = tokio::fs::File::open(&source.path).await?;
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            let mut buf = vec![0u8; chunk];
            // Bounded by the declared size: each pass advances `offset`.
            let max_chunks = accepted.size.div_ceil(chunk as u64) + 1;
            for _ in 0..max_chunks {
                if offset >= accepted.size {
                    break;
                }
                let want = ((accepted.size - offset) as usize).min(chunk);
                let mut filled = 0;
                while filled < want {
                    let n = file.read(&mut buf[filled..want]).await?;
                    if n == 0 {
                        return Err(Error::Transfer(format!(
                            "{} shrank while it was being sent",
                            source.path.display()
                        )));
                    }
                    filled += n;
                }
                let resp = teleport
                    .receive_files_chunk(pb::ReceiveFilesChunkRequest {
                        transfer_id: transfer_id.into(),
                        index: index as u32,
                        offset,
                        data: buf[..filled].to_vec(),
                    })
                    .await
                    .map_err(cua_spacesd_client::Error::from)?
                    .into_inner();
                offset = resp.received_bytes;
            }
            if offset != accepted.size {
                return Err(Error::Transfer(format!(
                    "{}: the Space acknowledged {offset} of {} bytes",
                    accepted.relative_path, accepted.size
                )));
            }
        }
        Ok(())
    }

    /// Copies a host file or folder to `dest` in the Space, through
    /// FilesystemService. An explicit `dest` is written as given (replacing
    /// a file there); with no `dest` it lands at `<home>/<name>`, or at the
    /// first free `<home>/<name> (n).ext` when that is taken.
    pub async fn upload(&self, local: &Path, dest: Option<&str>) -> Result<UploadReport> {
        check_host_readable(local).await?;
        let meta = tokio::fs::metadata(local)
            .await
            .map_err(|e| Error::invalid(format!("host path {}: {e}", local.display())))?;
        let name = file_name(local)?;
        let dest = match dest {
            Some(d) if !d.trim().is_empty() => d.trim_end_matches('/').to_string(),
            // No destination named: never replace something already in the
            // Space's home; take the first free `name (n).ext` instead.
            _ => {
                let home = self.home().await?;
                let env = self.spacesd()?;
                let mut chosen = None;
                for candidate in keep_both_names(&name, meta.is_dir()).take(1000) {
                    let path = format!("{home}/{candidate}");
                    match env.stat(&path).await {
                        Err(cua_spacesd_client::Error::PathNotFound(_)) => {
                            chosen = Some(path);
                            break;
                        }
                        Ok(_) => continue,
                        Err(e) => return Err(e.into()),
                    }
                }
                chosen.ok_or_else(|| {
                    Error::invalid(format!(
                        "{home}/{name} and its numbered variants all exist; pass `dest`"
                    ))
                })?
            }
        };
        let opts = || UploadOptions {
            mode: pb::WriteMode::Overwrite,
            create_parents: true,
            ..Default::default()
        };
        if !meta.is_dir() {
            let res = self
                .spacesd()?
                .upload(&dest, PathBuf::from(local), opts())
                .await?;
            return Ok(UploadReport {
                source: local.display().to_string(),
                dest,
                kind: "file",
                files: 1,
                directories: 0,
                bytes: res.size,
                sha256: Some(res.sha256),
                verified: true,
            });
        }
        let root = local.to_path_buf();
        let walked = tokio::task::spawn_blocking(move || walk::walk(&root, false))
            .await
            .map_err(|e| Error::Transfer(e.to_string()))??;
        self.spacesd()?.make_dir(&dest).await?;
        let (mut files, mut dirs, mut bytes) = (0, 1, 0);
        for e in &walked.entries {
            let target = format!("{dest}/{}", e.rel);
            if e.is_dir {
                self.spacesd()?.make_dir(&target).await?;
                dirs += 1;
            } else {
                let res = self
                    .spacesd()?
                    .upload(&target, e.path.clone(), opts())
                    .await?;
                files += 1;
                bytes += res.size;
            }
        }
        Ok(UploadReport {
            source: local.display().to_string(),
            dest,
            kind: "folder",
            files,
            directories: dirs,
            bytes,
            sha256: None,
            verified: true,
        })
    }

    /// Copies a file or folder out of the Space into `dest_dir` on this host.
    /// Nothing on the host is overwritten: when `dest_dir/<name>` exists the
    /// copy lands at `<name> (1).ext` (or `(2)`, ...), and the report names
    /// the path used. A file whose name is not a plain file name on every
    /// host (`..\..\x.bat`, `C:x`, `NUL.txt`) is refused, before any
    /// file is written. To replace one exact host file, use
    /// `SpacesdClient::download_to_file`.
    pub async fn download(&self, remote: &str, dest_dir: &Path) -> Result<DownloadReport> {
        let windows = self.is_windows();
        let remote = if remote.len() > 1 {
            remote.trim_end_matches(|c| is_guest_sep(c, windows))
        } else {
            remote
        };
        let entry = self.spacesd()?.stat(remote).await?;
        let name = guest_file_name(remote, windows);
        check_host_component(name)
            .map_err(|e| Error::invalid(format!("cannot download {remote:?}: {e}")))?;
        tokio::fs::create_dir_all(dest_dir).await?;
        let is_dir = entry.r#type == pb::FileType::Directory as i32;
        if !is_dir {
            let out = keep_both_path(&dest_dir.join(name));
            let res = self
                .spacesd()?
                .download_under(
                    remote,
                    dest_dir,
                    &file_name(&out)?,
                    DownloadOptions::default(),
                )
                .await?;
            let quarantined = quarantine(&out);
            return Ok(DownloadReport {
                source: remote.into(),
                dest: out.display().to_string(),
                kind: "file",
                files: 1,
                bytes: res.size,
                sha256: Some(res.sha256),
                verified: true,
                quarantined,
            });
        }
        let listing = self.spacesd()?.list_dir(remote, 64).await?;
        let mut wanted = vec![];
        for e in &listing {
            let is_dir = e.r#type == pb::FileType::Directory as i32;
            if !is_dir && e.r#type != pb::FileType::File as i32 {
                continue;
            }
            // The guest lists normalized absolute paths, which the folder as
            // it was asked for may not be; its own entry says which it is.
            let rel = [entry.path.as_str(), remote]
                .into_iter()
                .filter(|base| !base.is_empty())
                .find_map(|base| guest_relative(&e.path, base, windows))
                .ok_or_else(|| {
                    Error::Transfer(format!(
                        "the Space listed {:?}, which is not in {remote:?}",
                        e.path
                    ))
                })?;
            // Split by the guest's rules, then judged by every host's.
            let rel = rel
                .split(|c| is_guest_sep(c, windows))
                .collect::<Vec<_>>()
                .join("/");
            check_host_relative_path(&rel)
                .map_err(|why| Error::invalid(format!("cannot download {:?}: {why}", e.path)))?;
            wanted.push((e, rel, is_dir));
        }
        let root = create_new_dir(&dest_dir.join(name)).await?;
        let (mut files, mut bytes) = (0, 0);
        for (e, rel, is_dir) in &wanted {
            if *is_dir {
                create_host_dir_under(&root, rel).await?;
            } else {
                let res = self
                    .spacesd()?
                    .download_under(&e.path, &root, rel, DownloadOptions::default())
                    .await?;
                files += 1;
                bytes += res.size;
            }
        }
        let quarantined = quarantine(&root);
        Ok(DownloadReport {
            source: remote.into(),
            dest: root.display().to_string(),
            kind: "folder",
            files,
            bytes,
            sha256: None,
            verified: true,
            quarantined,
        })
    }
}

/// Marks what was just downloaded as coming from elsewhere. A failure to
/// mark is logged and counted as not marked: the download itself is done.
fn quarantine(path: &Path) -> usize {
    // Part of Secure Spaces; without the experiment downloads are left as
    // they were.
    if cua_vmm::network::Mode::from_env() == cua_vmm::network::Mode::Legacy {
        return 0;
    }
    match crate::quarantine::mark_tree(path) {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "could not mark a download as quarantined");
            0
        }
    }
}

/// `name`, then `stem (1).ext`, `stem (2).ext`, ... (folders: `name (n)`).
fn keep_both_names(name: &str, is_dir: bool) -> impl Iterator<Item = String> + '_ {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if !is_dir && i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    std::iter::once(name.to_string()).chain((1u32..).map(move |n| format!("{stem} ({n}){ext}")))
}

/// `path` when nothing is there, else the first free `stem (n).ext` beside
/// it (directories get `name (n)`), so a download never replaces host data.
fn keep_both_path(path: &Path) -> PathBuf {
    let taken = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    if !taken(path) {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let is_dir = std::fs::metadata(path).is_ok_and(|m| m.is_dir());
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = match (is_dir, path.file_stem(), path.extension()) {
        (false, Some(stem), Some(ext)) if !stem.is_empty() => (
            stem.to_string_lossy().into_owned(),
            format!(".{}", ext.to_string_lossy()),
        ),
        _ => (file_name, String::new()),
    };
    for n in 1..10_000u32 {
        let candidate = parent.join(format!("{stem} ({n}){ext}"));
        if !taken(&candidate) {
            return candidate;
        }
    }
    parent.join(format!("{stem} ({:016x}){ext}", rand::random::<u64>()))
}

/// Creates `path`, or the first free [`keep_both_path`] beside it, as a new
/// folder: one that appears meanwhile is not used.
async fn create_new_dir(path: &Path) -> Result<PathBuf> {
    let mut last = None;
    for _ in 0..16 {
        let dir = keep_both_path(path);
        match tokio::fs::create_dir(&dir).await {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(last
        .unwrap_or_else(|| std::io::Error::other("no free folder name"))
        .into())
}

/// The files of a transfer as they landed: one per `accepted` file the guest
/// did not skip, with the size and the digest it has on this host (`host_sha`,
/// by relative path). An error names those that did not land so.
fn landed(
    accepted: &[pb::TransferEntry],
    host_sha: &HashMap<String, String>,
    committed: &pb::CommitReceiveFilesResponse,
) -> Result<Vec<SentFile>> {
    let skipped: HashSet<&str> = committed.skipped.iter().map(String::as_str).collect();
    // Files are matched by content (a name may have changed on the way), each
    // path once. Many may have the same content.
    let mut paths = HashSet::new();
    let mut by_content: HashMap<(String, u64), VecDeque<&pb::ReceivedFile>> = HashMap::new();
    for f in &committed.files {
        if paths.insert(f.path.as_str()) {
            let content = (f.sha256.to_ascii_lowercase(), f.size);
            by_content.entry(content).or_default().push_back(f);
        }
    }
    let mut files = Vec::new();
    let mut unmatched: Vec<&str> = Vec::new();
    for e in accepted.iter().filter(|e| !e.directory) {
        if skipped.contains(e.relative_path.as_str()) {
            continue;
        }
        let want = host_sha.get(&e.relative_path).cloned().unwrap_or_default();
        match by_content
            .get_mut(&(want, e.size))
            .and_then(VecDeque::pop_front)
        {
            Some(f) => files.push(SentFile {
                path: f.path.clone(),
                size: f.size,
                sha256: f.sha256.clone(),
            }),
            None => unmatched.push(&e.relative_path),
        }
    }
    if !unmatched.is_empty() {
        return Err(Error::Transfer(format!(
            "{} file(s) did not land intact in the Space: {}",
            unmatched.len(),
            unmatched.join(", ")
        )));
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_paths_are_left_out_of_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        std::fs::create_dir_all(root.join("private/deep")).unwrap();
        for f in ["keep.txt", "secret.txt", "secret.txt.bak", "private/deep/a"] {
            std::fs::write(root.join(f), f).unwrap();
        }
        let left = |exclude: &[PathBuf]| {
            let mut w = walk::walk(&root, true).unwrap();
            leave_out(&root, exclude, &mut w).unwrap();
            w.entries.into_iter().map(|e| e.rel).collect::<Vec<_>>()
        };
        assert_eq!(
            left(&[root.join("secret.txt"), root.join("private")]),
            ["keep.txt", "secret.txt.bak"]
        );
        // The folder itself, one around it and a missing path change nothing.
        let all = left(&[]);
        assert_eq!(all.len(), 6);
        assert_eq!(
            left(&[root.clone(), dir.path().into(), root.join("gone")]),
            all
        );
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&root, &link).unwrap();
            assert!(!left(&[link.join("secret.txt")]).contains(&"secret.txt".to_string()));
        }
    }

    #[test]
    fn macos_privacy_folders_are_recognised() {
        let home = Some(Path::new("/Users/me"));
        let f = |p: &str| protected_folder(Path::new(p), home);
        assert_eq!(f("/Users/me/Documents/a.pdf"), Some("Documents folder"));
        assert_eq!(f("/Users/me/Documents"), Some("Documents folder"));
        assert_eq!(f("/Users/me/Desktop/x/y.txt"), Some("Desktop folder"));
        assert_eq!(f("/Users/me/Downloads/z"), Some("Downloads folder"));
        assert_eq!(
            f("/Users/me/Library/Mobile Documents/com~apple~CloudDocs/n.md"),
            Some("iCloud Drive")
        );
        assert_eq!(
            f("/Users/me/Library/CloudStorage/Dropbox/n.md"),
            Some("cloud storage folders")
        );
        assert_eq!(
            f("/Volumes/USB/n.md"),
            Some("removable and network volumes")
        );
        assert_eq!(f("/tmp/a.pdf"), None);
        assert_eq!(f("/Users/me/code/Documents/a"), None);
        assert_eq!(f("/Users/me/Library/Caches/a"), None);
        assert_eq!(f("/Users/meow/Documents/a"), None);
        assert_eq!(
            protected_folder(Path::new("/Users/me/Documents/a"), None),
            None
        );
    }

    /// A Python project has thousands of empty `__init__.py`: each is matched
    /// to a file of its own, without comparing every one with every other.
    #[tokio::test]
    async fn a_folder_of_equal_files_is_sent_and_checked_quickly() {
        const FILES: usize = 4000;
        let guest = cua_spacesd_client::testing::MockServer::start(Default::default()).await;
        let home = tempfile::tempdir().unwrap();
        let spaces = crate::Spaces::builder().home(home.path()).build();
        let added = spaces.add(&guest.url(), None, None).await.unwrap();
        let space = spaces.space(&added.id).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pkg");
        std::fs::create_dir(&root).unwrap();
        for i in 0..FILES {
            std::fs::write(root.join(format!("{i}.py")), "").unwrap();
        }
        let started = std::time::Instant::now();
        let sent = space.send_file(&root, Default::default()).await.unwrap();
        let took = started.elapsed();
        let paths: std::collections::BTreeSet<&str> =
            sent.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths.len(), FILES);
        assert!(took < std::time::Duration::from_secs(20), "{took:?}");
    }

    #[test]
    fn a_sent_file_lands_with_its_content_or_is_named() {
        let entry = |name: &str, size| pb::TransferEntry {
            relative_path: name.into(),
            size,
            ..Default::default()
        };
        let file = |path: &str, size, sha: &str| pb::ReceivedFile {
            path: path.into(),
            size,
            sha256: sha.into(),
        };
        let accepted = [entry("a", 1), entry("b", 1), entry("c", 2), entry("d", 1)];
        let sha = [("a", "aa"), ("b", "aa"), ("c", "cc"), ("d", "aa")]
            .map(|(n, s)| (n.to_string(), s.to_string()))
            .into();
        let mut committed = pb::CommitReceiveFilesResponse {
            files: vec![
                file("/a", 1, "AA"),
                file("/b (1)", 1, "aa"),
                file("/c", 2, "cc"),
            ],
            skipped: vec!["d".into()],
            ..Default::default()
        };
        let paths = |c: &pb::CommitReceiveFilesResponse| {
            landed(&accepted, &sha, c).map(|f| f.into_iter().map(|f| f.path).collect::<Vec<_>>())
        };
        assert_eq!(paths(&committed).unwrap(), ["/a", "/b (1)", "/c"]);
        // One file told of twice, and one of another size.
        committed.files[1] = file("/a", 1, "aa");
        committed.files[2].size = 3;
        let e = paths(&committed).unwrap_err().to_string();
        assert!(e.contains("2 file(s)") && e.ends_with(": b, c"), "{e}");
    }

    fn hangs(_: &Path) -> std::io::Result<()> {
        std::thread::sleep(std::time::Duration::from_secs(1));
        Ok(())
    }

    fn denied(_: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
    }

    const SHORT: std::time::Duration = std::time::Duration::from_millis(100);

    #[tokio::test]
    async fn a_blocked_read_in_a_protected_folder_says_how_to_allow_it() {
        let p = Path::new("/Users/me/Documents/report.pdf");
        let started = std::time::Instant::now();
        let e = check_readable_with(p, Some("Documents folder"), SHORT, hangs)
            .await
            .unwrap_err();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(e.tag(), "host_capability_missing");
        assert_eq!(
            e.to_string(),
            "Cua can't read /Users/me/Documents/report.pdf: macOS hasn't given Cua Spaces \
             access to your Documents folder (a macOS permission prompt may be waiting on \
             screen, possibly behind other windows). Allow it in System Settings > Privacy & \
             Security > Files and Folders, or move the file to another folder."
        );
    }

    #[tokio::test]
    async fn a_refused_read_in_a_protected_folder_says_the_same() {
        let p = Path::new("/Users/me/Desktop/a.txt");
        let e = check_readable_with(p, Some("Desktop folder"), SHORT, denied)
            .await
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("access to your Desktop folder. Allow"),
            "{e}"
        );
    }

    #[tokio::test]
    async fn a_hung_read_elsewhere_is_a_timeout() {
        let p = Path::new("/mnt/share/a.bin");
        let e = check_readable_with(p, None, SHORT, hangs)
            .await
            .unwrap_err();
        assert_eq!(e.tag(), "timeout");
        assert!(
            e.to_string().contains("Cua can't read /mnt/share/a.bin"),
            "{e}"
        );
    }

    #[tokio::test]
    async fn readable_paths_pass_and_missing_ones_say_so() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "hi").unwrap();
        check_host_readable(&file).await.unwrap();
        check_host_readable(dir.path()).await.unwrap();
        std::fs::write(dir.path().join("empty"), "").unwrap();
        check_host_readable(&dir.path().join("empty"))
            .await
            .unwrap();
        let e = check_host_readable(&dir.path().join("nope"))
            .await
            .unwrap_err();
        assert_eq!(e.tag(), "invalid_argument");
        assert!(e.to_string().contains("host path"), "{e}");
    }

    #[test]
    fn a_download_is_named_by_the_guest_path_last_component() {
        assert_eq!(guest_file_name("/home/u/py/note.txt", false), "note.txt");
        assert_eq!(guest_file_name(r"C:\Users\u\py\note.txt", true), "note.txt");
        assert_eq!(guest_file_name("C:/Users/u/note.txt", true), "note.txt");
        // A backslash is part of a Linux file name.
        assert_eq!(guest_file_name(r"/tmp/a\b", false), r"a\b");
        assert_eq!(guest_file_name("/", false), "root");
        assert_eq!(guest_file_name("C:", true), "root");
    }

    #[test]
    fn a_listed_path_is_taken_relative_to_its_folder() {
        let rel = |path, base| guest_relative(path, base, false);
        assert_eq!(rel("/w/a/b", "/w"), Some("a/b"));
        assert_eq!(rel("/w/a", "/w/"), Some("a"));
        assert_eq!(rel("/a", "/"), Some("a"));
        assert_eq!(rel("/work/a", "/w"), None);
        assert_eq!(rel("/w", "/w"), None);
        assert_eq!(rel("/", "/"), None);
        assert_eq!(guest_relative(r"C:\w\a", r"C:\w", true), Some("a"));
        assert_eq!(guest_relative(r"C:\a", r"C:\", true), Some("a"));
    }

    #[test]
    fn downloads_never_reuse_an_existing_host_path() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("report.pdf");
        assert_eq!(keep_both_path(&f), f);
        std::fs::write(&f, b"mine").unwrap();
        assert_eq!(keep_both_path(&f), dir.path().join("report (1).pdf"));
        std::fs::write(dir.path().join("report (1).pdf"), b"x").unwrap();
        assert_eq!(keep_both_path(&f), dir.path().join("report (2).pdf"));

        let d = dir.path().join("proj.v2");
        std::fs::create_dir(&d).unwrap();
        assert_eq!(keep_both_path(&d), dir.path().join("proj.v2 (1)"));

        let dot = dir.path().join(".env");
        std::fs::write(&dot, b"x").unwrap();
        assert_eq!(keep_both_path(&dot), dir.path().join(".env (1)"));

        // A dangling symlink counts as taken: it is never written through.
        #[cfg(unix)]
        {
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(dir.path().join("missing"), &link).unwrap();
            assert_eq!(keep_both_path(&link), dir.path().join("link (1).txt"));
        }
        assert_eq!(std::fs::read(&f).unwrap(), b"mine");
    }

    #[test]
    fn default_upload_names_never_reuse_the_original() {
        let n: Vec<_> = keep_both_names("report.pdf", false).take(3).collect();
        assert_eq!(n, ["report.pdf", "report (1).pdf", "report (2).pdf"]);
        let n: Vec<_> = keep_both_names("proj.v2", true).take(2).collect();
        assert_eq!(n, ["proj.v2", "proj.v2 (1)"]);
        let n: Vec<_> = keep_both_names(".env", false).take(2).collect();
        assert_eq!(n, [".env", ".env (1)"]);
    }

    #[test]
    fn targets_normalize_to_a_downloads_subdir() {
        assert_eq!(downloads_subdir(None, None).unwrap(), "");
        assert_eq!(downloads_subdir(Some("~/Downloads"), None).unwrap(), "");
        assert_eq!(downloads_subdir(Some("~/Downloads/"), None).unwrap(), "");
        assert_eq!(
            downloads_subdir(Some("~/Downloads/in/box"), None).unwrap(),
            "in/box"
        );
        assert_eq!(downloads_subdir(Some("inbox"), None).unwrap(), "inbox");
        assert_eq!(
            downloads_subdir(Some("/home/cua/Downloads/x"), Some("/home/cua")).unwrap(),
            "x"
        );
        for bad in [
            "/etc",
            "~/Desktop",
            "~/DownloadsX",
            "../x",
            "a/../b",
            "C:\\x",
        ] {
            assert!(
                downloads_subdir(Some(bad), Some("/home/cua")).is_err(),
                "{bad}"
            );
        }
    }

    /// The guest refuses these as well; the host says so first, and how to
    /// write the target instead.
    #[test]
    fn targets_the_guest_would_refuse_are_refused_on_the_host() {
        for (bad, why) in [
            ("..\\x", "must not contain `.` or `..`"),
            ("a\\..\\b", "must not contain `.` or `..`"),
            ("a\\.\\b", "must not contain `.` or `..`"),
            ("a/..\\b", "must not contain `.` or `..`"),
            ("a\\../b", "must not contain `.` or `..`"),
            ("~/Downloads/a\\..\\b", "must not contain `.` or `..`"),
            (
                "/home/cua/Downloads/a\\..\\b",
                "must not contain `.` or `..`",
            ),
            ("a\\b", "must separate folders with `/`"),
            ("a\\", "must separate folders with `/`"),
            ("~/Downloads/a\\b", "must separate folders with `/`"),
            ("/home/cua/Downloads/a\\b", "must separate folders with `/`"),
            ("a\0b", "must not contain a NUL"),
            ("~/Downloads/a\0b", "must not contain a NUL"),
        ] {
            let e = downloads_subdir(Some(bad), Some("/home/cua")).unwrap_err();
            assert_eq!(e.tag(), "invalid_argument", "{bad:?}");
            assert!(e.to_string().contains(why), "{bad:?}: {e}");
        }
    }

    /// Callers that fill in [`SendFileOptions`] themselves get the same
    /// check. The source does not exist, so an error about the target shows
    /// that it came before any read.
    #[tokio::test]
    async fn send_file_checks_the_subdir_before_it_reads_the_source() {
        let guest = cua_spacesd_client::testing::MockServer::start(Default::default()).await;
        let home = tempfile::tempdir().unwrap();
        let spaces = crate::Spaces::builder().home(home.path()).build();
        let added = spaces.add(&guest.url(), None, None).await.unwrap();
        let space = spaces.space(&added.id).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let to = |subdir: &str| SendFileOptions {
            subdir: subdir.into(),
            ..Default::default()
        };

        let missing = dir.path().join("missing");
        for bad in ["a\\b", "..\\x", "../x", "a/../b", "a\0b", "/etc"] {
            let e = space.send_file(&missing, to(bad)).await.unwrap_err();
            assert_eq!(e.tag(), "invalid_argument", "{bad:?}");
            assert!(e.to_string().contains("target_directory"), "{bad:?}: {e}");
        }

        let file = dir.path().join("note.txt");
        std::fs::write(&file, "hi").unwrap();
        for (subdir, landed) in [
            ("", "/Downloads/note.txt"),
            ("in/box", "/Downloads/in/box/note.txt"),
        ] {
            let sent = space.send_file(&file, to(subdir)).await.unwrap();
            assert!(sent.dest.ends_with(landed), "{}", sent.dest);
        }
    }
}
