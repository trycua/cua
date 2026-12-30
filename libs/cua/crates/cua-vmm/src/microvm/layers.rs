//! An OCI image's layers merged into one file tree, held in memory.
//!
//! Layer contents are untrusted. Nothing is unpacked on the host: a path in
//! a layer only ever names a node of this tree, so no symlink, `..`, link
//! target or odd file name in an image can reach a host file. The image
//! writers ([`super::ext4`], [`super::rootfs`]) read the finished tree and
//! stream file contents straight from the layer blobs.
//!
//! Layers apply in order, as the OCI image spec says: a layer's whiteouts
//! remove what the layers below it hold, then its entries are added. An entry
//! that cannot be placed exactly where it says is an error, never a guess: a
//! parent that is a symlink or a file, a `..`, a NUL, a hard link to nothing.
//!
//! What an image may cost is bounded too ([`LIMITS`]): the tree is in memory
//! and a small blob can stand for a very large one, so an image past a limit
//! is an error before the memory or the disk is taken.

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::error::{Result, VmmError};

/// Longest name of one file (Linux `NAME_MAX`).
const NAME_MAX: usize = 255;
/// Longest path or symlink target, without its NUL (Linux `PATH_MAX`).
const PATH_MAX: usize = 4095;
/// Most tar entries (whiteouts included) and directories no layer lists, over
/// all the layers of an image.
const MAX_ENTRIES: u64 = 1_000_000;
/// Most paths, link targets and extended attributes of one image, all of them
/// held in memory.
pub const MAX_META_BYTES: u64 = 256 << 20;
/// Most extended attributes of one file, names and values (Linux
/// `XATTR_LIST_MAX` and `XATTR_SIZE_MAX`).
const MAX_XATTR_BYTES_PER_NODE: u64 = 64 << 10;
/// What an extended attribute counts for besides its name and value, so that
/// many empty ones are not free.
const XATTR_COST: u64 = 64;
/// Most file data one image may hold: a sparse tar entry can claim any size
/// without carrying it.
pub(super) const MAX_BYTES: u64 = 32 << 30;
/// Most bytes of tar between the contents of two entries: headers and the
/// long-name, PAX and sparse records, which the `tar` crate reads whole.
const MAX_HEADER_BYTES: u64 = 1 << 20;
/// PAX records that carry extended attributes.
const XATTR_PREFIX: &str = "SCHILY.xattr.";

/// What one image may take, over all its layers.
#[derive(Clone, Copy)]
struct Limits {
    entries: u64,
    meta: u64,
    bytes: u64,
    /// Decompressed tar, headers and skipped entries included.
    stream: u64,
}

const LIMITS: Limits = Limits {
    entries: MAX_ENTRIES,
    meta: MAX_META_BYTES,
    bytes: MAX_BYTES,
    stream: MAX_BYTES + MAX_ENTRIES * 1024,
};

/// What is left of an image's [`Limits`]. The errors complete [`bad`]'s
/// sentence.
struct Budget {
    left: Limits,
}

impl Budget {
    fn take(left: &mut u64, n: u64, what: &str) -> std::result::Result<(), String> {
        *left = left
            .checked_sub(n)
            .ok_or_else(|| format!("takes the image past the limit on {what}"))?;
        Ok(())
    }

    /// One more entry or node.
    fn entry(&mut self) -> std::result::Result<(), String> {
        Self::take(&mut self.left.entries, 1, "the number of files")
    }

    fn meta(&mut self, n: u64) -> std::result::Result<(), String> {
        Self::take(&mut self.left.meta, n, "paths and extended attributes")
    }

    fn bytes(&mut self, n: u64) -> std::result::Result<(), String> {
        Self::take(&mut self.left.bytes, n, "file data")
    }
}

/// Index of a node in a [`Tree`].
pub type NodeId = usize;
/// The root directory.
pub const ROOT: NodeId = 0;

/// What a node is.
#[derive(Debug)]
pub enum Kind {
    Dir(BTreeMap<Vec<u8>, NodeId>),
    /// Contents: entry `entry` of layer `layer`, `size` bytes.
    File {
        layer: usize,
        entry: usize,
        size: u64,
    },
    /// A file cua adds, with these contents.
    Made(Vec<u8>),
    Symlink(Vec<u8>),
    Char(u32, u32),
    Block(u32, u32),
    Fifo,
}

/// One inode. Hard links are directory entries naming the same node.
#[derive(Debug)]
pub struct Node {
    pub kind: Kind,
    /// Permission bits (with setuid, setgid and sticky).
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    /// Extended attributes, by name (`security.capability`).
    pub xattrs: Vec<(String, Vec<u8>)>,
}

impl Node {
    fn implicit_dir() -> Self {
        Node {
            kind: Kind::Dir(BTreeMap::new()),
            mode: 0o755,
            uid: 0,
            gid: 0,
            mtime: 0,
            xattrs: Vec::new(),
        }
    }
}

/// One name in the merged tree, as [`Tree::walk`] lists it.
pub struct Item {
    /// Path from the root, without a leading `/`.
    pub path: Vec<u8>,
    pub id: NodeId,
    /// The first name of this node; later ones are hard links to it.
    pub first: bool,
}

/// The merged tree.
pub struct Tree {
    layers: Vec<PathBuf>,
    /// An arena: a replaced node stays, unreachable from [`ROOT`].
    nodes: Vec<Node>,
}

/// What a layer entry adds.
enum What {
    Node(Node),
    /// A hard link to this path.
    Link(Vec<u8>),
}

impl What {
    /// Bytes held in memory besides the entry's own path.
    fn meta(&self) -> u64 {
        match self {
            What::Link(to) => to.len() as u64,
            What::Node(n) => {
                let target = match &n.kind {
                    Kind::Symlink(to) => to.len() as u64,
                    _ => 0,
                };
                target + n.xattrs.iter().map(|(k, v)| xattr_cost(k, v)).sum::<u64>()
            }
        }
    }
}

