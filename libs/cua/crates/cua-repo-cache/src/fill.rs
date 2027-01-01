//! Filling, refreshing, verifying and evicting mirrors.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::git::{self, GitError};
use crate::store::{self, Entry, Pack, now_ms};
use crate::url::{self, RepoUrl};
use crate::{EVICTION_GRACE, Policy, RepoCache, shim, state};

const LS_REMOTE_LIMIT: Duration = Duration::from_secs(25);
/// The most memory git may take to list a remote's refs: several times what
/// the longest list the cache takes needs.
const LS_REMOTE_MEMORY: u64 = 512 << 20;
const FILL_LIMIT: Duration = Duration::from_secs(20 * 60);
const VERIFY_LIMIT: Duration = Duration::from_secs(10 * 60);
/// A repository found private is not asked again for this long; one that
/// could not be reached, for less.
const PRIVATE_FOR: Duration = Duration::from_secs(30 * 60);
const UNREACHABLE_FOR: Duration = Duration::from_secs(60);
/// One whose download was thrown away (too big, or it does not verify) is not
/// downloaded again for this long: every clone would cost the whole download.
const UNUSABLE_FOR: Duration = Duration::from_secs(30 * 60);
/// The same for a download that failed, which may be the network's doing.
const FILL_FAILED_FOR: Duration = Duration::from_secs(5 * 60);
/// A mirror confirmed this recently is not asked about again.
const CONFIRMED_FOR_SECS: u64 = 5;
/// Packs a mirror may hold before it is repacked into one.
const MAX_PACKS: usize = 8;
/// How often a fill looks whether another process is done with the cache.
const LOCK_POLL: Duration = Duration::from_millis(200);
/// Free disk the cache leaves alone.
pub(crate) const KEEP_FREE_BYTES: u64 = 1 << 30;
/// A partial download not written to for this long belongs to no running git.
const ABANDONED_AFTER: Duration = Duration::from_secs(10 * 60);

/// What [`RepoCache::ensure`] did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// A new mirror: its size, and what the network clone took.
    Filled { bytes: u64, secs: f64 },
    /// An existing mirror, checked against the remote's refs: whether the
    /// remote had changed.
    Refreshed { changed: bool },
    /// Nothing cached, and why.
    Skipped(Reason),
}

/// Why a repository is not cached or a mirror was not used: a fixed list
/// (these are the words telemetry sends).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    Disabled,
    NoGit,
    UnsupportedUrl,
    HostNotPublic,
    /// Needs a credential, or is not found without one.
    Private,
    Unreachable,
    /// Larger than the cache may hold, or than git may take memory for.
    TooBig,
    /// No room, with everything in it recently used.
    CacheFull,
    DiskFull,
    VerifyFailed,
    FillFailed,
}

impl Reason {
    /// The fixed word.
    pub fn word(self) -> &'static str {
        match self {
            Reason::Disabled => "disabled",
            Reason::NoGit => "no_git",
            Reason::UnsupportedUrl => "unsupported_url",
            Reason::HostNotPublic => "host_not_public",
            Reason::Private => "private",
            Reason::Unreachable => "unreachable",
            Reason::TooBig => "too_big",
            Reason::CacheFull => "cache_full",
            Reason::DiskFull => "disk_full",
            Reason::VerifyFailed => "verify_failed",
            Reason::FillFailed => "fill_failed",
        }
    }
}

/// A repository that is not cached for now ([`crate::State::negative`]).
pub(crate) struct Refused {
    until: Instant,
    reason: Reason,
    /// The cap it was judged against.
    cap: u64,
}

impl Refused {
    /// Whether this still holds for a cache of `cap` bytes. One too big is
    /// tried again when the cap was raised; the default cap follows the free
    /// disk, so a small change is no raise.
    fn holds(&self, cap: u64) -> bool {
        self.until > Instant::now()
            && (self.reason != Reason::TooBig || cap <= self.cap.saturating_add(self.cap / 10))
    }
}

