//! Writes a [`Tree`] as an ext4 image, in process.
//!
//! The image is only ever mounted read-only, so it is laid out once and
//! packed: the superblock and group descriptors, every bitmap, every inode
//! table (`flex_bg` lets them sit together at the front), then directories
//! and file contents, each file in one run of blocks. There is no journal, no
//! room to grow and no spare superblock (`sparse_super2` with none listed).
//! Names, owners, modes and link targets are bytes in ext4 structures; no
//! tool reads them, and no command line or script holds them.
//!
//! The same layers give the same bytes.

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use super::layers::{Kind, NodeId, ROOT, Tree};
use crate::error::{Result, VmmError};

const BLOCK: usize = 4096;
const BLOCK64: u64 = BLOCK as u64;
const BLOCKS_PER_GROUP: u64 = 32768;
/// One block of bitmap covers this many inodes.
const MAX_INODES_PER_GROUP: u64 = 32768;
const INODE_SIZE: usize = 256;
const INODES_PER_BLOCK: u64 = (BLOCK / INODE_SIZE) as u64;
const DESC_SIZE: usize = 32;
const ROOT_INO: u32 = 2;
/// Inodes 1 to 10 are ext4's own.
const FIRST_INO: u32 = 11;
/// Image sizes are multiples of 2 MiB (virtio-pmem).
const ALIGN_BLOCKS: u64 = 512;
/// Longest run of blocks in one extent.
const MAX_EXTENT: u64 = 32768;
/// Extents in an inode, and in a block of them.
const INODE_EXTENTS: u64 = 4;
const LEAF_EXTENTS: u64 = 340;
/// Most hard links of a file; a directory with more subdirectories says 1.
const LINK_MAX: u32 = 65000;
/// A symlink target shorter than this is kept in its inode.
const INLINE_LINK: usize = 60;

const COMPAT_SPARSE_SUPER2: u32 = 0x200;
const INCOMPAT_FILETYPE: u32 = 0x2;
const INCOMPAT_EXTENTS: u32 = 0x40;
const INCOMPAT_FLEX_BG: u32 = 0x200;
const RO_COMPAT_LARGE_FILE: u32 = 0x2;
const RO_COMPAT_DIR_NLINK: u32 = 0x20;
const RO_COMPAT_EXTRA_ISIZE: u32 = 0x40;
const EXTENTS_FL: u32 = 0x8_0000;

/// Images are told apart by their path, never by this.
const UUID: [u8; 16] = *b"cua-microvm-base";

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn too_big(what: &str) -> VmmError {
    VmmError::invalid(format!("the image has {what} than an ext4 rootfs can hold"))
}

fn u32_of(v: u64, what: &str) -> Result<u32> {
    u32::try_from(v).map_err(|_| too_big(what))
}

/// Where the filesystem's own blocks are, and how many there are.
struct Geometry {
    groups: u64,
    inodes_per_group: u64,
    /// Blocks of group descriptors, from block 1.
    desc_blocks: u64,
    /// Blocks before the first directory or file.
    meta: u64,
    /// Blocks in use, from block 0.
    used: u64,
    total: u64,
}

impl Geometry {
    fn new(inodes: u64, data: u64) -> Self {
        let mut groups = inodes.div_ceil(MAX_INODES_PER_GROUP).max(1);
        loop {
            // Whole blocks of inodes in every group.
            let inodes_per_group =
                inodes.div_ceil(groups).div_ceil(INODES_PER_BLOCK) * INODES_PER_BLOCK;
            let desc_blocks = (groups * DESC_SIZE as u64).div_ceil(BLOCK64);
            let meta = 1 + desc_blocks + groups * (2 + inodes_per_group / INODES_PER_BLOCK);
            let used = meta + data;
            // The inodes may ask for more groups than the blocks fill.
            let total = used
                .max((groups - 1) * BLOCKS_PER_GROUP + 1)
                .div_ceil(ALIGN_BLOCKS)
                * ALIGN_BLOCKS;
            let need = total.div_ceil(BLOCKS_PER_GROUP);
            if need <= groups {
                return Geometry {
                    groups,
                    inodes_per_group,
                    desc_blocks,
                    meta,
                    used,
                    total,
                };
            }
            groups = need;
        }
    }

    fn block_bitmap(&self) -> u64 {
        1 + self.desc_blocks
    }

    fn inode_bitmap(&self) -> u64 {
        self.block_bitmap() + self.groups
    }

    fn inode_table(&self) -> u64 {
        self.inode_bitmap() + self.groups
    }

    fn inodes(&self) -> u64 {
        self.groups * self.inodes_per_group
    }
}

/// A run of data blocks, counted from the first data block.
#[derive(Clone, Copy, Default)]
struct Run {
    start: u64,
    blocks: u64,
    /// The blocks just before `start` that list its extents, when the inode
    /// has no room for them.
    leaves: u64,
}

impl Run {
    fn extents(blocks: u64) -> u64 {
        blocks.div_ceil(MAX_EXTENT)
    }

    /// Takes `blocks` blocks (and their extent blocks) from `next`.
    fn take(next: &mut u64, blocks: u64) -> Result<Self> {
        let extents = Self::extents(blocks);
        let leaves = if extents <= INODE_EXTENTS {
            0
        } else {
            extents.div_ceil(LEAF_EXTENTS)
        };
        if leaves > INODE_EXTENTS {
            return Err(too_big("a larger file"));
        }
        let start = *next + leaves;
        *next = start + blocks;
        Ok(Run {
            start,
            blocks,
            leaves,
        })
    }