fn xattr_cost(name: &str, value: &[u8]) -> u64 {
    XATTR_COST + name.len() as u64 + value.len() as u64
}

/// Where a path leads in the tree.
enum Found {
    Node(NodeId),
    Missing,
    /// An ancestor is not a directory.
    Blocked,
}

/// Bytes of an image as text for an error message (control characters
/// escaped: they may hold terminal sequences), cut where no path goes on.
fn show(b: &[u8]) -> String {
    match b.get(..PATH_MAX) {
        Some(start) if b.len() > PATH_MAX => format!("{}...", start.escape_ascii()),
        _ => b.escape_ascii().to_string(),
    }
}

fn bad(layer: &Path, path: &[u8], why: &str) -> VmmError {
    VmmError::invalid(format!(
        "image layer {}: entry \"{}\" {why}",
        layer.file_name().unwrap_or_default().to_string_lossy(),
        show(path)
    ))
}

/// How far a layer's tar has been read, and how far it may be.
struct Gauge {
    pos: Cell<u64>,
    /// Where the next entry's contents must have begun.
    next: Cell<u64>,
    /// Where the image is past its limit.
    end: u64,
}

impl Gauge {
    /// `e` was just listed: its contents may be read, then the next headers.
    fn listed(&self, e: &mut Entry<'_>) -> Result<()> {
        let size = if e.header().entry_type().is_gnu_sparse() {
            stored_size(e)?
        } else {
            e.size()
        };
        self.next.set(
            self.pos
                .get()
                .saturating_add(size)
                .saturating_add(MAX_HEADER_BYTES),
        );
        Ok(())
    }
}

/// What the archive holds of a sparse entry, as the `tar` crate counts it
/// ([`Entry::size`] counts the holes as well): the PAX size, unless a
/// malformed record comes before it. Two of them are an error.
fn stored_size(e: &mut Entry<'_>) -> Result<u64> {
    let mut size = e.header().entry_size()?;
    let (mut found, mut malformed) = (false, false);
    for x in e.pax_extensions()?.into_iter().flatten() {
        let Ok(x) = x else {
            malformed = true;
            continue;
        };
        if x.key() != Ok("size") {
            continue;
        }
        if found {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "an entry of an image layer has more than one PAX size",
            )
            .into());
        }
        found = true;
        if !malformed && let Some(s) = x.value().ok().and_then(|v| v.parse().ok()) {
            size = s;
        }
    }
    Ok(size)
}

/// A layer's tar. Reading past its [`Gauge`] is an error, never an early end.
struct Metered {
    inner: Box<dyn Read>,
    gauge: Rc<Gauge>,
}

type Entry<'a> = tar::Entry<'a, Metered>;

impl Read for Metered {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let g = &self.gauge;
        // One byte more than allowed tells a longer tar from one that ends.
        let most = (g.next.get().min(g.end) - g.pos.get()).saturating_add(1);
        let want = usize::try_from(most).unwrap_or(usize::MAX).min(buf.len());
        let n = self.inner.read(&mut buf[..want])?;
        let pos = g.pos.get() + n as u64;
        let past = if pos > g.end {
            "the image's layers unpack to more than an image may hold"
        } else if pos > g.next.get() {
            "an entry of an image layer has headers longer than 1 MiB"
        } else {
            g.pos.set(pos);
            return Ok(n);
        };
        Err(std::io::Error::new(std::io::ErrorKind::InvalidData, past))
    }
}

/// Opens a layer blob, gunzipping it when it is gzip. At most `most` bytes of
/// tar can be read from it.
fn open_layer(path: &Path, most: u64) -> Result<(tar::Archive<Metered>, Rc<Gauge>)> {
    let gauge = Rc::new(Gauge {
        pos: Cell::new(0),
        next: Cell::new(MAX_HEADER_BYTES),
        end: most,
    });
    let tar = Metered {
        inner: decompressed(path)?,
        gauge: gauge.clone(),
    };
    Ok((tar::Archive::new(tar), gauge))
}

fn decompressed(path: &Path) -> Result<Box<dyn Read>> {
    let mut f = std::fs::File::open(path)?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    f.rewind()?;
    let f = BufReader::with_capacity(1 << 20, f);
    if n >= 2 && magic[..2] == [0x1f, 0x8b] {
        // A blob may be several gzip members, one after the other.
        return Ok(Box::new(flate2::read::MultiGzDecoder::new(f)));
    }
    if n == 4 && magic == [0x28, 0xb5, 0x2f, 0xfd] {
        return Err(VmmError::invalid(format!(
            "{}: zstd-compressed layers are not supported for microVMs yet (use a gzip image)",
            path.display()
        )));
    }
    Ok(Box::new(f))
}

/// `raw` without `./`, doubled or outer slashes (empty for the root), or why
/// it names no file inside the image.
fn normalize(raw: &[u8]) -> std::result::Result<Vec<u8>, &'static str> {
    if raw.len() > PATH_MAX {
        return Err("has a path longer than 4095 bytes");
    }
    if raw.contains(&0) {
        return Err("has a NUL in its path");
    }
    let mut out = Vec::with_capacity(raw.len());
    for c in raw.split(|b| *b == b'/') {
        match c {
            b"" | b"." => continue,
            b".." => return Err("has a \"..\" in its path"),
            c if c.len() > NAME_MAX => return Err("has a file name longer than 255 bytes"),
            c => {
                if !out.is_empty() {
                    out.push(b'/');
                }
                out.extend_from_slice(c);
            }
        }
    }
    Ok(out)
}

/// `path` as its directory (empty for the root) and its name.
fn split(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|b| *b == b'/') {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
}

fn components(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    path.split(|b| *b == b'/').filter(|c| !c.is_empty())
}

impl Tree {
    /// Merges `layers` (bottom first).
    pub fn read(layers: &[PathBuf]) -> Result<Self> {
        Self::read_within(layers, LIMITS)
    }

