//! Release files a guest downloads and runs (uv, micromamba, Mountpoint for
//! S3): each pinned here to a version and a SHA-256, and checked against it
//! before anything is unpacked or installed.
//!
//! A digest published next to a file proves nothing about it: whoever can
//! replace the file can replace the digest. So the expected digests are part
//! of this crate, a guest never asks the network for them, and a version or a
//! platform without one is refused. The Python builder does the same
//! (`cua_sandbox/builder/_downloads.py`).
//!
//! Every install is a `( ... )` group whose exit status says whether it
//! worked. It does not rely on `set -e`, which `if` and `&&` disable.

use crate::error::{ImageError, Result};

/// The uv installed when no version is asked for; the Python builder pins the
/// same one.
pub const UV_VERSION: &str = "0.12.19";

/// The micromamba installed when no version is asked for: what Modal's newest
/// image builder uses.
pub const MICROMAMBA_VERSION: &str = "2.9.0-0";

/// Mountpoint for S3. Its digests are those of the packages AWS signed with
/// the key its install guide names (8AEF E705 EBE3 29C0 948C 75A6 6F1C 3B3A
/// EF4B 030B).
pub const MOUNT_S3_VERSION: &str = "1.26.0";
const MOUNT_S3_X86_64: &str = "54e2e3624a883be6d92a1480aa328ecd2d9ab9ff0ee9cdb7f89a873d333838a8";
const MOUNT_S3_ARM64: &str = "854d64721548f347ae3b57bbef62ff10bcdcb01cf42aeecd91380a574e27c9ad";

/// [`UV_VERSION`] for macOS guests.
const UV_MACOS_X86_64: &str = "cb5fa57bafe68fc0fb94b17f06bee0b0b9a7feb94ccbd110445afa0696e39273";
const UV_MACOS_ARM64: &str = "a9a8df1eedeb192f2e47e40e2faabfb387db4b850209118786d42f89dde3e0ba";

const UV_RELEASES: &str = include_str!("pinned/uv.txt");
const MICROMAMBA_RELEASES: &str = include_str!("pinned/micromamba.txt");

/// POSIX shell function: `fetch_verified URL SHA256 FILE` downloads URL to
/// FILE and fails unless its content has that SHA-256. FILE belongs in a
/// directory from `mktemp -d`, so nobody else can change it after the check.
const FETCH_VERIFIED: &str = r#"fetch_verified() {
  curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL --retry 5 -o "$3" "$1" || return 1
  if command -v sha256sum >/dev/null 2>&1; then
    got="$(sha256sum <"$3")" || return 1
  elif command -v shasum >/dev/null 2>&1; then
    got="$(shasum -a 256 <"$3")" || return 1
  else
    echo "cannot check $1: neither sha256sum nor shasum is installed" >&2
    return 1
  fi
  got="${got%% *}"
  if [ -z "$got" ] || [ "$got" != "$2" ]; then
    echo "$1: SHA-256 $got is not the pinned $2; not installing it" >&2
    return 1
  fi
}
"#;

/// A release file for one platform.
struct Asset<'a> {
    /// `uname -s`-`uname -m` patterns of the platform, as in a shell `case`.
    platform: &'a str,
    /// The platform's name in the URL and in the archive: `$target`.
    target: &'a str,
    sha256: &'a str,
}

const LINUX_X86_64: &str = "Linux-x86_64|Linux-amd64";
const LINUX_ARM64: &str = "Linux-aarch64|Linux-arm64";

/// Shell that downloads the asset for the guest's platform to `$work/download`,
/// checks it and then runs `install`, whose commands must each end in
/// `|| exit 1`. `url` may use `$target`.
fn script(tool: &str, url: &str, assets: &[Asset<'_>], install: &str) -> String {
    let mut arms = String::new();
    for a in assets {
        arms.push_str(&format!(
            "  {}) target={} sha256={} ;;\n",
            a.platform, a.target, a.sha256
        ));
    }
    format!(
        r#"(
{FETCH_VERIFIED}case "$(uname -s)-$(uname -m)" in
{arms}  *) echo "no {tool} is pinned for $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac
work="$(mktemp -d)" || exit 1
trap 'rm -rf "${{work:?}}"' EXIT
fetch_verified "{url}" "$sha256" "$work/download" || exit 1
{install}
)"#
    )
}

