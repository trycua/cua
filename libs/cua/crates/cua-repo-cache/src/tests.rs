//! The cache against real git: local repositories stand in for remotes, and
//! the helper runs as a Space runs it.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Config, EVICTION_GRACE, Outcome, Reason, RepoCache, RepoUrl, shim, store};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository with `n` commits, each adding a file of `kb` KiB of
/// pseudo-random bytes.
fn source(dir: &Path, name: &str, n: usize, kb: usize) -> RepoUrl {
    let path = dir.join(name);
    std::fs::create_dir_all(&path).unwrap();
    git(&path, &["init", "-q", "-b", "main"]);
    for i in 0..n {
        add_commit(&path, i, kb);
    }
    repo_url(&path)
}

fn add_commit(path: &Path, i: usize, kb: usize) {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15 ^ (i as u64 + 1).wrapping_mul(0xff51_afd7_ed55_8ccd);
    let bytes: Vec<u8> = (0..kb * 1024)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect();
    std::fs::write(path.join(format!("f{i}.bin")), bytes).unwrap();
    git(path, &["add", "."]);
    git(path, &["commit", "-q", "-m", &format!("c{i}")]);
}

fn repo_url(path: &Path) -> RepoUrl {
    let url = format!("file://{}", path.display());
    let key = hex::encode(&<sha2::Sha256 as sha2::Digest>::digest(url.as_bytes())[..8]);
    RepoUrl {
        url,
        key,
        host: "example.com".into(),
    }
}

/// Git writes packs read-only.
fn make_writable(p: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644)).unwrap();
}

fn cache(root: &Path, cap: Option<u64>) -> RepoCache {
    RepoCache::new(
        root,
        Config {
            enabled: true,
            cap_bytes: cap,
        },
    )
    .allowing_local_repos()
}

fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    let root = t.path().join("cache");
    std::fs::create_dir_all(&src).unwrap();
    (t, src, root)
}

#[tokio::test]
async fn the_first_sight_fills_a_verified_mirror_and_a_repeat_is_confirmed() {
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 3, 64);
    let c = cache(&root, Some(1 << 30));
    let out = c.ensure(&repo).await;
    let Outcome::Filled { bytes, .. } = out else {
        panic!("not filled: {out:?}");
    };
    assert!(bytes > 0);
    let e = c.entries();
    assert_eq!(e.len(), 1);
    assert_eq!(e[0].head, git(&src.join("a"), &["rev-parse", "HEAD"]));
    assert!(!e[0].packs.is_empty());
    // The Space-facing files are all there.
    for ext in ["ok", "url", "fresh", "json"] {
        assert!(store::side(&root, &repo.key, ext).is_file(), "{ext}");
    }
    assert!(
        std::fs::read_to_string(root.join("gitconfig"))
            .unwrap()
            .contains(&format!("cuarepo::{}::{}", repo.key, repo.url))
    );
    // A repeat within seconds is confirmed without asking the remote again.
    assert_eq!(c.ensure(&repo).await, Outcome::Refreshed { changed: false });
}

#[tokio::test]
async fn a_new_commit_on_the_remote_reaches_the_mirror_and_is_never_served_stale() {
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    let before = c.entries()[0].head.clone();
    add_commit(&src.join("a"), 99, 16);
    git(&src.join("a"), &["tag", "v1"]);
    // The lease stamp of the first fill is still fresh: age it, as time does.
    std::fs::write(store::side(&root, &repo.key, "fresh"), "1\n").unwrap();
    assert_eq!(c.ensure(&repo).await, Outcome::Refreshed { changed: true });
    let e = c.entries();
    assert_ne!(e[0].head, before);
    assert_eq!(e[0].head, git(&src.join("a"), &["rev-parse", "HEAD"]));
    // The mirror has the tag and the commit.
    let mirror = store::mirror_dir(&root, &repo.key);
    assert_eq!(
        git(&mirror, &["rev-parse", "v1"]),
        git(&src.join("a"), &["rev-parse", "v1"])
    );
    // No loose objects: a Space copies packs.
    assert!(
        std::fs::read_dir(mirror.join("objects"))
            .unwrap()
            .flatten()
            .all(|e| e.file_name().to_string_lossy().len() != 2),
        "loose objects in a mirror"
    );
}

#[tokio::test]
async fn a_mirror_that_stopped_verifying_is_dropped_and_not_served() {
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 2, 32);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    // A pack loses its tail.
    let pack = &c.entries()[0].packs[0].name;
    let p = store::mirror_dir(&root, &repo.key)
        .join("objects/pack")
        .join(pack);
    let len = std::fs::metadata(&p).unwrap().len();
    make_writable(&p);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&p)
        .unwrap()
        .set_len(len - 10)
        .unwrap();
    // The helper in a Space reports it skipped the mirror; the daemon checks
    // and drops it.
    c.ingest_guest_log(&format!("1700000000 skipped {} 0\n", repo.key));
    assert!(c.entries().is_empty());
    assert!(!store::mirror_dir(&root, &repo.key).exists());
    assert!(
        !std::fs::read_to_string(root.join("gitconfig"))
            .unwrap()
            .contains(&repo.key)
    );
    // A fill after that makes a new one.
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
}

#[tokio::test]
async fn the_cache_stays_within_its_cap_under_churn_and_drops_the_least_recently_used() {
    let (_t, src, root) = dirs();
    let cap: u64 = 700 * 1024;
    let c = cache(&root, Some(cap));
    let mut repos = Vec::new();
    for i in 0..8 {
        repos.push(source(&src, &format!("r{i}"), 2, 100));
    }
    for r in &repos {
        let _ = c.ensure(r).await;
        // Pretend each was last used long ago, so eviction may take it.
        for e in c.entries() {
            let mut e = e;
            e.used_ms = e
                .used_ms
                .saturating_sub(EVICTION_GRACE.as_millis() as u64 * 2)
                .min(store::now_ms() - 1_000_000);
            store::publish(&root, &e, None).unwrap();
        }
        let on_disk = store::dir_size(&store::m_dir(&root));
        let held: u64 = c.entries().iter().map(|e| e.bytes).sum();
        assert!(held <= cap, "held {held} over cap {cap}");
        // Everything under m/ (mirrors plus their small side files).
        assert!(
            on_disk <= cap + 16 * 1024,
            "on disk {on_disk} over cap {cap}"
        );
    }
    assert!(!c.entries().is_empty());
    assert!(c.entries().len() < 8);
}

