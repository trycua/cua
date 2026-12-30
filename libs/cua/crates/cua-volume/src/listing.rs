// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reading a folder in pages while it changes.
//!
//! A kernel reads a large folder in several calls, and a program may delete
//! what it was told about in between (`rm -r`, `find -delete`). A page is
//! therefore continued from the inode number of the last entry the kernel
//! took, never from a count or from that entry itself: a count skips one
//! file for each one deleted, and the entry may be the one that is gone.

use crate::vfs::Attr;

/// The entries that follow the inode `last` (0: all of them), by inode.
pub(crate) fn after(mut entries: Vec<(String, Attr)>, last: u64) -> Vec<(String, Attr)> {
    entries.retain(|(_, a)| a.ino > last);
    entries.sort_by_key(|(_, a)| a.ino);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, ino: u64) -> (String, Attr) {
        let attr = Attr {
            ino,
            is_dir: false,
            size: 0,
            mtime_ms: 0,
            writable: true,
        };
        (name.into(), attr)
    }

    #[test]
    fn a_page_goes_on_after_an_entry_that_is_gone() {
        let all = vec![entry("a", 9), entry("b", 3), entry("c", 5), entry("d", 7)];
        let names = |v: Vec<(String, Attr)>| v.into_iter().map(|x| x.0).collect::<Vec<_>>();
        assert_eq!(names(after(all.clone(), 0)), ["b", "c", "d", "a"]);
        // `b` and `c` were read and deleted: the rest is still all there.
        assert_eq!(names(after(all[..1].to_vec(), 5)), ["a"]);
        assert_eq!(names(after(all, 5)), ["d", "a"]);
    }
}