/// Notes that `key` is not cached because of `reason`, for as long as that
/// is likely to last. What depends on the room here now is not noted.
fn refuse(key: &(PathBuf, String), reason: Reason, cap: u64) {
    let for_ = match reason {
        Reason::Private => PRIVATE_FOR,
        Reason::TooBig | Reason::VerifyFailed => UNUSABLE_FOR,
        Reason::FillFailed => FILL_FAILED_FOR,
        Reason::CacheFull | Reason::DiskFull => return,
        _ => UNREACHABLE_FOR,
    };
    if let Ok(mut n) = state().negative.lock() {
        let now = Instant::now();
        n.retain(|_, r| r.until > now);
        n.insert(
            key.clone(),
            Refused {
                until: now + for_,
                reason,
                cap,
            },
        );
    }
}

/// What a remote has, and the URL to download it from: another than was asked
/// when the remote moved.
struct Remote {
    refs: Refs,
    from: String,
    /// When it was asked. A download can take minutes, and the remote may
    /// change meanwhile.
    asked_ms: u64,
}

/// The refs of a remote, as `ls-remote` lists them.
#[derive(Debug, Default, PartialEq, Eq)]
struct Refs {
    /// `refs/heads/x` and `refs/tags/x` with their object ids (sorted).
    refs: Vec<(String, String)>,
    /// What `HEAD` points at (`refs/heads/main`), when the remote says.
    head: Option<String>,
}

fn parse_ls_remote(out: &str) -> Refs {
    let mut r = Refs::default();
    for l in out.lines() {
        if let Some(rest) = l.strip_prefix("ref: ") {
            if let Some((target, name)) = rest.split_once('\t')
                && name == "HEAD"
                // The remote's word, given to git as an argument later.
                && target.starts_with("refs/heads/")
            {
                r.head = Some(target.to_string());
            }
            continue;
        }
        let Some((oid, name)) = l.split_once('\t') else {
            continue;
        };
        if name.ends_with("^{}") {
            continue;
        }
        if (name.starts_with("refs/heads/") || name.starts_with("refs/tags/"))
            && oid.len() >= 40
            && oid.bytes().all(|b| b.is_ascii_hexdigit())
        {
            r.refs.push((name.to_string(), oid.to_string()));
        }
    }
    r.refs.sort();
    r.refs.dedup();
    r
}

fn skip(c: &RepoCache, r: Reason) -> Outcome {
    tracing::debug!(reason = r.word(), root = %c.root().display(), "repo cache: skipped");
    Outcome::Skipped(r)
}

pub(crate) async fn ensure(c: &RepoCache, repo: &RepoUrl) -> Outcome {
    if !c.cfg.enabled {
        return skip(c, Reason::Disabled);
    }
    let Some(bin) = git::binary() else {
        return skip(c, Reason::NoGit);
    };
    let cap = c.cap_bytes();
    if cap == 0 {
        return skip(c, Reason::CacheFull);
    }
    let neg_key = (c.root.clone(), repo.key.clone());
    let refused = || {
        let n = state().negative.lock().ok()?;
        n.get(&neg_key).filter(|r| r.holds(cap)).map(|r| r.reason)
    };
    if let Some(reason) = refused() {
        return skip(c, reason);
    }
    if c.make_ready().is_err() {
        return skip(c, Reason::DiskFull);
    }
    let _gate = state().gate.lock().await;
    // The gate is this process's; other processes fill the same root.
    let _lock = loop {
        match store::try_lock(&c.root) {
            Ok(Some(lock)) => break lock,
            Ok(None) => tokio::time::sleep(LOCK_POLL).await,
            Err(_) => return skip(c, Reason::DiskFull),
        }
    };
    // Turned off while this waited.
    if store::is_off(&c.root) {
        return skip(c, Reason::Disabled);
    }
    // Found so by the one that had the gate before.
    if let Some(reason) = refused() {
        return skip(c, reason);
    }

    // Confirmed a moment ago (another clone of the same repository).
    if store::entry(&c.root, &repo.key).is_some()
        && std::fs::read_to_string(store::side(&c.root, &repo.key, "fresh"))
            .ok()
            .and_then(|t| t.trim().parse::<u64>().ok())
            .is_some_and(|s| (now_ms() / 1000).saturating_sub(s) < CONFIRMED_FOR_SECS)
    {
        return Outcome::Refreshed { changed: false };
    }

    if c.policy.check_host && !url::host_is_public(&repo.host).await {
        return skip(c, Reason::HostNotPublic);
    }
    let home = store::home_dir(&c.root);
    let remote = match ls_remote(&bin, &home, c.policy, repo).await {
        Ok(r) => r,
        Err(reason) => {
            refuse(&neg_key, reason, cap);
            // A mirror of a repository that turned private is not served.
            if reason == Reason::Private && store::entry(&c.root, &repo.key).is_some() {
                store::drop_entry(&c.root, &repo.key);
                let _ = shim::write_config(&c.root);
            }
            return skip(c, reason);
        }
    };
    if remote.refs.refs.is_empty() {
        // An empty repository: nothing to mirror.
        return skip(c, Reason::FillFailed);
    }

    let out = match store::entry(&c.root, &repo.key) {
        Some(e) => refresh(c, &bin, repo, e, &remote).await,
        None => fill(c, &bin, repo, &remote, cap).await,
    };
    // With no mirror left the next clone would download all of it again.
    if let Outcome::Skipped(reason) = out
        && store::entry(&c.root, &repo.key).is_none()
    {
        refuse(&neg_key, reason, cap);
    }
    out
}