#[tokio::test]
async fn nothing_is_taken_in_while_the_cache_is_full_of_recently_used_mirrors() {
    let (_t, src, root) = dirs();
    let a = source(&src, "a", 2, 100);
    let b = source(&src, "b", 2, 100);
    let c = cache(&root, Some(300 * 1024));
    assert!(matches!(c.ensure(&a).await, Outcome::Filled { .. }));
    // `a` was just used: it is not evicted for `b`, and `b` is not taken.
    assert_eq!(c.ensure(&b).await, Outcome::Skipped(Reason::CacheFull));
    assert_eq!(c.entries().len(), 1);
    assert!(std::fs::read_dir(store::tmp_dir(&root)).map_or(true, |mut d| d.next().is_none()));
}

/// Room held by mirrors nobody uses is room: they go for a new one, and for
/// one that grew.
#[tokio::test]
async fn a_mirror_nobody_uses_makes_room_for_another() {
    let (_t, src, root) = dirs();
    let (a, b) = (source(&src, "a", 2, 100), source(&src, "b", 2, 100));
    let c = cache(&root, Some(300 * 1024));
    let age = |key: &str| {
        let mut e = store::entry(&root, key).unwrap();
        e.used_ms -= EVICTION_GRACE.as_millis() as u64 * 2;
        store::publish(&root, &e, None).unwrap();
    };
    assert!(matches!(c.ensure(&a).await, Outcome::Filled { .. }));
    age(&a.key);
    let out = c.ensure(&b).await;
    assert!(matches!(out, Outcome::Filled { .. }), "{out:?}");
    let keys = || -> Vec<String> { c.entries().into_iter().map(|e| e.key).collect() };
    assert_eq!(keys(), std::slice::from_ref(&b.key));

    let small = source(&src, "small", 1, 40);
    let out = c.ensure(&small).await;
    assert!(matches!(out, Outcome::Filled { .. }), "{out:?}");
    age(&small.key);
    add_commit(&src.join("b"), 74, 80);
    std::fs::write(store::side(&root, &b.key, "fresh"), "1\n").unwrap();
    assert_eq!(c.ensure(&b).await, Outcome::Refreshed { changed: true });
    assert_eq!(keys(), std::slice::from_ref(&b.key));
}

#[tokio::test]
async fn a_repository_bigger_than_the_cache_is_not_cached() {
    let (_t, src, root) = dirs();
    let a = source(&src, "a", 3, 200);
    let c = cache(&root, Some(100 * 1024));
    assert!(matches!(
        c.ensure(&a).await,
        Outcome::Skipped(Reason::TooBig | Reason::CacheFull)
    ));
    assert!(c.entries().is_empty());
    assert!(store::dir_size(&root.join("tmp")) == 0);
}

#[tokio::test]
async fn off_means_nothing_is_cached_and_clear_empties_the_cache() {
    let (_t, src, root) = dirs();
    let a = source(&src, "a", 2, 16);
    let off = RepoCache::new(
        &root,
        Config {
            enabled: false,
            cap_bytes: None,
        },
    )
    .allowing_local_repos();
    assert_eq!(off.ensure(&a).await, Outcome::Skipped(Reason::Disabled));
    assert!(off.mount_source().is_none());
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&a).await, Outcome::Filled { .. }));
    assert_eq!(c.status().repos, 1);
    c.clear();
    assert_eq!(c.status().repos, 0);
    assert!(c.entries().is_empty());
    assert_eq!(
        store::dir_size(&store::m_dir(&root)),
        std::fs::metadata(root.join("m/..")).map(|_| 0).unwrap()
    );
}

#[tokio::test]
async fn an_unreachable_remote_is_a_quiet_skip() {
    let (_t, _src, root) = dirs();
    let c = cache(&root, Some(1 << 30));
    let missing = repo_url(Path::new("/nonexistent/cua-repo-cache-test"));
    assert!(matches!(
        c.ensure(&missing).await,
        Outcome::Skipped(Reason::Unreachable | Reason::Private)
    ));
    assert!(c.entries().is_empty());
}

#[tokio::test]
async fn hits_reported_by_a_space_show_in_the_week() {
    let (_t, src, root) = dirs();
    let a = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&a).await, Outcome::Filled { .. }));
    c.ingest_guest_log(&format!(
        "1700000000 hit_lease {k} 0\n1700000001 hit_checked {k} 1\n1700000002 failed {k} 0\n",
        k = a.key
    ));
    let s = c.status();
    assert_eq!((s.hits, s.misses, s.repos), (2, 1, 1));
    assert!(s.bytes_saved > 0 && s.bytes > 0);
}

/// A clone made the way a Space makes it: the cache's system git config, the
/// helper on PATH, the mirror under the cache root.
fn clone_like_a_space(root: &Path, url: &str, dest: &Path, extra: &[&str]) -> std::process::Output {
    space_clone(root, url, dest, extra).output().unwrap()
}

fn space_clone(root: &Path, url: &str, dest: &Path, extra: &[&str]) -> Command {
    let mut clone = Command::new("git");
    clone
        .args(["clone", "-q"])
        .args(extra)
        .arg(url)
        .arg(dest)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", root.join("gitconfig"))
        .env("CUA_REPO_CACHE_ROOT", root)
        .env("CUA_REPO_CACHE_LOG", root.join("guest.log"))
        .env(
            "PATH",
            format!(
                "{}:{}",
                root.join("bin").display(),
                std::env::var("PATH").unwrap()
            ),
        );
    clone
}

