//! gVisor/container rootfs images (the `docker-*` tags): pack a rootfs
//! tar as a single-layer OCI image, and unpack OCI layers (with whiteouts)
//! into a directory.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::{BufReader, ErrorKind, Read, Write};
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::Compression;
use flate2::write::GzEncoder;

use crate::cache::{CacheLock, ImageCache, LOCK_STALE};
use crate::digest::HashWriter;
use crate::error::{ImageError, Result};
use crate::layout::PackedImage;
use crate::manifest::{Descriptor, image_config, total_size};
use crate::media_types::{OCI_LAYER_GZIP, is_container_layer};
use crate::registry::RegistryClient;
use crate::untar::{Untar, decompressed};

/// The whiteout that empties its directory.
const OPAQUE: &str = ".wh..wh..opq";
/// In an unpacked rootfs: every layer was applied.
const COMPLETE: &str = ".complete";
/// How much an archive may write between two looks at the free space.
const ROOM_STEP: u64 = 64 << 20;

/// Container config applied to a packed rootfs.
#[derive(Clone, Debug, Default)]
pub struct RootfsConfig {
    pub entrypoint: Option<Vec<String>>,
    pub cmd: Option<Vec<String>>,
    pub env: Vec<String>,
    /// `port/protocol` (`53/udp`).
    pub exposed_ports: Vec<String>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
}

/// Gzip an uncompressed rootfs tar (from `docker export`, or `tar -c` over
/// exec) into a single-layer OCI image in `out_dir`.
pub fn pack_tar(
    tar_stream: impl Read,
    arch: &str,
    cfg: &RootfsConfig,
    out_dir: &Path,
) -> Result<PackedImage> {
    std::fs::create_dir_all(out_dir)?;
    let tmp = out_dir.join("layer.tar.gz.partial");
    let compressed = HashWriter::new(std::io::BufWriter::with_capacity(
        1 << 20,
        std::fs::File::create(&tmp)?,
    ));
    let gz = GzEncoder::new(compressed, Compression::new(3));
    let mut uncompressed = HashWriter::new(gz);
    std::io::copy(
        &mut BufReader::with_capacity(1 << 20, tar_stream),
        &mut uncompressed,
    )?;
    let (gz, (diff_id, _)) = uncompressed.finish();
    let (mut file, (digest, size)) = gz.finish()?.finish();
    file.flush()?;
    drop(file);
    let layer_path = out_dir.join(format!("{}.tar.gz", &digest[7..]));
    std::fs::rename(&tmp, &layer_path)?;

    let mut config = image_config(
        arch,
        std::slice::from_ref(&diff_id),
        "rootfs # cua-image",
        cfg.cmd.clone(),
    );
    if let Some(e) = &cfg.entrypoint {
        config["config"]["Entrypoint"] = serde_json::json!(e);
    }
    if !cfg.env.is_empty() {
        config["config"]["Env"] = serde_json::json!(cfg.env);
    }
    if !cfg.exposed_ports.is_empty() {
        let ports: serde_json::Map<String, serde_json::Value> = cfg
            .exposed_ports
            .iter()
            .map(|p| (p.clone(), serde_json::json!({})))
            .collect();
        config["config"]["ExposedPorts"] = serde_json::Value::Object(ports);
    }
    if let Some(w) = &cfg.working_dir {
        config["config"]["WorkingDir"] = serde_json::json!(w);
    }
    if let Some(u) = &cfg.user {
        config["config"]["User"] = serde_json::json!(u);
    }
    let desc = Descriptor {
        media_type: OCI_LAYER_GZIP.into(),
        digest,
        size,
        ..Default::default()
    };
    PackedImage::new(arch, config, vec![(desc, layer_path)])
}

/// Tar a directory (as `docker export` would) and pack it.
pub fn pack_dir(dir: &Path, arch: &str, cfg: &RootfsConfig, out_dir: &Path) -> Result<PackedImage> {
    let tar_path = out_dir.join("rootfs.tar");
    std::fs::create_dir_all(out_dir)?;
    {
        let mut b = tar::Builder::new(std::fs::File::create(&tar_path)?);
        b.follow_symlinks(false);
        b.append_dir_all(".", dir)?;
        b.finish()?;
    }
    let img = pack_tar(std::fs::File::open(&tar_path)?, arch, cfg, out_dir);
    let _ = std::fs::remove_file(&tar_path);
    img
}

/// The free space an archive unpacked below `root` may still fill. A small
/// archive may hold files of any size (zeros, a sparse file), so the space is
/// looked at as they come, not once from the archive's own size.
struct Room<'a> {
    root: &'a Path,
    left: u64,
}

impl<'a> Room<'a> {
    fn new(root: &'a Path) -> Self {
        Self { root, left: 0 }
    }

    /// Room for `size` bytes more, or an error.
    fn take(&mut self, size: u64) -> Result<()> {
        if size > self.left {
            let step = size.max(ROOM_STEP);
            cua_vmm::disk::ensure_space(self.root, step, "unpack an image")
                .map_err(cua_vmm::VmmError::from)?;
            self.left = step;
        }
        self.left -= size;
        Ok(())
    }
}

fn refused(path: &Path, why: &str) -> ImageError {
    ImageError::Registry(format!(
        "refused archive entry \"{}\": {why}",
        path.display().to_string().escape_debug()
    ))
}