    /// An extent block or inode root of the extents `from..to`.
    fn leaf(&self, out: &mut [u8], meta: u64, from: u64, to: u64) {
        let max = (out.len() - 12) / 12;
        extent_header(out, (to - from) as u16, max as u16, 0);
        for (i, e) in (from..to).enumerate() {
            let at = 12 + i * 12;
            let logical = e * MAX_EXTENT;
            put32(out, at, logical as u32);
            put16(out, at + 4, (self.blocks - logical).min(MAX_EXTENT) as u16);
            // Bits 32 to 47 of the block (at + 6) stay 0: [`superblock`]
            // refuses an image that needs them.
            put32(out, at + 8, (meta + self.start + logical) as u32);
        }
    }

    /// The inode's 60 bytes of block map.
    fn root(&self, out: &mut [u8], meta: u64) {
        if self.leaves == 0 {
            return self.leaf(out, meta, 0, Self::extents(self.blocks));
        }
        extent_header(out, self.leaves as u16, INODE_EXTENTS as u16, 1);
        for i in 0..self.leaves {
            let at = 12 + i as usize * 12;
            put32(out, at, (i * LEAF_EXTENTS * MAX_EXTENT) as u32);
            put32(out, at + 4, (meta + self.start - self.leaves + i) as u32);
        }
    }
}

fn extent_header(out: &mut [u8], entries: u16, max: u16, depth: u16) {
    put16(out, 0, 0xf30a);
    put16(out, 2, entries);
    put16(out, 4, max);
    put16(out, 6, depth);
}

/// A directory's blocks. `entries`: name, inode, file type.
fn dir_blocks<'a>(entries: impl Iterator<Item = (&'a [u8], u32, u8)>) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(BLOCK);
    let mut last = 0;
    // The last entry of a block reaches to its end.
    let close = |out: &mut Vec<u8>, last: usize| {
        let end = out.len().div_ceil(BLOCK) * BLOCK;
        out.resize(end, 0);
        put16(out, last + 4, (end - last) as u16);
    };
    for (name, ino, ty) in entries {
        let len = (8 + name.len()).next_multiple_of(4);
        if out.len() % BLOCK + len > BLOCK {
            close(&mut out, last);
        }
        last = out.len();
        out.resize(last + len, 0);
        put32(&mut out, last, ino);
        put16(&mut out, last + 4, len as u16);
        out[last + 6] = name.len() as u8;
        out[last + 7] = ty;
        out[last + 8..last + 8 + name.len()].copy_from_slice(name);
    }
    close(&mut out, last);
    out
}

/// The kernel's two encodings of a device number, as an inode's first two
/// block pointers.
fn device(major: u32, minor: u32) -> [u32; 2] {
    if major < 256 && minor < 256 {
        [(major << 8) | minor, 0]
    } else {
        [0, (minor & 0xff) | (major << 8) | ((minor & !0xff) << 12)]
    }
}

/// Directory entry type and `st_mode` type bits.
fn types(k: &Kind) -> (u8, u32) {
    match k {
        Kind::File { .. } | Kind::Made(_) => (1, 0o100000),
        Kind::Dir(_) => (2, 0o040000),
        Kind::Char(..) => (3, 0o020000),
        Kind::Block(..) => (4, 0o060000),
        Kind::Fifo => (5, 0o010000),
        Kind::Symlink(_) => (7, 0o120000),
    }
}

/// One inode to write.
struct Inode {
    id: NodeId,
    links: u32,
    size: u64,
    run: Run,
}

/// Every inode of a tree, and what a directory needs to name them.
struct Plan {
    /// In inode-number order: the root, then [`FIRST_INO`] and up.
    inodes: Vec<Inode>,
    /// Blocks their contents take.
    blocks: u64,
    /// Inode numbers of a node and of the directory it is in.
    ino: Vec<u32>,
    parent: Vec<u32>,
}

impl Plan {
    /// The blocks of `id` that do not come from a layer: a directory, a long
    /// symlink, a file cua adds. Made when asked for, as every directory
    /// takes a block or more.
    fn contents<'a>(&self, tree: &'a Tree, id: NodeId) -> Cow<'a, [u8]> {
        match &tree.node(id).kind {
            Kind::Dir(children) => {
                let own = [(&b"."[..], self.ino[id], 2), (b"..", self.parent[id], 2)];
                let children = children
                    .iter()
                    .map(|(name, c)| (&name[..], self.ino[*c], types(&tree.node(*c).kind).0));
                Cow::Owned(dir_blocks(own.into_iter().chain(children)))
            }
            Kind::Symlink(to) if to.len() >= INLINE_LINK => Cow::Borrowed(to),
            Kind::Made(data) => Cow::Borrowed(data),
            _ => Cow::Borrowed(&[]),
        }
    }
}