/// Where git said a redirect led it.
fn redirected_to(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .filter_map(|l| l.strip_prefix("warning: redirecting to "))
        .next_back()
        .map(str::trim)
}

async fn ls_remote(
    bin: &Path,
    home: &Path,
    policy: Policy,
    repo: &RepoUrl,
) -> Result<Remote, Reason> {
    let mut cmd = git::command(bin, home, policy.allow);
    cmd.args(git::FIRST_REDIRECT).args([
        "ls-remote",
        "--symref",
        "--",
        &repo.url,
        "HEAD",
        "refs/heads/*",
        "refs/tags/*",
    ]);
    let asked_ms = now_ms();
    cmd.env("GIT_ALLOC_LIMIT", LS_REMOTE_MEMORY.to_string());
    match git::run_within(cmd, LS_REMOTE_LIMIT, LS_REMOTE_MEMORY).await {
        Ok(r) if r.ok => {
            // A public host can send git to one that is not. The download
            // follows no redirect, so it only ever comes from `from`.
            let from = match redirected_to(&r.stderr) {
                None => repo.url.clone(),
                Some(to) if !policy.check_host => to.to_string(),
                Some(to) => url::public_redirect(to)
                    .await
                    .ok_or(Reason::HostNotPublic)?,
            };
            Ok(Remote {
                refs: parse_ls_remote(&r.stdout),
                from,
                asked_ms,
            })
        }
        Ok(r) => {
            let e = r.stderr.to_ascii_lowercase();
            let needs_credentials = [
                "authentication failed",
                "could not read username",
                "terminal prompts disabled",
                // What a host answers for one that is gone or turned private.
                "' not found",
                "returned error: 40",
                "invalid credentials",
            ]
            .iter()
            .any(|w| e.contains(w));
            Err(if needs_credentials {
                Reason::Private
            } else {
                Reason::Unreachable
            })
        }
        Err(GitError::Missing) => Err(Reason::NoGit),
        Err(GitError::Spawn(why)) => {
            tracing::debug!(%why, "repo cache: git could not be started");
            Err(Reason::Unreachable)
        }
        Err(GitError::TimedOut | GitError::TooMuchOutput | GitError::TooMuchMemory) => {
            Err(Reason::Unreachable)
        }
    }
}

async fn local_refs(bin: &Path, home: &Path, allow: &str, dir: &Path) -> Option<Refs> {
    let mut cmd = git::in_mirror(bin, home, allow, dir).ok()?;
    cmd.args([
        "for-each-ref",
        "--format=%(objectname)\t%(refname)",
        "refs/heads",
        "refs/tags",
    ]);
    let r = git::run(cmd, Duration::from_secs(60)).await.ok()?;
    if !r.ok {
        return None;
    }
    let mut refs: Vec<(String, String)> = r
        .stdout
        .lines()
        .filter_map(|l| {
            let (oid, name) = l.split_once('\t')?;
            Some((name.to_string(), oid.to_string()))
        })
        .collect();
    refs.sort();
    // A tag object's own id is what `for-each-ref` lists and what `ls-remote`
    // lists (the peeled `^{}` lines are left out of both).
    Some(Refs { refs, head: None })
}