/// `git clone --reference` names a repository to borrow objects from: the
/// clone keeps borrowing from it, whatever the cache holds.
#[tokio::test]
async fn a_clone_that_borrows_from_another_repository_keeps_what_it_borrows() {
    let (t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    // The user's own copy has a commit the mirror does not.
    add_commit(&src.join("a"), 75, 16);
    git(&src, &["clone", "-q", "a", "mine"]);
    // Git finds its transports here first: this `https` one serves the test's
    // local repository.
    let bin = t.path().join("exec");
    std::fs::create_dir(&bin).unwrap();
    let https = bin.join("git-remote-https");
    std::fs::write(
        &https,
        "#!/bin/sh\nread -r _\nprintf 'connect\\n\\n'\nread -r _\nprintf '\\n'\n\
         exec git upload-pack \"${2#file://}\"\n",
    )
    .unwrap();
    store::set_mode(&https, 0o755).unwrap();
    let mine = src.join("mine");
    // Past the lease (the remote is asked), then within it.
    for fresh in [1, store::now_ms() / 1000] {
        std::fs::write(store::side(&root, &repo.key, "fresh"), format!("{fresh}\n")).unwrap();
        let dest = t.path().join(format!("clone-{fresh}"));
        let borrow = ["--reference", mine.to_str().unwrap()];
        let out = space_clone(&root, &repo.url, &dest, &borrow)
            .env("GIT_EXEC_PATH", &bin)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(git(&dest, &["fsck", "--connectivity-only"]), "");
        assert_eq!(
            git(&dest, &["rev-parse", "HEAD"]),
            git(&src.join("a"), &["rev-parse", "HEAD"])
        );
        let borrowed = std::fs::read_to_string(dest.join(".git/objects/info/alternates"));
        assert!(
            borrowed
                .as_ref()
                .is_ok_and(|b| b.contains("mine/.git/objects")),
            "{borrowed:?}"
        );
    }
}

#[tokio::test]
async fn a_clone_through_the_helper_is_complete_independent_and_matches_the_remote() {
    let (t, src, root) = dirs();
    let repo = source(&src, "a", 4, 64);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    // Within the lease the helper serves from the mirror with no remote.
    let dest = t.path().join("clone");
    let out = clone_like_a_space(&root, &repo.url, &dest, &[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        git(&dest, &["rev-parse", "HEAD"]),
        git(&src.join("a"), &["rev-parse", "HEAD"])
    );
    assert_eq!(git(&dest, &["fsck", "--connectivity-only"]), "");
    // Own objects: no alternate, and the packs are the clone's own files.
    assert!(!dest.join(".git/objects/info/alternates").exists());
    assert!(
        std::fs::read_dir(dest.join(".git/objects/pack"))
            .unwrap()
            .flatten()
            .count()
            >= 2
    );
    // The clone keeps the remote's own URL.
    assert_eq!(git(&dest, &["config", "remote.origin.url"]), repo.url);
    // The helper logged a lease hit that the daemon can read.
    let log = std::fs::read_to_string(root.join("guest.log")).unwrap();
    assert!(log.contains(&format!("hit_lease {}", repo.key)), "{log}");
    c.ingest_guest_log(&log);
    assert_eq!(c.status().hits, 1);
    // Removing the mirror afterwards leaves the clone whole.
    c.clear();
    assert_eq!(git(&dest, &["fsck", "--full"]), "");
    assert_eq!(git(&dest, &["log", "--oneline"]).lines().count(), 4);
}

/// The mount belongs to the host's user, not the Space's, and some gits
/// (2.39.5, say) then refuse `upload-pack`, after the helper took the fetch
/// over from the plain way. Others (2.50) only refuse to work in the
/// repository, so the `git` here asks that first.
#[tokio::test]
async fn the_mirror_of_another_user_is_served() {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    let (t, src, root) = dirs();
    let repo = source(&src, "a", 4, 64);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    let path = std::env::var("PATH").unwrap();
    let real = std::env::split_paths(&path)
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .unwrap();
    let bin = t.path().join("strict-bin");
    std::fs::create_dir(&bin).unwrap();
    let strict = bin.join("git");
    std::fs::write(
        &strict,
        format!(
            "#!/bin/sh\nreal='{}'\nfor mirror; do :; done\ncase \" $* \" in\n  \
             *' upload-pack '*)\n    config=\n    [ \"$1\" = -c ] && config=$2\n    \
             env -u GIT_DIR \"$real\" -c \"${{config:-core.bare=true}}\" -C \"$mirror\" \
             rev-parse --git-dir >/dev/null || exit 128 ;;\nesac\nexec \"$real\" \"$@\"\n",
            real.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&strict, std::fs::Permissions::from_mode(0o755)).unwrap();

    // What git runs for a clone that is just starting.
    let dest = t.path().join("clone");
    git(t.path(), &["init", "-q", dest.to_str().unwrap()]);
    let mut helper = Command::new(root.join("bin").join(shim::HELPER_NAME))
        .args(["origin", &format!("{}::{}", repo.key, repo.url)])
        .env("GIT_DIR", dest.join(".git"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1")
        .env("CUA_REPO_CACHE_ROOT", &root)
        .env("CUA_REPO_CACHE_LOG", root.join("guest.log"))
        .env("PATH", format!("{}:{path}", bin.display()))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Asks for the refs, then for nothing.
    helper
        .stdin
        .take()
        .unwrap()
        .write_all(b"capabilities\nconnect git-upload-pack\n0000")
        .unwrap();
    let out = helper.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let head = git(&src.join("a"), &["rev-parse", "HEAD"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(&head),
        "{out:?}"
    );
    let log = std::fs::read_to_string(root.join("guest.log")).unwrap();
    assert!(log.contains(&format!("hit_lease {}", repo.key)), "{log}");
}

#[tokio::test]
async fn a_clone_past_the_lease_without_a_remote_goes_the_plain_way_and_is_never_stale() {
    let (t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    // New commit upstream, the mirror not yet refreshed, the lease over.
    add_commit(&src.join("a"), 50, 16);
    std::fs::write(store::side(&root, &repo.key, "fresh"), "1\n").unwrap();
    // The helper hands over to `git remote-https`, which cannot reach a
    // file remote: the clone fails the same way a plain clone of this URL
    // would, and nothing stale is served.
    let dest = t.path().join("clone");
    let out = clone_like_a_space(&root, &repo.url, &dest, &[]);
    let plain = Command::new("git")
        .args(["clone", "-q", &repo.url])
        .arg(t.path().join("plain"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()
        .unwrap();
    assert!(plain.status.success());
    assert!(
        !out.status.success(),
        "a stale mirror must not be served past the lease"
    );
    assert!(!dest.join(".git/objects/info/alternates").exists());
}

#[tokio::test]
async fn a_mirror_that_fails_the_helper_checks_is_skipped_and_the_clone_is_plain() {
    let (t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    // Tamper: the pack is no longer the size that was verified.
    let pack = &c.entries()[0].packs[0].name;
    let p = store::mirror_dir(&root, &repo.key)
        .join("objects/pack")
        .join(pack);
    let mut data = std::fs::read(&p).unwrap();
    make_writable(&p);
    data.push(0);
    std::fs::write(&p, data).unwrap();
    let dest = t.path().join("clone");
    // Plain path: `git remote-https` cannot take a file URL, so this clone
    // fails; what matters is that the helper did not use the mirror.
    let _ = clone_like_a_space(&root, &repo.url, &dest, &[]);
    let log = std::fs::read_to_string(root.join("guest.log")).unwrap_or_default();
    assert!(!log.contains("hit_"), "{log}");
    assert!(log.contains(&format!("skipped {}", repo.key)), "{log}");
}

#[tokio::test]
async fn a_missing_mount_means_no_config_and_a_plain_clone() {
    let (t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    // The Space's system config includes a file that is gone.
    let sys = t.path().join("etc-gitconfig");
    std::fs::write(
        &sys,
        format!("[include]\n\tpath = {}/missing/gitconfig\n", root.display()),
    )
    .unwrap();
    let dest = t.path().join("clone");
    let out = Command::new("git")
        .args(["clone", "-q", &repo.url])
        .arg(&dest)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", &sys)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn the_helper_text_is_written_executable_and_is_valid_shell() {
    let (_t, _src, root) = dirs();
    let c = cache(&root, None);
    c.prepare().unwrap();
    let p = root.join("bin").join(shim::HELPER_NAME);
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o111,
        0o111
    );
    let out = Command::new("sh").arg("-n").arg(&p).output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn the_summary_is_plain_words() {
    use crate::{Status, size_words, time_words};
    assert_eq!(size_words(0), "0 MB");
    assert_eq!(size_words(340 * 1024 * 1024), "340 MB");
    assert_eq!(size_words(1_288_490_189), "1.2 GB");
    assert_eq!(size_words(5 << 30), "5 GB");
    assert_eq!(size_words(12 << 30), "12 GB");
    assert_eq!(time_words(20), "20 seconds");
    assert_eq!(time_words(125), "about 2 minutes");
    assert_eq!(time_words(3 * 3600), "about 3 hours");
    let s = Status {
        enabled: true,
        repos: 3,
        bytes: 1_288_490_189,
        cap_bytes: 5 << 30,
        hits: 8,
        misses: 2,
        seconds_saved: 125,
        bytes_saved: 0,
    };
    assert_eq!(s.size_line(), "Repos: 3, 1.2 GB of 5 GB");
    assert_eq!(
        s.week_line(),
        "Last week: 80% of clones came from the cache, about 2 minutes saved"
    );
    assert_eq!(Status::default().week_line(), "No clones yet this week");
    // No dot separators and no word the product avoids.
    for l in [s.size_line(), s.week_line()] {
        assert!(
            !l.contains('\u{b7}') && !l.to_lowercase().contains("device"),
            "{l}"
        );
    }
}

#[tokio::test]
async fn turning_the_cache_off_stops_spaces_using_what_it_holds() {
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let on = cache(&root, Some(1 << 30));
    assert!(matches!(on.ensure(&repo).await, Outcome::Filled { .. }));
    assert!(
        std::fs::read_to_string(root.join("gitconfig"))
            .unwrap()
            .contains(&repo.key)
    );
    let off = RepoCache::new(
        &root,
        Config {
            enabled: false,
            cap_bytes: None,
        },
    );
    off.sync_config();
    assert!(
        !std::fs::read_to_string(root.join("gitconfig"))
            .unwrap()
            .contains(&repo.key)
    );
    // A Space may still report a damaged mirror: that one goes, the rest stay
    // unused.
    let other = source(&src, "b", 2, 16);
    on.sync_config();
    assert!(matches!(on.ensure(&other).await, Outcome::Filled { .. }));
    off.sync_config();
    let packs = store::mirror_dir(&root, &other.key).join("objects/pack");
    let damaged = packs.join(&store::entry(&root, &other.key).unwrap().packs[0].name);
    std::fs::remove_file(damaged).unwrap();
    off.ingest_guest_log(&format!("1700000000 skipped {} 0\n", other.key));
    assert!(store::entry(&root, &other.key).is_none());
    assert!(
        !std::fs::read_to_string(root.join("gitconfig"))
            .unwrap()
            .contains(&repo.key),
        "the cache is on again"
    );
    // The mirrors stay until they are cleared, and come back when it is on again.
    assert_eq!(on.entries().len(), 1);
    on.sync_config();
    assert!(
        std::fs::read_to_string(root.join("gitconfig"))
            .unwrap()
            .contains(&repo.key)
    );
}

#[tokio::test]
async fn a_repository_the_cache_does_not_hold_clones_the_plain_way_without_the_helper() {
    let (t, src, root) = dirs();
    let held = source(&src, "held", 2, 16);
    let other = source(&src, "other", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&held).await, Outcome::Filled { .. }));
    // `other` has no mirror: its URL is not rewritten, the helper never runs.
    let dest = t.path().join("clone");
    let out = clone_like_a_space(&root, &other.url, &dest, &[]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        !root.join("guest.log").exists(),
        "the helper ran for an unmirrored repository"
    );
    assert_eq!(
        git(&dest, &["rev-parse", "HEAD"]),
        git(&src.join("other"), &["rev-parse", "HEAD"])
    );
}

#[tokio::test]
async fn an_object_written_in_one_clone_is_in_no_other_clone_and_not_in_the_mirror() {
    let (t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    let (a, b) = (t.path().join("a"), t.path().join("b"));
    for d in [&a, &b] {
        let out = clone_like_a_space(&root, &repo.url, d, &[]);
        assert!(out.status.success(), "{out:?}");
    }
    let canary = Command::new("sh")
        .current_dir(&a)
        .arg("-c")
        .arg("echo canary-object | git hash-object -w --stdin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    let h = String::from_utf8(canary.stdout).unwrap().trim().to_string();
    let seen = |dir: &Path| {
        Command::new("git")
            .current_dir(dir)
            .args(["cat-file", "-e", &h])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success()
    };
    assert!(seen(&a));
    assert!(!seen(&b), "another clone sees it");
    assert!(
        !seen(&store::mirror_dir(&root, &repo.key)),
        "the mirror has it"
    );
}

/// A refresh uses the cache's own settings only: it runs no hook and no
/// configured command that a mirror names.
#[tokio::test]
async fn a_refresh_runs_no_program_a_mirror_names() {
    let (t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    let mirror = store::mirror_dir(&root, &repo.key);
    assert!(
        !mirror.join("hooks").exists(),
        "a mirror is made without hooks"
    );

    let ran = t.path().join("ran");
    let program = t.path().join("program");
    let write_program = |p: &Path| {
        std::fs::write(p, format!("#!/bin/sh\necho x >>'{}'\n", ran.display())).unwrap();
        store::set_mode(p, 0o755).unwrap();
    };
    write_program(&program);
    let hooks = t.path().join("other-hooks");
    let names = [
        "reference-transaction",
        "post-update",
        "pre-auto-gc",
        "post-index-change",
    ];
    let add_programs = |config_hooks: bool| {
        for dir in [mirror.join("hooks"), hooks.clone()] {
            std::fs::create_dir_all(&dir).unwrap();
            for n in names {
                write_program(&dir.join(n));
            }
        }
        let mut config = format!(
            "[core]\n\trepositoryformatversion = 0\n\tbare = true\n\
             \tfsmonitor = {p}\n\tsshCommand = {p}\n\talternateRefsCommand = {p}\n\
             [credential]\n\thelper = {p}\n\
             [gc]\n\trecentObjectsHook = {p}\n",
            p = program.display()
        );
        if config_hooks {
            config.push_str(&format!("[core]\n\thooksPath = {}\n", hooks.display()));
        }
        std::fs::write(mirror.join("config"), config).unwrap();
    };

    // The hooks do run for a git that is not the cache's own: the test
    // would notice.
    for config_hooks in [false, true] {
        add_programs(config_hooks);
        git(&mirror, &["update-ref", "refs/heads/probe", "HEAD"]);
        assert!(ran.exists(), "the hook works with a plain git");
        std::fs::remove_file(&ran).unwrap();
        git(&mirror, &["update-ref", "-d", "refs/heads/probe"]);
        std::fs::remove_file(&ran).unwrap();
    }

    for (i, config_hooks) in [false, true].into_iter().enumerate() {
        // A refresh with something to fetch updates refs and checks.
        add_commit(&src.join("a"), 60 + i, 16);
        std::fs::write(store::side(&root, &repo.key, "fresh"), "1\n").unwrap();
        add_programs(config_hooks);
        assert_eq!(c.ensure(&repo).await, Outcome::Refreshed { changed: true });
        assert!(!ran.exists(), "a refresh ran a program the mirror names");
        assert!(!mirror.join("hooks").exists());
        assert!(
            !std::fs::read_to_string(mirror.join("config"))
                .unwrap()
                .contains("program")
        );
        assert_eq!(
            c.entries()[0].head,
            git(&src.join("a"), &["rev-parse", "HEAD"])
        );
    }
}

/// The command line alone keeps a repository's hooks and commands from
/// running, before anything in the repository is cleaned.
#[tokio::test]
async fn the_git_command_alone_runs_no_hook() {
    let (t, src, _root) = dirs();
    source(&src, "a", 1, 1);
    let dir = src.join("a");
    let ran = t.path().join("ran");
    let hook = dir.join(".git/hooks/reference-transaction");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(&hook, format!("#!/bin/sh\necho x >>'{}'\n", ran.display())).unwrap();
    store::set_mode(&hook, 0o755).unwrap();
    git(&dir, &["config", "core.hooksPath", ".git/hooks"]);
    git(&dir, &["update-ref", "refs/heads/probe", "HEAD"]);
    assert!(ran.exists(), "the hook works with a plain git");
    std::fs::remove_file(&ran).unwrap();

    let bin = crate::git::binary().unwrap();
    let mut cmd = crate::git::command(&bin, t.path(), "https");
    cmd.current_dir(&dir)
        .args(["update-ref", "refs/heads/probe2", "HEAD"]);
    let r = crate::git::run(cmd, std::time::Duration::from_secs(30))
        .await
        .unwrap();
    assert!(r.ok, "{r:?}");
    assert!(!ran.exists(), "the cache's git ran a hook");
    // And it reads no repository but an `https` one.
    let mut cmd = crate::git::command(&bin, t.path(), "https");
    cmd.args(["ls-remote", &repo_url(&dir).url]);
    let r = crate::git::run(cmd, std::time::Duration::from_secs(30))
        .await
        .unwrap();
    assert!(!r.ok && r.stderr.contains("not allowed"), "{r:?}");
}

#[test]
fn a_write_replaces_a_link_and_never_goes_through_one() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let t = tempfile::tempdir().unwrap();
    let dir = t.path().join("d");
    std::fs::create_dir(&dir).unwrap();
    let outside = t.path().join("outside");
    std::fs::write(&outside, "kept").unwrap();
    let path = dir.join("k.json");
    symlink(&outside, &path).unwrap();
    // The name an older version used for its temporary file.
    let old_tmp = path.with_extension(format!("tmp{}", std::process::id()));
    symlink(&outside, &old_tmp).unwrap();
    store::write_atomic(&path, b"new").unwrap();
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept");
    let meta = std::fs::symlink_metadata(&path).unwrap();
    assert!(meta.is_file());
    assert_eq!(meta.permissions().mode() & 0o777, 0o644);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    // No temporary file is left, after a write that failed either.
    std::fs::remove_file(&old_tmp).unwrap();
    let taken = dir.join("taken");
    std::fs::create_dir(&taken).unwrap();
    assert!(store::write_atomic(&taken, b"x").is_err());
    let mut left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["k.json", "taken"]);
}

#[test]
fn the_cache_directories_are_real_and_only_this_user_writes_to_them() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    let (t, _src, root) = dirs();
    std::fs::create_dir(&root).unwrap();
    store::set_mode(&root, 0o777).unwrap();
    cache(&root, None).prepare().unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    for d in [root.clone(), root.join("m"), root.join("bin")] {
        assert_eq!(mode(&d), 0o755, "{}", d.display());
    }
    for d in ["tmp", "trash", "home"] {
        assert_eq!(mode(&root.join(d)), 0o700, "{d}");
    }
    // A link where a directory of the cache goes turns the cache off
    // instead of filling what it names.
    let elsewhere = t.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let linked = t.path().join("linked");
    symlink(&elsewhere, &linked).unwrap();
    assert!(cache(&linked, None).mount_source().is_none());
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn the_cache_has_a_directory_of_its_own_and_drops_what_an_older_version_kept() {
    use std::os::unix::fs::symlink;
    let t = tempfile::tempdir().unwrap();
    let home = t.path().join("home");
    let jobs = home.join("job-cache");
    let root = RepoCache::root_in(&home);
    assert!(!root.starts_with(&jobs) && !jobs.starts_with(&root));
    assert_eq!(root.parent(), Some(home.as_path()));

    let outside = t.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("kept"), "x").unwrap();
    let kept = || assert!(outside.join("kept").is_file());
    let legacy = jobs.join("repos");
    std::fs::create_dir_all(legacy.join("m/0123456789abcdef.git")).unwrap();
    std::fs::write(legacy.join("gitconfig"), "old").unwrap();
    symlink(&outside, legacy.join("m/link")).unwrap();
    std::fs::create_dir_all(jobs.join("uv")).unwrap();
    let c = RepoCache::in_home(&home, Config::default());
    assert_eq!(c.root(), root);
    c.prepare().unwrap();
    let empty = || {
        assert!(std::fs::symlink_metadata(&legacy).unwrap().is_dir());
        assert_eq!(std::fs::read_dir(&legacy).unwrap().count(), 0);
    };
    empty();
    kept();
    assert!(c.entries().is_empty(), "nothing is taken over");
    assert!(jobs.join("uv").is_dir(), "the tool caches stay");

    // A link in its place goes; what it names stays.
    std::fs::remove_dir(&legacy).unwrap();
    symlink(&outside, &legacy).unwrap();
    store::retire_legacy(&legacy).unwrap();
    empty();
    kept();
    // Without one, none is made.
    std::fs::remove_dir(&legacy).unwrap();
    store::retire_legacy(&legacy).unwrap();
    assert!(!legacy.exists());
}

/// Answers each `GET` with what `answer` makes of its path: a status code, a
/// `Location` and a body.
fn http_server(
    answer: impl Fn(&str) -> (u16, Option<String>, Vec<u8>) + Send + 'static,
) -> std::net::SocketAddr {
    use std::io::{BufRead as _, BufReader, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
            let Some(Ok(first)) = lines.next() else {
                continue;
            };
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            let path = first.split(' ').nth(1).unwrap_or("/").to_string();
            let (code, location, body) = answer(&path);
            let location = location.map_or(String::new(), |l| format!("Location: {l}\r\n"));
            let _ = write!(
                stream,
                "HTTP/1.1 {code} X\r\n{location}Content-Type: text/plain\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        }
    });
    addr
}

/// A public host can answer with a redirect to a host only this machine
/// reaches: what is there is not mirrored for a Space. A redirect to where a
/// repository may come from is followed.
#[tokio::test]
async fn a_redirect_leads_only_to_a_host_a_repository_may_come_from() {
    let (_t, src, root) = dirs();
    source(&src, "a", 2, 16);
    git(&src, &["clone", "-q", "--bare", "a", "bare.git"]);
    let bare = src.join("bare.git");
    git(&bare, &["repack", "-a", "-d", "-q"]);
    git(&bare, &["update-server-info"]);
    let inside = http_server(move |path| {
        let path = path.split('?').next().unwrap_or("");
        let file = path
            .strip_prefix("/moved/a.git/")
            .and_then(|p| std::fs::read(bare.join(p)).ok());
        file.map_or((404, None, vec![]), |body| (200, None, body))
    });
    let public = http_server(move |path| {
        let to = path.replacen("/o/a/", "/moved/a.git/", 1);
        (302, Some(format!("http://{inside}{to}")), vec![])
    });
    let mut repo = repo_url(Path::new("/"));
    repo.url = format!("http://{public}/o/a");
    repo.host = "1.1.1.1".into();

    let mut c = cache(&root, Some(1 << 30));
    c.policy = crate::Policy {
        allow: "http",
        check_host: true,
        ..crate::STRICT
    };
    assert_eq!(
        c.ensure(&repo).await,
        Outcome::Skipped(Reason::HostNotPublic)
    );
    assert!(c.entries().is_empty());

    let (_t2, _, root) = dirs();
    let mut c = cache(&root, Some(1 << 30));
    c.policy = crate::Policy {
        allow: "http",
        check_host: false,
        ..crate::STRICT
    };
    let filled = c.ensure(&repo).await;
    assert!(matches!(filled, Outcome::Filled { .. }), "{filled:?}");
    let e = c.entries();
    assert_eq!(e[0].url, repo.url, "kept under the URL a clone names");
    assert_eq!(e[0].head, git(&src.join("a"), &["rev-parse", "HEAD"]));
}

/// What a refresh cut short after its fetch leaves: the mirror's refs and a
/// new pack, neither on the record.
fn fetch_without_recording(mirror: &Path, repo: &RepoUrl) {
    git(
        mirror,
        &[
            "-c",
            "fetch.unpackLimit=1",
            "fetch",
            "-q",
            &repo.url,
            "+refs/heads/*:refs/heads/*",
        ],
    );
}

fn pack_names(mirror: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(mirror.join("objects/pack"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".pack"))
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn a_clone_during_a_refresh_has_every_object_its_refs_need() {
    let (t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    add_commit(&src.join("a"), 70, 16);
    fetch_without_recording(&store::mirror_dir(&root, &repo.key), &repo);
    store::stamp_fresh(&root, &repo.key, store::now_ms()).unwrap();
    let dest = t.path().join("clone");
    let out = clone_like_a_space(&root, &repo.url, &dest, &[]);
    assert!(out.status.success(), "{out:?}");
    assert!(!dest.join(".git/objects/info/alternates").exists());
    c.clear();
    assert_eq!(git(&dest, &["fsck", "--full"]), "");
    assert_eq!(git(&dest, &["log", "--oneline"]).lines().count(), 3);
}

#[tokio::test]
async fn a_refresh_records_the_packs_an_interrupted_one_left() {
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    add_commit(&src.join("a"), 71, 16);
    let mirror = store::mirror_dir(&root, &repo.key);
    fetch_without_recording(&mirror, &repo);
    std::fs::write(store::side(&root, &repo.key, "fresh"), "1\n").unwrap();
    assert_eq!(c.ensure(&repo).await, Outcome::Refreshed { changed: false });
    let e = &c.entries()[0];
    let recorded: Vec<String> = e.packs.iter().map(|p| p.name.clone()).collect();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded, pack_names(&mirror));
    assert_eq!(e.head, git(&src.join("a"), &["rev-parse", "HEAD"]));
    let ok = std::fs::read_to_string(store::side(&root, &repo.key, "ok")).unwrap();
    assert!(recorded.iter().all(|n| ok.contains(n)), "{ok}");
}

#[tokio::test]
async fn a_refresh_removes_the_partial_packs_a_stopped_download_left() {
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    let packs = store::mirror_dir(&root, &repo.key).join("objects/pack");
    let (old, running) = (packs.join("tmp_pack_old"), packs.join("tmp_pack_new"));
    for p in [&old, &running] {
        std::fs::write(p, vec![0u8; 4096]).unwrap();
    }
    std::fs::File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    std::fs::write(store::side(&root, &repo.key, "fresh"), "1\n").unwrap();
    assert_eq!(c.ensure(&repo).await, Outcome::Refreshed { changed: false });
    assert!(!old.exists(), "the partial pack stays for good");
    assert!(running.exists(), "another download may be writing it");
}

#[tokio::test]
async fn a_refresh_is_no_use_of_a_mirror() {
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    let mut e = c.entries().remove(0);
    e.used_ms -= 3_600_000;
    store::publish(&root, &e, None).unwrap();
    for changed in [false, true] {
        if changed {
            add_commit(&src.join("a"), 72, 16);
        }
        std::fs::write(store::side(&root, &repo.key, "fresh"), "1\n").unwrap();
        assert_eq!(c.ensure(&repo).await, Outcome::Refreshed { changed });
        assert_eq!(c.entries()[0].used_ms, e.used_ms, "changed: {changed}");
    }
}

#[tokio::test]
async fn commands_that_name_many_repositories_start_a_bounded_number_of_tasks() {
    let (_t, _src, root) = dirs();
    let c = cache(&root, Some(1 << 30));
    let tasks = || {
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    };
    // None of the tasks runs: this test never waits.
    let before = tasks();
    for _ in 0..50 {
        c.learn("git clone https://example.com/o/same");
    }
    assert_eq!(tasks() - before, 1, "one repository, one task");
    for i in 0..500 {
        c.learn(&format!("git clone https://example.com/o/r{i}"));
    }
    assert!(tasks() - before <= 64, "{} tasks", tasks() - before);
}

#[tokio::test]
async fn clones_of_a_private_repository_at_once_ask_its_host_once() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let host = http_server(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        (401, None, vec![])
    });
    let (_t, _src, root) = dirs();
    let mut c = cache(&root, Some(1 << 30));
    c.policy = crate::Policy {
        allow: "http",
        check_host: false,
        ..crate::STRICT
    };
    let repo = |name: &str| {
        let mut r = repo_url(Path::new(name));
        r.url = format!("http://{host}{name}");
        r
    };
    let private = Outcome::Skipped(Reason::Private);
    assert_eq!(c.ensure(&repo("/o/one")).await, private);
    let once = asked.swap(0, Ordering::SeqCst);
    assert!(once > 0);
    let many = repo("/o/many");
    let all = tokio::join!(c.ensure(&many), c.ensure(&many), c.ensure(&many));
    assert_eq!(all, (private, private, private));
    assert_eq!(asked.load(Ordering::SeqCst), once);
}

/// Every record of a use waits for the disk: a Space that logs a thousand
/// does not hold the daemon up for each.
#[tokio::test]
async fn a_long_guest_log_records_the_use_of_a_mirror_once() {
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 1, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    let before = store::TOUCHES.get();
    c.ingest_guest_log(&format!("1700000000 hit_lease {} 0\n", repo.key).repeat(1000));
    assert_eq!(store::TOUCHES.get() - before, 1);
    // Each still counts.
    assert_eq!(crate::stats::week(&root).hits, 1000);
}

/// A host says "not found" for a repository that is gone or turned private:
/// what a Space cloned before is not served to the others any more.
#[tokio::test]
async fn a_mirror_of_a_repository_that_is_gone_is_dropped() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (_t, src, root) = dirs();
    source(&src, "a", 2, 16);
    git(&src, &["clone", "-q", "--bare", "a", "bare.git"]);
    let bare = src.join("bare.git");
    git(&bare, &["repack", "-a", "-d", "-q"]);
    git(&bare, &["update-server-info"]);
    let gone = Arc::new(AtomicBool::new(false));
    let now_gone = gone.clone();
    let host = http_server(move |path| {
        let path = path.split('?').next().unwrap_or("");
        let file = path
            .strip_prefix("/o/r/")
            .filter(|_| !now_gone.load(Ordering::SeqCst))
            .and_then(|p| std::fs::read(bare.join(p)).ok());
        file.map_or((404, None, vec![]), |body| (200, None, body))
    });
    let mut c = cache(&root, Some(1 << 30));
    c.policy = crate::Policy {
        allow: "http",
        check_host: false,
        ..crate::STRICT
    };
    let mut repo = repo_url(Path::new("/o/r"));
    repo.url = format!("http://{host}/o/r");
    let out = c.ensure(&repo).await;
    assert!(matches!(out, Outcome::Filled { .. }), "{out:?}");
    gone.store(true, Ordering::SeqCst);
    std::fs::write(store::side(&root, &repo.key, "fresh"), "1\n").unwrap();
    assert_eq!(c.ensure(&repo).await, Outcome::Skipped(Reason::Private));
    assert!(c.entries().is_empty(), "still served");
    assert!(!store::mirror_dir(&root, &repo.key).exists());
}

#[tokio::test]
async fn a_download_leaves_the_disk_its_free_space() {
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 3, 200);
    let full = Outcome::Skipped(Reason::DiskFull);
    let mut c = cache(&root, Some(1 << 30));
    // Room to start, not to finish.
    c.policy.free_bytes = |_| Some(crate::fill::KEEP_FREE_BYTES + 100 * 1024);
    assert_eq!(c.ensure(&repo).await, full);
    assert!(c.entries().is_empty());
    assert_eq!(store::dir_size(&root.join("tmp")), 0);
    c.policy.free_bytes = |_| None;
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    // A refresh downloads too.
    add_commit(&src.join("a"), 73, 200);
    std::fs::write(store::side(&root, &repo.key, "fresh"), "1\n").unwrap();
    c.policy.free_bytes = |_| Some(crate::fill::KEEP_FREE_BYTES - 1);
    assert_eq!(c.ensure(&repo).await, full);
    assert_eq!(c.entries().len(), 1, "the mirror stays");
}

/// The remote can change while a download runs, so the time a Space trusts a
/// mirror for counts from when the remote's refs were read.
#[tokio::test]
async fn a_long_download_does_not_make_a_mirror_look_fresher_than_it_is() {
    /// When room for the download was looked at: after the refs were read.
    fn slow(root: &Path) -> Option<u64> {
        let seen = root.join("seen");
        if !seen.exists() {
            std::fs::write(seen, (store::now_ms() / 1000).to_string()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
        None
    }
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let mut c = cache(&root, Some(1 << 30));
    c.policy.free_bytes = slow;
    let secs = |p: PathBuf| -> u64 { std::fs::read_to_string(p).unwrap().trim().parse().unwrap() };
    for refresh in [false, true] {
        if refresh {
            add_commit(&src.join("a"), 74, 16);
            std::fs::write(store::side(&root, &repo.key, "fresh"), "1\n").unwrap();
            std::fs::remove_file(root.join("seen")).unwrap();
        }
        let out = c.ensure(&repo).await;
        assert!(!matches!(out, Outcome::Skipped(_)), "{out:?}");
        let (fresh, seen) = (
            secs(store::side(&root, &repo.key, "fresh")),
            secs(root.join("seen")),
        );
        assert!(
            fresh > 1 && fresh <= seen,
            "refresh {refresh}: {fresh} > {seen}"
        );
        assert!(c.entries()[0].refreshed_ms / 1000 <= seen);
    }
}

/// A public repository that cannot be cached is not downloaded again for
/// every clone of it, and says why each time. More room is a reason to try.
#[tokio::test]
async fn a_repository_that_cannot_be_cached_is_not_downloaded_for_every_clone() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (_t, src, root) = dirs();
    source(&src, "a", 3, 200);
    git(&src, &["clone", "-q", "--bare", "a", "bare.git"]);
    let bare = src.join("bare.git");
    git(&bare, &["repack", "-a", "-d", "-q"]);
    git(&bare, &["update-server-info"]);
    let packs = Arc::new(AtomicUsize::new(0));
    let (count, served) = (packs.clone(), bare.clone());
    let host = http_server(move |path| {
        let path = path.split('?').next().unwrap_or("");
        if path.ends_with(".pack") {
            count.fetch_add(1, Ordering::SeqCst);
        }
        let file = path
            .strip_prefix("/o/")
            .and_then(|p| p.split_once('/'))
            .and_then(|(_, p)| std::fs::read(served.join(p)).ok());
        file.map_or((404, None, vec![]), |body| (200, None, body))
    });
    let small = |cap: u64| {
        let mut c = cache(&root, Some(cap));
        c.policy = crate::Policy {
            allow: "http",
            check_host: false,
            ..crate::STRICT
        };
        c
    };
    let repo = |name: &str| {
        let mut r = repo_url(Path::new(name));
        r.url = format!("http://{host}/o/{name}");
        r
    };

    let big = repo("big");
    let c = small(100 * 1024);
    let too_big = Outcome::Skipped(Reason::TooBig);
    assert_eq!(c.ensure(&big).await, too_big);
    assert_eq!(packs.swap(0, Ordering::SeqCst), 1);
    assert_eq!(c.ensure(&big).await, too_big);
    assert_eq!(packs.load(Ordering::SeqCst), 0, "downloaded again");
    let roomy = small(1 << 30);
    let out = roomy.ensure(&big).await;
    assert!(matches!(out, Outcome::Filled { .. }), "{out:?}");

    // `HEAD` names a branch that is not there: nothing to serve.
    std::fs::write(bare.join("HEAD"), "ref: refs/heads/gone\n").unwrap();
    packs.store(0, Ordering::SeqCst);
    let headless = repo("headless");
    let bad = Outcome::Skipped(Reason::VerifyFailed);
    assert_eq!(roomy.ensure(&headless).await, bad);
    assert_eq!(packs.swap(0, Ordering::SeqCst), 1);
    assert_eq!(roomy.ensure(&headless).await, bad);
    assert_eq!(packs.load(Ordering::SeqCst), 0, "downloaded again");
}

/// What a process that has not used `root` yet does first.
fn first_use_by_another_process(root: &Path) {
    crate::state().swept.lock().unwrap().remove(root);
    cache(root, None).prepare().unwrap();
}

/// The `cua` command and the app open the cache the daemon is filling.
#[tokio::test]
async fn a_process_that_starts_leaves_the_download_of_another_alone() {
    // Asked for in the middle of a fill, once its directory is there.
    fn another_starts(root: &Path) -> Option<u64> {
        first_use_by_another_process(root);
        let at_work = std::fs::read_dir(store::tmp_dir(root)).unwrap().count() > 0;
        Some(if at_work { 1 << 40 } else { 0 })
    }
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let mut c = cache(&root, Some(1 << 30));
    c.policy.free_bytes = another_starts;
    let out = c.ensure(&repo).await;
    assert!(matches!(out, Outcome::Filled { .. }), "{out:?}");
    // What nobody works on goes at the next start.
    let left = store::tmp_dir(&root).join("left.git");
    std::fs::create_dir(&left).unwrap();
    first_use_by_another_process(&root);
    assert!(!left.exists());
}

/// A crash between two steps leaves a mirror nothing lists: it would take its
/// room on the disk for good, outside the cap.
#[tokio::test]
async fn a_mirror_nothing_lists_is_removed_at_the_next_start() {
    let (_t, src, root) = dirs();
    let c = cache(&root, Some(1 << 30));
    let repos = ["a", "b", "c"].map(|name| source(&src, name, 2, 16));
    for repo in &repos {
        assert!(matches!(c.ensure(repo).await, Outcome::Filled { .. }));
    }
    let [no_stamp, no_record, whole] = repos;
    std::fs::remove_file(store::side(&root, &no_stamp.key, "ok")).unwrap();
    std::fs::write(store::side(&root, &no_record.key, "json"), "{}").unwrap();
    first_use_by_another_process(&root);
    assert!(!store::mirror_dir(&root, &no_stamp.key).exists());
    assert!(!store::mirror_dir(&root, &no_record.key).exists());
    assert_eq!(
        c.entries().iter().map(|e| &e.key).collect::<Vec<_>>(),
        [&whole.key]
    );
}

/// A download that was waiting or running when the cache was turned off must
/// not turn it on again for the Spaces.
#[tokio::test]
async fn work_in_hand_does_not_undo_turning_the_cache_off() {
    let (_t, src, root) = dirs();
    let on = cache(&root, Some(1 << 30));
    let first = source(&src, "a", 2, 16);
    assert!(matches!(on.ensure(&first).await, Outcome::Filled { .. }));
    let config = || std::fs::read_to_string(root.join("gitconfig")).unwrap();
    assert!(config().contains(&first.key));

    let off = RepoCache::new(
        &root,
        Config {
            enabled: false,
            cap_bytes: None,
        },
    );
    off.sync_config();
    // What a fill does when it ends.
    crate::shim::write_config(&root).unwrap();
    assert!(!config().contains(&first.key), "a fill turned it on again");
    // One whose turn comes now, with the setting it read before.
    let second = source(&src, "b", 2, 16);
    assert_eq!(on.ensure(&second).await, Outcome::Skipped(Reason::Disabled));
    assert!(!config().contains("insteadOf"));

    // On again: whoever reads the settings now uses it.
    on.prepare().unwrap();
    assert!(config().contains(&first.key));
    assert!(matches!(on.ensure(&second).await, Outcome::Filled { .. }));
}

/// A refresh replaces packs before it records them. A Space that sees that
/// reports a mirror that failed its checks; it is not damaged.
#[tokio::test]
async fn a_mirror_being_refreshed_is_not_dropped_as_damaged() {
    let (_t, src, root) = dirs();
    let repo = source(&src, "a", 2, 16);
    let c = cache(&root, Some(1 << 30));
    assert!(matches!(c.ensure(&repo).await, Outcome::Filled { .. }));
    let mut e = c.entries().remove(0);
    e.packs[0].size += 1;
    store::publish(&root, &e, None).unwrap();
    let report = format!("1700000000 skipped {} 0\n", repo.key);
    let refreshing = store::try_lock(&root).unwrap().unwrap();
    c.ingest_guest_log(&report);
    assert!(store::entry(&root, &repo.key).is_some());
    drop(refreshing);
    c.ingest_guest_log(&report);
    assert!(store::entry(&root, &repo.key).is_none());
}