/// `r`, with something that is not there as `None`.
fn present<T>(r: std::io::Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The names in `path`, a path of a layer. One that is absolute or has a
/// `..` is refused.
fn names(path: &Path) -> Result<Vec<&OsStr>> {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .map(|c| match c {
            Component::Normal(n) => Ok(n),
            _ => Err(refused(path, "it escapes the rootfs")),
        })
        .collect()
}

/// The directory `names` below `root`, for entry `path`. Every one on the way
/// must be a directory of the rootfs itself: a symlink, which may lead to any
/// directory of this host, is refused and never followed. Missing ones are
/// made, or with `make` off, end the walk with `None`.
fn directory(root: &Path, names: &[&OsStr], path: &Path, make: bool) -> Result<Option<PathBuf>> {
    let mut dir = root.to_path_buf();
    for name in names {
        dir.push(name);
        match present(std::fs::symlink_metadata(&dir))? {
            Some(m) if m.is_dir() => {}
            Some(_) => {
                return Err(refused(
                    path,
                    "it is below a symlink or a file, not a directory",
                ));
            }
            None if make => std::fs::create_dir(&dir)?,
            None => return Ok(None),
        }
    }
    Ok(Some(dir))
}

/// Removes `path` itself, with all below it: a symlink goes, never what it
/// leads to. Its parent must come from [`directory`].
fn remove(path: &Path) -> Result<()> {
    let removed = match present(std::fs::symlink_metadata(path))? {
        None => return Ok(()),
        Some(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Some(_) => std::fs::remove_file(path).or_else(|e| match cfg!(windows) {
            // A symlink to a directory.
            true => std::fs::remove_dir(path),
            false => Err(e),
        }),
    };
    present(removed).map(|_| ())
}

/// The paths one layer has put in a rootfs so far.
#[derive(Default)]
struct Placed(BTreeSet<PathBuf>);

impl Placed {
    /// The first path that is `path` or sorts after it.
    fn first_from(&self, path: &Path) -> Option<&PathBuf> {
        let from = (Bound::Included(path), Bound::Unbounded);
        self.0.range::<Path, _>(from).next()
    }

    /// Whether the layer put something at `path` or below it.
    fn holds(&self, path: &Path) -> bool {
        // Paths sort by their names: those below `path` come right after it.
        self.first_from(path).is_some_and(|p| p.starts_with(path))
    }

    /// `path` is in the rootfs now, in place of what was there.
    fn put(&mut self, path: PathBuf, directory: bool) {
        while !directory
            && let Some(below) = self.first_from(&path)
            && below.starts_with(&path)
        {
            let below = below.clone();
            self.0.remove(&below);
        }
        self.0.insert(path);
    }

    /// Removes what the layers below left at `path` of the rootfs at `root`,
    /// keeping what this one put there. Its parent must come from
    /// [`directory`].
    fn white_out(&self, root: &Path, path: &Path) -> Result<()> {
        let full = root.join(path);
        if !self.holds(path) {
            return remove(&full);
        }
        match std::fs::symlink_metadata(&full)?.is_dir() {
            true => self.empty(root, path),
            false => Ok(()),
        }
    }

    /// [`Self::white_out`] of everything in directory `path`.
    fn empty(&self, root: &Path, path: &Path) -> Result<()> {
        for e in std::fs::read_dir(root.join(path))? {
            self.white_out(root, &path.join(e?.file_name()))?;
        }
        Ok(())
    }
}

/// Apply one OCI layer onto `root`, honouring whiteouts (`.wh.<name>` deletes
/// `<name>`, `.wh..wh..opq` empties the directory). They act on the layers
/// below only, wherever this layer lists them: what it adds itself stays.
///
/// A layer is untrusted, and `root` is a directory of this host. So no
/// symlink in `root` is ever followed: an entry, whiteout or hard link that
/// goes through one is an error, and one in an entry's place is replaced. Nor
/// may it fill the disk: a file there is no room for is an error.
pub fn apply_layer(layer: impl Read, root: &Path) -> Result<()> {
    std::fs::create_dir_all(root)?;
    let mut room = Room::new(root);
    let mut placed = Placed::default();
    let mut tar = Untar::new(layer);
    tar.archive.set_preserve_permissions(true);
    tar.archive.set_overwrite(true);
    tar.archive.set_unpack_xattrs(false);
    for entry in tar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let names = names(&path)?;
        let Some((leaf, parents)) = names.split_last() else {
            continue; // The root itself.
        };
        if leaf.as_encoded_bytes() == OPAQUE.as_bytes() {
            if directory(root, parents, &path, false)?.is_some() {
                placed.empty(root, &parents.iter().collect::<PathBuf>())?;
            }
            continue;
        }
        // AUFS bookkeeping (`.wh..wh.plnk/`), not files of the image.
        if names
            .iter()
            .any(|n| n.as_encoded_bytes().starts_with(b".wh..wh."))
        {
            continue;
        }
        if leaf.as_encoded_bytes().starts_with(b".wh.") {
            let gone = leaf.to_str().and_then(|n| n.strip_prefix(".wh."));
            // One name: not empty, `.`, `..` or (on Windows) a path.
            let gone = gone
                .filter(|n| {
                    Path::new(n)
                        .components()
                        .eq([Component::Normal(n.as_ref())])
                })
                .ok_or_else(|| refused(&path, "a whiteout of no file"))?;
            if directory(root, parents, &path, false)?.is_some() {
                placed.white_out(root, &parents.iter().collect::<PathBuf>().join(gone))?;
            }
            continue;
        }
        room.take(entry.size())?;
        let dest = place(&mut entry, root, &path, parents, leaf)?;
        // Some entries (global pax headers) make nothing.
        let Ok(made) = std::fs::symlink_metadata(&dest) else {
            continue;
        };
        // Not `is_directory`: a symlink may be named `x/`.
        if made.is_dir() {
            keep_usable(&dest)?;
        }
        placed.put(names.iter().collect(), made.is_dir());
    }
    Ok(())
}

/// Whether `entry` is a directory. (Before ustar, a trailing slash said so.)
fn is_directory(entry: &tar::Entry<'_, impl Read>) -> bool {
    entry.header().entry_type().is_dir() || entry.path_bytes().ends_with(b"/")
}

/// Lets this user go on using directory `dir` of a rootfs, whatever its mode
/// in the image. A distribution's `/usr/bin` may be `0555`: for anyone but
/// root, the files in it could then neither be unpacked nor, later, deleted
/// with the cache entry.
fn keep_usable(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let m = std::fs::symlink_metadata(dir)?;
        let mode = m.mode() & 0o7777;
        // Root made it: no mode is in its way.
        if m.uid() != 0 && mode & 0o700 != 0o700 {
            std::fs::set_permissions(dir, PermissionsExt::from_mode(mode | 0o700))?;
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Puts `entry` at `parents`/`leaf` below `root`, following no symlink, and
/// returns where that is.
fn place(
    entry: &mut tar::Entry<'_, impl Read>,
    root: &Path,
    path: &Path,
    parents: &[&OsStr],
    leaf: &OsStr,
) -> Result<PathBuf> {
    // Found before anything is made or removed.
    let link = match entry.header().entry_type().is_hard_link() {
        true => Some(link_target(entry, root, path)?),
        false => None,
    };
    let dest = directory(root, parents, path, true)?
        .expect("made where missing")
        .join(leaf);
    // A directory over a directory keeps what is in it.
    if !is_directory(entry) || !std::fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) {
        remove(&dest)?;
    }
    match link {
        Some(target) => std::fs::hard_link(target, &dest)?,
        None => {
            entry.unpack(&dest)?;
        }
    }
    Ok(dest)
}

/// Unpacks an untrusted plain tar (a build context, not an image layer: a
/// `.wh.` name is an ordinary file) into `root`.
///
/// As in [`apply_layer`] no symlink is ever followed. A symlink that leads
/// out of the tree (an absolute one, or too many `..`) is an error, and so is
/// an entry that is no file, directory or link, or a file there is no room for.
pub fn unpack_tree(tree: impl Read, root: &Path) -> Result<()> {
    std::fs::create_dir_all(root)?;
    let mut room = Room::new(root);
    let mut tar = Untar::new(tree);
    tar.archive.set_preserve_permissions(true);
    tar.archive.set_overwrite(true);
    tar.archive.set_unpack_xattrs(false);
    let mut dirs = Vec::new();
    for entry in tar.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let names = names(&path)?;
        let Some((leaf, parents)) = names.split_last() else {
            continue; // The root itself.
        };
        if is_directory(&entry) {
            directory(root, &names, &path, true)?;
            // Its mode goes on last: it may not let its files be written.
            dirs.push((path, entry));
            continue;
        }
        if kind.is_symlink() {
            let to = entry.link_name()?.unwrap_or_default();
            if !stays_inside(parents.len(), &to) {
                return Err(refused(&path, "a symlink that leads out of the tree"));
            }
        } else if !(kind.is_file()
            || kind.is_contiguous()
            || kind.is_gnu_sparse()
            || kind.is_hard_link())
        {
            return Err(refused(&path, "not a file, a directory or a link"));
        }
        room.take(entry.size())?;
        place(&mut entry, root, &path, parents, leaf)?;
    }
    // Deepest first, so a mode never hides a directory still to be done.
    dirs.sort_by(|(a, _), (b, _)| b.cmp(a));
    for (path, mut entry) in dirs {
        let names = names(&path)?;
        // Looked up again: a later entry may have taken its place.
        if let Some(dir) = directory(root, &names, &path, false)? {
            entry.unpack(&dir)?;
        }
    }
    Ok(())
}

/// Whether symlink target `to`, read from a directory `depth` levels below
/// the root, names something below the root. A `..` may only come first: after
/// a name it would start from wherever that name leads, if it is a symlink.
fn stays_inside(depth: usize, to: &Path) -> bool {
    let names = to.components().filter(|c| *c != Component::CurDir);
    let up = names
        .clone()
        .take_while(|c| *c == Component::ParentDir)
        .count();
    up <= depth && names.skip(up).all(|c| matches!(c, Component::Normal(_)))
}

/// The file of the rootfs that hard link `entry`, at `path`, names.
fn link_target(entry: &tar::Entry<'_, impl Read>, root: &Path, path: &Path) -> Result<PathBuf> {
    let no_file = || refused(path, "a hard link to no file of the image");
    let to = entry.link_name()?.ok_or_else(no_file)?;
    let names = names(&to).map_err(|_| no_file())?;
    let (leaf, parents) = names.split_last().ok_or_else(no_file)?;
    let target = directory(root, parents, path, false)?
        .ok_or_else(no_file)?
        .join(leaf);
    match present(std::fs::symlink_metadata(&target))? {
        // `hard_link` links a symlink itself on Unix only.
        Some(m) if !m.is_dir() && (cfg!(unix) || !m.is_symlink()) => Ok(target),
        _ => Err(no_file()),
    }
}

/// Unpack a list of (possibly gzip or zstd compressed) layer files, bottom first.
pub fn unpack_layers(layers: &[PathBuf], root: &Path) -> Result<()> {
    std::fs::create_dir_all(root)?;
    for l in layers {
        let f = BufReader::with_capacity(1 << 20, std::fs::File::open(l)?);
        apply_layer(decompressed(f)?, root)?;
    }
    Ok(())
}

/// Pull a rootfs image for `linux/<arch>` and unpack it into the cache
/// (`~/.cua/images/rootfs/<manifest-hex>`); returns the directory.
pub async fn pull(
    client: &RegistryClient,
    cache: &ImageCache,
    reference: &str,
    arch: &str,
) -> Result<PathBuf> {
    let (pinned, manifest, digest) = client.resolve_platform(reference, arch).await?;
    let dest = cache.rootfs_dir(&digest)?;
    let lock_path = sibling_path(&dest, "lock")?;
    let _lock = loop {
        if reuse(&dest)? {
            return Ok(dest);
        }
        if let Some(lock) =
            CacheLock::acquire(&lock_path, || is_complete(&dest), LOCK_STALE).await?
        {
            break lock;
        }
    };
    if reuse(&dest)? {
        return Ok(dest);
    }
    // Layers plus the unpacked tree (about twice the compressed size).
    let expected = total_size(&manifest.layers).saturating_mul(3);
    cua_vmm::disk::ensure_space(cache.root(), expected, &format!("pull {reference}"))
        .map_err(cua_vmm::VmmError::from)?;
    let mut files = Vec::new();
    for layer in &manifest.layers {
        if !is_container_layer(&layer.media_type) {
            return Err(ImageError::WrongFormat {
                reference: reference.into(),
                expected: "container rootfs",
                detail: format!("layer media type {}", layer.media_type),
            });
        }
        let blob = cache.blob_path(&layer.digest)?;
        if !cache.has_intact_blob(layer).await? {
            client.blob_to_file(&pinned, layer, &blob).await?;
        }
        files.push(blob);
    }
    let d = dest.clone();
    let dig = digest.clone();
    tokio::task::spawn_blocking(move || unpack_staged(&files, &d, &dig))
        .await
        .map_err(|e| ImageError::Registry(e.to_string()))??;
    cache.record_ref(reference, &digest)?;
    Ok(dest)
}

/// Removes a staging directory on drop unless disarmed after rename.
struct StageGuard(Option<PathBuf>);

impl StageGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StageGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = remove(&dir);
        }
    }
}

