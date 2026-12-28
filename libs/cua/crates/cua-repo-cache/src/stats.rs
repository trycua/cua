//! What the cache saved over the last week, for Settings: counts and
//! numbers only, never a URL or a name (the file is `stats.jsonl`, one line
//! per event).

use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::store::now_ms;

const WEEK_MS: u64 = 7 * 24 * 3600 * 1000;
/// The file is rewritten without what is older than a week when it is
/// larger than this, and then keeps at most half of it: Spaces decide how
/// many events there are, and every trim rewrites the file.
const TRIM_AT: u64 = 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Line {
    /// Unix ms.
    t: u64,
    /// `hit`, `miss` or `fallback`.
    k: String,
    /// Seconds a hit saved.
    #[serde(default)]
    s: f64,
    /// Bytes a hit did not download.
    #[serde(default)]
    b: u64,
}

/// What the last week shows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Week {
    pub hits: u32,
    pub misses: u32,
    pub seconds_saved: u64,
    pub bytes_saved: u64,
}

fn path(root: &Path) -> PathBuf {
    root.join("stats.jsonl")
}

fn append(root: &Path, line: &Line) {
    let _ = std::fs::create_dir_all(root);
    let p = path(root);
    if std::fs::metadata(&p).is_ok_and(|m| m.len() > TRIM_AT) {
        trim(root);
    }
    let mut open = std::fs::OpenOptions::new();
    open.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NOFOLLOW);
    if let Ok(mut f) = open.open(&p)
        && let Ok(mut s) = serde_json::to_string(line)
    {
        s.push('\n');
        let _ = f.write_all(s.as_bytes());
    }
}

fn trim(root: &Path) {
    let p = path(root);
    let Ok(text) = std::fs::read_to_string(&p) else {
        return;
    };
    let from = now_ms().saturating_sub(WEEK_MS);
    let kept: String = text
        .lines()
        .filter(|l| {
            serde_json::from_str::<Line>(l)
                .map(|l| l.t >= from)
                .unwrap_or(false)
        })
        .flat_map(|l| [l, "\n"])
        .collect();
    // The newest whole lines that fit.
    let kept = kept.as_bytes();
    let over = kept.len().saturating_sub(TRIM_AT as usize / 2);
    let start = match over.checked_sub(1) {
        None => 0,
        Some(before) => kept[before..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(kept.len(), |at| before + at + 1),
    };
    let _ = crate::store::write_atomic(&p, &kept[start..]);
}

/// A clone served from a mirror.
pub fn hit(root: &Path, seconds_saved: f64, bytes_saved: u64) {
    append(
        root,
        &Line {
            t: now_ms(),
            k: "hit".into(),
            s: seconds_saved.max(0.0),
            b: bytes_saved,
        },
    );
}

/// A clone of a repository with no usable mirror.
pub fn miss(root: &Path) {
    append(
        root,
        &Line {
            t: now_ms(),
            k: "miss".into(),
            s: 0.0,
            b: 0,
        },
    );
}

/// A mirror that could not be used (the clone went the normal way).
pub fn fallback(root: &Path) {
    append(
        root,
        &Line {
            t: now_ms(),
            k: "fallback".into(),
            s: 0.0,
            b: 0,
        },
    );
}

/// The last week.
pub fn week(root: &Path) -> Week {
    let Ok(text) = std::fs::read_to_string(path(root)) else {
        return Week::default();
    };
    let from = now_ms().saturating_sub(WEEK_MS);
    let mut w = Week::default();
    let mut secs = 0.0;
    for l in text.lines() {
        let Ok(l) = serde_json::from_str::<Line>(l) else {
            continue;
        };
        if l.t < from {
            continue;
        }
        match l.k.as_str() {
            "hit" => {
                w.hits += 1;
                secs += l.s;
                w.bytes_saved += l.b;
            }
            "miss" | "fallback" => w.misses += 1,
            _ => {}
        }
    }
    w.seconds_saved = secs.round() as u64;
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Space can log as many events as it likes within a week.
    #[test]
    fn the_file_stays_small_when_every_line_is_new() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        let line = format!("{{\"t\":{},\"k\":\"miss\",\"s\":0.0,\"b\":0}}\n", now_ms());
        std::fs::write(path(root), line.repeat(1_500_000 / line.len())).unwrap();
        hit(root, 2.0, 10);
        let text = std::fs::read_to_string(path(root)).unwrap();
        assert!(text.len() < 1_000_000, "{} bytes", text.len());
        // Whole lines, and the newest is there.
        assert!(
            text.lines()
                .all(|l| serde_json::from_str::<Line>(l).is_ok())
        );
        let w = week(root);
        assert!(w.hits == 1 && w.misses > 1_000 && w.bytes_saved == 10);
    }
}
