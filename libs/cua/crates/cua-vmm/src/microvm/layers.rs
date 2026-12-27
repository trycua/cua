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

use std::collections::{BTreeMap, HashMap};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use crate::error::{Result, VmmError};

/// Longest name of one file (Linux `NAME_MAX`).
const NAME_MAX: usize = 255;
/// Longest path or symlink target, without its NUL (Linux `PATH_MAX`).
const PATH_MAX: usize = 4095;
/// Most file data one image may hold: a sparse tar entry can claim any size
/// without carrying it.
const MAX_BYTES: u64 = 1 << 40;
/// PAX records that carry extended attributes.
const XATTR_PREFIX: &str = "SCHILY.xattr.";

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

/// Where a path leads in the tree.
enum Found {
    Node(NodeId),
    Missing,
    /// An ancestor is not a directory.
    Blocked,
}

/// Bytes of an image as text for an error message (control characters
/// escaped: they may hold terminal sequences).
fn show(b: &[u8]) -> String {
    b.escape_ascii().to_string()
}

fn bad(layer: &Path, path: &[u8], why: &str) -> VmmError {
    VmmError::invalid(format!(
        "image layer {}: entry \"{}\" {why}",
        layer.file_name().unwrap_or_default().to_string_lossy(),
        show(path)
    ))
}

/// Opens a layer blob, gunzipping it when it is gzip.
fn open_layer(path: &Path) -> Result<Box<dyn Read>> {
    let mut f = std::fs::File::open(path)?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    let f = BufReader::with_capacity(1 << 20, std::fs::File::open(path)?);
    if n >= 2 && magic[..2] == [0x1f, 0x8b] {
        return Ok(Box::new(flate2::read::GzDecoder::new(f)));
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
    if out.len() > PATH_MAX {
        return Err("has a path longer than 4095 bytes");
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
        let mut t = Tree {
            layers: layers.to_vec(),
            nodes: vec![Node::implicit_dir()],
        };
        let mut bytes = 0u64;
        for li in 0..layers.len() {
            t.apply(li, &mut bytes)?;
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

    /// Calls `f` with the contents of every file in the tree, once per node,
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
            let mut a = tar::Archive::new(open_layer(layer)?);
            for (ei, e) in a.entries()?.enumerate() {
                let mut e = e?;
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
    /// left it out; `None` when something on the way is not a directory.
    fn dir_at(&mut self, path: &[u8]) -> Option<NodeId> {
        let mut at = ROOT;
        for c in components(path) {
            at = match self.child(at, c) {
                Some(id) if self.is_dir(id) => id,
                Some(_) => return None,
                None => {
                    let id = self.add(Node::implicit_dir());
                    self.link(at, c, id);
                    id
                }
            };
        }
        Some(at)
    }

    /// Applies layer `li`; `bytes` counts the file data of every layer.
    fn apply(&mut self, li: usize, bytes: &mut u64) -> Result<()> {
        let layer = self.layers[li].clone();
        let mut entries: Vec<(Vec<u8>, What)> = Vec::new();
        // The directory each whiteout acts in, and the name it removes
        // (`None`: everything).
        let mut whiteouts: Vec<(Vec<u8>, Option<Vec<u8>>)> = Vec::new();
        let mut a = tar::Archive::new(open_layer(&layer)?);
        for (ei, e) in a.entries()?.enumerate() {
            let mut e = e?;
            if e.header().entry_type().is_pax_global_extensions() {
                continue;
            }
            let raw = e.path_bytes().into_owned();
            let path = normalize(&raw).map_err(|why| bad(&layer, &raw, why))?;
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
            if let What::Node(Node {
                kind: Kind::File { size, .. },
                ..
            }) = &what
            {
                *bytes = bytes
                    .checked_add(*size)
                    .filter(|b| *b <= MAX_BYTES)
                    .ok_or_else(|| bad(&layer, &path, "takes the image past 1 TiB"))?;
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
            self.place(&layer, path, what)?;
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

    fn place(&mut self, layer: &Path, path: Vec<u8>, what: What) -> Result<()> {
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
            .dir_at(parent)
            .ok_or_else(|| bad(layer, &path, "is below something that is not a directory"))?;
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
    e: &mut tar::Entry<'_, Box<dyn Read>>,
) -> Result<What> {
    use tar::EntryType as T;
    let mut xattrs = Vec::new();
    if let Ok(Some(px)) = e.pax_extensions() {
        for x in px.flatten() {
            if let Some(name) = x.key().ok().and_then(|k| k.strip_prefix(XATTR_PREFIX)) {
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

        pub fn save(mut self, path: PathBuf) -> PathBuf {
            self.0.resize(self.0.len() + 1024, 0);
            std::fs::write(&path, self.0).unwrap();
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

    /// A sparse entry can claim a size it does not carry.
    #[test]
    fn an_image_of_impossible_size_is_refused() {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(T::GNUSparse);
        h.set_path("big").unwrap();
        h.set_mode(0o644);
        h.set_size(0);
        let g = h.as_gnu_mut().unwrap();
        g.set_real_size(MAX_BYTES + 1);
        g.sparse[0].set_offset(MAX_BYTES + 1);
        g.sparse[0].set_length(0);
        h.set_cksum();
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("l.tar");
        let mut b = h.as_bytes().to_vec();
        b.resize(512 * 3, 0);
        std::fs::write(&p, b).unwrap();
        let e = Tree::read(&[p]).err().unwrap().to_string();
        assert!(e.contains("1 TiB"), "{e}");
    }
}