fn sibling_path(dest: &Path, suffix: &str) -> Result<PathBuf> {
    let name = dest
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| ImageError::Registry("rootfs cache path has no name".into()))?;
    Ok(dest.with_file_name(format!(".{name}.{suffix}")))
}

fn unique_suffix() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    format!("{pid}-{seq}-{nanos:016x}")
}

fn create_staging_dir(dest: &Path) -> Result<PathBuf> {
    let parent = dest
        .parent()
        .ok_or_else(|| ImageError::Registry("rootfs cache path has no parent".into()))?;
    std::fs::create_dir_all(parent)?;
    for _ in 0..64 {
        let stage = sibling_path(dest, &format!("unpack-{}", unique_suffix()))?;
        match std::fs::create_dir(&stage) {
            Ok(()) => return Ok(stage),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(std::io::Error::new(
        ErrorKind::AlreadyExists,
        "could not allocate a unique rootfs staging directory",
    )
    .into())
}

/// Unpacks `files` into a fresh sibling staging directory, writes `.last-used`
/// and `.complete`, and atomically moves it into place at `dest`. Cleans up
/// the staging directory on any error or when another caller already completed
/// `dest`, and replaces any partial non-complete `dest` without following a
/// symlink at `dest`.
fn unpack_staged(files: &[PathBuf], dest: &Path, digest: &str) -> Result<()> {
    let stage = create_staging_dir(dest)?;
    let mut guard = StageGuard(Some(stage.clone()));
    unpack_layers(files, &stage)?;
    write_marker(&stage.join(cua_vmm::disk::LAST_USED), b"")?;
    write_marker(&stage.join(COMPLETE), digest.as_bytes())?;
    if is_complete(dest) {
        mark_used(dest)?;
        return Ok(());
    }
    match std::fs::rename(&stage, dest) {
        Ok(()) => {
            guard.disarm();
            Ok(())
        }
        Err(_) if is_complete(dest) => {
            mark_used(dest)?;
            Ok(())
        }
        Err(first_err) => {
            if present(std::fs::symlink_metadata(dest))?.is_none() {
                return Err(first_err.into());
            }
            if is_complete(dest) {
                mark_used(dest)?;
                return Ok(());
            }
            remove(dest)?;
            match std::fs::rename(&stage, dest) {
                Ok(()) => {
                    guard.disarm();
                    Ok(())
                }
                Err(_) if is_complete(dest) => {
                    mark_used(dest)?;
                    Ok(())
                }
                Err(e) => Err(e.into()),
            }
        }
    }
}

/// Whether `dir` is a directory itself (not a symlink) holding a regular
/// `.complete` marker file.
fn is_complete(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) && is_file(&dir.join(COMPLETE))
}

/// Whether unpacked rootfs `dir` is here to use, marked as used. Looked at
/// again after the mark: a cache cleanup moves an entry away before it looks
/// at its mark once more, so one of the two sees the other.
fn reuse(dir: &Path) -> Result<bool> {
    if !is_complete(dir) {
        return Ok(false);
    }
    match mark_used(dir) {
        Err(ImageError::Io(e)) if e.kind() == ErrorKind::NotFound => return Ok(false),
        r => r?,
    }
    Ok(is_complete(dir))
}

/// Whether `path` is a file itself, not a symlink to one.
fn is_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// Writes a file of the cache's own into an unpacked rootfs, in place of what
/// the image has there: written through a symlink, it would overwrite a file
/// of this host.
fn write_marker(path: &Path, data: &[u8]) -> Result<()> {
    remove(path)?;
    Ok(std::fs::File::create_new(path)?.write_all(data)?)
}

/// [`cua_vmm::disk::mark_used`] for unpacked rootfs `dir`.
fn mark_used(dir: &Path) -> Result<()> {
    let marker = dir.join(cua_vmm::disk::LAST_USED);
    if !is_file(&marker) {
        write_marker(&marker, b"")?;
    }
    cua_vmm::disk::mark_used(dir);
    Ok(())
}

/// The run config (`Entrypoint`, `Cmd`, `Env`, `WorkingDir`, `User`) in an
/// OCI image config blob.
pub fn run_config(config_json: &[u8]) -> Result<cua_vmm::OciRunConfig> {
    let v: serde_json::Value = serde_json::from_slice(config_json)
        .map_err(|e| ImageError::Registry(format!("image config: {e}")))?;
    let c = &v["config"];
    let strings = |k: &str| -> Vec<String> {
        c[k].as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let text = |k: &str| c[k].as_str().map(String::from).filter(|s| !s.is_empty());
    Ok(cua_vmm::OciRunConfig {
        entrypoint: strings("Entrypoint"),
        cmd: strings("Cmd"),
        env: strings("Env"),
        working_dir: text("WorkingDir"),
        user: text("User"),
    })
}

/// Pulls a rootfs image's layer blobs (into the blob cache, not unpacked)
/// and its run config: what the microVM backend builds its root filesystem
/// from.
pub async fn pull_layers(
    client: &RegistryClient,
    cache: &ImageCache,
    reference: &str,
    arch: &str,
) -> Result<cua_vmm::RootfsLayers> {
    let (pinned, manifest, digest) = client.resolve_platform(reference, arch).await?;
    let config = match &manifest.config {
        Some(d) => run_config(&client.blob_bytes(&pinned, d).await?)?,
        None => cua_vmm::OciRunConfig::default(),
    };
    let files = fetch_layers(client, cache, reference, &pinned, &manifest, false).await?;
    cache.record_ref(reference, &digest)?;
    Ok(cua_vmm::RootfsLayers {
        digest,
        layers: files,
        config,
    })
}

/// Downloads the layer blobs of `manifest` that the cache lacks (checking
/// the disk first, reporting progress) and returns their files, bottom
/// first. With `verify`, the content of those it has is checked too, which
/// reads them whole.
async fn fetch_layers(
    client: &RegistryClient,
    cache: &ImageCache,
    reference: &str,
    pinned: &str,
    manifest: &crate::manifest::ImageManifest,
    verify: bool,
) -> Result<Vec<PathBuf>> {
    let layers = manifest.layers.iter();
    let missing = total_size(layers.filter(|l| !cache.has_blob(l)));
    if missing > 0 {
        cua_vmm::disk::ensure_space(cache.root(), missing, &format!("pull {reference}"))
            .map_err(cua_vmm::VmmError::from)?;
    }
    let total = total_size(&manifest.layers).max(1);
    let mut done = 0u64;
    let mut files = Vec::new();
    for layer in &manifest.layers {
        if !is_container_layer(&layer.media_type) {
            return Err(ImageError::WrongFormat {
                reference: reference.into(),
                expected: "container rootfs",
                detail: format!("layer media type {}", layer.media_type),
            });
        }
        let blob = cache.blob_path(&layer.digest)?;
        let here = match verify {
            true => cache.has_intact_blob(layer).await?,
            false => cache.reuse_blob(layer),
        };
        if !here {
            cua_vmm::progress::report(
                cua_vmm::progress::Progress::phase(cua_vmm::progress::Phase::Pulling)
                    .fraction(done as f64 / total as f64)
                    .detail(reference),
            );
            client.blob_to_file(pinned, layer, &blob).await?;
        }
        done = done.saturating_add(layer.size);
        files.push(blob);
    }
    Ok(files)
}

/// `reference` as a runtime's image store names it: registry, repository
/// and tag (or digest), the registry spelled out (`alpine` is
/// `docker.io/library/alpine:latest`).
pub fn image_name(reference: &str) -> Result<String> {
    let r = crate::registry::parse_ref(reference)?;
    Ok(r.whole())
}

/// One regular file of an archive.
fn add_bytes<W: Write>(b: &mut tar::Builder<W>, name: &str, bytes: &[u8]) -> Result<()> {
    let mut h = tar::Header::new_gnu();
    h.set_size(bytes.len() as u64);
    h.set_mode(0o644);
    h.set_entry_type(tar::EntryType::Regular);
    b.append_data(&mut h, name, bytes)?;
    Ok(())
}

/// Pulls `reference` (the layers into the blob cache, as [`pull_layers`])
/// and writes it to `out` as an OCI image layout archive: `oci-layout`,
/// `index.json` naming the platform manifest as [`image_name`] says, and
/// every blob (manifest, config, layers) byte for byte as the registry
/// served it, so each digest holds. Returns the platform manifest's digest.
/// `out` is written whole or not at all.
pub async fn pull_oci_archive(
    client: &RegistryClient,
    cache: &ImageCache,
    reference: &str,
    arch: &str,
    out: &Path,
) -> Result<String> {
    let (pinned, manifest, digest) = client.resolve_platform(reference, arch).await?;
    let (raw_manifest, raw_digest) = client.manifest_bytes(&pinned).await?;
    if raw_digest != digest {
        return Err(ImageError::Registry(format!(
            "{reference}: the registry served manifest {raw_digest}, not {digest}"
        )));
    }
    let config_desc = manifest
        .config
        .clone()
        .ok_or_else(|| ImageError::Registry(format!("{reference}: the manifest has no config")))?;
    let config = client.blob_bytes(&pinned, &config_desc).await?;
    // Damaged ones would be refused by whoever loads the archive, each time.
    let layers = fetch_layers(client, cache, reference, &pinned, &manifest, true).await?;
    cache.record_ref(reference, &digest)?;
    let name = image_name(reference)?;
    let tag = crate::registry::parse_ref(reference)?
        .tag()
        .map(str::to_string);
    let media_type = if manifest.media_type.is_empty() {
        crate::media_types::OCI_MANIFEST.to_string()
    } else {
        manifest.media_type.clone()
    };
    let mut annotations = serde_json::Map::new();
    annotations.insert("io.containerd.image.name".into(), name.into());
    if let Some(t) = tag {
        annotations.insert("org.opencontainers.image.ref.name".into(), t.into());
    }
    let index = serde_json::json!({
        "schemaVersion": 2,
        "manifests": [{
            "mediaType": media_type,
            "digest": digest,
            "size": raw_manifest.len(),
            "annotations": annotations,
        }]
    });
    let total = total_size(&manifest.layers);
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)?;
        cua_vmm::disk::ensure_space(dir, total, &format!("pack {reference}"))
            .map_err(cua_vmm::VmmError::from)?;
    }
    let partial = out.with_extension("partial");
    let blob_name = |d: &str| -> Result<String> {
        Ok(format!(
            "blobs/sha256/{}",
            cache
                .blob_path(d)?
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
        ))
    };
    let result = (|| -> Result<()> {
        let mut b = tar::Builder::new(std::io::BufWriter::with_capacity(
            1 << 20,
            std::fs::File::create(&partial)?,
        ));
        add_bytes(&mut b, "oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
        add_bytes(&mut b, "index.json", &serde_json::to_vec(&index)?)?;
        add_bytes(&mut b, &blob_name(&digest)?, &raw_manifest)?;
        add_bytes(&mut b, &blob_name(&config_desc.digest)?, &config)?;
        for (desc, file) in manifest.layers.iter().zip(&layers) {
            let mut f = std::fs::File::open(file)?;
            let mut h = tar::Header::new_gnu();
            h.set_size(f.metadata()?.len());
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            b.append_data(&mut h, blob_name(&desc.digest)?, &mut f)?;
        }
        b.into_inner()?.into_inner().map_err(|e| e.into_error())?;
        std::fs::rename(&partial, out)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    result?;
    Ok(digest)
}

/// [`cua_vmm::RootfsResolver`] over the image cache (microVM rootfs
/// images).
#[derive(Clone, Default)]
pub struct RootfsLayerResolver {
    pub client: RegistryClient,
    pub cache: ImageCache,
}

impl RootfsLayerResolver {
    pub fn shared() -> std::sync::Arc<dyn cua_vmm::RootfsResolver> {
        std::sync::Arc::new(Self::default())
    }
}

#[async_trait::async_trait]
impl cua_vmm::RootfsResolver for RootfsLayerResolver {
    async fn resolve_rootfs(
        &self,
        reference: &str,
        arch: cua_vmm::Arch,
        creds: Option<&cua_vmm::RegistryCredentials>,
    ) -> cua_vmm::Result<cua_vmm::RootfsLayers> {
        let scoped;
        let client = match creds {
            Some(c) => {
                scoped = RegistryClient::with_credentials(c, reference);
                &scoped
            }
            None => &self.client,
        };
        Ok(pull_layers(client, &self.cache, reference, arch.oci()).await?)
    }

    async fn pull_oci_archive(
        &self,
        reference: &str,
        arch: cua_vmm::Arch,
        creds: Option<&cua_vmm::RegistryCredentials>,
        out: &Path,
    ) -> cua_vmm::Result<String> {
        let scoped;
        let client = match creds {
            Some(c) => {
                scoped = RegistryClient::with_credentials(c, reference);
                &scoped
            }
            None => &self.client,
        };
        Ok(pull_oci_archive(client, &self.cache, reference, arch.oci(), out).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (path, data) in entries {
            let mut h = tar::Header::new_gnu();
            match data {
                Some(d) => {
                    h.set_entry_type(tar::EntryType::Regular);
                    h.set_size(d.len() as u64);
                    h.set_mode(0o644);
                    b.append_data(&mut h, path, *d).unwrap();
                }
                None => {
                    h.set_entry_type(tar::EntryType::Directory);
                    h.set_size(0);
                    h.set_mode(0o755);
                    b.append_data(&mut h, path, std::io::empty()).unwrap();
                }
            }
        }
        b.into_inner().unwrap()
    }

    #[test]
    fn layers_apply_with_whiteouts_and_opaque_dirs() {
        let d = tempfile::tempdir().unwrap();
        let l1 = d.path().join("l1.tar");
        let l2 = d.path().join("l2.tar.gz");
        std::fs::write(
            &l1,
            layer(&[
                ("etc/", None),
                ("etc/keep", Some(b"k")),
                ("etc/gone", Some(b"g")),
                ("var/", None),
                ("var/cache/", None),
                ("var/cache/a", Some(b"a")),
            ]),
        )
        .unwrap();
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&layer(&[
            ("etc/.wh.gone", Some(b"")),
            ("var/cache/.wh..wh..opq", Some(b"")),
            ("var/cache/b", Some(b"b")),
            ("etc/new", Some(b"n")),
        ]))
        .unwrap();
        std::fs::write(&l2, gz.finish().unwrap()).unwrap();
        let root = d.path().join("root");
        unpack_layers(&[l1, l2], &root).unwrap();
        assert!(root.join("etc/keep").exists());
        assert!(!root.join("etc/gone").exists());
        assert!(root.join("etc/new").exists());
        assert!(!root.join("var/cache/a").exists());
        assert_eq!(std::fs::read(root.join("var/cache/b")).unwrap(), b"b");
    }

    /// A layer may be several gzip members (eStargz starts one per file).
    #[test]
    fn every_gzip_member_of_a_layer_is_unpacked() {
        let d = tempfile::tempdir().unwrap();
        let tar = layer(&[("a", Some(b"a")), ("b", Some(b"b"))]);
        let gz = |part: &[u8]| {
            let mut w = GzEncoder::new(Vec::new(), Compression::default());
            w.write_all(part).unwrap();
            w.finish().unwrap()
        };
        // The header and the block of `a`, then the rest.
        let blob = [gz(&tar[..1024]), gz(&tar[1024..])].concat();
        let l = d.path().join("l.tar.gz");
        std::fs::write(&l, blob).unwrap();
        let root = d.path().join("root");
        unpack_layers(&[l], &root).unwrap();
        assert_eq!(std::fs::read(root.join("a")).unwrap(), b"a");
        assert_eq!(std::fs::read(root.join("b")).unwrap(), b"b");
    }

    /// Whiteouts hide what the layers below have, wherever a layer lists them.
    #[test]
    fn a_whiteout_keeps_what_its_own_layer_adds() {
        let below = layer(&[
            ("d/", None),
            ("d/old", Some(b"old")),
            ("d/both", Some(b"old")),
            ("d/sub/", None),
            ("d/sub/old", Some(b"old")),
            ("f", Some(b"old")),
            ("gone", Some(b"old")),
        ]);
        let own: [(&str, Option<&[u8]>); 5] = [
            ("d/", None),
            ("d/both", Some(b"new")),
            ("d/sub/new", Some(b"new")),
            ("d-other", Some(b"new")),
            ("f", Some(b"new")),
        ];
        let empty = Some(&b""[..]);
        let opaque = [("d/.wh..wh..opq", empty), (".wh.f", empty)];
        let named = [(".wh.d", empty), (".wh.f", empty)];
        for whiteouts in [opaque, named] {
            for last in [false, true] {
                let mut entries = own.to_vec();
                let at = if last { entries.len() } else { 0 };
                entries.splice(at..at, whiteouts);
                entries.push((".wh.gone", empty));
                let what = format!("{} last={last}", whiteouts[0].0);
                let d = tempfile::tempdir().unwrap();
                apply_layer(&below[..], d.path()).unwrap();
                apply_layer(&layer(&entries)[..], d.path()).unwrap();
                let read = |p: &str| std::fs::read(d.path().join(p)).ok();
                for p in ["d/both", "d/sub/new", "d-other", "f"] {
                    assert_eq!(read(p).as_deref(), Some(&b"new"[..]), "{what}: {p}");
                }
                for p in ["d/old", "d/sub/old", "gone"] {
                    assert_eq!(read(p), None, "{what}: {p}");
                }
            }
        }
    }

    /// Fedora's `/usr/bin` is `0555`: its files, and those of later layers,
    /// are unpacked by a user who is not root, who can delete them again.
    #[cfg(unix)]
    #[test]
    fn files_go_into_a_directory_the_image_makes_read_only() {
        let read_only = |file: &str| {
            let mut b = tar::Builder::new(Vec::new());
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Directory);
            h.set_mode(0o555);
            h.set_size(0);
            b.append_data(&mut h, "bin/", std::io::empty()).unwrap();
            let mut h = tar::Header::new_gnu();
            h.set_mode(0o555);
            h.set_size(1);
            b.append_data(&mut h, format!("bin/{file}"), &b"x"[..])
                .unwrap();
            b.into_inner().unwrap()
        };
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        for file in ["a", "b"] {
            apply_layer(&read_only(file)[..], &root).unwrap();
        }
        assert!(root.join("bin/a").exists() && root.join("bin/b").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Read whole into memory, a long name of zeros takes gigabytes from a
    /// layer of a few KiB.
    #[test]
    fn a_name_of_any_size_is_not_read_into_memory() {
        const HUGE: u64 = 256 << 20;
        struct Counted<R>(R, std::rc::Rc<std::cell::Cell<u64>>);
        impl<R: Read> Read for Counted<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.read(buf)?;
                self.1.set(self.1.get() + n as u64);
                Ok(n)
            }
        }
        for kind in [
            tar::EntryType::GNULongName,
            tar::EntryType::GNULongLink,
            tar::EntryType::XHeader,
        ] {
            // After an entry that nothing reads, which does not count.
            let mut skipped = tar::Header::new_gnu();
            skipped.set_path("a/.wh.b").unwrap();
            skipped.set_size(16 << 20);
            skipped.set_cksum();
            let mut h = tar::Header::new_gnu();
            h.set_path("long").unwrap();
            h.set_entry_type(kind);
            h.set_size(HUGE);
            h.set_cksum();
            for tree in [false, true] {
                let read = std::rc::Rc::default();
                let start = if tree { 0 } else { 512 + (16 << 20) };
                let first = skipped.as_bytes().chain(std::io::repeat(b'x')).take(start);
                let tar = first
                    .chain(&h.as_bytes()[..])
                    .chain(std::io::repeat(b'a').take(HUGE));
                let tar = Counted(tar, std::rc::Rc::clone(&read));
                let d = tempfile::tempdir().unwrap();
                let e = match tree {
                    true => unpack_tree(tar, d.path()),
                    false => apply_layer(tar, d.path()),
                };
                let e = e.unwrap_err().to_string();
                let read = read.get() - start;
                assert!(read < 16 << 20, "{kind:?}: {read} bytes");
                assert!(e.contains("headers are too large"), "{kind:?}: {e}");
            }
        }
    }

    /// A sparse file of a few hundred bytes may stand for any size, which the
    /// unpacking would write out as zeros: refused before it fills the disk.
    #[test]
    fn a_file_there_is_no_room_for_is_refused() {
        const HUGE: u64 = 1 << 60;
        let entry = |sparse: bool| {
            let mut h = tar::Header::new_gnu();
            h.set_path("zeros").unwrap();
            h.set_mode(0o644);
            h.set_size(if sparse { 0 } else { HUGE });
            if sparse {
                h.set_entry_type(tar::EntryType::GNUSparse);
                let g = h.as_gnu_mut().unwrap();
                g.realsize[..].copy_from_slice(b"\x80\0\0\0\x10\0\0\0\0\0\0\0");
                // One block of no bytes, at the end.
                g.sparse[0]
                    .offset
                    .copy_from_slice(b"\x80\0\0\0\x10\0\0\0\0\0\0\0");
                g.sparse[0].numbytes.copy_from_slice(b"00000000000\0");
            }
            h.set_cksum();
            let mut tar = h.as_bytes().to_vec();
            tar.extend([0u8; 1024]);
            tar
        };
        for (name, sparse) in [("plain", false), ("sparse", true)] {
            let tar = entry(sparse);
            let d = tempfile::tempdir().unwrap();
            for (i, r) in [
                apply_layer(&tar[..], &d.path().join("0")),
                unpack_tree(&tar[..], &d.path().join("1")),
            ]
            .into_iter()
            .enumerate()
            {
                let e = r.unwrap_err();
                assert!(
                    matches!(e, ImageError::Vmm(cua_vmm::VmmError::InsufficientDisk(_))),
                    "{name}: {e:?}"
                );
                assert!(!d.path().join(i.to_string()).join("zeros").exists());
            }
        }
    }

    #[test]
    fn a_zstd_layer_unpacks_like_a_gzip_one() {
        let d = tempfile::tempdir().unwrap();
        let tar_bytes = layer(&[
            ("etc/a", Some(b"zstd layer")),
            ("bin/", None),
            ("bin/b", Some(b"b")),
        ]);
        let z = d.path().join("z.tar.zst");
        std::fs::write(&z, zstd::stream::encode_all(&tar_bytes[..], 3).unwrap()).unwrap();
        let g = d.path().join("g.tar.gz");
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&layer(&[("etc/c", Some(b"gzip layer"))]))
            .unwrap();
        std::fs::write(&g, gz.finish().unwrap()).unwrap();
        let root = d.path().join("root");
        // A gzip layer under a zstd one (and the other way round) in one image.
        unpack_layers(&[g, z], &root).unwrap();
        assert_eq!(std::fs::read(root.join("etc/a")).unwrap(), b"zstd layer");
        assert_eq!(std::fs::read(root.join("etc/c")).unwrap(), b"gzip layer");
        assert_eq!(std::fs::read(root.join("bin/b")).unwrap(), b"b");
    }

    #[test]
    fn traversal_is_rejected() {
        let d = tempfile::tempdir().unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(1);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        // tar::Builder refuses `..` in append_data paths, so write the name raw.
        h.as_gnu_mut().unwrap().name[..9].copy_from_slice(b"../escape");
        h.set_cksum();
        b.append(&h, &b"x"[..]).unwrap();
        let bytes = b.into_inner().unwrap();
        assert!(apply_layer(&bytes[..], &d.path().join("r")).is_err());
        assert!(!d.path().join("escape").exists());
    }

    /// One entry: its path, type, link target and contents, as given (the
    /// builder would refuse some of them).
    type Raw<'a> = (&'a str, tar::EntryType, &'a str, &'a [u8]);

    fn raw_layer(entries: &[Raw]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (path, kind, to, data) in entries {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(*kind);
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            let g = h.as_gnu_mut().unwrap();
            g.name[..path.len()].copy_from_slice(path.as_bytes());
            g.linkname[..to.len()].copy_from_slice(to.as_bytes());
            h.set_cksum();
            b.append(&h, *data).unwrap();
        }
        b.into_inner().unwrap()
    }

    const FILE: tar::EntryType = tar::EntryType::Regular;
    const DIR: tar::EntryType = tar::EntryType::Directory;
    #[cfg(unix)]
    const SYMLINK: tar::EntryType = tar::EntryType::Symlink;
    const HARDLINK: tar::EntryType = tar::EntryType::Link;

    /// A host directory with `secret` and `sub/secret`, beside an empty
    /// rootfs. Short paths: a tar header holds 100 bytes.
    #[cfg(unix)]
    struct Host(tempfile::TempDir);

    #[cfg(unix)]
    impl Host {
        fn new() -> Self {
            let d = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
            std::fs::create_dir_all(d.path().join("host/sub")).unwrap();
            for f in ["host/secret", "host/sub/secret"] {
                std::fs::write(d.path().join(f), b"secret").unwrap();
            }
            Self(d)
        }

        fn dir(&self) -> PathBuf {
            self.0.path().join("host")
        }

        fn root(&self) -> PathBuf {
            self.0.path().join("root")
        }

        /// Its two files are there, whole, and nothing else.
        #[track_caller]
        fn untouched(&self, what: &str) {
            use std::os::unix::fs::MetadataExt;
            for (dir, want) in [("", vec!["secret", "sub"]), ("sub", vec!["secret"])] {
                let dir = self.dir().join(dir);
                let mut got: Vec<_> = std::fs::read_dir(&dir)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect();
                got.sort();
                assert_eq!(got, want, "{what}");
                let secret = dir.join("secret");
                assert_eq!(std::fs::read(&secret).unwrap(), b"secret", "{what}");
                assert_eq!(secret.metadata().unwrap().nlink(), 1, "{what}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn no_entry_goes_through_a_symlink() {
        for (path, kind, to) in [
            ("link/.wh..wh..opq", FILE, ""),
            ("link/.wh.secret", FILE, ""),
            ("link/.wh.sub", FILE, ""),
            ("link/sub/.wh..wh..opq", FILE, ""),
            ("link/sub/.wh.secret", FILE, ""),
            ("./link/./.wh.secret", FILE, ""),
            ("link/pwn", FILE, ""),
            ("link/secret", FILE, ""),
            ("link/sub/pwn", FILE, ""),
            ("link/pwn", DIR, ""),
            ("link/pwn/deeper", DIR, ""),
            ("link/pwn", SYMLINK, "x"),
            ("link/pwn", HARDLINK, "own"),
            ("stolen", HARDLINK, "link/secret"),
        ] {
            // The symlink in the same layer, or in one below; to the host
            // directory by an absolute path or a relative one.
            for split in [false, true] {
                for relative in [false, true] {
                    let h = Host::new();
                    let dir = h.dir().display().to_string();
                    let entries = [
                        ("own", FILE, "", &b"own"[..]),
                        (
                            "link",
                            SYMLINK,
                            if relative { "../host" } else { &dir },
                            b"",
                        ),
                        (path, kind, to, b""),
                    ];
                    let what = format!("{path} {kind:?} split={split} relative={relative}");
                    let r = if split {
                        apply_layer(&raw_layer(&entries[..2])[..], &h.root()).unwrap();
                        apply_layer(&raw_layer(&entries[2..])[..], &h.root())
                    } else {
                        apply_layer(&raw_layer(&entries)[..], &h.root())
                    };
                    let e = r.expect_err(&what).to_string();
                    assert!(e.contains("refused archive entry"), "{what}: {e}");
                    h.untouched(&what);
                }
            }
        }
    }

    /// What takes a symlink's place, or removes it, leaves its target alone.
    #[cfg(unix)]
    #[test]
    fn a_symlink_is_replaced_and_removed_itself() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
        for (path, kind) in [
            ("link", FILE),
            ("link", DIR),
            ("link/", DIR),
            (".wh.link", FILE),
            (".wh..wh..opq", FILE),
        ] {
            for to in ["../host", "../host/secret"] {
                let h = Host::new();
                std::fs::set_permissions(h.dir(), PermissionsExt::from_mode(0o700)).unwrap();
                // In a layer of its own: a whiteout acts on those below.
                for entry in [("link", SYMLINK, to, &b""[..]), (path, kind, "", b"")] {
                    apply_layer(&raw_layer(&[entry])[..], &h.root()).unwrap();
                }
                let link = h.root().join("link");
                assert!(!link.is_symlink(), "{path}");
                assert_eq!(link.exists(), !path.starts_with(".wh."), "{path}");
                assert_eq!(link.is_dir(), kind == DIR, "{path}");
                h.untouched(path);
                assert_eq!(mode(&h.dir()), 0o700, "{path}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_tree_keeps_inner_symlinks_and_refuses_the_rest() {
        use std::os::unix::fs::PermissionsExt;
        let h = Host::new();
        let abs = h.dir().join("secret").display().to_string();
        let fifo = tar::EntryType::Fifo;
        for (path, kind, to) in [
            (".done", SYMLINK, abs.as_str()),
            ("d/link", SYMLINK, "../../host/secret"),
            ("up", SYMLINK, "d/../../host/secret"),
            ("pipe", fifo, ""),
            ("../pwn", FILE, ""),
            ("stolen", HARDLINK, "../host/secret"),
        ] {
            let e = unpack_tree(&raw_layer(&[(path, kind, to, b"")])[..], &h.root())
                .expect_err(path)
                .to_string();
            assert!(e.contains("refused"), "{path}: {e}");
            h.untouched(path);
        }
        // Through a symlink of the tree itself, even one that stays inside.
        let through = raw_layer(&[
            ("a/f", FILE, "", b"f"),
            ("l", SYMLINK, "a", b""),
            ("l/f", FILE, "", b"g"),
        ]);
        assert!(unpack_tree(&through[..], &h.root()).is_err());

        let root = h.0.path().join("ok");
        let mut b = tar::Builder::new(Vec::new());
        for (path, kind, mode, to) in [
            ("ro", DIR, 0o555, ""),
            ("ro/.wh.f", FILE, 0o640, ""),
            ("ro/l", SYMLINK, 0o777, "./../ro/.wh.f"),
        ] {
            let mut e = tar::Header::new_gnu();
            e.set_entry_type(kind);
            e.set_size(0);
            e.set_mode(mode);
            if to.is_empty() {
                b.append_data(&mut e, path, std::io::empty()).unwrap();
            } else {
                b.append_link(&mut e, path, to).unwrap();
            }
        }
        unpack_tree(&b.into_inner().unwrap()[..], &root).unwrap();
        let mode = |p: &str| root.join(p).metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!((mode("ro"), mode("ro/l")), (0o555, 0o640));
        // So the temporary directory can be removed.
        std::fs::set_permissions(root.join("ro"), PermissionsExt::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_whiteout_removes_only_what_it_names() {
        // `.` is the directory itself, `..` the one above.
        for path in [
            "d/.wh.", "d/.wh..", "d/.wh...", ".wh...", "../.wh.x", "/.wh.x",
        ] {
            let d = tempfile::tempdir().unwrap();
            let root = d.path().join("root");
            std::fs::write(d.path().join("x"), b"x").unwrap();
            apply_layer(&layer(&[("d/", None), ("d/f", Some(b"f"))])[..], &root).unwrap();
            let r = apply_layer(&raw_layer(&[(path, FILE, "", b"")])[..], &root);
            assert!(r.is_err(), "{path}");
            assert!(root.join("d/f").exists(), "{path}");
            assert!(d.path().join("x").exists(), "{path}");
        }
        // Nothing to remove, and AUFS bookkeeping.
        let d = tempfile::tempdir().unwrap();
        for path in [
            "no/such/.wh.f",
            "no/.wh..wh..opq",
            ".wh..wh.plnk",
            ".wh..wh.orph/f",
        ] {
            apply_layer(&raw_layer(&[(path, FILE, "", b"")])[..], d.path()).unwrap();
        }
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 0);
    }

    #[test]
    fn hard_links_stay_in_the_rootfs() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("root");
        std::fs::write(d.path().join("secret"), b"secret").unwrap();
        let secret = d.path().join("secret").display().to_string();
        let long = secret.len() > 100;
        for to in [
            "../secret",
            "none",
            "d",
            "",
            if long { "/x" } else { &secret },
        ] {
            let bytes = raw_layer(&[("d/", DIR, "", b""), ("l", HARDLINK, to, b"")]);
            assert!(apply_layer(&bytes[..], &root).is_err(), "{to}");
            assert!(!root.join("l").exists(), "{to}");
        }
        let bytes = raw_layer(&[
            ("d/f", FILE, "", b"f"),
            ("d/l", HARDLINK, "./d/f", b""),
            // Over a file, and over a directory with something in it.
            ("e/g", FILE, "", b"g"),
            ("e", HARDLINK, "d/f", b""),
        ]);
        apply_layer(&bytes[..], &root).unwrap();
        assert_eq!(std::fs::read(root.join("d/l")).unwrap(), b"f");
        assert_eq!(std::fs::read(root.join("e")).unwrap(), b"f");
    }

    /// The cache's own files in a rootfs are never written through a symlink
    /// the image put there.
    #[cfg(unix)]
    #[test]
    fn markers_are_not_written_through_a_symlink() {
        let used = cua_vmm::disk::LAST_USED;
        for to in ["../host/secret", "../host/new"] {
            let h = Host::new();
            let bytes = raw_layer(&[(COMPLETE, SYMLINK, to, b""), (used, SYMLINK, to, b"")]);
            apply_layer(&bytes[..], &h.root()).unwrap();
            assert!(!is_file(&h.root().join(COMPLETE)));
            let before = std::fs::metadata(h.dir().join("secret")).unwrap();
            mark_used(&h.root()).unwrap();
            write_marker(&h.root().join(COMPLETE), b"sha256:0").unwrap();
            h.untouched(to);
            let after = std::fs::metadata(h.dir().join("secret")).unwrap();
            assert_eq!(before.modified().unwrap(), after.modified().unwrap());
            assert!(is_file(&h.root().join(COMPLETE)) && is_file(&h.root().join(used)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn hard_link_to_a_symlink_leaf_does_not_follow_it() {
        for split in [false, true] {
            for relative in [false, true] {
                let h = Host::new();
                let abs = h.dir().join("secret").display().to_string();
                let target = if relative { "../host/secret" } else { &abs };
                let entries = [
                    ("link", SYMLINK, target, &b""[..]),
                    ("stolen", HARDLINK, "link", &b""[..]),
                ];
                let what = format!("split={split} relative={relative}");
                if split {
                    apply_layer(&raw_layer(&entries[..1])[..], &h.root()).unwrap();
                    apply_layer(&raw_layer(&entries[1..])[..], &h.root()).unwrap();
                } else {
                    apply_layer(&raw_layer(&entries)[..], &h.root()).unwrap();
                }
                let stolen = h.root().join("stolen");
                assert!(stolen.is_symlink(), "{what}");
                assert_eq!(std::fs::read_link(&stolen).unwrap(), Path::new(target));
                h.untouched(&what);
            }
        }
    }

    #[test]
    fn unpack_staged_replaces_partial_and_keeps_complete() {
        let d = tempfile::tempdir().unwrap();
        let l = d.path().join("l.tar");
        std::fs::write(&l, layer(&[("etc/ok", Some(b"ok"))])).unwrap();
        let rootfs_root = d.path().join("rootfs");
        let dest = rootfs_root.join("abc123");

        // Partial directory left without `.complete` is replaced cleanly.
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("stale"), b"old").unwrap();
        unpack_staged(std::slice::from_ref(&l), &dest, "sha256:abc123").unwrap();
        assert!(!dest.join("stale").exists());
        assert_eq!(std::fs::read(dest.join("etc/ok")).unwrap(), b"ok");
        assert_eq!(
            std::fs::read(dest.join(COMPLETE)).unwrap(),
            b"sha256:abc123"
        );
        assert!(is_file(&dest.join(cua_vmm::disk::LAST_USED)));

        // Already-complete destination is kept and staging dir is removed.
        std::fs::write(dest.join("existing"), b"keep").unwrap();
        unpack_staged(std::slice::from_ref(&l), &dest, "sha256:other").unwrap();
        assert_eq!(std::fs::read(dest.join("existing")).unwrap(), b"keep");
        assert_eq!(
            std::fs::read(dest.join(COMPLETE)).unwrap(),
            b"sha256:abc123"
        );
        let names: Vec<_> = std::fs::read_dir(&rootfs_root)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec!["abc123"]);
    }

    #[cfg(unix)]
    #[test]
    fn unpack_staged_replaces_symlink_dest_without_following() {
        let h = Host::new();
        std::fs::write(h.dir().join(COMPLETE), b"host").unwrap();
        let l = h.0.path().join("l.tar");
        std::fs::write(&l, layer(&[("etc/ok", Some(b"ok"))])).unwrap();
        let rootfs_root = h.0.path().join("rootfs");
        std::fs::create_dir_all(&rootfs_root).unwrap();
        let dest = rootfs_root.join("sym");
        std::os::unix::fs::symlink(h.dir(), &dest).unwrap();
        assert!(!is_complete(&dest));

        unpack_staged(&[l], &dest, "sha256:sym").unwrap();
        assert!(!dest.is_symlink() && is_complete(&dest));
        assert_eq!(std::fs::read(dest.join("etc/ok")).unwrap(), b"ok");
        assert_eq!(std::fs::read(h.dir().join(COMPLETE)).unwrap(), b"host");
        assert!(!h.dir().join("etc").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pull_does_not_leave_complete_marker_after_refused_layer() {
        use std::collections::HashMap;
        use std::sync::Arc;

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        struct RoomyProbe(PathBuf);
        impl cua_vmm::disk::SpaceProbe for RoomyProbe {
            fn space(&self, path: &Path) -> std::io::Result<cua_vmm::disk::Space> {
                if path.starts_with(&self.0) {
                    Ok(cua_vmm::disk::Space {
                        available: 1 << 50,
                        total: 1 << 50,
                    })
                } else {
                    cua_vmm::disk::SystemProbe.space(path)
                }
            }
        }
        struct ResetProbe;
        impl Drop for ResetProbe {
            fn drop(&mut self) {
                cua_vmm::disk::set_probe(None);
            }
        }

        let gzip = |raw: &[u8]| {
            let mut gz = GzEncoder::new(Vec::new(), Compression::default());
            gz.write_all(raw).unwrap();
            gz.finish().unwrap()
        };
        let l1 = gzip(&layer(&[
            (COMPLETE, Some(b"from-image")),
            ("etc/ok", Some(b"ok")),
        ]));
        let l2 = gzip(&raw_layer(&[
            ("link", SYMLINK, "../host", b""),
            ("link/pwn", FILE, "", b"x"),
        ]));
        let cfg = br#"{"os":"linux","architecture":"amd64","config":{}}"#.to_vec();
        let d_cfg = crate::digest::sha256_bytes(&cfg);
        let d_l1 = crate::digest::sha256_bytes(&l1);
        let d_l2 = crate::digest::sha256_bytes(&l2);
        let manifest = serde_json::to_vec(&serde_json::json!({
            "schemaVersion": 2,
            "mediaType": crate::media_types::OCI_MANIFEST,
            "config": {
                "mediaType": crate::media_types::OCI_CONFIG,
                "digest": d_cfg,
                "size": cfg.len(),
            },
            "layers": [
                {"mediaType": OCI_LAYER_GZIP, "digest": d_l1, "size": l1.len()},
                {"mediaType": OCI_LAYER_GZIP, "digest": d_l2, "size": l2.len()},
            ],
        }))
        .unwrap();
        let digest = crate::digest::sha256_bytes(&manifest);

        let mut docs: HashMap<String, (String, Vec<u8>)> = HashMap::new();
        for tag in ["1", digest.as_str()] {
            docs.insert(
                format!("/v2/bad/manifests/{tag}"),
                (crate::media_types::OCI_MANIFEST.into(), manifest.clone()),
            );
        }
        docs.insert(
            format!("/v2/bad/blobs/{d_cfg}"),
            ("application/octet-stream".into(), cfg),
        );
        docs.insert(
            format!("/v2/bad/blobs/{d_l1}"),
            ("application/octet-stream".into(), l1),
        );
        docs.insert(
            format!("/v2/bad/blobs/{d_l2}"),
            ("application/octet-stream".into(), l2),
        );
        let docs = Arc::new(docs);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("127.0.0.1:{}", listener.local_addr().unwrap().port());
        let server = tokio::spawn(async move {
            for _ in 0..100 {
                let Ok((mut s, _)) = listener.accept().await else {
                    return;
                };
                let docs = docs.clone();
                tokio::spawn(async move {
                    let mut req = Vec::new();
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        let mut buf = [0u8; 4096];
                        match s.read(&mut buf).await {
                            Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                            _ => return,
                        }
                    }
                    let req = String::from_utf8_lossy(&req).to_string();
                    let path = req.split_whitespace().nth(1).unwrap_or("");
                    let ok = ("application/json".to_string(), b"{}".to_vec());
                    let (status, (mime, body)) = match docs.get(path) {
                        Some(d) => ("200 OK", d.clone()),
                        None if path == "/v2/" => ("200 OK", ok),
                        None => ("404 Not Found", ok),
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nDocker-Content-Digest: {}\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n",
                        crate::digest::sha256_bytes(&body),
                        body.len()
                    );
                    let _ = s.write_all(head.as_bytes()).await;
                    if !req.starts_with("HEAD ") {
                        let _ = s.write_all(&body).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        cua_vmm::disk::set_probe(Some(Arc::new(RoomyProbe(tmp.path().to_path_buf()))));
        let _reset = ResetProbe;
        let cache = ImageCache::new(tmp.path().join("cache"));
        let dest = cache.rootfs_dir(&digest).unwrap();
        let host_dir = cache.root().join("rootfs/host");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::write(host_dir.join("secret"), b"secret").unwrap();

        let client = RegistryClient::new(vec![host.clone()]);
        let reference = format!("{host}/bad:1");
        for attempt in [1, 2] {
            let err = pull(&client, &cache, &reference, "amd64")
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("refused archive entry"),
                "attempt {attempt}: {err}"
            );
            assert!(!dest.exists(), "attempt {attempt}: dest must not exist");
            assert!(
                !dest.join(COMPLETE).exists(),
                "attempt {attempt}: .complete must not exist"
            );
            assert!(!host_dir.join("pwn").exists(), "attempt {attempt}");
            assert_eq!(
                std::fs::read(host_dir.join("secret")).unwrap(),
                b"secret",
                "attempt {attempt}"
            );
            let entries: Vec<_> = std::fs::read_dir(cache.root().join("rootfs"))
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(entries, vec!["host"], "attempt {attempt}: {entries:?}");
        }
        server.abort();
    }

    #[test]
    fn pack_dir_produces_config_with_cmd_env_ports() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(src.join("bin/hello"), b"#!/bin/sh\necho hi\n").unwrap();
        let cfg = RootfsConfig {
            cmd: Some(vec!["/bin/hello".into()]),
            env: vec!["A=b".into()],
            exposed_ports: vec!["8080/tcp".into()],
            ..Default::default()
        };
        let img = pack_dir(&src, "amd64", &cfg, &d.path().join("out")).unwrap();
        let c: serde_json::Value = serde_json::from_slice(&img.config).unwrap();
        assert_eq!(c["architecture"], "amd64");
        assert_eq!(c["config"]["Cmd"][0], "/bin/hello");
        assert_eq!(c["config"]["Env"][0], "A=b");
        assert!(c["config"]["ExposedPorts"].get("8080/tcp").is_some());
        let root = d.path().join("unpacked");
        unpack_layers(&[img.layers[0].1.clone()], &root).unwrap();
        assert_eq!(
            std::fs::read(root.join("bin/hello")).unwrap(),
            b"#!/bin/sh\necho hi\n"
        );
        // OCI layout export.
        let layout = d.path().join("layout");
        img.write_oci_layout(&layout).unwrap();
        assert!(layout.join("index.json").exists());
        assert!(
            layout
                .join("blobs/sha256")
                .join(&img.layers[0].0.digest[7..])
                .exists()
        );
    }

    #[test]
    fn run_config_reads_the_image_config() {
        let cfg = br#"{"architecture":"amd64","config":{"Env":["PATH=/bin","DISPLAY=:1"],
            "Cmd":["/opt/cua/desktop/entrypoint.sh"],"WorkingDir":"","User":"cua"}}"#;
        let r = run_config(cfg).unwrap();
        assert_eq!(r.cmd, ["/opt/cua/desktop/entrypoint.sh"]);
        assert!(r.entrypoint.is_empty());
        assert_eq!(r.env, ["PATH=/bin", "DISPLAY=:1"]);
        assert_eq!(r.working_dir, None);
        assert_eq!(r.user.as_deref(), Some("cua"));
        assert_eq!(run_config(b"{}").unwrap(), cua_vmm::OciRunConfig::default());
    }
}