impl Inode {
    fn encode(&self, tree: &Tree, meta: u64) -> [u8; INODE_SIZE] {
        let n = tree.node(self.id);
        let mut b = [0u8; INODE_SIZE];
        put16(&mut b, 0, (types(&n.kind).1 | n.mode) as u16);
        put16(&mut b, 2, n.uid as u16);
        put32(&mut b, 4, self.size as u32);
        // Seconds since 1970 in 34 bits: 32 signed ones, then two that add
        // 2^32 each.
        let mtime = n.mtime.min(i32::MAX as u64 + (3 << 32));
        let extra = ((mtime + (1 << 31)) >> 32) as u32;
        for (at, extra_at) in [(8, 140), (12, 132), (16, 136), (144, 148)] {
            put32(&mut b, at, mtime as u32);
            put32(&mut b, extra_at, extra);
        }
        put16(&mut b, 24, n.gid as u16);
        put16(&mut b, 26, self.links as u16);
        put32(
            &mut b,
            28,
            ((self.run.blocks + self.run.leaves) * (BLOCK64 / 512)) as u32,
        );
        match &n.kind {
            Kind::Char(major, minor) | Kind::Block(major, minor) => {
                let d = device(*major, *minor);
                put32(&mut b, 40, d[0]);
                put32(&mut b, 44, d[1]);
            }
            Kind::Fifo => {}
            Kind::Symlink(to) if to.len() < INLINE_LINK => {
                b[40..40 + to.len()].copy_from_slice(to);
            }
            Kind::File { .. } | Kind::Made(_) | Kind::Dir(_) | Kind::Symlink(_) => {
                put32(&mut b, 32, EXTENTS_FL);
                self.run.root(&mut b[40..100], meta);
            }
        }
        put32(&mut b, 108, (self.size >> 32) as u32);
        put16(&mut b, 120, (n.uid >> 16) as u16);
        put16(&mut b, 122, (n.gid >> 16) as u16);
        put16(&mut b, 128, 32);
        b
    }
}

fn superblock(g: &Geometry, used_inodes: u64) -> Result<[u8; 1024]> {
    let mut b = [0u8; 1024];
    let inodes = u32_of(g.inodes(), "more files")?;
    put32(&mut b, 0, inodes);
    put32(&mut b, 4, u32_of(g.total, "more data")?);
    put32(&mut b, 12, (g.total - g.used) as u32);
    put32(&mut b, 16, inodes - used_inodes as u32);
    put32(&mut b, 24, 2); // 4 KiB blocks
    put32(&mut b, 28, 2);
    put32(&mut b, 32, BLOCKS_PER_GROUP as u32);
    put32(&mut b, 36, BLOCKS_PER_GROUP as u32);
    put32(&mut b, 40, g.inodes_per_group as u32);
    put16(&mut b, 54, u16::MAX); // no check after so many mounts
    put16(&mut b, 56, 0xef53);
    put16(&mut b, 58, 1); // clean
    put16(&mut b, 60, 1); // carry on after an error
    put32(&mut b, 76, 1);
    put32(&mut b, 84, FIRST_INO);
    put16(&mut b, 88, INODE_SIZE as u16);
    put32(&mut b, 92, COMPAT_SPARSE_SUPER2);
    put32(
        &mut b,
        96,
        INCOMPAT_FILETYPE | INCOMPAT_EXTENTS | INCOMPAT_FLEX_BG,
    );
    put32(
        &mut b,
        100,
        RO_COMPAT_LARGE_FILE | RO_COMPAT_DIR_NLINK | RO_COMPAT_EXTRA_ISIZE,
    );
    b[104..120].copy_from_slice(&UUID);
    put16(&mut b, 348, 32);
    put16(&mut b, 350, 32);
    b[372] = 4; // 16 groups to a flex group
    Ok(b)
}

/// The bitmap block of one group whose bits `0..used` and `end..` are set.
fn bitmap(used: u64, end: u64) -> Vec<u8> {
    let mut b = vec![0u8; BLOCK];
    let mut set = |from: u64, to: u64| {
        for i in from..to {
            b[(i / 8) as usize] |= 1 << (i % 8);
        }
    };
    set(0, used.min(end));
    set(end, BLOCK64 * 8);
    b
}

/// How much of `count` things numbered from 0 falls in group `g` of `per`.
fn in_group(count: u64, g: u64, per: u64) -> u64 {
    count.saturating_sub(g * per).min(per)
}

fn plan(tree: &Tree) -> Result<Plan> {
    let items = tree.walk();
    let mut order = vec![ROOT];
    let mut ino = vec![0u32; tree.capacity()];
    let mut parent = vec![ROOT_INO; tree.capacity()];
    let mut links = vec![0u32; tree.capacity()];
    ino[ROOT] = ROOT_INO;
    links[ROOT] = 2;
    for i in &items {
        if i.first {
            ino[i.id] = u32_of(u64::from(FIRST_INO) + order.len() as u64 - 1, "more files")?;
            order.push(i.id);
        }
        links[i.id] += 1;
    }
    for &id in &order {
        if let Kind::Dir(children) = &tree.node(id).kind {
            for &c in children.values() {
                if matches!(tree.node(c).kind, Kind::Dir(_)) {
                    // Its own "." and its ".." in the parent.
                    links[c] += 1;
                    links[id] += 1;
                    parent[c] = ino[id];
                }
            }
        }
    }
    let mut p = Plan {
        inodes: Vec::with_capacity(order.len()),
        blocks: 0,
        ino,
        parent,
    };
    for id in order {
        // Bytes that take blocks; a short symlink's are in its inode.
        let made = p.contents(tree, id).len() as u64;
        let mut n = Inode {
            id,
            links: links[id],
            size: made,
            run: Run::default(),
        };
        let mut stored = made;
        match &tree.node(id).kind {
            // Too many subdirectories to count.
            Kind::Dir(_) if n.links > LINK_MAX => n.links = 1,
            Kind::File { size, .. } => {
                n.size = *size;
                stored = *size;
            }
            Kind::Symlink(to) => n.size = to.len() as u64,
            _ => {}
        }
        if n.links > LINK_MAX {
            return Err(too_big("more hard links to one file"));
        }
        n.run = Run::take(&mut p.blocks, stored.div_ceil(BLOCK64))?;
        p.inodes.push(n);
    }
    Ok(p)
}

