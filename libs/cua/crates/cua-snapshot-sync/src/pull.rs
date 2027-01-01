//! Fetching the files of a manifest this host does not have yet.
//!
//! Each missing file is asked of the sources in order (the hosts that have
//! it, then the fallback). A download goes to `partial/<sha256>` and
//! resumes from its length (a range request), so a copy cut off by a
//! network drop or a restart goes on where it stopped. Every file's SHA-256
//! and size are checked before it is kept; one that does not match is
//! thrown away and asked of the next source (of the same one again when the
//! bytes it added to came from another). A source that sends more than the
//! file's size is cut off there. A few files download at once, for as long as
//! somebody waits for the pull, and as long as they leave the disk some free
//! space: a pull that cannot fit is refused before it starts.
//!
//! A host is asked with a read grant, so [`HttpSource`] sends it only where
//! it was meant to go: over `https`, or over plain `http` to an address of
//! your own network (which a cloud's metadata service is not, wherever it
//! answers), only for a snapshot file, and never on to where a redirect
//! points.
//!
//! This host makes the request, so whoever names a source reaches what this
//! host reaches. One that somebody other than its owner names
//! ([`NamedBy::Another`]) must also be another machine.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use tokio::io::AsyncWriteExt as _;

use crate::store::Store;
use crate::{Error, HTTP_BASE, Manifest, Progress, ProgressFn, Result};

/// Files downloading at once.
pub const PARALLEL_FILES: usize = 4;

/// Free disk a pull leaves alone: the sandboxes of this host write to it too.
const KEEP_FREE_BYTES: u64 = 1 << 30;
/// How often a running pull looks at the free disk.
const DISK_CHECK: Duration = Duration::from_millis(250);

/// Somewhere a file can come from.
#[async_trait::async_trait]
pub trait BlobSource: Send + Sync {
    /// For progress reports: a host's name, `s3` or `volume`.
    fn label(&self) -> String;
    /// Appends the bytes of blob `sha` (of `size` bytes) to `partial`
    /// after the bytes already there, calling `on_bytes` as they arrive, and
    /// never more than makes `size` in all.
    async fn fetch(
        &self,
        sha: &str,
        size: u64,
        partial: &Path,
        on_bytes: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<()>;
}

/// Whether `ip` is a cloud's metadata service at an address that otherwise
/// looks like one of your own network. The link-local ones
/// (`169.254.169.254`, ...) and Azure's public `168.63.129.16` never do.
fn is_cloud_metadata(ip: IpAddr) -> bool {
    match ip {
        // Alibaba Cloud, in a block Tailscale gives to no machine.
        IpAddr::V4(v4) => v4 == Ipv4Addr::new(100, 100, 100, 200),
        IpAddr::V6(v6) => {
            // All of AWS's fd00:ec2::/32: instance metadata (::254), EKS
            // credentials (::23), DNS and time.
            v6.segments()[..2] == [0xfd00, 0xec2]
                || [
                    // Google Cloud
                    Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254),
                    // Oracle Cloud
                    Ipv6Addr::new(0xfd00, 0xc1, 0, 0, 0, 0, 0xa9fe, 0xa9fe),
                    // Scaleway
                    Ipv6Addr::new(0xfd00, 0x42, 0, 0, 0, 0, 0, 0x42),
                ]
                .contains(&v6)
        }
    }
}

/// Whether plain HTTP may carry a read grant to `ip`: loopback, a private LAN
/// address or a Tailscale one, the peers a host serves its files to, and
/// never a cloud's metadata service.
fn is_own_network(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if is_cloud_metadata(ip) {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            // RFC 6598 shared address space (Tailscale's range).
            v4.is_loopback() || v4.is_private() || (a == 100 && (b & 0xc0) == 64)
        }
        // fc00::/7 holds Tailscale's range too.
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local(),
    }
}

/// Who named a source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedBy {
    /// This host's owner.
    Owner,
    /// Another account the host is shared with.
    Another,
}

/// Whether `ip` is this machine's: loopback, or an address one of its
/// interfaces has (only those can be bound).
fn is_this_machine(ip: IpAddr) -> bool {
    ip.is_loopback() || std::net::UdpSocket::bind((ip, 0)).is_ok()
}

/// Whether `ip` can only be something near this machine that is no host of
/// yours: link-local, a cloud's own services, or no single machine at all.
fn is_no_host(ip: IpAddr) -> bool {
    is_cloud_metadata(ip)
        || ip.is_unspecified()
        || ip.is_multicast()
        || match ip {
            IpAddr::V4(v4) => {
                v4.is_link_local()
                    || v4.is_broadcast()
                    // Azure's wireserver.
                    || v4 == Ipv4Addr::new(168, 63, 129, 16)
            }
            IpAddr::V6(v6) => v6.is_unicast_link_local(),
        }
}

/// Why a source `by` named may not be at `ip`, or `None`.
fn address_refusal(by: NamedBy, https: bool, ip: IpAddr) -> Option<String> {
    let real = ip.to_canonical();
    if !https && !is_own_network(real) {
        return Some(format!(
            "plain HTTP is only used on your own network, and {ip} is not on it"
        ));
    }
    if by == NamedBy::Another && (is_no_host(real) || is_this_machine(real)) {
        return Some(format!("{ip} is not another machine"));
    }
    None
}

/// The addresses of a source's host name, all of them ones it may be at. The
/// client connects to exactly these: there is no second lookup.
struct Checked {
    by: NamedBy,
    https: bool,
}

impl reqwest::dns::Resolve for Checked {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let Checked { by, https } = *self;
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let addrs = tokio::task::spawn_blocking(move || {
                std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), 0))
                    .map(|a| a.collect::<Vec<SocketAddr>>())
            })
            .await??;
            if let Some(why) = addrs
                .iter()
                .find_map(|a| address_refusal(by, https, a.ip()))
            {
                return Err(format!("{}: {why}", name.as_str()).into());
            }
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// A host that has the files ([`crate::serve`]).
pub struct HttpSource {
    /// Base URL (`http://<host>:<port>/v1/snapshots`).
    url: String,
    /// The read grant.
    grant: String,
    /// The host's name.
    name: String,
    client: reqwest::Client,
    /// Why this source is not asked at all, if it isn't: its URL is not one
    /// a grant may be sent to. The other sources still are.
    refused: Option<String>,
}

/// Why no read grant may be sent to `url`, which `by` named, or `None`.
fn refusal(by: NamedBy, url: &str) -> Option<String> {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return Some("its address is not a URL".into());
    };
    let https = match parsed.scheme() {
        "https" => true,
        "http" => false,
        scheme => return Some(format!("{scheme} is not https or http")),
    };
    let Some(host) = parsed.host_str() else {
        return Some("its address names no host".into());
    };
    let literal = host.trim_start_matches('[').trim_end_matches(']');
    // A name is checked when it is looked up ([`Checked`]).
    if let Ok(ip) = literal.parse::<IpAddr>()
        && let Some(why) = address_refusal(by, https, ip)
    {
        return Some(why);
    }
    // The file's path goes after it: a query or a fragment would swallow that
    // and leave a request for anything else.
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Some("its address has a query or a fragment".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Some("its address carries a user or password".into());
    }
    // Whoever may copy a checkpoint here names the URL, and is told what it
    // answered. Without this, that is any page of any server this host reaches.
    if !parsed.path().trim_end_matches('/').ends_with(HTTP_BASE) {
        return Some(format!(
            "its address does not end in {HTTP_BASE}, where hosts serve snapshot files"
        ));
    }
    None
}