async fn fill(c: &RepoCache, bin: &Path, repo: &RepoUrl, remote: &Remote, cap: u64) -> Outcome {
    let home = store::home_dir(&c.root);
    // A new directory with a random name, removed unless it is kept below.
    let Ok(work) = tempfile::Builder::new()
        .prefix("")
        .suffix(".git")
        .tempdir_in(store::tmp_dir(&c.root))
    else {
        return skip(c, Reason::DiskFull);
    };
    let tmp = work.path();
    let room = match room(c, tmp, &repo.key, cap) {
        Ok(r) => r,
        Err(r) => return skip(c, r),
    };
    let started = Instant::now();
    let mut cmd = git::command(bin, &home, c.policy.allow);
    // Packs only: a Space copies packs, never loose objects.
    cmd.args(["-c", "transfer.unpackLimit=1", "-c", "fetch.unpackLimit=1"])
        // No template: a mirror has no hooks.
        .args(["clone", "--bare", "--progress", "--template=", "--"])
        .arg(&remote.from)
        .arg(tmp);
    let ran = run_bounded(cmd, tmp, room, FILL_LIMIT).await;
    let secs = started.elapsed().as_secs_f64();
    match ran {
        Ok(true) => {}
        Ok(false) => return skip(c, Reason::FillFailed),
        Err(r) => return skip(c, r),
    }
    // One that ended between two looks at its size.
    if store::dir_size(tmp) > room.bytes {
        return skip(c, room.over);
    }
    let (head, packs) = match verify(c, bin, tmp, true).await {
        Ok(v) => v,
        Err(r) => return skip(c, r),
    };
    let bytes = store::dir_size(tmp);
    if !make_room(c, bytes, &repo.key, cap) {
        return skip(c, Reason::CacheFull);
    }
    let dest = store::mirror_dir(&c.root, &repo.key);
    // A damaged leftover of the same key is replaced.
    if dest.exists() {
        store::drop_entry(&c.root, &repo.key);
    }
    // A Space reads it as another user.
    if store::set_mode(tmp, 0o755).is_err() || std::fs::rename(tmp, &dest).is_err() {
        return skip(c, Reason::DiskFull);
    }
    let _ = work.keep();
    let now = now_ms();
    let entry = Entry {
        url: repo.url.clone(),
        key: repo.key.clone(),
        filled_ms: now,
        refreshed_ms: remote.asked_ms,
        used_ms: now,
        bytes,
        fill_secs: secs,
        head,
        packs,
    };
    if store::publish(&c.root, &entry, Some(remote.asked_ms)).is_err() {
        store::drop_entry(&c.root, &repo.key);
        return skip(c, Reason::DiskFull);
    }
    let _ = shim::write_config(&c.root);
    Outcome::Filled { bytes, secs }
}

fn held_by_others(c: &RepoCache, key: &str) -> u64 {
    store::entries(&c.root)
        .iter()
        .filter(|e| e.key != key)
        .map(|e| e.bytes)
        .sum()
}

/// Whether `e` was used so recently that it is not evicted.
fn in_use(e: &Entry) -> bool {
    now_ms().saturating_sub(e.used_ms) < EVICTION_GRACE.as_millis() as u64
}

/// The most a directory may grow to, and what it means to pass that.
#[derive(Clone, Copy, Debug)]
struct Room {
    bytes: u64,
    over: Reason,
}