    fn read_within(layers: &[PathBuf], limits: Limits) -> Result<Self> {
        let mut t = Tree {
            layers: layers.to_vec(),
            nodes: vec![Node::implicit_dir()],
        };
        let mut budget = Budget { left: limits };
        for li in 0..layers.len() {
            t.apply(li, &mut budget)?;
        }
        Ok(t)
    }

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id]
    }

    /// How many nodes the arena holds (ids are below it).
    pub fn capacity(&self) -> usize {
        self.nodes.len()
    }

    /// Adds an empty root-owned directory `name` to the root unless the
    /// image has something there.
    pub fn ensure_root_dir(&mut self, name: &[u8], mode: u32) {
        if self.child(ROOT, name).is_none() {
            let id = self.add(Node {
                mode,
                ..Node::implicit_dir()
            });
            self.link(ROOT, name, id);
        }
    }

    /// Puts a root-owned file only root can read in the root, over whatever
    /// the image has there.
    pub fn set_root_file(&mut self, name: &[u8], data: Vec<u8>) {
        let id = self.add(Node {
            kind: Kind::Made(data),
            mode: 0o600,
            ..Node::implicit_dir()
        });
        self.link(ROOT, name, id);
    }

    /// Takes `name`, and all below it, out of the root.
    pub fn remove_root_entry(&mut self, name: &[u8]) {
        if let Kind::Dir(c) = &mut self.nodes[ROOT].kind {
            c.remove(name);
        }
    }

    /// Every name but the root's, each directory before what it holds, in
    /// byte order of their path components.
    pub fn walk(&self) -> Vec<Item> {
        let mut out = Vec::new();
        let mut seen = vec![false; self.nodes.len()];
        let mut stack: Vec<(Vec<u8>, NodeId)> = Vec::new();
        self.push_children(&mut stack, &[], ROOT);
        while let Some((path, id)) = stack.pop() {
            self.push_children(&mut stack, &path, id);
            let first = !std::mem::replace(&mut seen[id], true);
            out.push(Item { path, id, first });
        }
        out
    }

    fn push_children(&self, stack: &mut Vec<(Vec<u8>, NodeId)>, path: &[u8], id: NodeId) {
        if let Kind::Dir(children) = &self.nodes[id].kind {
            for (name, child) in children.iter().rev() {
                let mut p = Vec::with_capacity(path.len() + 1 + name.len());
                p.extend_from_slice(path);
                if !p.is_empty() {
                    p.push(b'/');
                }
                p.extend_from_slice(name);
                stack.push((p, *child));
            }
        }
    }

    /// Calls `f` with the contents of every file of the layers, once per node,
    /// in the order the layers hold them. The reader ends at the file's size.
    pub fn for_each_file(
        &self,
        mut f: impl FnMut(NodeId, u64, &mut dyn Read) -> Result<()>,
    ) -> Result<()> {
        let mut wanted: Vec<HashMap<usize, (NodeId, u64)>> =
            self.layers.iter().map(|_| HashMap::new()).collect();
        for i in self.walk() {
            if let Kind::File { layer, entry, size } = self.nodes[i.id].kind {
                wanted[layer].insert(entry, (i.id, size));
            }
        }
        for (layer, wanted) in self.layers.iter().zip(&mut wanted) {
            if wanted.is_empty() {
                continue;
            }
            let (mut a, gauge) = open_layer(layer, LIMITS.stream)?;
            for (ei, e) in a.entries()?.enumerate() {
                let mut e = e?;
                gauge.listed(&mut e)?;
                let Some((id, size)) = wanted.remove(&ei) else {
                    continue;
                };
                if e.size() != size {
                    return Err(changed(layer));
                }
                let mut exact = Exact {
                    inner: &mut e,
                    left: size,
                };
                f(id, size, &mut exact)?;
                if exact.left != 0 {
                    return Err(VmmError::other("a file was not read to its end"));
                }
                if wanted.is_empty() {
                    break;
                }
            }
            if !wanted.is_empty() {
                return Err(changed(layer));
            }
        }
        Ok(())
    }

    fn add(&mut self, n: Node) -> NodeId {
        self.nodes.push(n);
        self.nodes.len() - 1
    }

    /// `dir`'s entry `name` becomes `id` (`dir` is a directory).
    fn link(&mut self, dir: NodeId, name: &[u8], id: NodeId) {
        if let Kind::Dir(c) = &mut self.nodes[dir].kind {
            c.insert(name.to_vec(), id);
        }
    }

    fn child(&self, dir: NodeId, name: &[u8]) -> Option<NodeId> {
        match &self.nodes[dir].kind {
            Kind::Dir(c) => c.get(name).copied(),
            _ => None,
        }
    }

    fn is_dir(&self, id: NodeId) -> bool {
        matches!(self.nodes[id].kind, Kind::Dir(_))
    }

    /// Looks `path` up. Symlinks are never followed.
    fn find(&self, path: &[u8]) -> Found {
        let mut at = ROOT;
        for c in components(path) {
            if !self.is_dir(at) {
                return Found::Blocked;
            }
            match self.child(at, c) {
                Some(id) => at = id,
                None => return Found::Missing,
            }
        }
        Found::Node(at)
    }

    /// The directory at `path`, made (with its parents) where the layers
    /// left it out, or why there can be none.
    fn dir_at(&mut self, path: &[u8], budget: &mut Budget) -> std::result::Result<NodeId, String> {
        let mut at = ROOT;
        let mut len = 0;
        for c in components(path) {
            len += c.len() as u64 + 1;
            at = match self.child(at, c) {
                Some(id) if self.is_dir(id) => id,
                Some(_) => return Err("is below something that is not a directory".into()),
                None => {
                    // [`Self::walk`] spells every path out.
                    budget.entry()?;
                    budget.meta(len)?;
                    let id = self.add(Node::implicit_dir());
                    self.link(at, c, id);
                    id
                }
            };
        }
        Ok(at)
    }

    /// Applies layer `li`, within what `budget` has left.
    fn apply(&mut self, li: usize, budget: &mut Budget) -> Result<()> {
        let layer = self.layers[li].clone();
        let mut entries: Vec<(Vec<u8>, What)> = Vec::new();
        // The directory each whiteout acts in, and the name it removes
        // (`None`: everything).
        let mut whiteouts: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        let (mut a, gauge) = open_layer(&layer, budget.left.stream)?;
        for (ei, e) in a.entries()?.enumerate() {
            let mut e = e?;
            gauge.listed(&mut e)?;
            budget
                .entry()
                .map_err(|why| bad(&layer, &e.path_bytes(), &why))?;
            if e.header().entry_type().is_pax_global_extensions() {
                continue;
            }
            let raw = e.path_bytes().into_owned();
            let path = normalize(&raw).map_err(|why| bad(&layer, &raw, why))?;
            let over = |why: String| bad(&layer, &path, &why);
            budget.meta(path.len() as u64).map_err(over)?;
            let (parent, name) = split(&path);
            if name == b".wh..wh..opq" {
                whiteouts.push((parent.to_vec(), None));
                continue;
            }
            // AUFS bookkeeping (`.wh..wh.plnk/`), not files of the image.
            if components(&path).any(|c| c.starts_with(b".wh..wh.")) {
                continue;
            }
            if let Some(gone) = name.strip_prefix(b".wh.") {
                if matches!(gone, b"" | b"." | b"..") {
                    return Err(bad(&layer, &path, "is a whiteout of no file"));
                }
                whiteouts.push((parent.to_vec(), Some(gone.to_vec())));
                continue;
            }
            let what = read_entry(&layer, li, ei, &raw, &path, &mut e)?;
            budget.meta(what.meta()).map_err(over)?;
            if let What::Node(Node {
                kind: Kind::File { size, .. },
                ..
            }) = &what
            {
                budget.bytes(*size).map_err(over)?;
            }
            if path.is_empty() {
                // The root itself: every image gets the same one.
                if !matches!(&what, What::Node(n) if matches!(n.kind, Kind::Dir(_))) {
                    return Err(bad(&layer, &raw, "replaces the root directory"));
                }
                continue;
            }
            entries.push((path, what));
        }
        budget.left.stream -= gauge.pos.get();

        // Whiteouts act on the layers below, wherever this layer lists them.
        for (dir, name) in &whiteouts {
            if let Found::Node(id) = self.find(dir)
                && let Kind::Dir(c) = &mut self.nodes[id].kind
            {
                match name {
                    Some(name) => {
                        c.remove(name);
                    }
                    None => c.clear(),
                }
            }
        }
        for (path, what) in entries {
            self.place(&layer, path, what, budget)?;
        }
        // One in something that is not a directory removed nothing. That is
        // right when this layer put a directory there (over a symlink, say).
        for (dir, _) in &whiteouts {
            let ok = match self.find(dir) {
                Found::Node(id) => self.is_dir(id),
                Found::Missing => true,
                Found::Blocked => false,
            };
            if !ok {
                return Err(bad(
                    &layer,
                    dir,
                    "holds a whiteout but is not a directory of the image",
                ));
            }
        }
        Ok(())
    }

    fn place(
        &mut self,
        layer: &Path,
        path: Vec<u8>,
        what: What,
        budget: &mut Budget,
    ) -> Result<()> {
        let (parent, name) = split(&path);
        // Found before the parents are made: a refused link adds nothing.
        let target = match &what {
            What::Link(to) => match self.find(to) {
                Found::Node(id) if !self.is_dir(id) => Some(id),
                _ => {
                    return Err(bad(
                        layer,
                        &path,
                        &format!(
                            "is a hard link to \"{}\", not a file of the image",
                            show(to)
                        ),
                    ));
                }
            },
            What::Node(_) => None,
        };
        let dir = self
            .dir_at(parent, budget)
            .map_err(|why| bad(layer, &path, &why))?;
        match (what, target) {
            (_, Some(id)) => self.link(dir, name, id),
            (What::Node(mut n), None) => {
                // A directory over a directory keeps what is in it.
                if let Kind::Dir(new) = &mut n.kind
                    && let Some(old) = self.child(dir, name)
                    && let Kind::Dir(kept) = &mut self.nodes[old].kind
                {
                    std::mem::swap(new, kept);
                    self.nodes[old] = n;
                } else {
                    let id = self.add(n);
                    self.link(dir, name, id);
                }
            }
            (What::Link(_), None) => unreachable!("a link has a target or was refused"),
        }
        Ok(())
    }
}

