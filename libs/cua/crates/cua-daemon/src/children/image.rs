//! The image a Space may start a child or a pool job from.
//!
//! The daemon makes both with the owner's rights, so an image string is
//! read the way the owner's own would be: it can also name a disk or any
//! other file of the computer it runs on, or a saved machine (a checkpoint,
//! a local build) of a Space that is not the caller's. A Space names a
//! published image only: an alias or a registry reference.

/// What a Space may name, for a refusal.
const ALLOWED: &str = "start from a published image (linux, macos, windows, or a registry \
                       reference such as ghcr.io/org/image:tag), never from a file, checkpoint \
                       or build of the computer it runs on";

/// Prefixes that only pick how the image runs.
const BACKENDS: [&str; 4] = ["container", "docker", "vm", "lume"];

/// Words that name something of this computer, not a registry image.
const LOCAL_WORDS: [&str; 9] = [
    "disk",
    "checkpoint",
    "build",
    "file",
    "local",
    "pool",
    "warm",
    "oci",
    "sha256",
];

/// Disk images, by name.
const DISKS: [&str; 5] = [".qcow2", ".img", ".raw", ".iso", ".vhdx"];

/// The image `asked` becomes when a Space asks for it, or what a Space can
/// do instead (it completes "a Space can only ..."). Empty (the default)
/// and an alias stay as they are. A registry reference is written in full:
/// a short one (`org/name`) would also be the relative path of a file on
/// the computer that makes the Space, which may be another one.
pub(crate) fn published(asked: &str) -> Result<String, String> {
    let word = asked.trim();
    if word.is_empty() {
        return Ok(String::new());
    }
    let refused = || Err(ALLOWED.to_owned());
    let (backend, rest) = match word.split_once(':') {
        Some((p, rest)) if BACKENDS.contains(&p) => (Some(p), rest),
        _ => (None, word),
    };
    let lower = rest.to_ascii_lowercase();
    if LOCAL_WORDS.contains(&lower.split(':').next().unwrap_or_default())
        || DISKS.iter().any(|e| lower.ends_with(e))
        || rest.starts_with(['/', '.', '~'])
        || rest.contains("..")
        || rest.contains("//")
        || rest.contains(|c: char| c == '\\' || c.is_whitespace() || c.is_control())
    {
        return refused();
    }
    if cua_image::canonical::alias_with(rest, &|_| None).is_some() {
        return Ok(word.to_owned());
    }
    let Ok(parsed) = cua_image::resolve::NormalizedRef::parse(rest) else {
        return refused();
    };
    // The images this computer made (commits, checkpoints and builds).
    if parsed.repository.split('/').next() == Some("cua-vmm") {
        return refused();
    }
    let full = parsed.full();
    Ok(match backend {
        Some(b) => format!("{b}:{full}"),
        None => full,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_images_pass_and_short_references_are_written_in_full() {
        for (asked, image) in [
            ("", ""),
            (" linux ", "linux"),
            ("macos:26", "macos:26"),
            ("linux-slim", "linux-slim"),
            ("vm:windows", "vm:windows"),
            ("ghcr.io/trycua/linux:24.04", "ghcr.io/trycua/linux:24.04"),
            (
                "container:ghcr.io/org/tool:1",
                "container:ghcr.io/org/tool:1",
            ),
            ("localhost:5000/img:tag", "localhost:5000/img:tag"),
            ("python:3.12", "docker.io/library/python:3.12"),
            ("ubuntu:24.04", "docker.io/library/ubuntu:24.04"),
            // Also the relative path of a file: only ever the reference.
            ("etc/hosts", "docker.io/etc/hosts:latest"),
            ("vm:etc/hosts", "vm:docker.io/etc/hosts:latest"),
        ] {
            assert_eq!(published(asked).as_deref(), Ok(image), "{asked:?}");
        }
    }

    #[test]
    fn what_only_this_computer_has_is_refused() {
        for asked in [
            "disk:/data/a.qcow2",
            "DISK:/data/a",
            "/data/a",
            "vm:/data/a",
            "vm:data/a.IMG",
            "./a",
            "~/a",
            "data/../a",
            "a.vhdx",
            "org/name:x.raw",
            "linux:x.img",
            "checkpoint:before",
            "vm:checkpoint:before",
            "Checkpoint:before",
            "build:tool",
            "file:a",
            "cua-vmm/build:b",
            "docker.io/cua-vmm/checkpoint:c",
            "container:cua-vmm/checkpoint:c",
            "sha256:0123456789ab",
            "a b",
            "a\\b",
            "NOT A REF",
        ] {
            let e = published(asked).unwrap_err();
            assert!(e.contains("published image"), "{asked:?}: {e}");
        }
    }
}