impl HttpSource {
    /// A source this host's owner named, at `url` with `grant`.
    pub fn new(url: &str, grant: &str, name: &str) -> Result<HttpSource> {
        HttpSource::named_by(NamedBy::Owner, url, grant, name)
    }

    /// A source `by` named, at `url` with `grant`.
    pub fn named_by(by: NamedBy, url: &str, grant: &str, name: &str) -> Result<HttpSource> {
        let mut client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            // A stalled transfer fails (and the next source is asked)
            // instead of hanging.
            .read_timeout(Duration::from_secs(30))
            // The grant is for this host only.
            .redirect(reqwest::redirect::Policy::none());
        let refused = refusal(by, url);
        let https = reqwest::Url::parse(url).is_ok_and(|u| u.scheme() == "https");
        if !https || by == NamedBy::Another {
            // Straight to the peer: a proxy would read the grant of a plain
            // request, and look the name up itself, unchecked.
            client = client
                .no_proxy()
                .dns_resolver(Arc::new(Checked { by, https }));
        }
        let client = client
            .build()
            .map_err(|e| Error::Unavailable(format!("http client: {e}")))?;
        Ok(HttpSource {
            url: url.trim_end_matches('/').to_string(),
            grant: grant.to_string(),
            name: name.to_string(),
            client,
            refused,
        })
    }
}

/// Opens `partial` for appending, returning how many bytes it has (a file
/// longer than `size` is started over).
async fn open_partial(partial: &Path, size: u64) -> Result<(tokio::fs::File, u64)> {
    let have = tokio::fs::metadata(partial)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let mut o = tokio::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    o.mode(0o600);
    if have > size {
        tokio::fs::remove_file(partial).await?;
        return Ok((o.open(partial).await?, 0));
    }
    Ok((o.open(partial).await?, have))
}

/// Most of an error answer that is read.
const ERROR_BODY: usize = 4 << 10;

/// What a host said went wrong: the start of its answer, however much it
/// sends and however slowly.
async fn error_text(resp: reqwest::Response) -> String {
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while out.len() < ERROR_BODY
            && let Some(Ok(chunk)) = stream.next().await
        {
            let n = chunk.len().min(ERROR_BODY - out.len());
            out.extend_from_slice(&chunk[..n]);
        }
    })
    .await;
    String::from_utf8_lossy(&out).into_owned()
}

#[async_trait::async_trait]
impl BlobSource for HttpSource {
    fn label(&self) -> String {
        self.name.clone()
    }

    async fn fetch(
        &self,
        sha: &str,
        size: u64,
        partial: &Path,
        on_bytes: &(dyn Fn(u64) + Send + Sync),
    ) -> Result<()> {
        if let Some(why) = &self.refused {
            return Err(Error::Denied(format!("{}: {why}", self.name)));
        }
        let (mut f, have) = open_partial(partial, size).await?;
        if have == size {
            return Ok(());
        }
        let resp = self
            .client
            .get(format!("{}/blobs/{sha}", self.url))
            .bearer_auth(&self.grant)
            .header(reqwest::header::RANGE, format!("bytes={have}-"))
            .send()
            .await
            .map_err(|e| Error::Unavailable(format!("{}: {e}", self.name)))?;
        let status = resp.status();
        let mut left = size - have;
        match status.as_u16() {
            206 => {}
            // The whole file (no range support): start over.
            200 => {
                drop(f);
                tokio::fs::remove_file(partial).await?;
                f = open_partial(partial, size).await?.0;
                left = size;
            }
            401 | 403 => {
                let body = error_text(resp).await;
                return Err(Error::Denied(format!("{}: {body}", self.name)));
            }
            300..=399 => {
                return Err(Error::Denied(format!(
                    "{}: HTTP {status}: a host may not redirect to another",
                    self.name
                )));
            }
            code => {
                let said = format!("{}: HTTP {status}: {}", self.name, error_text(resp).await);
                // The host is up and answers for this file only (not there,
                // changed): it is still asked for the others.
                return Err(match code {
                    408 | 429 => Error::Unavailable(said),
                    400..=499 => Error::NotFound(said),
                    _ => Error::Unavailable(said),
                });
            }
        }
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| Error::Unavailable(format!("{}: {e}", self.name)))?;
            // Never more than the file: a host could fill this disk.
            let Some(rest) = left.checked_sub(chunk.len() as u64) else {
                drop(f);
                tokio::fs::remove_file(partial).await?;
                return Err(Error::Corrupt(format!(
                    "{}: sent more than the {size} bytes of file {sha}; it was discarded",
                    self.name
                )));
            };
            left = rest;
            f.write_all(&chunk).await?;
            on_bytes(chunk.len() as u64);
        }
        f.flush().await?;
        f.sync_all().await?;
        Ok(())
    }
}

/// The lock of blob `sha` in `store` (process-wide).
fn blob_lock(store: &Store, sha: &str) -> Arc<tokio::sync::Mutex<()>> {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    static LOCKS: LazyLock<Mutex<HashMap<std::path::PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Default::default);
    let mut m = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    // Forget locks nobody holds or waits for.
    m.retain(|_, l| Arc::strong_count(l) > 1);
    m.entry(store.blob_path(sha)).or_default().clone()
}

/// What a pull did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullReport {
    /// Bytes downloaded.
    pub bytes_done: u64,
    /// Bytes this host had already.
    pub bytes_reused: u64,
    /// Where each downloaded blob came from (sha256 to source label).
    pub from: std::collections::BTreeMap<String, String>,
}

/// Fetches every file of `m` this host does not have, from `sources` in
/// order, verifying each. Reports progress at most every 250 ms (and at
/// the end, `done` and `verified`). Fails when the disk has no room for them,
/// before anything is fetched or as soon as it runs low.
pub async fn pull(
    store: &Store,
    m: &Manifest,
    sources: Vec<Arc<dyn BlobSource>>,
    progress: Option<ProgressFn>,
) -> Result<PullReport> {
    pull_while(store, m, sources, progress, crate::store::free_bytes).await
}

fn disk_full(why: String) -> Error {
    Error::Io(std::io::Error::new(std::io::ErrorKind::StorageFull, why))
}