fn changed(layer: &Path) -> VmmError {
    VmmError::other(format!(
        "{} changed while it was being read",
        layer.display()
    ))
}

/// Entry `ei` of layer `li` as what it adds at `path`.
fn read_entry(
    layer: &Path,
    li: usize,
    ei: usize,
    raw: &[u8],
    path: &[u8],
    e: &mut Entry<'_>,
) -> Result<What> {
    use tar::EntryType as T;
    let mut xattrs = Vec::new();
    // Asked of a PAX header itself (one without a ustar magic is listed as an
    // entry), `pax_extensions` would read its contents into memory.
    if !e.header().entry_type().is_pax_local_extensions()
        && let Ok(Some(px)) = e.pax_extensions()
    {
        let mut cost = 0;
        for x in px.flatten() {
            if let Some(name) = x.key().ok().and_then(|k| k.strip_prefix(XATTR_PREFIX)) {
                cost += xattr_cost(name, x.value_bytes());
                if cost > MAX_XATTR_BYTES_PER_NODE {
                    return Err(bad(
                        layer,
                        path,
                        "has more than 64 KiB of extended attributes",
                    ));
                }
                xattrs.push((name.to_string(), x.value_bytes().to_vec()));
            }
        }
    }
    let target = || {
        e.link_name_bytes()
            .map(|t| t.into_owned())
            .unwrap_or_default()
    };
    let h = e.header();
    let dev = || {
        let major = h.device_major().ok().flatten().unwrap_or(0);
        let minor = h.device_minor().ok().flatten().unwrap_or(0);
        // The kernel's own limits: 12 and 20 bits.
        if major > 0xfff || minor > 0xf_ffff {
            return Err(bad(layer, path, "has an impossible device number"));
        }
        Ok((major, minor))
    };
    let kind = match h.entry_type() {
        T::Directory => Kind::Dir(BTreeMap::new()),
        // How archives older than ustar say "directory".
        T::Regular if raw.ends_with(b"/") => Kind::Dir(BTreeMap::new()),
        T::Regular | T::Continuous | T::GNUSparse => Kind::File {
            layer: li,
            entry: ei,
            size: e.size(),
        },
        T::Symlink => {
            let to = target();
            if to.is_empty() || to.len() > PATH_MAX || to.contains(&0) {
                return Err(bad(layer, path, "is a symlink with an impossible target"));
            }
            Kind::Symlink(to)
        }
        T::Link => {
            let to = target();
            return Ok(What::Link(normalize(&to).map_err(|why| {
                bad(layer, path, &format!("is a hard link whose target {why}"))
            })?));
        }
        T::Char => dev().map(|(a, b)| Kind::Char(a, b))?,
        T::Block => dev().map(|(a, b)| Kind::Block(a, b))?,
        T::Fifo => Kind::Fifo,
        _ => return Err(bad(layer, path, "is of an unknown type")),
    };
    let id = |v: std::io::Result<u64>| {
        u32::try_from(v.unwrap_or(0)).map_err(|_| bad(layer, path, "has an impossible owner"))
    };
    let default_mode = match kind {
        Kind::Dir(_) => 0o755,
        _ => 0o644,
    };
    Ok(What::Node(Node {
        mode: h.mode().unwrap_or(default_mode) & 0o7777,
        uid: id(h.uid())?,
        gid: id(h.gid())?,
        mtime: h.mtime().unwrap_or(0),
        kind,
        xattrs,
    }))
}

