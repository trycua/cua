// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Path constraints compare both the requested name and its real location.
use super::*;

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Root {
    File(PathBuf),
    Directory {
        dir: PathBuf,
        #[serde(default)]
        recursive: bool,
    },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PathScope {
    allowed: Option<Vec<Root>>,
    #[serde(default)]
    deny: Vec<PathBuf>,
    #[serde(default)]
    write: bool,
}

fn normalized(p: &Path) -> bool {
    p.is_absolute() && !p.components().any(|c| c == std::path::Component::ParentDir)
}

fn resolve(path: &Path, write: bool) -> Option<PathBuf> {
    if !normalized(path) {
        return None;
    }
    match path.canonicalize() {
        Ok(target) => Some(target),
        // A dangling symlink is not a new output file.
        Err(e)
            if write
                && e.kind() == std::io::ErrorKind::NotFound
                && path
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Some(path.parent()?.canonicalize().ok()?.join(path.file_name()?))
        }
        _ => None,
    }
}

impl PathScope {
    pub(super) fn valid(&self) -> bool {
        (self.allowed.is_some() || !self.deny.is_empty())
            && self.deny.iter().all(|p| normalized(p))
            && self.allowed.iter().flatten().all(|r| {
                normalized(match r {
                    Root::File(p) | Root::Directory { dir: p, .. } => p,
                })
            })
    }
    pub(super) fn contains(&self, path: &Path) -> bool {
        let Some(target) = resolve(path, self.write) else {
            return false;
        };
        let overlaps = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
        for denied in &self.deny {
            // The excluded subtree may not exist yet. Resolve its longest
            // existing ancestor, preserving all missing path components.
            let real = denied
                .ancestors()
                .find_map(|p| Some(p.canonicalize().ok()?.join(denied.strip_prefix(p).ok()?)));
            if overlaps(path, denied) || real.is_none_or(|d| overlaps(&target, &d)) {
                return false;
            }
        }
        let Some(allowed) = &self.allowed else {
            return true;
        };
        allowed.iter().any(|root| match root {
            Root::File(file) => {
                path == file
                    && path.parent().and_then(|p| p.canonicalize().ok()).as_deref()
                        == target.parent()
            }
            Root::Directory { dir, recursive } => {
                let Some(root) = resolve(dir, false) else {
                    return false;
                };
                if *recursive {
                    path.starts_with(dir) && target.starts_with(root)
                } else {
                    path.parent() == Some(dir) && target.parent() == Some(&root)
                }
            }
        })
    }
}