/// One line of a release table: version, x86_64 digest, arm64 digest.
type Release = (&'static str, &'static str, &'static str);

fn releases(table: &'static str) -> impl Iterator<Item = Release> {
    table
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split_ascii_whitespace();
            Some((f.next()?, f.next()?, f.next()?))
        })
}

/// The release an image tag names: `latest` is `default`, `1.2.3` is itself,
/// and `1.2` or `1` the newest release under it. Tables are newest first.
fn release(tool: &str, table: &'static str, default: &str, tag: &str) -> Result<Release> {
    let want = if tag == "latest" { default } else { tag };
    releases(table)
        .find(|(v, ..)| {
            v.strip_prefix(want)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '-']))
        })
        .ok_or_else(|| {
            let newest = releases(table).next().map_or("", |r| r.0);
            ImageError::Spec(format!(
                "{tool} {tag:?} has no pinned SHA-256, so it is not installed: use \"latest\" ({default}) or a release up to {newest}"
            ))
        })
}

fn uv_url(version: &str) -> String {
    format!("https://github.com/astral-sh/uv/releases/download/{version}/uv-$target.tar.gz")
}

/// The static Linux builds, which run on glibc and musl guests alike.
fn uv_linux(r: Release) -> [Asset<'static>; 2] {
    [
        Asset {
            platform: LINUX_X86_64,
            target: "x86_64-unknown-linux-musl",
            sha256: r.1,
        },
        Asset {
            platform: LINUX_ARM64,
            target: "aarch64-unknown-linux-musl",
            sha256: r.2,
        },
    ]
}

/// Shell that puts `uv` and `uvx` into `/usr/local/bin` unless `uv` is already
/// on `PATH`. `sudo` is `""` when already root, else a prefix such as
/// `"sudo -n "`.
pub fn install_uv(sudo: &str) -> String {
    let r = release("uv", UV_RELEASES, UV_VERSION, "latest").expect("UV_VERSION is pinned");
    let [x86_64, arm64] = uv_linux(r);
    let assets = [
        x86_64,
        arm64,
        Asset {
            platform: "Darwin-x86_64",
            target: "x86_64-apple-darwin",
            sha256: UV_MACOS_X86_64,
        },
        Asset {
            platform: "Darwin-arm64",
            target: "aarch64-apple-darwin",
            sha256: UV_MACOS_ARM64,
        },
    ];
    let install = format!(
        r#"tar -xzf "$work/download" -C "$work" "uv-$target/uv" "uv-$target/uvx" || exit 1
{sudo}mkdir -p /usr/local/bin || exit 1
{sudo}install -m 0755 "$work/uv-$target/uv" "$work/uv-$target/uvx" /usr/local/bin/ || exit 1"#
    );
    format!(
        "if ! command -v uv >/dev/null 2>&1; then\n{}\nfi",
        script("uv", &uv_url(r.0), &assets, &install)
    )
}

/// Shell (run as root) that writes one binary, `uv` or `uvx`, of the uv
/// release `tag` to `dest` (into it when it ends in `/`). `tag` is an image
/// tag: `latest`, `0.8` or `0.8.3`.
pub fn copy_uv(tag: &str, bin: &str, dest: &str) -> Result<String> {
    let r = release("uv", UV_RELEASES, UV_VERSION, tag)?;
    let dest = cua_vmm::exec::shell_quote(dest);
    let install = format!(
        r#"tar -xzf "$work/download" -C "$work" "uv-$target/{bin}" || exit 1
dest={dest}
case "$dest" in */) dest="${{dest}}{bin}" ;; esac
mkdir -p "$(dirname "$dest")" || exit 1
install -m 0755 "$work/uv-$target/{bin}" "$dest" || exit 1"#
    );
    Ok(script("uv", &uv_url(r.0), &uv_linux(r), &install))
}