/// Exactly `left` more bytes of `inner`: a source that ends early is an
/// error, not a short file.
struct Exact<'a> {
    inner: &'a mut dyn Read,
    left: u64,
}

impl Read for Exact<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let want = usize::try_from(self.left)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        if want == 0 {
            return Ok(0);
        }
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= n as u64;
        Ok(n)
    }
}

/// Layer tars for tests, hostile ones included: the `tar` crate refuses to
/// write some of these names, so headers are filled in by hand.
#[cfg(test)]
pub(super) mod testing {
    use std::path::{Path, PathBuf};
    use tar::EntryType as T;

    #[derive(Default)]
    pub struct Layer(Vec<u8>);

    impl Layer {
        /// An entry with these exact bytes as its path and link target. Long
        /// or NUL-holding ones go in GNU long-name records.
        pub fn raw(mut self, ty: T, path: &[u8], link: &[u8], mode: u32, data: &[u8]) -> Self {
            for (long, bytes) in [(b'L', path), (b'K', link)] {
                if bytes.len() > 100 || bytes.contains(&0) {
                    let mut h = tar::Header::new_gnu();
                    h.set_entry_type(T::new(long));
                    let body = [bytes, b"\0"].concat();
                    self.push(h, b"long", b"", &body);
                }
            }
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(ty);
            h.set_mode(mode);
            h.set_uid(0);
            h.set_gid(0);
            h.set_mtime(1_700_000_000);
            h.set_device_major(1).unwrap();
            h.set_device_minor(3).unwrap();
            self.push(h, path, link, data);
            self
        }

        fn push(&mut self, mut h: tar::Header, path: &[u8], link: &[u8], data: &[u8]) {
            h.set_size(data.len() as u64);
            let old = h.as_old_mut();
            let (n, l) = (path.len().min(100), link.len().min(100));
            old.name[..n].copy_from_slice(&path[..n]);
            old.linkname[..l].copy_from_slice(&link[..l]);
            h.set_cksum();
            self.0.extend_from_slice(h.as_bytes());
            self.0.extend_from_slice(data);
            self.0.resize(self.0.len().next_multiple_of(512), 0);
        }

        pub fn file(self, path: &str, data: &[u8]) -> Self {
            self.raw(T::Regular, path.as_bytes(), b"", 0o644, data)
        }

        pub fn dir(self, path: &str, mode: u32) -> Self {
            self.raw(T::Directory, path.as_bytes(), b"", mode, b"")
        }

        pub fn symlink(self, path: &str, to: &Path) -> Self {
            let to = to.to_str().unwrap().as_bytes();
            self.raw(T::Symlink, path.as_bytes(), to, 0o777, b"")
        }

        pub fn hardlink(self, path: &str, to: &str) -> Self {
            self.raw(T::Link, path.as_bytes(), to.as_bytes(), 0o644, b"")
        }

        /// PAX records of the entry that comes next.
        pub fn pax(mut self, records: &[(&str, &[u8])]) -> Self {
            let mut b = tar::Builder::new(&mut self.0);
            b.append_pax_extensions(records.iter().copied()).unwrap();
            // Without the end of archive that dropping the builder writes.
            std::mem::forget(b);
            self
        }

        /// A file of `size` bytes, of which the layer holds the last 512
        /// (sevens): the rest is a hole.
        pub fn sparse(mut self, path: &str, size: u64) -> Self {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(T::GNUSparse);
            h.set_mode(0o644);
            h.set_uid(0);
            h.set_gid(0);
            let g = h.as_gnu_mut().unwrap();
            g.set_real_size(size);
            g.sparse[0].set_offset(size - 512);
            g.sparse[0].set_length(512);
            self.push(h, path.as_bytes(), b"", &[7; 512]);
            self
        }

        /// The tar, with its end.
        pub fn tar(mut self) -> Vec<u8> {
            self.0.resize(self.0.len() + 1024, 0);
            self.0
        }