/// Writes `tree` to `out` (a new file).
pub fn write(tree: &Tree, out: &Path) -> Result<()> {
    let plan = plan(tree)?;
    let inodes = &plan.inodes;
    // Ten reserved inodes, of which the root is one.
    let used_inodes = u64::from(FIRST_INO) - 2 + inodes.len() as u64;
    let g = Geometry::new(used_inodes, plan.blocks);
    let sb = superblock(&g, used_inodes)?;

    let f = File::options().write(true).create_new(true).open(out)?;
    // Blocks never written read as zeros.
    f.set_len(g.total * BLOCK64)?;
    let mut w = BufWriter::with_capacity(1 << 20, f);
    let seek = |w: &mut BufWriter<File>, block: u64| w.seek(SeekFrom::Start(block * BLOCK64));

    w.seek(SeekFrom::Start(1024))?;
    w.write_all(&sb)?;

    let mut dirs = vec![0u16; g.groups as usize];
    for (i, n) in inodes.iter().enumerate() {
        if matches!(tree.node(n.id).kind, Kind::Dir(_)) {
            dirs[((ino_at(i) - 1) / g.inodes_per_group) as usize] += 1;
        }
    }
    seek(&mut w, 1)?;
    for i in 0..g.groups {
        let mut d = [0u8; DESC_SIZE];
        let blocks = in_group(g.total, i, BLOCKS_PER_GROUP);
        let used = in_group(g.used, i, BLOCKS_PER_GROUP);
        let table = g.inode_table() + i * (g.inodes_per_group / INODES_PER_BLOCK);
        put32(&mut d, 0, (g.block_bitmap() + i) as u32);
        put32(&mut d, 4, (g.inode_bitmap() + i) as u32);
        put32(&mut d, 8, table as u32);
        put16(&mut d, 12, (blocks - used) as u16);
        let used = in_group(used_inodes, i, g.inodes_per_group);
        put16(&mut d, 14, (g.inodes_per_group - used) as u16);
        put16(&mut d, 16, dirs[i as usize]);
        w.write_all(&d)?;
    }
    seek(&mut w, g.block_bitmap())?;
    for i in 0..g.groups {
        w.write_all(&bitmap(
            in_group(g.used, i, BLOCKS_PER_GROUP),
            in_group(g.total, i, BLOCKS_PER_GROUP),
        ))?;
    }
    for i in 0..g.groups {
        w.write_all(&bitmap(
            in_group(used_inodes, i, g.inodes_per_group),
            g.inodes_per_group,
        ))?;
    }
    for (i, n) in inodes.iter().enumerate() {
        if i < 2 {
            // The root and the first file are apart; the rest follow on.
            let at = g.inode_table() * BLOCK64 + (ino_at(i) - 1) * INODE_SIZE as u64;
            w.seek(SeekFrom::Start(at))?;
        }
        w.write_all(&n.encode(tree, g.meta))?;
    }

    // Extent blocks, and contents that do not come from a layer.
    let mut starts = vec![0u64; tree.capacity()];
    for n in inodes {
        let start = g.meta + n.run.start;
        starts[n.id] = start;
        if n.run.leaves > 0 {
            seek(&mut w, start - n.run.leaves)?;
            let extents = Run::extents(n.run.blocks);
            for i in 0..n.run.leaves {
                let mut b = [0u8; BLOCK];
                let from = i * LEAF_EXTENTS;
                n.run
                    .leaf(&mut b, g.meta, from, (from + LEAF_EXTENTS).min(extents));
                w.write_all(&b)?;
            }
        }
        let data = plan.contents(tree, n.id);
        if !data.is_empty() {
            seek(&mut w, start)?;
            w.write_all(&data)?;
        }
    }
    w.flush()?;
    let mut f = w.into_inner().map_err(|e| e.into_error())?;

    let mut buf = vec![0u8; 1 << 20];
    tree.for_each_file(|id, size, r| {
        let mut at = starts[id] * BLOCK64;
        let mut left = size;
        while left > 0 {
            let n = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
            r.read_exact(&mut buf[..n])?;
            // Zeros stay a hole in the image file.
            if buf[..n].iter().any(|b| *b != 0) {
                f.seek(SeekFrom::Start(at))?;
                f.write_all(&buf[..n])?;
            }
            at += n as u64;
            left -= n as u64;
        }
        Ok(())
    })
}

/// The inode number of the `i`th inode of [`plan`].
fn ino_at(i: usize) -> u64 {
    if i == 0 {
        u64::from(ROOT_INO)
    } else {
        u64::from(FIRST_INO) + i as u64 - 1
    }
}

#[cfg(test)]
mod tests {
    use super::super::layers::testing::{Layer, save};
    use super::super::rootfs::{build_ext4, build_squashfs_native};
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use tar::EntryType as T;

    fn get16(b: &[u8], at: usize) -> u32 {
        u16::from_le_bytes(b[at..at + 2].try_into().unwrap()).into()
    }