/// How large the download into `dir` (the mirror `key`) may get: what the
/// cache's cap leaves beside the mirrors that [`make_room`] would not evict,
/// while the disk keeps [`KEEP_FREE_BYTES`]. An error when the disk has less
/// than that already.
fn room(c: &RepoCache, dir: &Path, key: &str, cap: u64) -> Result<Room, Reason> {
    let kept: u64 = store::entries(&c.root)
        .iter()
        .filter(|e| e.key != key && in_use(e))
        .map(|e| e.bytes)
        .sum();
    let by_cap = cap.saturating_sub(kept);
    let by_disk = match (c.policy.free_bytes)(&c.root) {
        None => u64::MAX,
        Some(free) => free
            .checked_sub(KEEP_FREE_BYTES)
            .ok_or(Reason::DiskFull)?
            .saturating_add(store::dir_size(dir)),
    };
    Ok(if by_disk < by_cap {
        Room {
            bytes: by_disk,
            over: Reason::DiskFull,
        }
    } else {
        Room {
            bytes: by_cap,
            over: if kept > 0 {
                Reason::CacheFull
            } else {
                Reason::TooBig
            },
        }
    })
}

/// Removes the partial packs a stopped download left in the mirror `dir`
/// that were not written to for `idle`: git never does.
fn sweep_partial_packs(dir: &Path, idle: Duration) {
    let Ok(rd) = std::fs::read_dir(dir.join("objects/pack")) else {
        return;
    };
    for e in rd.flatten() {
        let partial = e.file_name().to_string_lossy().starts_with("tmp_");
        let abandoned = idle.is_zero()
            || e.metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > idle));
        if partial && abandoned {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Runs `cmd` (which writes `dir`) until it ends, stopping it when `dir`
/// grows past `room`, git past [`git::MEMORY_MAX`], or `limit` passes.
/// `Ok(true)`: it succeeded.
///
/// `cmd` reports its progress, which is read and dropped: with no reader left
/// git ends by itself, so a download does not go on after this process.
async fn run_bounded(
    cmd: tokio::process::Command,
    dir: &Path,
    room: Room,
    limit: Duration,
) -> Result<bool, Reason> {
    run_bounded_within(cmd, dir, room, limit, git::MEMORY_MAX).await
}

async fn run_bounded_within(
    mut cmd: tokio::process::Command,
    dir: &Path,
    room: Room,
    limit: Duration,
    memory: u64,
) -> Result<bool, Reason> {
    use std::process::Stdio;
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut git = git::Running::spawn(&mut cmd).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            Reason::NoGit
        } else {
            Reason::FillFailed
        }
    })?;
    let (_, progress) = git.output();
    let too_big = git::past_memory(git.group(), memory);
    let deadline = Instant::now() + limit;
    let stopped_for = {
        let ended = async {
            if let Some(mut progress) = progress {
                let _ = tokio::io::copy(&mut progress, &mut tokio::io::sink()).await;
            }
            git.wait().await
        };
        tokio::pin!(ended, too_big);
        loop {
            tokio::select! {
                status = &mut ended => {
                    return Ok(status.is_ok_and(|s| s.success()));
                }
                () = &mut too_big => break Reason::TooBig,
                () = tokio::time::sleep(Duration::from_millis(400)) => {
                    if store::dir_size(dir) > room.bytes {
                        break room.over;
                    }
                    if Instant::now() > deadline {
                        break Reason::FillFailed;
                    }
                }
            }
        }
    };
    git.stop().await;
    Err(stopped_for)
}

/// Frees what `needed` bytes more (for `key`) take beyond `cap` by dropping
/// the least recently used mirrors that were not used within the grace
/// period. `false` when that is not enough.
fn make_room(c: &RepoCache, needed: u64, key: &str, cap: u64) -> bool {
    let others = held_by_others(c, key);
    if needed > cap {
        return false;
    }
    if others + needed <= cap {
        return true;
    }
    let mut held = others;
    for e in store::entries(&c.root) {
        if held + needed <= cap {
            break;
        }
        if e.key == key || in_use(&e) {
            continue;
        }
        store::drop_entry(&c.root, &e.key);
        held = held.saturating_sub(e.bytes);
    }
    let _ = shim::write_config(&c.root);
    held + needed <= cap
}

/// Drops least recently used mirrors until the cache fits its cap.
pub(crate) fn enforce_cap(c: &RepoCache) {
    let cap = c.cap_bytes();
    let total: u64 = store::entries(&c.root).iter().map(|e| e.bytes).sum();
    if total > cap {
        let _ = make_room(c, 0, "", cap);
    }
}