/// Shell (run as root) that puts the micromamba release `tag` into
/// `/usr/local/bin` unless `micromamba` is already on `PATH`. `tag` is an image
/// tag: `latest`, `2.1` or `2.1.1`.
pub fn install_micromamba(tag: &str) -> Result<String> {
    let r = release("micromamba", MICROMAMBA_RELEASES, MICROMAMBA_VERSION, tag)?;
    let assets = [
        Asset {
            platform: LINUX_X86_64,
            target: "linux-64",
            sha256: r.1,
        },
        Asset {
            platform: LINUX_ARM64,
            target: "linux-aarch64",
            sha256: r.2,
        },
    ];
    let url = format!(
        "https://github.com/mamba-org/micromamba-releases/releases/download/{}/micromamba-$target",
        r.0
    );
    let install = r#"mkdir -p /usr/local/bin || exit 1
install -m 0755 "$work/download" /usr/local/bin/micromamba || exit 1"#;
    Ok(format!(
        "if ! command -v micromamba >/dev/null 2>&1; then\n{}\nfi",
        script("micromamba", &url, &assets, install)
    ))
}

/// Shell (run as root) that installs AWS Mountpoint for S3 (Apache-2.0) from
/// AWS's release bucket on a Debian or Ubuntu guest.
pub fn install_mount_s3() -> String {
    let assets = [
        Asset {
            platform: LINUX_X86_64,
            target: "x86_64",
            sha256: MOUNT_S3_X86_64,
        },
        Asset {
            platform: LINUX_ARM64,
            target: "arm64",
            sha256: MOUNT_S3_ARM64,
        },
    ];
    script(
        "Mountpoint for S3",
        &format!(
            "https://s3.amazonaws.com/mountpoint-s3-release/{MOUNT_S3_VERSION}/$target/mount-s3-{MOUNT_S3_VERSION}-$target.deb"
        ),
        &assets,
        // apt takes a local file only by a name ending in .deb.
        r#"mv "$work/download" "$work/mount-s3.deb" || exit 1
(apt-get update -qq >/dev/null 2>&1 || true)
DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "$work/mount-s3.deb" >/dev/null || exit 1"#,
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use sha2::Digest;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::{Command, Output};

    fn stub(bin: &Path, name: &str, body: &str) {
        std::fs::create_dir_all(bin).unwrap();
        let p = bin.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Runs `script` in a real shell whose `uname` reports `os` and `arch` and
    /// whose `curl` serves `payload`, logging its arguments to `curl.log`.
    fn run(dir: &Path, os: &str, arch: &str, payload: &[u8], script: &str) -> Output {
        let bin = dir.join("bin");
        let tmp = dir.join("tmp");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(dir.join("payload"), payload).unwrap();
        stub(
            &bin,
            "uname",
            &format!("case \"$1\" in -s) echo {os} ;; -m) echo {arch} ;; esac"),
        );
        stub(
            &bin,
            "curl",
            r#"echo "$@" >>"$T/curl.log"
while [ $# -gt 0 ]; do [ "$1" = -o ] && out="$2"; shift; done
cp "$T/payload" "$out""#,
        );
        Command::new("/bin/sh")
            .arg("-c")
            .arg(script)
            .env("PATH", format!("{}:/usr/bin:/bin:/sbin", bin.display()))
            .env("T", dir)
            .env("TMPDIR", &tmp)
            .output()
            .unwrap()
    }

    fn stderr(o: &Output) -> String {
        String::from_utf8_lossy(&o.stderr).into_owned()
    }

    /// `script` over an asset with `sha256`, installing by copy to `$T/installed`.
    fn tool(sha256: &str) -> String {
        script(
            "tool",
            "https://example.com/tool-$target",
            &[Asset {
                platform: LINUX_X86_64,
                target: "x64",
                sha256,
            }],
            r#"cp "$work/download" "$T/installed" || exit 1"#,
        )
    }

    #[test]
    fn installs_only_what_matches_the_pin() {
        let d = tempfile::tempdir().unwrap();
        let good = hex::encode(sha2::Sha256::digest(b"good"));

        let o = run(d.path(), "Linux", "x86_64", b"tampered", &tool(&good));
        assert!(!o.status.success());
        assert!(stderr(&o).contains("is not the pinned"), "{}", stderr(&o));
        assert!(!d.path().join("installed").exists());

        let o = run(d.path(), "Linux", "x86_64", b"good", &tool(&good));
        assert!(o.status.success(), "{}", stderr(&o));
        assert_eq!(std::fs::read(d.path().join("installed")).unwrap(), b"good");

        // HTTPS only, redirects included, and nothing left behind.
        let log = std::fs::read_to_string(d.path().join("curl.log")).unwrap();
        for l in log.lines() {
            assert!(l.starts_with("--proto =https --proto-redir =https --tlsv1.2 -fsSL"));
            assert!(l.ends_with("https://example.com/tool-x64"), "{l}");
        }
        assert_eq!(
            std::fs::read_dir(d.path().join("tmp")).unwrap().count(),
            0,
            "the download directory is removed"
        );
    }

    #[test]
    fn an_unpinned_platform_downloads_nothing() {
        let d = tempfile::tempdir().unwrap();
        for s in [
            tool("00"),
            install_uv(""),
            install_micromamba("latest").unwrap(),
            install_mount_s3(),
            copy_uv("latest", "uv", "/x").unwrap(),
        ] {
            for (os, arch) in [("Linux", "riscv64"), ("FreeBSD", "x86_64")] {
                let o = run(d.path(), os, arch, b"x", &s);
                assert!(!o.status.success());
                assert!(stderr(&o).contains("is pinned for"), "{}", stderr(&o));
            }
        }
        assert!(!d.path().join("curl.log").exists());
    }

    /// The real scripts, given a file that is not the release: each names the
    /// URL it asked for, fails and reaches no install command.
    #[test]
    fn every_install_refuses_a_changed_file() {
        let d = tempfile::tempdir().unwrap();
        let dest = d.path().join("uv");
        for c in ["tar", "install", "apt-get", "sudo", "mv"] {
            stub(&d.path().join("bin"), c, "echo \"$0 $@\" >>\"$T/ran.log\"");
        }
        let scripts = [
            (install_uv(""), "uv/releases/download/0.12.19/uv-"),
            (install_uv("sudo -n "), "uv/releases/download/0.12.19/uv-"),
            (
                copy_uv("0.8.3", "uv", dest.to_str().unwrap()).unwrap(),
                "uv/releases/download/0.8.3/uv-",
            ),
            (
                install_micromamba("1.5.8").unwrap(),
                "download/1.5.8-0/micromamba-linux-",
            ),
            (install_mount_s3(), "mountpoint-s3-release/1.26.0/"),
        ];
        for (s, url) in &scripts {
            for arch in ["x86_64", "aarch64", "arm64"] {
                // A failure the caller's `&&` sees, as in `builder::render`.
                let o = run(
                    d.path(),
                    "Linux",
                    arch,
                    b"changed",
                    &format!("{s} && echo went-on"),
                );
                assert!(!o.status.success());
                assert!(o.stdout.is_empty());
                let e = stderr(&o);
                assert!(e.contains(url) && e.contains("is not the pinned"), "{e}");
            }
        }
        assert!(!d.path().join("ran.log").exists());
        assert!(!dest.exists());
    }

    /// A destination ending in `/` is a directory; one with a quote in it is
    /// only a name.
    #[test]
    fn uv_is_copied_where_it_was_asked_for() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("uv-x86_64-unknown-linux-musl");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("uv"), "binary").unwrap();
        let tgz = d.path().join("uv.tgz");
        let ok = Command::new("tar")
            .arg("-czf")
            .arg(&tgz)
            .arg("-C")
            .arg(d.path())
            .arg("uv-x86_64-unknown-linux-musl")
            .status()
            .unwrap();
        assert!(ok.success());
        let payload = std::fs::read(&tgz).unwrap();
        let sha = hex::encode(sha2::Sha256::digest(&payload));
        let pinned = release("uv", UV_RELEASES, UV_VERSION, "latest").unwrap().1;
        for (dest, at) in [("a/", "a/uv"), ("b/it's", "b/it's")] {
            let s = copy_uv("latest", "uv", &format!("{}/{dest}", d.path().display()))
                .unwrap()
                .replace(pinned, &sha);
            let o = run(d.path(), "Linux", "x86_64", &payload, &s);
            assert!(o.status.success(), "{}", stderr(&o));
            let p = d.path().join(at);
            assert_eq!(std::fs::read(&p).unwrap(), b"binary");
            assert_eq!(p.metadata().unwrap().permissions().mode() & 0o777, 0o755);
        }
    }

    #[test]
    fn an_installed_uv_is_kept() {
        let d = tempfile::tempdir().unwrap();
        stub(&d.path().join("bin"), "uv", "true");
        let o = run(d.path(), "Linux", "x86_64", b"x", &install_uv(""));
        assert!(o.status.success(), "{}", stderr(&o));
        assert!(!d.path().join("curl.log").exists());
    }

    #[test]
    fn tags_name_pinned_releases() {
        let uv = |t| release("uv", UV_RELEASES, UV_VERSION, t).map(|r| r.0);
        assert_eq!(uv("latest").unwrap(), UV_VERSION);
        assert_eq!(uv("0.8.3").unwrap(), "0.8.3");
        // 0.1 is not 0.10, 0.11, ...
        assert!(uv("0.1").unwrap().starts_with("0.1."));
        for t in ["99.0.0", "0.8.3-alpine", "", ".", "0.", "#", "nightly"] {
            let e = uv(t).unwrap_err().to_string();
            assert!(e.contains("no pinned SHA-256"), "{t}: {e}");
        }
        let mm = |t| release("micromamba", MICROMAMBA_RELEASES, MICROMAMBA_VERSION, t).map(|r| r.0);
        assert_eq!(mm("latest").unwrap(), MICROMAMBA_VERSION);
        // Every version Modal's image builders start from.
        for v in ["1.3.1", "1.5.8", "1.5.10", "2.1.1", "2.9.0"] {
            assert!(mm(v).unwrap().starts_with(&format!("{v}-")));
        }
        assert!(mm("99").is_err());
    }

    /// Rows are complete, newest first and named once, so a prefix finds the
    /// newest release and no digest was pasted twice.
    #[test]
    fn tables_are_well_formed() {
        for (table, min) in [(UV_RELEASES, 300), (MICROMAMBA_RELEASES, 40)] {
            let lines = table.lines().filter(|l| !l.starts_with('#')).count();
            let rows: Vec<Release> = releases(table).collect();
            assert_eq!(rows.len(), lines);
            assert!(rows.len() >= min);
            let mut digests = std::collections::HashSet::new();
            let mut last: Option<Vec<u32>> = None;
            for (v, x, a) in rows {
                for h in [x, a] {
                    assert!(
                        h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                        "{v}: {h}"
                    );
                    assert!(digests.insert(h), "{v}: {h} twice");
                }
                let n: Vec<u32> = v.split(['.', '-']).map(|p| p.parse().unwrap()).collect();
                assert!(last.is_none_or(|l| l > n), "{v} is out of order");
                last = Some(n);
            }
        }
    }
}