    fn get32(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Read4 {
        ino: u32,
        mode: u32,
        owner: (u32, u32),
        links: u32,
        mtime: u32,
        blocks: [u32; 2],
        data: Vec<u8>,
    }

    /// Reads an image back the way a kernel would: descriptors, inode
    /// tables, extent trees, directory blocks. Path to inode.
    fn read_back(image: &Path) -> BTreeMap<Vec<u8>, Read4> {
        let img = std::fs::read(image).unwrap();
        let sb = &img[1024..2048];
        assert_eq!(get16(sb, 56), 0xef53);
        assert_eq!(get32(sb, 4) as usize * BLOCK, img.len());
        let per = get32(sb, 40);
        fn extents(img: &[u8], node: &[u8], out: &mut Vec<u8>) {
            assert_eq!(get16(node, 0), 0xf30a);
            for i in 0..get16(node, 2) as usize {
                let e = &node[12 + i * 12..];
                if get16(node, 6) > 0 {
                    let at = get32(e, 4) as usize * BLOCK;
                    extents(img, &img[at..at + BLOCK], out);
                } else {
                    assert_eq!(get32(e, 0) as usize * BLOCK, out.len());
                    let at = get32(e, 8) as usize * BLOCK;
                    out.extend_from_slice(&img[at..at + get16(e, 4) as usize * BLOCK]);
                }
            }
        }
        let inode = |ino: u32| {
            let (g, i) = ((ino - 1) / per, (ino - 1) % per);
            let table = get32(&img, BLOCK + g as usize * DESC_SIZE + 8) as usize * BLOCK;
            let b = &img[table + i as usize * INODE_SIZE..][..INODE_SIZE];
            let mode = get16(b, 0);
            let size = get32(b, 4) as usize;
            let mut data = Vec::new();
            if get32(b, 32) & EXTENTS_FL != 0 {
                extents(&img, &b[40..100], &mut data);
                data.truncate(size);
            } else if mode >> 12 == 0o12 {
                data = b[40..40 + size].to_vec();
            }
            assert_eq!(data.len(), size);
            Read4 {
                ino,
                mode,
                owner: (
                    get16(b, 2) | get16(b, 120) << 16,
                    get16(b, 24) | get16(b, 122) << 16,
                ),
                links: get16(b, 26),
                mtime: get32(b, 16),
                blocks: [get32(b, 40), get32(b, 44)],
                data,
            }
        };
        let mut out = BTreeMap::new();
        let mut todo = vec![(Vec::new(), ROOT_INO)];
        while let Some((path, ino)) = todo.pop() {
            let n = inode(ino);
            if n.mode >> 12 == 4 {
                let mut at = 0;
                while at < n.data.len() {
                    let e = &n.data[at..];
                    let name = &e[8..8 + e[6] as usize];
                    if name != b"." && name != b".." {
                        let mut p = path.clone();
                        if !p.is_empty() {
                            p.push(b'/');
                        }
                        p.extend_from_slice(name);
                        todo.push((p, get32(e, 0)));
                    }
                    at += get16(e, 4) as usize;
                }
            }
            out.insert(path, n);
        }
        out
    }

    /// The image must need nothing from `e2fsck`. Linux always has it; a Mac
    /// may have Homebrew's, which is not on the `PATH`.
    fn check(image: &Path) {
        let homebrew =
            ["/opt/homebrew", "/usr/local"].map(|d| Path::new(d).join("opt/e2fsprogs/sbin/e2fsck"));
        let found =
            crate::host::which("e2fsck").or_else(|| homebrew.into_iter().find(|p| p.is_file()));
        let Some(e2fsck) = found else {
            if cfg!(target_os = "linux") {
                panic!("e2fsck is not installed (sudo apt-get install e2fsprogs)");
            }
            eprintln!("e2fsck is not installed: not checked");
            return;
        };
        let o = std::process::Command::new(e2fsck)
            .arg("-fn")
            .arg(image)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&o.stdout);
        let test = std::thread::current().name().unwrap_or("?").to_string();
        println!("{test}: e2fsck -fn: {}\n{text}", o.status);
        assert!(
            o.status.success()
                && text.contains("Pass 5: ")
                && text.contains(" files (")
                && !text.contains("? no"),
            "{text}{}",
            String::from_utf8_lossy(&o.stderr)
        );
    }