async fn refresh(
    c: &RepoCache,
    bin: &Path,
    repo: &RepoUrl,
    mut entry: Entry,
    remote: &Remote,
) -> Outcome {
    let Remote {
        refs: remote,
        from,
        asked_ms,
    } = remote;
    let confirmed = Some(*asked_ms);
    let home = store::home_dir(&c.root);
    let dir = store::mirror_dir(&c.root, &repo.key);
    sweep_partial_packs(&dir, ABANDONED_AFTER);
    let local = local_refs(bin, &home, c.policy.allow, &dir).await;
    let head_now = current_head(bin, &home, c.policy.allow, &dir).await;
    let same = local.as_ref().is_some_and(|l| l.refs == remote.refs)
        && remote
            .head
            .as_ref()
            .is_none_or(|h| head_now.as_deref() == Some(h.as_str()));
    if same && local.is_some() {
        // A refresh that was cut short after its fetch left packs that are
        // not on the record: the refs may need them.
        if packs_of(&dir) != entry.packs {
            return settle(c, bin, repo, entry, confirmed, false).await;
        }
        entry.refreshed_ms = *asked_ms;
        entry.bytes = store::dir_size(&dir);
        let _ = record(c, &mut entry, confirmed);
        return Outcome::Refreshed { changed: false };
    }

    let cap = c.cap_bytes();
    let room = match room(c, &dir, &repo.key, cap) {
        Ok(r) => r,
        Err(r) => return skip(c, r),
    };

    // Fetch what changed. Packs only, so a Space can copy them.
    let Ok(mut cmd) = git::in_mirror(bin, &home, c.policy.allow, &dir) else {
        return drop_mirror(c, &repo.key, Reason::VerifyFailed);
    };
    cmd.args([
        "-c",
        "transfer.unpackLimit=1",
        "-c",
        "fetch.unpackLimit=1",
        "fetch",
        "--progress",
        "--prune",
        "--no-write-fetch-head",
        "--force",
        "--no-auto-gc",
        "--",
        from,
        "+refs/heads/*:refs/heads/*",
        "+refs/tags/*:refs/tags/*",
    ]);
    let failed = match run_bounded(cmd, &dir, room, FILL_LIMIT).await {
        Ok(true) => None,
        Ok(false) => Some(Reason::Unreachable),
        // The mirror may hold a partial fetch past the cap: what is
        // not verified is not kept.
        Err(r @ (Reason::TooBig | Reason::CacheFull)) => return drop_mirror(c, &repo.key, r),
        Err(r) => Some(r),
    };
    if let Some(r) = failed {
        sweep_partial_packs(&dir, Duration::ZERO);
        // It may have moved some refs before it failed: the record must
        // cover the packs they need.
        if packs_of(&dir) != entry.packs {
            settle(c, bin, repo, entry, None, false).await;
        }
        return skip(c, r);
    }
    if let Some(h) = &remote.head
        && let Ok(mut cmd) = git::in_mirror(bin, &home, c.policy.allow, &dir)
    {
        cmd.args(["symbolic-ref", "HEAD", h]);
        let _ = git::run(cmd, Duration::from_secs(30)).await;
    }
    settle(c, bin, repo, entry, confirmed, true).await
}

/// Writes the record of a refreshed mirror. A use noted while the refresh
/// ran is kept, and a refresh is no use itself: one the daemon does by itself
/// would keep a mirror nobody clones from ever being dropped.
fn record(c: &RepoCache, entry: &mut Entry, confirmed_ms: Option<u64>) -> std::io::Result<()> {
    if let Some(now) = store::entry(&c.root, &entry.key) {
        entry.used_ms = entry.used_ms.max(now.used_ms);
    }
    store::publish(&c.root, entry, confirmed_ms)
}