/// [`pull`], with `free` telling the free bytes of the disk a path is on.
async fn pull_while(
    store: &Store,
    m: &Manifest,
    sources: Vec<Arc<dyn BlobSource>>,
    progress: Option<ProgressFn>,
    free: impl Fn(&Path) -> Option<u64>,
) -> Result<PullReport> {
    m.validate()?;
    let digest = m.digest();
    let mut missing = Vec::new();
    let mut reused = 0;
    for (sha, size) in m.blobs() {
        if store.has_blob(&sha, size) {
            reused += size;
        } else {
            missing.push((sha, size));
        }
    }
    let total: u64 = missing.iter().map(|(_, s)| *s).sum();
    if !missing.is_empty() {
        // The sizes are the manifest's word: one that is wrong, or a snapshot
        // that is simply too big, must not fill the disk.
        let mut to_write = 0u64;
        for (sha, size) in &missing {
            let have = std::fs::metadata(store.partial_path(sha)?).map_or(0, |m| m.len());
            to_write += size - have.min(*size);
        }
        if let Some(free) = free(store.root())
            && free < to_write.saturating_add(KEEP_FREE_BYTES)
        {
            return Err(disk_full(format!(
                "{} needs {to_write} more bytes here and {KEEP_FREE_BYTES} must stay free, but the disk has {free} left",
                m.name
            )));
        }
    }
    let done = Arc::new(AtomicU64::new(0));
    let last = Arc::new(std::sync::Mutex::new((Instant::now(), String::new())));
    let report = {
        let done = done.clone();
        let progress = progress.clone();
        let name = m.name.clone();
        let digest = digest.clone();
        let last = last.clone();
        Arc::new(move |from: &str, force: bool| {
            let Some(p) = &progress else { return };
            let mut l = last.lock().unwrap();
            if !force && l.0.elapsed() < Duration::from_millis(250) && l.1 == from {
                return;
            }
            *l = (Instant::now(), from.to_string());
            p(Progress {
                name: name.clone(),
                digest: digest.clone(),
                from: from.to_string(),
                bytes_done: done.load(Ordering::Relaxed),
                bytes_total: total,
                bytes_reused: reused,
                done: false,
                verified: false,
            });
        })
    };
    report("", true);
    let sem = Arc::new(tokio::sync::Semaphore::new(PARALLEL_FILES));
    // Files another pull here fetched while this one waited.
    let shared = Arc::new(AtomicU64::new(0));
    // Sources that could not be reached: not asked again for other files.
    let dead: Arc<std::sync::Mutex<std::collections::HashSet<usize>>> = Default::default();
    // Stopped when this future is dropped: a pull nobody waits for any more
    // does not go on downloading.
    let mut tasks = tokio::task::JoinSet::new();
    for (sha, size) in missing {
        let sem = sem.clone();
        let sources = sources.clone();
        let store = store.clone();
        let done = done.clone();
        let report = report.clone();
        let shared = shared.clone();
        let dead = dead.clone();
        tasks.spawn(async move {
            let _permit = sem.acquire_owned().await;
            // One download of a file at a time on this machine: pulls of
            // checkpoints that share it (a base disk) wait for the first
            // and then find it here.
            let lock = blob_lock(&store, &sha);
            let _one = lock.lock().await;
            if store.has_blob(&sha, size) {
                shared.fetch_add(size, Ordering::Relaxed);
                return Ok::<_, Error>((sha, String::new()));
            }
            let partial = store.partial_path(&sha)?;
            // And one at a time over all processes: two that append to one
            // partial file spoil it.
            let alone = crate::store::lock_file(&partial.with_extension("lock"))?;
            loop {
                match alone.try_lock() {
                    Ok(()) => break,
                    Err(std::fs::TryLockError::WouldBlock) => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
                }
            }
            if store.has_blob(&sha, size) {
                shared.fetch_add(size, Ordering::Relaxed);
                return Ok((sha, String::new()));
            }
            let mut errors = Vec::new();
            let mut asks: std::collections::VecDeque<_> = sources.iter().enumerate().collect();
            while let Some((si, src)) = asks.pop_front() {
                let label = src.label();
                if dead.lock().unwrap().contains(&si) {
                    errors.push(format!("{label}: unreachable"));
                    continue;
                }
                // Bytes a failed attempt counted are taken back: the next
                // source resumes from what is on disk.
                let before = tokio::fs::metadata(&partial).await.map(|m| m.len()).unwrap_or(0);
                let counted = AtomicU64::new(0);
                // What this attempt adds to `done`. Never more than the file:
                // a host that cannot resume sends all of it again.
                let share = |counted: u64| before.saturating_add(counted).min(size);
                done.fetch_add(share(0), Ordering::Relaxed);
                let on = |n: u64| {
                    let was = counted.fetch_add(n, Ordering::Relaxed);
                    done.fetch_add(share(was + n) - share(was), Ordering::Relaxed);
                    report(&label, false);
                };
                let got = src.fetch(&sha, size, &partial, &on).await;
                let r = match got {
                    Ok(()) => store.finalize_partial(&sha, size).await,
                    Err(e) => Err(e),
                };
                match r {
                    Ok(()) => return Ok::<_, Error>((sha, label)),
                    Err(e) => {
                        // Nothing came from it at all: it is down or not
                        // reachable from here.
                        if matches!(e, Error::Unavailable(_)) && counted.load(Ordering::Relaxed) == 0 {
                            dead.lock().unwrap().insert(si);
                        }
                        done.fetch_sub(share(counted.load(Ordering::Relaxed)), Ordering::Relaxed);
                        tracing::info!(sha, source = %label, "snapshot file not copied from this source: {e}");
                        errors.push(format!("{label}: {e}"));
                        // The file it added to was thrown away: the bad bytes
                        // may be those an earlier source left. Once more, from
                        // nothing (which it then answers for alone).
                        if matches!(e, Error::Corrupt(_))
                            && before > 0
                            && !tokio::fs::try_exists(&partial).await.unwrap_or(true)
                        {
                            asks.push_front((si, src));
                        }
                    }
                }
            }
            Err(Error::Unavailable(format!(
                "no source gave file {sha}: {}",
                if errors.is_empty() {
                    "there are no sources".to_string()
                } else {
                    errors.join("; ")
                }
            )))
        });
    }
    let mut out = PullReport::default();
    let mut first_err = None;
    let mut look = tokio::time::interval(DISK_CHECK);
    loop {
        let t = tokio::select! {
            // First: a pull that has everything needs no room.
            biased;
            t = tasks.join_next() => t,
            // Something else may be filling the disk, other pulls included.
            // Leaving stops the downloads; what they have is resumed later.
            _ = look.tick() => {
                if free(store.root()).is_some_and(|free| free < KEEP_FREE_BYTES) {
                    return Err(disk_full(format!(
                        "stopped copying {}: the disk is almost full",
                        m.name
                    )));
                }
                continue;
            }
        };
        let Some(t) = t else { break };
        match t {
            // Another pull here fetched it meanwhile.
            Ok(Ok((sha, from))) if from.is_empty() => {
                let _ = sha;
            }
            Ok(Ok((sha, from))) => {
                out.from.insert(sha, from);
            }
            Ok(Err(e)) => {
                first_err.get_or_insert(e);
            }
            Err(e) => {
                first_err.get_or_insert(Error::Unavailable(e.to_string()));
            }
        }
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    out.bytes_done = done.load(Ordering::Relaxed);
    out.bytes_reused = reused + shared.load(Ordering::Relaxed);
    if let Some(p) = &progress {
        let mut from: Vec<&str> = out.from.values().map(String::as_str).collect();
        from.sort();
        from.dedup();
        p(Progress {
            name: m.name.clone(),
            digest,
            from: from.join(","),
            bytes_done: out.bytes_done,
            bytes_total: total - shared.load(Ordering::Relaxed),
            bytes_reused: out.bytes_reused,
            done: true,
            verified: true,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileSpec, Manifest};
    use std::path::PathBuf;

    /// Lookups of a plain-HTTP source the owner named.
    const PLAIN: Checked = Checked {
        by: NamedBy::Owner,
        https: false,
    };

    async fn exported(dir: &Path) -> (Store, Manifest, String, Vec<PathBuf>) {
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let mut paths = vec![];
        // 3 MiB and 1 MiB of distinct bytes, plus a duplicate of the first.
        for (i, n) in [(0u8, 3 << 20), (1, 1 << 20)] {
            let p = src.join(format!("file{i}"));
            let v: Vec<u8> = (0..n)
                .map(|j: usize| (j as u8).wrapping_mul(31).wrapping_add(i))
                .collect();
            std::fs::write(&p, v).unwrap();
            paths.push(p);
        }
        let dup = src.join("dup");
        std::fs::copy(&paths[0], &dup).unwrap();
        let store = Store::at(dir.join("a"));
        let files = vec![
            FileSpec {
                id: "f0".into(),
                path: paths[0].clone(),
                dir: None,
                qcow2_backing: None,
            },
            FileSpec {
                id: "f1".into(),
                path: paths[1].clone(),
                dir: None,
                qcow2_backing: None,
            },
            FileSpec {
                id: "f2".into(),
                path: dup,
                dir: None,
                qcow2_backing: None,
            },
        ];
        let (m, d) = store
            .export(
                "w0",
                "qemu",
                "abi",
                serde_json::json!({}),
                serde_json::json!({}),
                vec![],
                files,
            )
            .await
            .unwrap();
        (store, m, d, paths)
    }

    async fn serve(dir: &Path, allow: crate::serve::AllowFn) -> String {
        let home = dir.to_path_buf();
        let app = crate::serve::router(Arc::new(move || Some(home.clone())), allow);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}{}", crate::HTTP_BASE)
    }

    fn allow_all() -> crate::serve::AllowFn {
        Arc::new(|_| Ok(()))
    }

    /// The export lives in `<home>/snapshots`: the server's home is the
    /// parent of the store's root.
    async fn setup() -> (tempfile::TempDir, Store, Manifest, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home-a");
        let (_, m, d, _) = exported(&dir.path().join("x")).await;
        // Export again into the served home (same files, same digest).
        let served = Store::of_home(&home);
        let src = dir.path().join("x/src");
        let (m2, d2) = served
            .export(
                "w0",
                "qemu",
                "abi",
                serde_json::json!({}),
                serde_json::json!({}),
                vec![],
                vec![
                    FileSpec {
                        id: "f0".into(),
                        path: src.join("file0"),
                        dir: None,
                        qcow2_backing: None,
                    },
                    FileSpec {
                        id: "f1".into(),
                        path: src.join("file1"),
                        dir: None,
                        qcow2_backing: None,
                    },
                    FileSpec {
                        id: "f2".into(),
                        path: src.join("dup"),
                        dir: None,
                        qcow2_backing: None,
                    },
                ],
            )
            .await
            .unwrap();
        assert_eq!((m2.clone(), d2.clone()), (m, d));
        let url = serve(&home, allow_all()).await;
        let grant =
            crate::grant::issue(&served.grant_key().unwrap(), &d2, 600, crate::grant::now());
        (dir, served, m2, url, grant)
    }

    #[tokio::test]
    async fn pulls_verifies_and_dedupes() {
        let (dir, _served, m, url, grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        let seen = Arc::new(std::sync::Mutex::new(vec![]));
        let s2 = seen.clone();
        let src: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &grant, "mac-a").unwrap());
        let r = pull(
            &b,
            &m,
            vec![src.clone()],
            Some(Arc::new(move |p| s2.lock().unwrap().push(p))),
        )
        .await
        .unwrap();
        // The duplicate file is one blob: 4 MiB copied, not 7.
        assert_eq!(r.bytes_done, 4 << 20);
        assert_eq!(r.from.len(), 2);
        let last = seen.lock().unwrap().last().cloned().unwrap();
        assert!(last.done && last.verified);
        assert_eq!(last.bytes_total, 4 << 20);
        for f in &m.files {
            assert!(b.has_blob(&f.sha256, f.size));
        }
        // Again: nothing to copy.
        let r = pull(&b, &m, vec![src], None).await.unwrap();
        assert_eq!(r.bytes_done, 0);
        assert_eq!(r.bytes_reused, 4 << 20);
    }

    #[tokio::test]
    async fn a_partial_download_resumes_where_it_stopped() {
        let (dir, served, m, url, grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        let big = m.files.iter().find(|f| f.size == 3 << 20).unwrap();
        // 1 MiB of it arrived before the connection dropped.
        let idx = served
            .export_index(&served.digest_of("w0").unwrap())
            .unwrap();
        let full = std::fs::read(&idx.files[&big.sha256].path).unwrap();
        std::fs::write(b.partial_path(&big.sha256).unwrap(), &full[..1 << 20]).unwrap();
        let src: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &grant, "mac-a").unwrap());
        let r = pull(&b, &m, vec![src], None).await.unwrap();
        // 2 MiB of the big file plus the 1 MiB file came over the wire; the
        // resumed MiB counts as done too.
        assert_eq!(r.bytes_done, 4 << 20);
        assert!(b.has_blob(&big.sha256, big.size));
        assert_eq!(std::fs::read(b.blob_path(&big.sha256)).unwrap(), full);
    }

    /// A host without range support sends a resumed file from its start: the
    /// bytes that were here are not counted a second time.
    #[tokio::test]
    async fn a_file_sent_again_from_its_start_is_counted_once() {
        let (dir, served, m, _url, grant) = setup().await;
        let big = m.files.iter().find(|f| f.size == 3 << 20).unwrap().clone();
        let idx = served
            .export_index(&served.digest_of("w0").unwrap())
            .unwrap();
        let files: std::collections::HashMap<String, Vec<u8>> = m
            .files
            .iter()
            .map(|f| {
                let bytes = std::fs::read(&idx.files[&f.sha256].path).unwrap();
                (format!("{HTTP_BASE}/blobs/{}", f.sha256), bytes)
            })
            .collect();
        let b = Store::at(dir.path().join("b"));
        let start = &files[&format!("{HTTP_BASE}/blobs/{}", big.sha256)][..1 << 20];
        std::fs::write(b.partial_path(&big.sha256).unwrap(), start).unwrap();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let body = files[uri.path()].clone();
            async move { body }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{HTTP_BASE}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let src: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &grant, "old").unwrap());
        let most = Arc::new(AtomicU64::new(0));
        let seen = most.clone();
        let progress: ProgressFn = Arc::new(move |p: Progress| {
            assert_eq!(p.bytes_total, 4 << 20);
            seen.fetch_max(p.bytes_done, Ordering::Relaxed);
        });
        let r = pull(&b, &m, vec![src], Some(progress)).await.unwrap();
        assert_eq!(r.bytes_done, 4 << 20);
        assert_eq!(most.load(Ordering::Relaxed), 4 << 20);
        assert!(b.has_blob(&big.sha256, big.size));
    }

    #[tokio::test]
    async fn bad_grants_and_peers_are_refused() {
        let (dir, served, m, url, _grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        // A grant signed by another key.
        let forged = crate::grant::issue(&[9u8; 32], &m.digest(), 600, crate::grant::now());
        let src: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &forged, "mac-a").unwrap());
        let e = pull(&b, &m, vec![src], None).await.unwrap_err();
        assert!(e.to_string().contains("not valid on this host"), "{e}");
        // A grant for another manifest.
        let other = crate::grant::issue(
            &served.grant_key().unwrap(),
            &"0".repeat(64),
            600,
            crate::grant::now(),
        );
        let src: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &other, "mac-a").unwrap());
        assert!(pull(&b, &m, vec![src], None).await.is_err());
        // The peer rule.
        let home = served.root().parent().unwrap().to_path_buf();
        let deny = serve(&home, Arc::new(|_| Err("not from the LAN".into()))).await;
        let g = crate::grant::issue(
            &served.grant_key().unwrap(),
            &m.digest(),
            600,
            crate::grant::now(),
        );
        let src: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&deny, &g, "mac-a").unwrap());
        let e = pull(&b, &m, vec![src], None).await.unwrap_err();
        assert!(e.to_string().contains("not from the LAN"), "{e}");
        assert!(m.files.iter().all(|f| !b.has_blob(&f.sha256, f.size)));
    }

    /// Pulls of two checkpoints that share a file, at once: it is fetched
    /// once, both complete (they used to race on its partial file).
    #[tokio::test]
    async fn concurrent_pulls_share_a_file_safely() {
        let (dir, served, m, url, grant) = setup().await;
        // A second manifest with one of the same files plus its own.
        let src = dir.path().join("x/src");
        std::fs::write(src.join("own"), vec![7u8; 1 << 20]).unwrap();
        let (m2, d2) = served
            .export(
                "w1",
                "qemu",
                "abi",
                serde_json::json!({}),
                serde_json::json!({}),
                vec![],
                vec![
                    FileSpec {
                        id: "f0".into(),
                        path: src.join("file0"),
                        dir: None,
                        qcow2_backing: None,
                    },
                    FileSpec {
                        id: "f1".into(),
                        path: src.join("own"),
                        dir: None,
                        qcow2_backing: None,
                    },
                ],
            )
            .await
            .unwrap();
        let g2 = crate::grant::issue(&served.grant_key().unwrap(), &d2, 600, crate::grant::now());
        let b = Store::at(dir.path().join("b"));
        let s1: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &grant, "mac-a").unwrap());
        let s2: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &g2, "mac-a").unwrap());
        let (r1, r2) = tokio::join!(pull(&b, &m, vec![s1], None), pull(&b, &m2, vec![s2], None));
        let (r1, r2) = (r1.unwrap(), r2.unwrap());
        // The shared 3 MiB file came over once.
        assert_eq!(r1.from.len() + r2.from.len(), 3, "{r1:?} {r2:?}");
        for f in m.files.iter().chain(&m2.files) {
            assert!(b.has_blob(&f.sha256, f.size));
        }
    }

    /// A source that serves wrong bytes: the file is discarded and taken
    /// from the next source.
    struct Liar;
    #[async_trait::async_trait]
    impl BlobSource for Liar {
        fn label(&self) -> String {
            "liar".into()
        }
        async fn fetch(
            &self,
            _: &str,
            size: u64,
            partial: &Path,
            on: &(dyn Fn(u64) + Send + Sync),
        ) -> Result<()> {
            std::fs::write(partial, vec![0u8; size as usize])?;
            on(size);
            Ok(())
        }
    }

    /// A source that is down.
    struct Down;
    #[async_trait::async_trait]
    impl BlobSource for Down {
        fn label(&self) -> String {
            "down".into()
        }
        async fn fetch(
            &self,
            _: &str,
            _: u64,
            _: &Path,
            _: &(dyn Fn(u64) + Send + Sync),
        ) -> Result<()> {
            Err(Error::Unavailable("connection refused".into()))
        }
    }

    #[tokio::test]
    async fn the_next_source_is_asked_after_a_bad_or_dead_one() {
        let (dir, _served, m, url, grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        let good: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &grant, "mac-a").unwrap());
        let r = pull(&b, &m, vec![Arc::new(Down), Arc::new(Liar), good], None)
            .await
            .unwrap();
        assert!(r.from.values().all(|f| f == "mac-a"), "{r:?}");
        assert_eq!(r.bytes_done, 4 << 20, "failed attempts are not counted");
        // No source works: the error names each.
        let c = Store::at(dir.path().join("c"));
        let e = pull(&c, &m, vec![Arc::new(Down), Arc::new(Liar)], None)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("down: ") && e.contains("liar:"), "{e}");
        // Nothing was half-kept.
        assert!(m.files.iter().all(|f| !c.has_blob(&f.sha256, f.size)));
    }

    /// A host answering every request with `status` and `total` bytes.
    async fn flood(status: u16, total: usize) -> String {
        let app = axum::Router::new().fallback(move || async move {
            let chunk = axum::body::Bytes::from(vec![b'x'; 64 << 10]);
            let n = total / chunk.len();
            let body = futures_util::stream::iter(
                std::iter::repeat_n(chunk, n).map(Ok::<_, std::io::Error>),
            );
            (
                axum::http::StatusCode::from_u16(status).unwrap(),
                axum::body::Body::from_stream(body),
            )
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}{HTTP_BASE}")
    }

    /// A host that sends more than the file has (or never stops) used to
    /// fill the disk; its error messages, the memory.
    #[tokio::test]
    async fn a_host_that_sends_too_much_is_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        for status in [200, 206] {
            let url = flood(status, 32 << 20).await;
            let src = HttpSource::new(&url, "g", "peer").unwrap();
            let partial = dir.path().join(format!("p{status}"));
            std::fs::write(&partial, vec![1u8; 1 << 10]).unwrap();
            let got = AtomicU64::new(0);
            let on = |n: u64| {
                got.fetch_add(n, Ordering::Relaxed);
            };
            let e = src
                .fetch(&"a".repeat(64), 1 << 20, &partial, &on)
                .await
                .unwrap_err();
            assert!(matches!(e, Error::Corrupt(_)), "{e}");
            assert!(got.load(Ordering::Relaxed) <= 1 << 20);
            assert!(!partial.exists());
        }
        for status in [403, 500] {
            let url = flood(status, 8 << 20).await;
            let src = HttpSource::new(&url, "g", "peer").unwrap();
            let e = src
                .fetch(&"a".repeat(64), 1 << 20, &dir.path().join("e"), &|_| ())
                .await
                .unwrap_err()
                .to_string();
            assert!(e.contains("xxx") && e.len() < 8 << 10, "{}", e.len());
        }
    }

    /// Bad bytes a crash or a lying host left in a partial file do not make
    /// a good host look bad.
    #[tokio::test]
    async fn a_spoiled_partial_file_is_started_over_from_the_same_source() {
        let (dir, _served, m, url, grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        let big = m.files.iter().find(|f| f.size == 3 << 20).unwrap();
        for left in [1 << 20, 3 << 20] {
            let _ = std::fs::remove_file(b.blob_path(&big.sha256));
            std::fs::write(b.partial_path(&big.sha256).unwrap(), vec![9u8; left]).unwrap();
            let src: Arc<dyn BlobSource> =
                Arc::new(HttpSource::new(&url, &grant, "mac-a").unwrap());
            let r = pull(&b, &m, vec![src], None).await.unwrap();
            assert_eq!(r.bytes_done + r.bytes_reused, 4 << 20);
            assert!(b.has_blob(&big.sha256, big.size));
        }
    }

    /// Sends the file in two pieces, with a pause between.
    struct Slow(Vec<u8>);
    #[async_trait::async_trait]
    impl BlobSource for Slow {
        fn label(&self) -> String {
            "slow".into()
        }
        async fn fetch(
            &self,
            _: &str,
            size: u64,
            partial: &Path,
            on: &(dyn Fn(u64) + Send + Sync),
        ) -> Result<()> {
            let (mut f, have) = open_partial(partial, size).await?;
            let rest = &self.0[have as usize..];
            let (a, b) = rest.split_at(rest.len() / 2);
            for piece in [a, b] {
                f.write_all(piece).await?;
                f.flush().await?;
                on(piece.len() as u64);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Ok(())
        }
    }

    /// Two processes that pull one file at once do not both append to its
    /// partial file. (Two spellings of one store stand in for them: the lock
    /// of this process goes by path.)
    #[tokio::test]
    async fn two_processes_pull_one_file_in_turn() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("disk");
        let bytes: Vec<u8> = (0..1000u32).flat_map(|i| i.to_le_bytes()).collect();
        std::fs::write(&file, &bytes).unwrap();
        let (m, _) = Store::at(dir.path().join("a"))
            .export(
                "w0",
                "qemu",
                "abi",
                serde_json::json!({}),
                serde_json::json!({}),
                vec![],
                vec![FileSpec {
                    id: "f0".into(),
                    path: file,
                    dir: None,
                    qcow2_backing: None,
                }],
            )
            .await
            .unwrap();
        let one = Store::at(dir.path().join("b"));
        let two = Store::at(dir.path().join("a/../b"));
        let src: Arc<dyn BlobSource> = Arc::new(Slow(bytes));
        let (r1, r2) = tokio::join!(
            pull(&one, &m, vec![src.clone()], None),
            pull(&two, &m, vec![src.clone()], None)
        );
        assert_eq!(r1.unwrap().from.len() + r2.unwrap().from.len(), 1);
        assert!(one.has_blob(&m.files[0].sha256, m.files[0].size));
    }

    /// A source that is down after a delay, counting the calls it gets.
    struct SlowDown(AtomicU64);
    #[async_trait::async_trait]
    impl BlobSource for SlowDown {
        fn label(&self) -> String {
            "slow-down".into()
        }
        async fn fetch(
            &self,
            _: &str,
            _: u64,
            _: &Path,
            _: &(dyn Fn(u64) + Send + Sync),
        ) -> Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            Err(Error::Unavailable("timed out".into()))
        }
    }

    /// A host that cannot be reached is not asked again for the other files
    /// (each would wait for its connect timeout): only the files already
    /// asking it when it failed did.
    #[tokio::test]
    async fn an_unreachable_source_is_not_asked_again() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let mut files = vec![];
        for i in 0..(PARALLEL_FILES * 3) {
            let p = src.join(format!("f{i}"));
            std::fs::write(&p, format!("file {i}")).unwrap();
            files.push(FileSpec {
                id: format!("f{i}"),
                path: p,
                dir: None,
                qcow2_backing: None,
            });
        }
        let a = Store::at(dir.path().join("a"));
        let (m, _) = a
            .export(
                "w0",
                "qemu",
                "abi",
                serde_json::json!({}),
                serde_json::json!({}),
                vec![],
                files,
            )
            .await
            .unwrap();
        let down = Arc::new(SlowDown(AtomicU64::new(0)));
        let b = Store::at(dir.path().join("b"));
        assert!(pull(&b, &m, vec![down.clone()], None).await.is_err());
        let calls = down.0.load(Ordering::SeqCst);
        assert!(calls as usize <= PARALLEL_FILES, "{calls} calls");
    }

    /// A server that answers every request with `status` and `total` bytes,
    /// counting those it was asked for.
    async fn flooding(status: u16, total: u64) -> (String, Arc<AtomicU64>) {
        let sent = Arc::new(AtomicU64::new(0));
        let count = sent.clone();
        let app = axum::Router::new().fallback(move || {
            let count = count.clone();
            async move {
                let body = futures_util::stream::unfold(0u64, move |at| {
                    let count = count.clone();
                    async move {
                        const N: usize = 64 << 10;
                        (at < total).then(|| {
                            count.fetch_add(N as u64, Ordering::SeqCst);
                            (Ok::<_, std::io::Error>(vec![b'x'; N]), at + N as u64)
                        })
                    }
                });
                axum::response::Response::builder()
                    .status(status)
                    .body(axum::body::Body::from_stream(body))
                    .unwrap()
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}{HTTP_BASE}"), sent)
    }

    /// A host that never stops sending does not fill this disk.
    #[tokio::test]
    async fn a_source_that_sends_too_much_is_cut_off() {
        const TOTAL: u64 = 256 << 20;
        let dir = tempfile::tempdir().unwrap();
        for (status, have) in [(200u16, 0usize), (206, 0), (206, 1000)] {
            let (url, sent) = flooding(status, TOTAL).await;
            let partial = dir.path().join(format!("p{status}-{have}"));
            if have > 0 {
                std::fs::write(&partial, vec![1u8; have]).unwrap();
            }
            let src = HttpSource::new(&url, "g", "mac-a").unwrap();
            let kept = AtomicU64::new(0);
            let r = src
                .fetch(&"a".repeat(64), 1 << 20, &partial, &|n| {
                    kept.fetch_add(n, Ordering::SeqCst);
                })
                .await;
            assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
            assert!(!partial.exists());
            assert!(kept.load(Ordering::SeqCst) <= 1 << 20);
            let sent = sent.load(Ordering::SeqCst);
            assert!(sent < TOTAL / 2, "read on for {sent} bytes");
        }
    }

    #[tokio::test]
    async fn an_error_answer_is_read_only_so_far() {
        const TOTAL: u64 = 256 << 20;
        let dir = tempfile::tempdir().unwrap();
        for status in [403u16, 404, 500] {
            let (url, sent) = flooding(status, TOTAL).await;
            let src = HttpSource::new(&url, "g", "mac-a").unwrap();
            let e = src
                .fetch(&"a".repeat(64), 10, &dir.path().join("p"), &|_| {})
                .await
                .unwrap_err()
                .to_string();
            assert!(e.len() < 2 * ERROR_BODY, "{} bytes", e.len());
            assert!(sent.load(Ordering::SeqCst) < TOTAL / 2);
        }
    }

    /// What a host says about one file does not count as the host being down,
    /// which would skip it for every other file.
    #[tokio::test]
    async fn an_answer_about_one_file_is_not_a_host_that_is_down() {
        let dir = tempfile::tempdir().unwrap();
        for (status, down) in [
            (404u16, false),
            (409, false),
            (416, false),
            (429, true),
            (500, true),
            (503, true),
        ] {
            let (url, _) = flooding(status, 1).await;
            let src = HttpSource::new(&url, "g", "mac-a").unwrap();
            let e = src
                .fetch(&"a".repeat(64), 10, &dir.path().join("p"), &|_| {})
                .await
                .unwrap_err();
            assert_eq!(matches!(e, Error::Unavailable(_)), down, "{status}: {e:?}");
            assert_eq!(matches!(e, Error::NotFound(_)), !down, "{status}: {e:?}");
        }
    }

    /// A source that sends half a file of wrong bytes and goes away.
    struct HalfLiar;
    #[async_trait::async_trait]
    impl BlobSource for HalfLiar {
        fn label(&self) -> String {
            "half-liar".into()
        }
        async fn fetch(
            &self,
            _: &str,
            size: u64,
            partial: &Path,
            on: &(dyn Fn(u64) + Send + Sync),
        ) -> Result<()> {
            std::fs::write(partial, vec![0u8; size as usize / 2])?;
            on(size / 2);
            Err(Error::Unavailable("connection reset".into()))
        }
    }

    #[tokio::test]
    async fn bad_bytes_an_earlier_source_left_do_not_fail_a_good_one() {
        let (dir, _served, m, url, grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        let good: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &grant, "mac-a").unwrap());
        let r = pull(&b, &m, vec![Arc::new(HalfLiar), good], None)
            .await
            .unwrap();
        assert!(r.from.values().all(|f| f == "mac-a"), "{r:?}");
        assert_eq!(r.bytes_done, 4 << 20, "failed attempts are not counted");
        // One that only lies is asked again once, not for ever.
        let c = Store::at(dir.path().join("c"));
        let e = pull(&c, &m, vec![Arc::new(HalfLiar), Arc::new(Liar)], None).await;
        assert!(e.is_err());
    }

    /// A source that never finishes, noting when it is dropped.
    struct Stuck(Arc<AtomicU64>, Arc<AtomicU64>);
    #[async_trait::async_trait]
    impl BlobSource for Stuck {
        fn label(&self) -> String {
            "stuck".into()
        }
        async fn fetch(
            &self,
            _: &str,
            _: u64,
            _: &Path,
            _: &(dyn Fn(u64) + Send + Sync),
        ) -> Result<()> {
            struct Ends(Arc<AtomicU64>);
            impl Drop for Ends {
                fn drop(&mut self) {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
            self.0.fetch_add(1, Ordering::SeqCst);
            let _ends = Ends(self.1.clone());
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn a_pull_nobody_waits_for_stops_downloading() {
        let (dir, _served, m, _url, _grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        let (began, ended) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let src: Arc<dyn BlobSource> = Arc::new(Stuck(began.clone(), ended.clone()));
        let gone = tokio::time::timeout(Duration::from_millis(300), pull(&b, &m, vec![src], None));
        assert!(gone.await.is_err());
        assert_eq!(began.load(Ordering::SeqCst), 2);
        let all_ended = tokio::time::timeout(Duration::from_secs(5), async {
            while ended.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert!(all_ended.await.is_ok(), "the downloads went on");
    }

    /// A file that changed on the source after the export is refused there
    /// (409), not served as the old content.
    #[tokio::test]
    async fn a_changed_source_file_is_not_served() {
        let (dir, served, m, url, grant) = setup().await;
        let idx = served.export_index(&m.digest()).unwrap();
        let (_, e) = idx.files.iter().next().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let mut bytes = std::fs::read(&e.path).unwrap();
        bytes[0] ^= 1;
        std::fs::write(&e.path, bytes).unwrap();
        let b = Store::at(dir.path().join("b"));
        let src: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &grant, "mac-a").unwrap());
        let err = pull(&b, &m, vec![src], None).await.unwrap_err().to_string();
        assert!(
            err.contains("changed since the snapshot was exported"),
            "{err}"
        );
    }

    /// A server that counts its requests and answers each with `status` and
    /// a `Location`.
    async fn redirecting(
        status: u16,
        to: String,
    ) -> (String, Arc<std::sync::Mutex<Vec<Option<String>>>>) {
        let seen: Arc<std::sync::Mutex<Vec<Option<String>>>> = Default::default();
        let log = seen.clone();
        let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| {
            let (log, to) = (log.clone(), to.clone());
            async move {
                let grant = headers
                    .get("authorization")
                    .map(|v| v.to_str().unwrap().to_string());
                log.lock().unwrap().push(grant);
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    [("location", to)],
                )
            }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}{HTTP_BASE}"), seen)
    }

    #[tokio::test]
    async fn a_redirect_is_refused_and_never_sees_the_grant() {
        let (dir, _served, m, url, grant) = setup().await;
        for status in [301, 302, 303, 307, 308] {
            let (target, reached) = redirecting(404, String::new()).await;
            let (from, asked) = redirecting(status, target).await;
            let b = Store::at(dir.path().join(format!("b{status}")));
            let src: Arc<dyn BlobSource> =
                Arc::new(HttpSource::new(&from, &grant, "mac-a").unwrap());
            let e = pull(&b, &m, vec![src.clone()], None).await.unwrap_err();
            assert!(e.to_string().contains("may not redirect"), "{e}");
            assert!(!asked.lock().unwrap().is_empty());
            assert!(reached.lock().unwrap().is_empty(), "{status} was followed");
            // The next source still gives the files.
            let good: Arc<dyn BlobSource> =
                Arc::new(HttpSource::new(&url, &grant, "mac-b").unwrap());
            let r = pull(&b, &m, vec![src, good], None).await.unwrap();
            assert!(r.from.values().all(|f| f == "mac-b"), "{r:?}");
        }
    }

    #[test]
    fn a_grant_goes_over_https_or_to_your_own_network() {
        let ts = format!(
            "http://{}:3211/v1/snapshots",
            std::net::Ipv4Addr::new(100, 64, 0, 9)
        );
        let next_to_alibaba = format!(
            "http://{}:3211/v1/snapshots",
            Ipv4Addr::new(100, 100, 100, 201)
        );
        for ok in [
            "https://203.0.113.7/v1/snapshots",
            "https://mac.example.com/v1/snapshots",
            "http://127.0.0.1:3211/v1/snapshots",
            "http://[::1]:3211/v1/snapshots",
            "http://192.168.1.20:3211/v1/snapshots",
            "http://10.0.0.2:3211/v1/snapshots",
            "http://172.16.4.4:3211/v1/snapshots",
            ts.as_str(),
            "http://[fd7a:115c:a1e0::1]:3211/v1/snapshots",
            "http://[fd12:3456:789a::1]:3211/v1/snapshots",
            // Next to a metadata address, but not one.
            "http://[fd20:ce::255]:3211/v1/snapshots",
            next_to_alibaba.as_str(),
            // Checked when it is looked up.
            "http://studio.local:3211/v1/snapshots",
        ] {
            assert_eq!(refusal(NamedBy::Owner, ok), None, "{ok}");
        }
        for bad in [
            "http://203.0.113.7:3211/v1/snapshots",
            "http://100.128.0.1/v1/snapshots",
            "http://169.254.169.254/v1/snapshots",
            "http://0.0.0.0:3211/v1/snapshots",
            "http://[2001:db8::1]/v1/snapshots",
            "http://[::ffff:203.0.113.7]/v1/snapshots",
            "ftp://192.168.1.20/v1/snapshots",
            "file:///v1/snapshots",
            "192.168.1.20:3211",
            "",
        ] {
            assert!(refusal(NamedBy::Owner, bad).is_some(), "{bad}");
        }
    }

    /// A cloud's metadata service hands out the machine's credentials, and
    /// some answer at private addresses: neither a URL nor a name leads there.
    #[tokio::test]
    async fn a_metadata_service_is_not_your_own_network() {
        use reqwest::dns::Resolve as _;
        let alibaba = Ipv4Addr::new(100, 100, 100, 200);
        let alibaba_ip = alibaba.to_string();
        let alibaba_mapped = format!("::ffff:{alibaba}");
        let alibaba_dot = format!("http://{alibaba}./v1/snapshots");
        let mut allowed = vec![];
        for ip in [
            "169.254.169.254",
            "169.254.170.2",
            "169.254.170.23",
            "168.63.129.16",
            alibaba_ip.as_str(),
            "fd00:ec2::254",
            "fd00:ec2::23",
            "fd00:ec2::253",
            "fd20:ce::254",
            "fd00:c1::a9fe:a9fe",
            "fd00:42::42",
            "fe80::a9fe:a9fe",
            "::ffff:169.254.169.254",
            alibaba_mapped.as_str(),
            "::169.254.169.254",
            "64:ff9b::169.254.169.254",
        ] {
            let addr: IpAddr = ip.parse().unwrap();
            let url = format!("http://{}/v1/snapshots", SocketAddr::new(addr, 80));
            if refusal(NamedBy::Owner, &url).is_none() {
                allowed.push(url);
            }
            // An address in a name's place resolves to itself.
            let name = ip.parse::<reqwest::dns::Name>().unwrap();
            if PLAIN.resolve(name).await.is_ok() {
                allowed.push(format!("a name for {ip}"));
            }
        }
        // Other ways to write the same addresses.
        for url in [
            "http://1684301000/v1/snapshots",
            "http://0x64.0x64.0x64.0xc8/v1/snapshots",
            alibaba_dot.as_str(),
            "http://[fd00:0ec2:0:0:0:0:0:254]/v1/snapshots",
            "http://[FD20:CE::254]:80/v1/snapshots",
        ] {
            if refusal(NamedBy::Owner, url).is_none() {
                allowed.push(url.into());
            }
        }
        assert!(allowed.is_empty(), "{allowed:#?}");
    }

    #[tokio::test]
    async fn a_refused_address_does_not_stop_the_other_sources() {
        let (dir, _served, m, url, grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        let public: Arc<dyn BlobSource> =
            Arc::new(HttpSource::new("http://203.0.113.7:3211", &grant, "far").unwrap());
        let e = pull(&b, &m, vec![public.clone()], None).await.unwrap_err();
        assert!(
            e.to_string().contains("only used on your own network"),
            "{e}"
        );
        let good: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &grant, "mac-a").unwrap());
        let r = pull(&b, &m, vec![public, good], None).await.unwrap();
        assert!(r.from.values().all(|f| f == "mac-a"), "{r:?}");
    }

    #[tokio::test]
    async fn a_plain_http_name_is_used_when_it_is_on_your_own_network() {
        use reqwest::dns::Resolve as _;
        let name = |s: &str| s.parse::<reqwest::dns::Name>().unwrap();
        let got = PLAIN.resolve(name("localhost")).await.unwrap();
        assert!(got.into_iter().all(|a| a.ip().is_loopback()));
        // An address in a name's place resolves to itself: no network needed.
        let e = PLAIN.resolve(name("203.0.113.7")).await;
        let e = e.err().unwrap().to_string();
        assert!(e.contains("only used on your own network"), "{e}");
        // End to end by name.
        let (dir, _served, m, url, grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        let url = url.replace("127.0.0.1", "localhost");
        let src: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &grant, "mac-a").unwrap());
        pull(&b, &m, vec![src], None).await.unwrap();
    }

    /// What an editor names, this host asks: never itself, what is around it
    /// or anything but snapshot files.
    #[tokio::test]
    async fn a_source_another_account_names_is_another_machines_snapshot_files() {
        use reqwest::dns::Resolve as _;
        let refusal = |url: &str| refusal(NamedBy::Another, url);
        for ok in [
            "http://192.168.254.253:3211/v1/snapshots",
            "http://[fd12:3456:789a::1]:3211/v1/snapshots/",
            "https://203.0.113.7/v1/snapshots",
            "https://mac.example.com/some/prefix/v1/snapshots",
            // Checked when it is looked up.
            "http://studio.local:3211/v1/snapshots",
        ] {
            assert_eq!(refusal(ok), None, "{ok}");
        }
        let mut allowed = vec![];
        for host in [
            "127.0.0.1:3211",
            "127.1:3211",
            "2130706433",
            "[::1]:3211",
            "[::ffff:127.0.0.1]",
            "0.0.0.0:3211",
            "[::]:3211",
            "169.254.169.254",
            "[fe80::1]",
            "[fd00:ec2::254]",
            "168.63.129.16",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            for scheme in ["http", "https"] {
                let url = format!("{scheme}://{host}/v1/snapshots");
                if refusal(&url).is_none() {
                    allowed.push(url);
                }
            }
        }
        for url in [
            "http://192.168.254.253:3211",
            "http://192.168.254.253:3211/admin/restart",
            "http://192.168.254.253:3211/admin?x=/v1/snapshots",
            "https://mac.example.com/admin#/v1/snapshots",
        ] {
            if refusal(url).is_none() {
                allowed.push(url.into());
            }
        }
        for https in [false, true] {
            let by = NamedBy::Another;
            let name = "localhost".parse::<reqwest::dns::Name>().unwrap();
            if (Checked { by, https }).resolve(name).await.is_ok() {
                allowed.push(format!("a name for this machine ({https})"));
            }
        }
        assert!(allowed.is_empty(), "{allowed:#?}");
    }

    /// The path of the file is part of what is asked for, whoever named the
    /// source.
    #[tokio::test]
    async fn a_source_cannot_be_an_address_that_swallows_the_file() {
        let (at, asked) = redirecting(404, String::new()).await;
        let dir = tempfile::tempdir().unwrap();
        for url in [format!("{at}/admin?x="), format!("{at}/admin#")] {
            let e = HttpSource::new(&url, "g", "mac-a")
                .unwrap()
                .fetch(&"a".repeat(64), 10, &dir.path().join("p"), &|_| {})
                .await
                .unwrap_err();
            assert!(matches!(e, Error::Denied(_)), "{url}: {e}");
        }
        assert!(asked.lock().unwrap().is_empty(), "it was asked");
    }

    /// Whoever may copy a checkpoint to this host names the sources and reads
    /// what they answered: that is never another page of a server only this
    /// host reaches.
    #[tokio::test]
    async fn only_a_snapshot_file_is_asked_of_a_source() {
        let (dir, _served, m, _url, grant) = setup().await;
        let asked: Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let log = asked.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            log.lock().unwrap().push(uri.to_string());
            async { (axum::http::StatusCode::BAD_REQUEST, "SECRET") }
        });
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let b = Store::at(dir.path().join("b"));
        for url in [
            format!("http://{at}/admin/keys?x="),
            format!("http://{at}/admin/keys?x={HTTP_BASE}"),
            format!("http://{at}/admin/keys#{HTTP_BASE}"),
            format!("http://{at}{HTTP_BASE}?x="),
            format!("http://{at}{HTTP_BASE}/../../admin"),
            format!("http://user:pw@{at}{HTTP_BASE}"),
            format!("http://{at}"),
        ] {
            let src: Arc<dyn BlobSource> = Arc::new(HttpSource::new(&url, &grant, "peer").unwrap());
            let e = pull(&b, &m, vec![src], None).await.unwrap_err().to_string();
            assert!(!e.contains("SECRET"), "{url}: {e}");
            assert!(asked.lock().unwrap().is_empty(), "{url} was asked");
        }
        // Behind a path of its own, a host still serves them.
        assert_eq!(
            refusal(NamedBy::Owner, "https://example.com/mac-a/v1/snapshots/"),
            None
        );
    }

    /// A manifest says how much is copied: one that does not fit is refused
    /// before a byte is written, and what is here already is not counted.
    #[tokio::test]
    async fn a_pull_that_does_not_fit_is_refused_before_it_starts() {
        let (dir, _served, m, url, grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        let src = || -> Vec<Arc<dyn BlobSource>> {
            vec![Arc::new(HttpSource::new(&url, &grant, "mac-a").unwrap())]
        };
        let room = |n: u64| move |_: &Path| Some(KEEP_FREE_BYTES + n);
        let e = pull_while(&b, &m, src(), None, room((4 << 20) - 1)).await;
        let e = e.unwrap_err();
        assert!(
            matches!(&e, Error::Io(e) if e.kind() == std::io::ErrorKind::StorageFull),
            "{e:?}"
        );
        assert_eq!(
            std::fs::read_dir(b.root().join("partial")).unwrap().count(),
            0
        );
        // A download cut off before needs only its rest.
        let big = m.files.iter().find(|f| f.size == 3 << 20).unwrap();
        let start = std::fs::read(dir.path().join("x/src/file0")).unwrap();
        std::fs::write(b.partial_path(&big.sha256).unwrap(), &start[..1 << 20]).unwrap();
        pull_while(&b, &m, src(), None, room(3 << 20))
            .await
            .unwrap();
        // With every file here, a full disk is no reason to fail.
        pull_while(&b, &m, src(), None, |_| Some(0)).await.unwrap();
    }

    /// The disk runs low while files are downloading: they stop.
    #[tokio::test]
    async fn a_pull_stops_when_the_disk_runs_low() {
        let (dir, _served, m, _url, _grant) = setup().await;
        let b = Store::at(dir.path().join("b"));
        let (began, ended) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let src: Arc<dyn BlobSource> = Arc::new(Stuck(began.clone(), ended.clone()));
        let filling = began.clone();
        let free = move |_: &Path| {
            let low = filling.load(Ordering::SeqCst) > 0;
            Some(if low { KEEP_FREE_BYTES - 1 } else { u64::MAX })
        };
        let r = tokio::time::timeout(
            Duration::from_secs(10),
            pull_while(&b, &m, vec![src], None, free),
        );
        let e = r.await.expect("the pull went on").unwrap_err();
        assert!(e.to_string().contains("almost full"), "{e}");
        let all_ended = tokio::time::timeout(Duration::from_secs(5), async {
            while ended.load(Ordering::SeqCst) < began.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert!(all_ended.await.is_ok(), "the downloads went on");
    }
}