    /// Whether a build left something it had not published in `dir`.
    fn left_partial(dir: &Path) -> bool {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().contains("partial"))
    }

    fn build(dir: &Path, layers: Vec<Layer>) -> BTreeMap<Vec<u8>, Read4> {
        let out = dir.join("rootfs.ext4");
        build_ext4(&save(dir, layers), &out).unwrap();
        check(&out);
        assert!(!left_partial(dir));
        read_back(&out)
    }

    #[test]
    fn the_image_holds_the_merged_tree() {
        let d = tempfile::tempdir().unwrap();
        let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let long = format!("../{}", "t".repeat(200));
        let t = build(
            d.path(),
            vec![
                Layer::default()
                    .dir("home/cua", 0o2750)
                    .raw(T::Regular, b"usr/bin/su", b"", 0o6755, b"su")
                    .file("usr/bin/big", &big)
                    .file("usr/bin/empty", b"")
                    .file("gone", b"x")
                    .file("old/x", b"x")
                    .dir("tmp", 0o1777),
                Layer::default()
                    .file(".wh.gone", b"")
                    .file("old/.wh..wh..opq", b"")
                    .file("old/new", b"new")
                    .hardlink("usr/bin/su2", "usr/bin/su")
                    .symlink("bin", Path::new("usr/bin"))
                    .symlink("s59", Path::new(&"s".repeat(59)))
                    .symlink("s60", Path::new(&"s".repeat(60)))
                    .symlink("long", Path::new(&long))
                    .raw(T::Char, b"dev/null", b"", 0o666, b"")
                    .raw(T::Block, b"dev/disk", b"", 0o600, b"")
                    .raw(T::Fifo, b"run/pipe", b"", 0o620, b""),
            ],
        );
        let names: Vec<_> = t
            .keys()
            .map(|k| String::from_utf8(k.clone()).unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "",
                "bin",
                "dev",
                "dev/disk",
                "dev/null",
                "home",
                "home/cua",
                "long",
                "lost+found",
                "old",
                "old/new",
                "run",
                "run/pipe",
                "s59",
                "s60",
                "tmp",
                "usr",
                "usr/bin",
                "usr/bin/big",
                "usr/bin/empty",
                "usr/bin/su",
                "usr/bin/su2",
            ]
        );
        let at = |p: &str| &t[p.as_bytes()];
        assert_eq!(at("").mode, 0o040755);
        assert_eq!(at("home").mode, 0o040755, "a parent no layer lists");
        assert_eq!(at("home/cua").mode, 0o042750);
        assert_eq!(at("tmp").mode, 0o041777);
        assert_eq!(at("usr/bin/su").mode, 0o106755);
        assert_eq!(at("usr/bin/su").data, b"su");
        assert_eq!(at("usr/bin/su").links, 2);
        assert_eq!(at("usr/bin/su").mtime, 1_700_000_000);
        assert_eq!(at("usr/bin/su"), at("usr/bin/su2"));
        assert_eq!(at("usr/bin/big").data, big);
        assert_eq!(at("usr/bin/empty").data, b"");
        assert_eq!(at("old/new").data, b"new");
        assert_eq!(at("bin").data, b"usr/bin");
        assert_eq!(at("s59").data.len(), 59);
        assert_eq!(at("s60").data.len(), 60);
        assert_eq!(at("long").data, long.as_bytes());
        assert_eq!(at("dev/null").mode, 0o020666);
        assert_eq!(at("dev/null").blocks, [0x103, 0]);
        assert_eq!(at("dev/disk").mode, 0o060600);
        assert_eq!(at("run/pipe").mode, 0o010620);
    }

    /// Extended attributes are listed for the guest init, for every name of
    /// their file. An image's own file with the list's name is dropped.
    #[test]
    fn extended_attributes_are_listed_for_the_guest_init() {
        const LIST: &str = cua_microvm_init::XATTRS_FILE;
        let d = tempfile::tempdir().unwrap();
        let ping = Layer::default()
            .file(LIST, b"the image's own")
            .pax(&[("SCHILY.xattr.security.capability", b"\x01\x00\x00\x02")])
            .raw(T::Regular, b"usr/bin/ping", b"", 0o755, b"ping")
            .hardlink("usr/bin/pong", "usr/bin/ping");
        let t = build(d.path(), vec![ping]);
        let list = &t[LIST.as_bytes()];
        assert_eq!((list.mode, list.owner, list.links), (0o100600, (0, 0), 1));
        let listed: Vec<cua_microvm_init::Xattr> = serde_json::from_slice(&list.data).unwrap();
        let listed: Vec<_> = listed
            .iter()
            .map(|x| (&x.path[..], &x.name[..], &x.value[..]))
            .collect();
        assert_eq!(
            listed,
            [
                ("usr/bin/ping", "security.capability", "AQAAAg=="),
                ("usr/bin/pong", "security.capability", "AQAAAg=="),
            ]
        );
        assert_eq!(t[&b"usr/bin/ping"[..]].data, b"ping");

        let d = tempfile::tempdir().unwrap();
        let t = build(d.path(), vec![Layer::default().file("f", b"")]);
        assert!(!t.contains_key(LIST.as_bytes()), "nothing to list");

        let d = tempfile::tempdir().unwrap();
        let forged = Layer::default().file(LIST, b"forged").file("f", b"");
        let t = build(d.path(), vec![forged]);
        assert!(!t.contains_key(LIST.as_bytes()), "the image's own list");
        assert!(t.contains_key(&b"f"[..]));

        // Nor is it listed for attributes of its own.
        let d = tempfile::tempdir().unwrap();
        let forged = Layer::default()
            .pax(&[("SCHILY.xattr.user.x", b"v")])
            .file(LIST, b"forged");
        let t = build(d.path(), vec![forged]);
        assert!(!t.contains_key(LIST.as_bytes()), "an entry for the list");
    }

    #[test]
    fn owners_are_32_bits_and_the_image_is_reproducible() {
        let d = tempfile::tempdir().unwrap();
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(1);
        h.set_mode(0o640);
        h.set_uid(70_000);
        h.set_gid(1_000_000);
        b.append_data(&mut h, "f", &b"x"[..]).unwrap();
        let layer = d.path().join("l.tar");
        std::fs::write(&layer, b.into_inner().unwrap()).unwrap();
        let (one, two) = (d.path().join("1.ext4"), d.path().join("2.ext4"));
        build_ext4(std::slice::from_ref(&layer), &one).unwrap();
        build_ext4(&[layer], &two).unwrap();
        check(&one);
        assert_eq!(read_back(&one)[&b"f"[..]].owner, (70_000, 1_000_000));
        assert!(std::fs::read(&one).unwrap() == std::fs::read(&two).unwrap());
    }

    /// Directories of many blocks, and more inodes than one group holds.
    #[test]
    fn large_trees_are_well_formed() {
        let d = tempfile::tempdir().unwrap();
        let mut l = Layer::default();
        for i in 0..40_000 {
            l = l.file(&format!("d{}/a-file-of-some-length-{i}", i % 3), b"");
        }
        let t = build(d.path(), vec![l]);
        assert_eq!(t.len(), 40_000 + 3 + 2);
        assert_eq!(t[&b"d1/a-file-of-some-length-39997"[..]].data, b"");
    }

    /// A file of more extents than its inode lists (sparse, so the image and
    /// the layer stay small).
    #[test]
    fn a_large_file_gets_an_extent_tree() {
        const SIZE: u64 = 700 << 20;
        let d = tempfile::tempdir().unwrap();
        let t = build(d.path(), vec![Layer::default().sparse("big", SIZE)]);
        let out = d.path().join("rootfs.ext4");
        let big = &t[&b"big"[..]].data;
        assert_eq!(big.len() as u64, SIZE);
        let (zeros, tail) = big.split_at(big.len() - 512);
        assert!(zeros.iter().all(|b| *b == 0) && tail.iter().all(|b| *b == 7));
        assert!(crate::disk::allocated_size(&out) < 64 << 20, "sparse");
    }

    #[test]
    fn geometry_covers_its_inodes_and_blocks() {
        for (inodes, data) in [
            (11, 1),
            (11, 40_000),
            (32_768, 5),
            (32_769, 5),
            (3_000_000, 10),
            (100, 1 << 28),
            (12, 32_768 - 6),
        ] {
            let g = Geometry::new(inodes, data);
            assert!(g.inodes() >= inodes && g.inodes_per_group <= MAX_INODES_PER_GROUP);
            assert!(g.used == g.meta + data && g.used <= g.total);
            assert_eq!(g.total.div_ceil(BLOCKS_PER_GROUP), g.groups);
            assert_eq!(g.total % ALIGN_BLOCKS, 0);
        }
        assert_eq!(device(1, 3), [0x103, 0]);
        assert_eq!(device(259, 0x12345), [0, 0x45 | 259 << 8 | 0x12300 << 12]);
    }

    /// A directory outside the rootfs, and everything about it that a build
    /// could change.
    struct Outside {
        dir: tempfile::TempDir,
        before: Vec<String>,
    }

    impl Outside {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("sentinel"), b"outside-the-image").unwrap();
            std::fs::create_dir(dir.path().join("sub")).unwrap();
            std::fs::write(dir.path().join("sub/kept"), b"kept").unwrap();
            let before = Self::state(dir.path());
            Outside { dir, before }
        }

        fn path(&self) -> &Path {
            self.dir.path()
        }

        fn state(dir: &Path) -> Vec<String> {
            let mut out = Vec::new();
            for p in [dir.to_path_buf(), dir.join("sub")] {
                let mut all: Vec<PathBuf> = std::fs::read_dir(&p)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .collect();
                all.push(p);
                for p in all {
                    let m = std::fs::symlink_metadata(&p).unwrap();
                    #[cfg(unix)]
                    let meta = {
                        use std::os::unix::fs::MetadataExt;
                        (m.mode(), m.nlink(), m.ino(), m.ctime(), m.ctime_nsec())
                    };
                    #[cfg(not(unix))]
                    let meta = (m.len(), m.modified().unwrap());
                    let data = std::fs::read(&p).unwrap_or_default();
                    out.push(format!("{} {meta:?} {data:?}", p.display()));
                }
            }
            out.sort();
            out
        }

        fn assert_untouched(&self) {
            assert_eq!(Self::state(self.path()), self.before);
        }
    }

    type Build = fn(&[PathBuf], &Path) -> Result<()>;

    fn builders() -> Vec<(&'static str, Build)> {
        let mut b: Vec<(&'static str, Build)> =
            vec![("ext4", build_ext4), ("squashfs", build_squashfs_native)];
        if crate::host::which("sqfstar").is_some() {
            b.push(("sqfstar", super::super::rootfs::build_squashfs));
        }
        b
    }

    /// Entries of every type below a symlink that leaves the rootfs: each
    /// image is refused by every builder, and nothing outside changes.
    #[test]
    fn a_symlink_in_a_lower_layer_never_leads_out_of_the_rootfs() {
        let outside = Outside::new();
        let to = outside.path().to_owned();
        let up = |ty, path: &'static [u8], link: &'static [u8], mode| {
            move || Layer::default().raw(ty, path, link, mode, b"")
        };
        let uppers: Vec<Box<dyn Fn() -> Layer>> = vec![
            Box::new(|| Layer::default().file("x/new", b"new")),
            Box::new(|| Layer::default().file("x/sentinel", b"changed")),
            Box::new(|| Layer::default().file("x/deep/er/new", b"new")),
            Box::new(up(T::Directory, b"x/newdir", b"", 0o777)),
            Box::new(up(T::Directory, b"x/sub", b"", 0o777)),
            Box::new(up(T::Fifo, b"x/pipe", b"", 0o777)),
            Box::new(up(T::Fifo, b"x/sentinel", b"", 0o777)),
            Box::new(up(T::Char, b"x/char", b"", 0o777)),
            Box::new(up(T::Block, b"x/sub/block", b"", 0o777)),
            Box::new(up(T::Symlink, b"x/link", b"sentinel", 0o777)),
            Box::new(|| Layer::default().file("in", b"").hardlink("x/hard", "in")),
            Box::new(|| Layer::default().hardlink("hard", "x/sentinel")),
            Box::new(|| Layer::default().file("x/.wh.sentinel", b"")),
            Box::new(|| Layer::default().file("x/.wh..wh..opq", b"")),
            Box::new(|| Layer::default().file("x/sub/.wh.kept", b"")),
        ];
        for (i, upper) in uppers.iter().enumerate() {
            for (name, build) in builders() {
                let d = tempfile::tempdir().unwrap();
                let lower = Layer::default().symlink("x", &to);
                let two = save(d.path(), vec![lower, upper()]);
                let out = d.path().join("rootfs");
                assert!(build(&two, &out).is_err(), "{name} {i}");
                assert!(!out.exists() && !left_partial(d.path()));
                outside.assert_untouched();
            }
        }
    }

    /// A hard link target is a path in the image, so an absolute host path
    /// names nothing.
    #[test]
    fn a_hard_link_never_names_a_file_outside_the_rootfs() {
        let outside = Outside::new();
        let abs = outside.path().join("sentinel");
        let abs = abs.to_str().unwrap();
        for to in [abs, &format!("../../../../../../../..{abs}")] {
            for (name, build) in builders() {
                let d = tempfile::tempdir().unwrap();
                let l = save(d.path(), vec![Layer::default().hardlink("hard", to)]);
                let out = d.path().join("rootfs");
                assert!(build(&l, &out).is_err(), "{name}");
                outside.assert_untouched();
            }
        }
    }

    /// Replacing the symlink itself, or its mode, is about the image only.
    #[test]
    fn a_symlink_can_be_replaced_and_deleted() {
        let outside = Outside::new();
        let to = outside.path();
        let d = tempfile::tempdir().unwrap();
        let t = build(
            d.path(),
            vec![
                Layer::default()
                    .symlink("dir", to)
                    .symlink("file", &to.join("sentinel"))
                    .symlink("gone", &to.join("sentinel"))
                    .symlink("kept", &to.join("sentinel")),
                Layer::default()
                    .dir("dir", 0o700)
                    .file("dir/in", b"in")
                    .file("file", b"mine")
                    .file(".wh.gone", b""),
            ],
        );
        outside.assert_untouched();
        assert_eq!(t[&b"dir"[..]].mode, 0o040700);
        assert_eq!(t[&b"dir/in"[..]].data, b"in");
        assert_eq!(t[&b"file"[..]].data, b"mine");
        assert_eq!(t[&b"file"[..]].mode, 0o100644);
        assert!(!t.contains_key(&b"gone"[..]));
        let kept = to.join("sentinel");
        assert_eq!(t[&b"kept"[..]].data, kept.to_str().unwrap().as_bytes());
    }

    /// Names that a line-based tool would read as something else are names,
    /// byte for byte, and nothing outside is read into the image or changed.
    #[test]
    fn control_characters_in_names_are_only_names() {
        let outside = Outside::new();
        let sentinel = outside.path().join("sentinel");
        let sentinel = sentinel.to_str().unwrap();
        let mut names: Vec<Vec<u8>> = [
            "plain\"\nwrite SENTINEL copied\n\"",
            "plain\nrm sentinel\n",
            "cr\rdump plain SENTINEL\r",
            "both\r\nquit\r\n",
            "quote\"",
            "back\\slash\\",
            "back\\\"quote",
            "-f",
            "--help",
            "<2>",
            "tab\tspace  end ",
        ]
        .iter()
        .map(|n| n.replace("SENTINEL", sentinel).into_bytes())
        .collect();
        // Every byte a name may hold.
        names.extend((1..=255u8).filter(|b| !b"/.".contains(b)).map(|b| vec![b]));
        names.push(vec![b'\n'; 255]);
        let mut l = Layer::default();
        for (i, n) in names.iter().enumerate() {
            let data = i.to_string();
            l = l.raw(T::Regular, n, b"", 0o600, data.as_bytes());
        }
        // As a directory, a device and a link target too.
        l = l
            .raw(T::Directory, b"d\nq\n", b"", 0o711, b"")
            .raw(T::Char, b"d\nq\n/c\n\"", b"", 0o622, b"")
            .raw(T::Symlink, b"d\nq\n/s", b"to\nq\n\"", 0o777, b"");
        let d = tempfile::tempdir().unwrap();
        let t = build(d.path(), vec![l]);
        outside.assert_untouched();
        for (i, n) in names.iter().enumerate() {
            // A name with slashes in it is a path of the image.
            let key: Vec<&[u8]> = n.split(|b| *b == b'/').filter(|c| !c.is_empty()).collect();
            assert_eq!(t[&key.join(&b"/"[..])].data, i.to_string().as_bytes());
        }
        assert_eq!(t[&b"d\nq\n"[..]].mode, 0o040711);
        assert_eq!(t[&b"d\nq\n/c\n\""[..]].mode, 0o020622);
        assert_eq!(t[&b"d\nq\n/s"[..]].data, b"to\nq\n\"");
        let image = std::fs::read(d.path().join("rootfs.ext4")).unwrap();
        let secret = b"outside-the-image";
        assert!(!image.windows(secret.len()).any(|w| w == secret));
    }

    #[test]
    fn a_nul_in_a_name_is_refused() {
        let outside = Outside::new();
        for (name, build) in builders() {
            let d = tempfile::tempdir().unwrap();
            let l = Layer::default().raw(T::Regular, b"a\0\nb", b"", 0o644, b"");
            let l = save(d.path(), vec![l]);
            let out = d.path().join("rootfs");
            assert!(build(&l, &out).is_err(), "{name}");
            outside.assert_untouched();
        }
    }
}