/// Verifies a mirror whose packs changed and records what it has now, or
/// drops it. `confirmed_ms`: when the remote had the refs it has.
async fn settle(
    c: &RepoCache,
    bin: &Path,
    repo: &RepoUrl,
    mut entry: Entry,
    confirmed_ms: Option<u64>,
    changed: bool,
) -> Outcome {
    let dir = store::mirror_dir(&c.root, &repo.key);
    // Idle mirrors are tidied; one a Space may be reading is left as it is
    // (a new pack beside the old ones is safe, removing the old is not).
    let idle = now_ms().saturating_sub(entry.used_ms) > EVICTION_GRACE.as_millis() as u64;
    match verify(c, bin, &dir, idle).await {
        Ok((head, packs)) => {
            entry.head = head;
            entry.packs = packs;
            entry.bytes = store::dir_size(&dir);
            if let Some(ms) = confirmed_ms {
                entry.refreshed_ms = ms;
            }
            if record(c, &mut entry, confirmed_ms).is_err() {
                return drop_mirror(c, &repo.key, Reason::DiskFull);
            }
            // It may have grown into the room of mirrors nobody uses.
            if !make_room(c, entry.bytes, &repo.key, c.cap_bytes()) {
                return drop_mirror(c, &repo.key, Reason::CacheFull);
            }
            let _ = shim::write_config(&c.root);
            Outcome::Refreshed { changed }
        }
        Err(r) => drop_mirror(c, &repo.key, r),
    }
}

/// Removes a mirror that may not be served any more.
fn drop_mirror(c: &RepoCache, key: &str, r: Reason) -> Outcome {
    store::drop_entry(&c.root, key);
    let _ = shim::write_config(&c.root);
    skip(c, r)
}

async fn current_head(bin: &Path, home: &Path, allow: &str, dir: &Path) -> Option<String> {
    let mut cmd = git::in_mirror(bin, home, allow, dir).ok()?;
    cmd.args(["symbolic-ref", "HEAD"]);
    let r = git::run(cmd, Duration::from_secs(30)).await.ok()?;
    r.ok.then(|| r.stdout.trim().to_string())
}

/// Checks a mirror before a Space may use it: no loose objects (a Space
/// copies packs; they are packed first when `may_repack`), every pack with
/// its index and a matching trailer, `git fsck --connectivity-only`, and a
/// `HEAD` that resolves. The packs, with their sizes, are what the Space's
/// helper checks on each use.
pub(crate) async fn verify(
    c: &RepoCache,
    bin: &Path,
    dir: &Path,
    may_repack: bool,
) -> Result<(String, Vec<Pack>), Reason> {
    let home = store::home_dir(&c.root);
    let git_in = |args: &[&str]| {
        let mut cmd =
            git::in_mirror(bin, &home, c.policy.allow, dir).map_err(|_| Reason::VerifyFailed)?;
        cmd.args(args);
        Ok::<_, Reason>(cmd)
    };
    let loose = || -> bool {
        std::fs::read_dir(dir.join("objects"))
            .map(|rd| {
                rd.flatten().any(|e| {
                    let n = e.file_name().to_string_lossy().into_owned();
                    n.len() == 2 && n.bytes().all(|b| b.is_ascii_hexdigit())
                })
            })
            .unwrap_or(true)
    };
    let pack_count = || packs_of(dir).len();
    if loose() || (may_repack && pack_count() > MAX_PACKS) {
        if !may_repack && loose() {
            return Err(Reason::VerifyFailed);
        }
        let r = git::run(git_in(&["repack", "-a", "-d", "-q"])?, VERIFY_LIMIT).await;
        if !r.is_ok_and(|r| r.ok) || loose() {
            // `repack -a -d` leaves loose objects that are unreachable.
            let _ = git::run(git_in(&["prune-packed"])?, VERIFY_LIMIT).await;
            if loose() {
                return Err(Reason::VerifyFailed);
            }
        }
    }
    let fsck = git::run(
        git_in(&[
            "fsck",
            "--connectivity-only",
            "--no-dangling",
            "--no-progress",
        ])?,
        VERIFY_LIMIT,
    )
    .await;
    if !fsck.is_ok_and(|r| r.ok) {
        return Err(Reason::VerifyFailed);
    }
    let head = git::run(
        git_in(&["rev-parse", "--verify", "HEAD"])?,
        Duration::from_secs(30),
    )
    .await
    .map_err(|_| Reason::VerifyFailed)?;
    if !head.ok {
        return Err(Reason::VerifyFailed);
    }
    let packs = packs_of(dir);
    if packs.is_empty() || !packs.iter().all(|p| pack_trailer_matches(dir, &p.name)) {
        return Err(Reason::VerifyFailed);
    }
    Ok((head.stdout.trim().to_string(), packs))
}