        pub fn save(self, path: PathBuf) -> PathBuf {
            std::fs::write(&path, self.tar()).unwrap();
            path
        }
    }

    /// `layers` as files in `dir`.
    pub fn save(dir: &Path, layers: Vec<Layer>) -> Vec<PathBuf> {
        layers
            .into_iter()
            .enumerate()
            .map(|(i, l)| l.save(dir.join(format!("l{i}.tar"))))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{Layer, save};
    use super::*;
    use tar::EntryType as T;

    fn read(layers: Vec<Layer>) -> Result<Tree> {
        let d = tempfile::tempdir().unwrap();
        Tree::read(&save(d.path(), layers))
    }

    fn paths(t: &Tree) -> Vec<String> {
        t.walk().into_iter().map(|i| show(&i.path)).collect()
    }

    fn refused(layers: Vec<Layer>, why: &str) {
        let e = match read(layers) {
            Ok(t) => panic!("accepted: {:?}", paths(&t)),
            Err(e) => e.to_string(),
        };
        assert!(e.contains(why), "{e}");
    }

    #[test]
    fn upper_layers_win_and_whiteouts_delete() {
        let d = tempfile::tempdir().unwrap();
        let layers = vec![
            Layer::default()
                .dir("etc", 0o755)
                .file("etc/a", b"low")
                .file("etc/b", b"")
                .dir("opt", 0o755)
                .file("opt/x", b"")
                .file("var/log/old", b"")
                .file("link", b""),
            // Whiteouts act on the layers below even when listed last.
            Layer::default()
                .dir("etc", 0o700)
                .file("etc/a", b"upper")
                .file("opt/y", b"")
                .file("opt/.wh..wh..opq", b"")
                .file("etc/.wh.b", b"")
                .file("var/.wh.log", b"")
                .file("nowhere/.wh.x", b"")
                .file(".wh..wh.plnk/1", b"")
                .dir("link", 0o755)
                .file("link/inside", b""),
        ];
        let t = Tree::read(&save(d.path(), layers)).unwrap();
        assert_eq!(
            paths(&t),
            ["etc", "etc/a", "link", "link/inside", "opt", "opt/y", "var"]
        );
        let Found::Node(etc) = t.find(b"etc") else {
            panic!()
        };
        assert_eq!(t.node(etc).mode, 0o700);
        let mut contents = Vec::new();
        t.for_each_file(|_, _, r| {
            r.read_to_end(&mut contents)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(contents, b"upper");
    }

    #[test]
    fn an_opaque_root_hides_every_lower_layer() {
        let t = read(vec![
            Layer::default().file("a/b", b""),
            Layer::default().file(".wh..wh..opq", b"").file("c", b""),
        ])
        .unwrap();
        assert_eq!(paths(&t), ["c"]);
    }

    #[test]
    fn a_non_directory_hides_what_was_below_it() {
        let t = read(vec![
            Layer::default().file("usr/lib/x", b""),
            Layer::default().file("usr/lib", b""),
        ])
        .unwrap();
        assert_eq!(paths(&t), ["usr", "usr/lib"]);
    }

    /// A hard link names the inode, so it outlives its first name.
    #[test]
    fn hard_links_share_a_node_across_layers() {
        let d = tempfile::tempdir().unwrap();
        let layers = vec![
            Layer::default().file("a", b"one"),
            Layer::default().hardlink("b", "/a"),
            Layer::default().file("a", b"two").hardlink("b", "b"),
        ];
        let t = Tree::read(&save(d.path(), layers)).unwrap();
        assert_eq!(paths(&t), ["a", "b"]);
        let mut all = Vec::new();
        t.for_each_file(|_, _, r| {
            let mut s = String::new();
            r.read_to_string(&mut s)?;
            all.push(s);
            Ok(())
        })
        .unwrap();
        assert_eq!(all, ["one", "two"]);
    }

    #[test]
    fn a_layer_may_replace_a_symlink_with_an_opaque_directory() {
        let t = read(vec![
            Layer::default().symlink("x", Path::new("/etc")),
            Layer::default()
                .dir("x", 0o755)
                .file("x/.wh..wh..opq", b"")
                .file("x/f", b""),
        ])
        .unwrap();
        assert_eq!(paths(&t), ["x", "x/f"]);
    }

    #[test]
    fn nothing_goes_through_a_symlink_or_a_file() {
        for ty in [
            T::Regular,
            T::Directory,
            T::Symlink,
            T::Fifo,
            T::Char,
            T::Block,
        ] {
            for path in [&b"x/f"[..], b"x/deep/f"] {
                let upper = || Layer::default().raw(ty, path, b"to", 0o777, b"");
                let low = Layer::default().symlink("x", Path::new("/somewhere"));
                refused(vec![low, upper()], "not a directory");
                let low = Layer::default().file("x", b"");
                refused(vec![low, upper()], "not a directory");
            }
            // In one layer too.
            let one = Layer::default()
                .symlink("x", Path::new("y"))
                .dir("y", 0o755)
                .raw(ty, b"x/f", b"to", 0o777, b"");
            refused(vec![one], "not a directory");
        }
        for wh in ["x/.wh.f", "x/.wh..wh..opq", "x/deep/.wh.f"] {
            refused(
                vec![
                    Layer::default().symlink("x", Path::new("/somewhere")),
                    Layer::default().file(wh, b""),
                ],
                "whiteout",
            );
        }
    }

    #[test]
    fn a_hard_link_names_a_file_of_the_image() {
        let low = || {
            Layer::default()
                .symlink("x", Path::new("/somewhere"))
                .dir("d", 0o755)
        };
        for to in ["x/f", "missing", "d", "/", ""] {
            refused(
                vec![low(), Layer::default().hardlink("l", to)],
                "not a file of the image",
            );
        }
        refused(vec![low().hardlink("l", "../f")], "\"..\"");
        refused(vec![low().file("f", b"").hardlink("x/l", "f")], "not a dir");
        // To the symlink itself, not through it.
        assert_eq!(
            paths(&read(vec![low().hardlink("l", "x")]).unwrap()).len(),
            3
        );
    }

    #[test]
    fn impossible_paths_are_refused() {
        let file = |p: &[u8]| vec![Layer::default().raw(T::Regular, p, b"", 0o644, b"")];
        for p in [&b"../f"[..], b"a/../../f", b"/..", b"a/.."] {
            refused(file(p), "\"..\"");
        }
        refused(file(b"a\0b"), "NUL");
        refused(file(&[b'n'; 256]), "longer than 255");
        refused(file(&b"d/".repeat(2100)), "longer than 4095");
        refused(file(b"."), "root");
        refused(file(b"d/.wh."), "whiteout");
        refused(file(b"d/.wh..."), "whiteout");
        let link = |to: &[u8]| vec![Layer::default().raw(T::Symlink, b"l", to, 0o777, b"")];
        refused(link(b""), "target");
        refused(link(b"a\0b"), "target");
        assert_eq!(normalize(b"./etc//passwd").unwrap(), b"etc/passwd");
        assert_eq!(normalize(b"/usr/bin/").unwrap(), b"usr/bin");
        assert_eq!(normalize(b"./").unwrap(), b"");
    }

    /// Names are bytes: what a shell or a script would trip on is a name like
    /// any other, and an error message shows it escaped.
    #[test]
    fn odd_names_are_kept_as_they_are() {
        let odd: [&[u8]; 5] = [b"a\nb", b"a\r\"b\\", b"-f", b"\x1b[31m", b"\xff\xfe"];
        for name in odd {
            let t = read(vec![Layer::default().raw(
                T::Regular,
                name,
                b"",
                0o644,
                b"",
            )])
            .unwrap();
            assert_eq!(t.walk()[0].path, name);
        }
        let e = read(vec![
            Layer::default()
                .raw(T::Symlink, b"a\nb", b"/x", 0o777, b"")
                .raw(T::Regular, b"a\nb/c", b"", 0o644, b""),
        ])
        .err()
        .unwrap()
        .to_string();
        assert!(e.contains(r"a\nb/c") && !e.contains('\n'), "{e}");
    }

    fn refused_within(layers: Vec<Layer>, limits: Limits, why: &str) {
        let d = tempfile::tempdir().unwrap();
        let e = Tree::read_within(&save(d.path(), layers), limits);
        let e = e.err().expect("accepted").to_string();
        assert!(e.contains(why), "{e}");
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        z.write_all(data).unwrap();
        z.finish().unwrap()
    }

    /// Sparse entries can claim sizes they do not carry, one or many.
    #[test]
    fn an_image_of_impossible_size_is_refused() {
        let one = Layer::default().sparse("big", MAX_BYTES + 1);
        refused(vec![one], "limit on file data");
        // Each one fits, in layers that each fit; together they do not.
        let half = || Layer::default().sparse("big", MAX_BYTES / 2);
        assert!(read(vec![half(), half()]).is_ok());
        refused(vec![half(), half(), half()], "limit on file data");
        let one = Layer::default()
            .sparse("a", 1 << 40)
            .sparse("b", u64::MAX / 4);
        refused(vec![one], "limit on file data");
    }

    /// Everything a tar lists counts, over all layers, and so does every
    /// directory a path implies.
    #[test]
    fn too_many_entries_are_refused() {
        let limits = Limits {
            entries: 10,
            ..LIMITS
        };
        let files = |layer: usize, n: usize| {
            (0..n).fold(Layer::default(), |l, i| {
                l.file(&format!("f{layer}-{i}"), b"")
            })
        };
        let whiteouts = (0..11).fold(Layer::default(), |l, i| l.file(&format!(".wh.{i}"), b""));
        let same = (0..11).fold(Layer::default(), |l, _| l.file("f", b""));
        let d = tempfile::tempdir().unwrap();
        let fits = save(d.path(), vec![files(0, 5), files(1, 5)]);
        assert!(Tree::read_within(&fits, limits).is_ok());
        for layers in [
            vec![files(0, 11)],
            vec![files(0, 5), files(1, 6)],
            vec![whiteouts],
            vec![same],
            vec![Layer::default().file("1/2/3/4/5/6/7/8/9/10/f", b"")],
        ] {
            refused_within(layers, limits, "limit on the number of files");
        }
    }

    #[test]
    fn too_much_metadata_is_refused() {
        let limits = Limits {
            meta: 1000,
            ..LIMITS
        };
        let name = "n".repeat(200);
        let paths = (0..6).fold(Layer::default(), |l, i| l.file(&format!("{i}{name}"), b""));
        let targets = (0..6).fold(Layer::default(), |l, i| {
            l.symlink(&i.to_string(), Path::new(&name))
        });
        let xattrs = Layer::default()
            .pax(&[("SCHILY.xattr.user.x", &[b'v'; 1000])])
            .file("f", b"");
        // 199 bytes of path, but thousands once every parent is spelled out.
        let deep = Layer::default().file(&"d/".repeat(99), b"");
        for l in [paths, targets, xattrs, deep] {
            refused_within(vec![l], limits, "limit on paths and extended attributes");
        }
    }

    #[test]
    fn too_many_extended_attributes_are_refused() {
        let file = |records: &[(&str, &[u8])]| vec![Layer::default().pax(records).file("f", b"")];
        let most = vec![b'v'; MAX_XATTR_BYTES_PER_NODE as usize - 64 - "user.x".len()];
        let t = read(file(&[("SCHILY.xattr.user.x", &most)])).unwrap();
        assert_eq!(
            t.node(t.walk()[0].id).xattrs,
            [("user.x".into(), most.clone())]
        );
        let why = "more than 64 KiB of extended attributes";
        let one = [("SCHILY.xattr.user.x", &most[..]), ("SCHILY.xattr.y", b"")];
        refused(file(&one), why);
        // Many empty ones cost memory too.
        refused(file(&[("SCHILY.xattr.y", &b""[..]); 1100]), why);
    }

    /// A small gzip blob can stand for a tar of any length.
    #[test]
    fn a_layer_that_unpacks_to_too_much_is_refused() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("l.tar.gz");
        let limits = Limits {
            stream: 4 << 20,
            ..LIMITS
        };
        let zeros = vec![0; 3 << 20];
        // Contents that end up in no file count as well.
        for name in ["f", ".wh.f", ".wh..wh.plnk/f"] {
            let one = gzip(&Layer::default().file(name, &zeros).file("g", b"").tar());
            assert!(one.len() < 16 << 10);
            std::fs::write(&p, one).unwrap();
            assert!(Tree::read_within(std::slice::from_ref(&p), limits).is_ok());
            let e = Tree::read_within(&[p.clone(), p.clone()], limits);
            let e = e.err().expect("accepted").to_string();
            assert!(e.contains("more than an image may hold"), "{e}");
        }
    }

    /// Long-name and PAX records are read into memory whole, so their length
    /// is bounded before that.
    #[test]
    fn long_header_records_are_refused() {
        let long = vec![b'v'; 2 << 20];
        let why = "headers longer than 1 MiB";
        refused(
            vec![Layer::default().raw(T::Regular, &long, b"", 0o644, b"")],
            why,
        );
        refused(
            vec![Layer::default().raw(T::Symlink, b"l", &long, 0o777, b"")],
            why,
        );
        let pax = Layer::default().file("a", b"a").pax(&[("comment", &long)]);
        refused(vec![pax.file("f", b"")], why);
        // File contents of that length are fine, before and after.
        let files = Layer::default().file("a", &long).file("b", &long);
        assert_eq!(paths(&read(vec![files]).unwrap()), ["a", "b"]);
    }

    /// The room an entry's contents get is what the `tar` crate skips for
    /// them, whatever its PAX records say.
    #[test]
    fn a_pax_size_leaves_no_room_for_long_headers() {
        type Records<'a> = &'a [(&'a str, &'a [u8])];
        const BIG: &[u8] = b"4194304";
        let long = vec![b'v'; 2 << 20];
        let four = vec![0; 4 << 20];
        let malformed = ("comment", &b"a\nb"[..]);
        let cases: [(Records, &[u8]); 3] = [
            (&[("size", BIG), ("size", b"0")], &four),
            (&[("size", b"0"), ("size", BIG)], b""),
            // The crate looks no further than a malformed record.
            (&[malformed, ("size", BIG)], b""),
        ];
        for (records, data) in cases {
            let first = || Layer::default().pax(records).file("a", data);
            assert_eq!(paths(&read(vec![first().file("b", b"")]).unwrap()).len(), 2);
            let name = first().raw(T::Regular, &long, b"", 0o644, b"");
            let pax = first().pax(&[("comment", &long)]).file("b", b"");
            for l in [name, pax] {
                refused(vec![l], "headers longer than 1 MiB");
            }
        }

        let sparse = |records: Records| Layer::default().pax(records).sparse("a", 4096);
        assert!(read(vec![sparse(&[("size", b"512")])]).is_ok());
        // (One that is not the length of the sparse map fails in the crate.)
        for second in [BIG, b"512"] {
            let two = sparse(&[("size", b"512"), ("size", second)]);
            refused(vec![two], "more than one PAX size");
        }
        let l = sparse(&[malformed, ("size", BIG)]).raw(T::Regular, &long, b"", 0o644, b"");
        refused(vec![l], "headers longer than 1 MiB");
    }

    /// The `tar` crate lists a PAX header without a ustar magic as an entry:
    /// it is refused for its type, its contents unread.
    #[test]
    fn a_pax_header_without_a_magic_is_not_read() {
        let value = vec![b'v'; 2 * MAX_XATTR_BYTES_PER_NODE as usize];
        let mut tar = Layer::default()
            .pax(&[("SCHILY.xattr.user.x", &value)])
            .file("f", b"")
            .tar();
        let mut h = tar::Header::new_old();
        h.as_mut_bytes().copy_from_slice(&tar[..512]);
        h.as_mut_bytes()[257..265].fill(0);
        h.set_cksum();
        tar[..512].copy_from_slice(h.as_bytes());
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("l.tar");
        std::fs::write(&p, tar).unwrap();
        let e = Tree::read(&[p]).err().expect("accepted").to_string();
        assert!(e.contains("unknown type"), "{e}");
    }

    /// A cap is an error; a reader that just ended would drop files.
    #[test]
    fn the_metered_reader_errs_past_its_end() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("blob");
        std::fs::write(&p, [1; 10]).unwrap();
        let mut out = Vec::new();
        let (a, _) = open_layer(&p, 10).unwrap();
        assert_eq!(a.into_inner().read_to_end(&mut out).unwrap(), 10);
        let (a, _) = open_layer(&p, 9).unwrap();
        assert!(a.into_inner().read_to_end(&mut out).is_err());
    }

    /// Concatenated gzip members are one stream (RFC 1952), wherever they are
    /// cut.
    #[test]
    fn every_member_of_a_gzip_layer_is_read() {
        let tar = Layer::default()
            .file("a", b"one")
            .file("b", &[b'x'; 2000])
            .file("c", b"three")
            .tar();
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("l.tar.gz");
        for cuts in [[1024, 1536], [100, 1700]] {
            let (first, rest) = tar.split_at(cuts[0]);
            let (second, third) = rest.split_at(cuts[1] - cuts[0]);
            std::fs::write(&p, [first, second, third].map(gzip).concat()).unwrap();
            let t = Tree::read(std::slice::from_ref(&p)).unwrap();
            assert_eq!(paths(&t), ["a", "b", "c"]);
            let mut sizes = Vec::new();
            t.for_each_file(|_, size, r| {
                sizes.push(size);
                std::io::copy(r, &mut std::io::sink())?;
                Ok(())
            })
            .unwrap();
            assert_eq!(sizes, [3, 2000, 5]);
        }
    }
}