fn packs_of(dir: &Path) -> Vec<Pack> {
    let Ok(rd) = std::fs::read_dir(dir.join("objects/pack")) else {
        return Vec::new();
    };
    let mut v: Vec<Pack> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.ends_with(".pack").then(|| Pack {
                size: e.metadata().map_or(0, |m| m.len()),
                name,
            })
        })
        .collect();
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v
}

/// A pack's last 20 bytes (its checksum) are the first 20 of the last 40 of
/// its index; a truncated or swapped file does not match.
fn pack_trailer_matches(dir: &Path, pack: &str) -> bool {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let base = pack.trim_end_matches(".pack");
    let read_tail = |p: PathBuf, n: i64| -> Option<Vec<u8>> {
        let mut f = std::fs::File::open(p).ok()?;
        f.seek(SeekFrom::End(-n)).ok()?;
        let mut b = vec![0u8; n as usize];
        f.read_exact(&mut b).ok()?;
        Some(b)
    };
    let d = dir.join("objects/pack");
    let (Some(pk), Some(ix)) = (
        read_tail(d.join(format!("{base}.pack")), 20),
        read_tail(d.join(format!("{base}.idx")), 40),
    ) else {
        return false;
    };
    pk == ix[..20]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ls_remote_output_parses_to_heads_tags_and_head() {
        let oid = |c: char| c.to_string().repeat(40);
        let out = format!(
            "ref: refs/heads/main\tHEAD\n{a}\tHEAD\n{a}\trefs/heads/main\n{b}\trefs/tags/v1\n{c}\trefs/tags/v1^{{}}\n",
            a = oid('a'),
            b = oid('b'),
            c = oid('c'),
        );
        let r = parse_ls_remote(&out);
        assert_eq!(r.head.as_deref(), Some("refs/heads/main"));
        assert_eq!(
            r.refs,
            vec![
                ("refs/heads/main".to_string(), oid('a')),
                ("refs/tags/v1".to_string(), oid('b')),
            ]
        );
    }

    #[test]
    fn a_remote_cannot_name_an_option_as_its_head() {
        for target in ["--delete", "-d", "refs/tags/v1", "HEAD", ""] {
            let r = parse_ls_remote(&format!("ref: {target}\tHEAD\n"));
            assert_eq!(r.head, None, "{target:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_download_that_is_stopped_or_given_up_leaves_no_helper_running() {
        use crate::git::tests::{helper_ends, with_a_helper};
        let t = tempfile::tempdir().unwrap();
        let second = Duration::from_secs(1);

        let pid = t.path().join("late");
        let room = |bytes| Room {
            bytes,
            over: Reason::TooBig,
        };
        let r = run_bounded(with_a_helper(&pid), t.path(), room(u64::MAX), second).await;
        assert_eq!(r, Err(Reason::FillFailed));
        assert!(helper_ends(&pid).await, "past the limit");

        let pid = t.path().join("big");
        let r = run_bounded(with_a_helper(&pid), t.path(), room(0), FILL_LIMIT).await;
        assert_eq!(r, Err(Reason::TooBig));
        assert!(helper_ends(&pid).await, "past the budget");

        let pid = t.path().join("dropped");
        let download = run_bounded(with_a_helper(&pid), t.path(), room(u64::MAX), FILL_LIMIT);
        assert!(tokio::time::timeout(second, download).await.is_err());
        assert!(helper_ends(&pid).await, "nobody waits for it");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_download_that_takes_too_much_memory_is_stopped() {
        let t = tempfile::tempdir().unwrap();
        let room = Room {
            bytes: u64::MAX,
            over: Reason::DiskFull,
        };
        let (hog, limit) = (crate::git::tests::hog(), Duration::from_secs(30));
        let r = run_bounded_within(hog, t.path(), room, limit, 64 << 20).await;
        assert_eq!(r, Err(Reason::TooBig));
    }
}
