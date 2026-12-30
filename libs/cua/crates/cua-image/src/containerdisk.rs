//! KubeVirt containerDisk images: `FROM scratch` + `/disk/disk.img` (qcow2,
//! owned by uid/gid 107). This is the KubeVirt format, so the same ref
//! runs locally under QEMU.

use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use cua_vmm::VmmError;
use cua_vmm::disk_image::{AdmittedDisk, DiskFormat};
use flate2::Compression;
use flate2::write::GzEncoder;

use crate::cache::{CacheLock, ImageCache, LOCK_STALE};
use crate::digest::HashWriter;
use crate::error::{ImageError, Result};
use crate::layout::PackedImage;
use crate::manifest::{Descriptor, image_config, total_size};
use crate::media_types::{
    CONTAINER_DISK_PATH, CONTAINER_DISK_UID, OCI_LAYER_GZIP, is_vm_media_type,
};
use crate::registry::RegistryClient;
use crate::untar::{Untar, decompressed};

/// Opens the tar of a layer file ([`decompressed`]). `read` counts the layer's
/// bytes consumed so far.
fn open_layer(path: &Path, read: Arc<AtomicU64>) -> Result<Box<dyn Read>> {
    let f = CountingReader {
        inner: std::fs::File::open(path)?,
        read,
    };
    Ok(decompressed(BufReader::with_capacity(1 << 20, f))?)
}

/// A reader that counts the bytes read through it.
struct CountingReader<R> {
    inner: R,
    read: Arc<AtomicU64>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

fn is_disk_entry(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let s = s.trim_start_matches("./").trim_start_matches('/');
    s == CONTAINER_DISK_PATH
}

/// What admitted the disk of a cache entry (`admission.json` beside it): the
/// file that was checked, so a later pull notices another one in its place.
#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Admission {
    version: u32,
    format: DiskFormat,
    size: u64,
    mtime_ns: u128,
}

impl Admission {
    const VERSION: u32 = 1;
    const FILE: &str = "admission.json";

    /// Checks `disk`'s header and describes the file.
    fn of(disk: &Path) -> Result<Self> {
        let admitted = AdmittedDisk::admit(disk)?;
        let meta = std::fs::metadata(admitted.path())?;
        Ok(Self {
            version: Self::VERSION,
            format: admitted.format(),
            size: meta.len(),
            mtime_ns: meta
                .modified()?
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        })
    }

    fn recorded(dir: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(dir.join(Self::FILE)).ok()?).ok()
    }

    fn record(&self, dir: &Path) -> Result<()> {
        let tmp = dir.join("admission.json.partial");
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(tmp, dir.join(Self::FILE))?;
        Ok(())
    }
}

/// Whether the cached disk in `dir` can be used as it is: its header is
/// checked again on every use (the record alone proves nothing), and it is
/// the file that was admitted.
fn cached(dir: &Path, disk: &Path) -> bool {
    Admission::recorded(dir).is_some_and(|was| Admission::of(disk).is_ok_and(|now| now == was))
}

/// [`cached`], marked as used. Looked at again after the mark: a cache
/// cleanup moves the disk away before it looks at the mark once more, so one
/// of the two sees the other.
fn reuse(dir: &Path, disk: &Path) -> bool {
    cached(dir, disk) && {
        cua_vmm::disk::mark_used(dir);
        cached(dir, disk)
    }
}

/// [`cached`], settling an entry that is not, under its lock: a disk from
/// before admissions were recorded is admitted now, one that is refused is
/// deleted, and one that is not the file recorded is pulled again (over it).
fn settle(dir: &Path, disk: &Path) -> Result<bool> {
    if !disk.exists() {
        return Ok(false);
    }
    match Admission::of(disk) {
        Ok(now) if !dir.join(Admission::FILE).exists() => {
            now.record(dir)?;
            Ok(true)
        }
        Ok(now) => Ok(Admission::recorded(dir) == Some(now)),
        Err(e @ ImageError::Vmm(VmmError::Refused(_))) => {
            tracing::warn!(disk = %disk.display(), error = %e, "removing an unsafe disk from the image cache");
            std::fs::remove_file(disk)?;
            // Its record too: the next pull may fail and leave nothing.
            let _ = std::fs::remove_file(dir.join(Admission::FILE));
            Ok(false)
        }
        // Unreadable now says nothing about what it is.
        Err(e) => Err(e),
    }
}

/// Extract `disk/disk.img` from a (possibly compressed) layer tar into `dest`.
/// Returns `false` when the layer does not contain it. The disk is admitted
/// ([`AdmittedDisk::admit`]) before it gets its name: one that refers to
/// other files, or is no qcow2 or raw disk, is an error and leaves nothing,
/// and so does one there is no room for: a small layer may hold a huge disk.
pub fn extract_disk(layer: &Path, dest: &Path) -> Result<bool> {
    extract_disk_counting(layer, dest, Arc::default())
}

/// [`extract_disk`], counting the layer bytes read into `read`.
fn extract_disk_counting(layer: &Path, dest: &Path, read: Arc<AtomicU64>) -> Result<bool> {
    let mut tar = Untar::new(open_layer(layer, read)?);
    for entry in tar.entries()? {
        let mut entry = entry?;
        if entry.header().entry_type().is_file() && is_disk_entry(&entry.path()?) {
            cua_vmm::disk::ensure_space(
                dest.parent().unwrap_or(Path::new(".")),
                entry.size(),
                "extract the disk of an image",
            )
            .map_err(VmmError::from)?;
            let tmp = dest.with_extension("partial");
            let extracted = (|| -> Result<()> {
                let mut out =
                    std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(&tmp)?);
                std::io::copy(&mut entry, &mut out)?;
                out.flush()?;
                drop(out);
                AdmittedDisk::admit(&tmp)?;
                Ok(std::fs::rename(&tmp, dest)?)
            })();
            if extracted.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            return extracted.map(|()| true);
        }
    }
    Ok(false)
}

/// Pack a qcow2 disk as a containerDisk layer (`disk/` + `disk/disk.img`,
/// uid/gid 107) into `out_dir`, returning a pushable image.
pub fn pack(disk: &Path, arch: &str, out_dir: &Path) -> Result<PackedImage> {
    std::fs::create_dir_all(out_dir)?;
    let tmp = out_dir.join("layer.tar.gz.partial");
    let compressed = HashWriter::new(std::io::BufWriter::with_capacity(
        1 << 20,
        std::fs::File::create(&tmp)?,
    ));
    // qcow2 from `qemu-img convert -c` is already compressed; fast gzip keeps
    // the layer a standard tar+gzip without spending minutes re-compressing.
    let gz = GzEncoder::new(compressed, Compression::fast());
    let uncompressed = HashWriter::new(gz);
    let mut builder = tar::Builder::new(uncompressed);
    builder.mode(tar::HeaderMode::Deterministic);

    let mut dir = tar::Header::new_gnu();
    dir.set_entry_type(tar::EntryType::Directory);
    dir.set_mode(0o555);
    dir.set_uid(CONTAINER_DISK_UID);
    dir.set_gid(CONTAINER_DISK_UID);
    dir.set_size(0);
    dir.set_mtime(0);
    builder.append_data(&mut dir, "disk/", std::io::empty())?;

    let meta = std::fs::metadata(disk)?;
    let mut h = tar::Header::new_gnu();
    h.set_entry_type(tar::EntryType::Regular);
    h.set_mode(0o444);
    h.set_uid(CONTAINER_DISK_UID);
    h.set_gid(CONTAINER_DISK_UID);
    h.set_size(meta.len());
    h.set_mtime(0);
    builder.append_data(
        &mut h,
        CONTAINER_DISK_PATH,
        BufReader::with_capacity(1 << 20, std::fs::File::open(disk)?),
    )?;

    let uncompressed = builder.into_inner()?;
    let (gz, (diff_id, _)) = uncompressed.finish();
    let compressed = gz.finish()?;
    let (mut file, (digest, size)) = compressed.finish();
    file.flush()?;
    drop(file);
    let layer_path = out_dir.join(format!("{}.tar.gz", &digest[7..]));
    std::fs::rename(&tmp, &layer_path)?;

    let config = image_config(
        arch,
        std::slice::from_ref(&diff_id),
        "COPY disk.img /disk/disk.img # cua-image",
        None,
    );
    let desc = Descriptor {
        media_type: OCI_LAYER_GZIP.into(),
        digest,
        size,
        ..Default::default()
    };
    PackedImage::new(arch, config, vec![(desc, layer_path)])
}

/// Pull a containerDisk for `linux/<arch>` and return the cached qcow2.
///
/// Cached per platform-manifest digest at `~/.cua/images/disks/<hex>/disk.qcow2`
/// (so a moving tag re-pulls only when it changes). A disk is returned only
/// once admitted, from the cache too ([`Admission`]).
pub async fn pull(
    client: &RegistryClient,
    cache: &ImageCache,
    reference: &str,
    arch: &str,
) -> Result<PathBuf> {
    let (pinned, manifest, digest) = client.resolve_platform(reference, arch).await?;
    let dir = cache.disk_dir(&digest)?;
    let disk = dir.join("disk.qcow2");
    let lock_path = dir.join(".lock");
    let _lock = loop {
        if reuse(&dir, &disk) {
            cache.record_ref(reference, &digest)?;
            return Ok(disk);
        }
        if let Some(lock) =
            CacheLock::acquire(&lock_path, || cached(&dir, &disk), LOCK_STALE).await?
        {
            break lock;
        }
    };
    if settle(&dir, &disk)? {
        cua_vmm::disk::mark_used(&dir);
        return Ok(disk);
    }
    // The compressed layer and the extracted disk exist side by side until
    // the layer is deleted; qcow2 disks are already compressed, so the
    // extracted disk is about the layer's size.
    let layers = manifest.layers.iter();
    let expected =
        total_size(layers.filter(|l| !is_vm_media_type(&l.media_type))).saturating_mul(2);
    cua_vmm::disk::ensure_space(cache.root(), expected, &format!("pull {reference}"))
        .map_err(cua_vmm::VmmError::from)?;
    // The pull reports one fraction over downloading and then extracting
    // each layer, by bytes (see `PullProgress`).
    let mut progress = PullProgress::new(reference, &manifest.layers);
    // The disk is normally in the last layer; search from the top.
    for layer in manifest.layers.iter().rev() {
        if is_vm_media_type(&layer.media_type) {
            continue;
        }
        let blob = cache.blob_path(&layer.digest)?;
        if !cache.has_intact_blob(layer).await? {
            tracing::info!(reference, digest = %layer.digest, size = layer.size, "pulling containerDisk layer");
            client
                .blob_to_file_with_progress(&pinned, layer, &blob, |n| progress.downloaded(n))
                .await?;
        }
        progress.download_done(layer.size);
        let (b, d) = (blob.clone(), disk.clone());
        std::fs::create_dir_all(&dir)?;
        let read = Arc::new(AtomicU64::new(0));
        let counter = read.clone();
        let mut extract =
            tokio::task::spawn_blocking(move || extract_disk_counting(&b, &d, counter));
        let found = loop {
            tokio::select! {
                done = &mut extract => break done,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    progress.extracted(read.load(Ordering::Relaxed));
                }
            }
        }
        .map_err(|e| ImageError::Registry(e.to_string()));
        let _ = std::fs::remove_file(&blob);
        let _ = std::fs::remove_file(disk.with_extension("partial"));
        let found = found?.map_err(|e| match e {
            ImageError::Vmm(VmmError::Refused(why)) => {
                VmmError::Refused(format!("{reference}: {why}")).into()
            }
            e => e,
        })?;
        progress.extract_done(layer.size);
        if found {
            Admission::of(&disk)?.record(&dir)?;
            cache.record_ref(reference, &digest)?;
            cua_vmm::disk::mark_used(&dir);
            return Ok(disk);
        }
    }
    Err(ImageError::WrongFormat {
        reference: reference.into(),
        expected: "KubeVirt containerDisk",
        detail: format!("no {CONTAINER_DISK_PATH} in any layer"),
    })
}

/// Share of a containerDisk pull spent downloading (the rest is extracting
/// the disk from the layer), from measured cold pulls on an Apple silicon
/// Mac: `omarchy:edge` (1.6 GB) 54 s down, 9 s extracting;
/// `linux:24.04-slim-disk` (0.55 GB) 17 s down, 3 s extracting.
const DOWNLOAD_SHARE: f64 = 0.85;

/// A containerDisk pull's progress, reported as `pulling` with one fraction
/// (downloading, then extracting, each by bytes), at most once per percent.
struct PullProgress<'a> {
    reference: &'a str,
    /// Bytes of every layer that may be pulled.
    total: u64,
    /// Bytes of finished layers (downloads, extractions).
    downloads: u64,
    extractions: u64,
    last: f64,
    /// The download's bytes, a few reports a second.
    meter: cua_vmm::progress::Meter,
}

impl<'a> PullProgress<'a> {
    fn new(reference: &'a str, layers: &[Descriptor]) -> Self {
        let total = total_size(layers.iter().filter(|l| !is_vm_media_type(&l.media_type)));
        cua_vmm::progress::report(
            cua_vmm::progress::Progress::phase(cua_vmm::progress::Phase::Pulling).detail(reference),
        );
        Self {
            reference,
            total,
            downloads: 0,
            extractions: 0,
            last: -1.0,
            meter: cua_vmm::progress::Meter::new(),
        }
    }

    fn report(&mut self, download: u64, extract: u64) {
        if self.total == 0 {
            return;
        }
        let t = self.total as f64;
        let f = DOWNLOAD_SHARE * (download as f64 / t).min(1.0)
            + (1.0 - DOWNLOAD_SHARE) * (extract as f64 / t).min(1.0);
        let downloaded = download.min(self.total);
        // Bytes still arriving: the meter's pace; then (extracting) a
        // report per percent.
        let transfer = self.meter.sample(downloaded, self.total);
        if transfer.is_some() || f - self.last >= 0.01 || (f >= 1.0 && self.last < 1.0) {
            self.last = self.last.max(f);
            cua_vmm::progress::report(
                cua_vmm::progress::Progress::phase(cua_vmm::progress::Phase::Pulling)
                    .fraction(f)
                    .detail(self.reference)
                    .bytes(transfer.unwrap_or_else(|| self.meter.peek(downloaded, self.total))),
            );
        }
    }

    fn downloaded(&mut self, bytes: u64) {
        self.report(self.downloads.saturating_add(bytes), self.extractions);
    }

    fn download_done(&mut self, size: u64) {
        self.downloads = self.downloads.saturating_add(size);
        self.report(self.downloads, self.extractions);
    }

    fn extracted(&mut self, bytes: u64) {
        self.report(self.downloads, self.extractions.saturating_add(bytes));
    }

    fn extract_done(&mut self, size: u64) {
        self.extractions = self.extractions.saturating_add(size);
        self.report(self.downloads, self.extractions);
    }
}

/// [`cua_vmm::DiskResolver`] that pulls containerDisks into the image cache,
/// so `ImageSource::Oci` works with the QEMU backend.
#[derive(Clone, Default)]
pub struct ContainerDiskResolver {
    pub client: RegistryClient,
    pub cache: ImageCache,
}

impl ContainerDiskResolver {
    pub fn shared() -> Arc<dyn cua_vmm::DiskResolver> {
        Arc::new(Self::default())
    }
}

#[async_trait::async_trait]
impl cua_vmm::DiskResolver for ContainerDiskResolver {
    async fn resolve(&self, reference: &str, arch: cua_vmm::Arch) -> cua_vmm::Result<PathBuf> {
        // `windows:11` and its kin have no published image: the first create
        // installs Windows from an ISO on this computer, later ones find it.
        let win_arch = match arch {
            cua_vmm::Arch::X86_64 => crate::windows::WindowsArch::Amd64,
            cua_vmm::Arch::Aarch64 => crate::windows::WindowsArch::Arm64,
        };
        if let Some(disk) = crate::windows::ensure_local_base(reference, win_arch).await? {
            return Ok(disk);
        }
        Ok(pull(&self.client, &self.cache, reference, arch.oci()).await?)
    }

    /// Pulls a private containerDisk with the caller's credentials (a
    /// client scoped to this pull; the shared client keeps its own auth).
    async fn resolve_with_credentials(
        &self,
        reference: &str,
        arch: cua_vmm::Arch,
        creds: Option<&cua_vmm::RegistryCredentials>,
    ) -> cua_vmm::Result<PathBuf> {
        match creds {
            None => self.resolve(reference, arch).await,
            Some(c) => {
                let client = RegistryClient::with_credentials(c, reference);
                Ok(pull(&client, &self.cache, reference, arch.oci()).await?)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_of_any_size_is_not_read_into_memory() {
        let d = tempfile::tempdir().unwrap();
        let layer = d.path().join("layer.tar");
        let mut h = tar::Header::new_gnu();
        h.set_path("long").unwrap();
        h.set_entry_type(tar::EntryType::GNULongName);
        h.set_size(256 << 20);
        h.set_cksum();
        let mut f = std::fs::File::create(&layer).unwrap();
        f.write_all(h.as_bytes()).unwrap();
        // Zeros that take no space.
        f.set_len(512 + (256 << 20)).unwrap();
        let read = Arc::new(AtomicU64::new(0));
        let r = extract_disk_counting(&layer, &d.path().join("disk"), read.clone());
        assert!(r.is_err());
        let read = read.load(Ordering::Relaxed);
        assert!(read < 16 << 20, "{read} bytes");
    }

    #[tokio::test]
    async fn a_pull_reports_one_fraction_over_download_then_extraction() {
        use cua_vmm::progress::{Phase, Progress, scope};
        let heard: Arc<std::sync::Mutex<Vec<Progress>>> = Arc::default();
        let sink = heard.clone();
        let layer = |size: u64| Descriptor {
            media_type: OCI_LAYER_GZIP.into(),
            digest: format!("sha256:{}", "a".repeat(64)),
            size,
            ..Default::default()
        };
        scope(
            Arc::new(move |p: &Progress| sink.lock().unwrap().push(p.clone())),
            async {
                let layers = [layer(1000)];
                let mut p = PullProgress::new("r", &layers);
                for n in (0..=1000).step_by(100) {
                    p.downloaded(n);
                }
                p.download_done(1000);
                p.extracted(500);
                p.extract_done(1000);
            },
        )
        .await;
        let heard = heard.lock().unwrap();
        assert!(
            heard
                .iter()
                .all(|p| p.phase == Phase::Pulling && p.detail == "r")
        );
        let fractions: Vec<f64> = heard.iter().filter_map(|p| p.fraction).collect();
        assert!(fractions.windows(2).all(|w| w[0] < w[1]), "{fractions:?}");
        // The download's bytes ride along: the first sample and the end
        // (the meter throttles the instant samples between them).
        let bytes: Vec<(u64, u64)> = heard
            .iter()
            .filter_map(|p| p.bytes.map(|b| (b.done, b.total)))
            .collect();
        assert_eq!(bytes.first(), Some(&(0, 1000)), "{bytes:?}");
        assert!(bytes.contains(&(1000, 1000)), "{bytes:?}");
        assert!(bytes.windows(2).all(|w| w[0].0 <= w[1].0), "{bytes:?}");
        let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
        assert!(
            fractions.iter().any(|f| near(*f, DOWNLOAD_SHARE)),
            "downloaded"
        );
        assert!(
            fractions
                .iter()
                .any(|f| near(*f, DOWNLOAD_SHARE + (1.0 - DOWNLOAD_SHARE) / 2.0))
        );
        assert!(near(*fractions.last().unwrap(), 1.0));
    }

    #[test]
    fn pack_then_extract_round_trips_with_kubevirt_ownership() {
        let d = tempfile::tempdir().unwrap();
        let disk = d.path().join("in.qcow2");
        let payload: Vec<u8> = (0..300_000u32).flat_map(|i| i.to_le_bytes()).collect();
        std::fs::write(&disk, &payload).unwrap();
        let img = pack(&disk, "aarch64", &d.path().join("out")).unwrap();
        assert_eq!(img.arch, "arm64");
        let (desc, layer) = &img.layers[0];
        assert_eq!(desc.size, std::fs::metadata(layer).unwrap().len());
        assert_eq!(crate::digest::sha256_file(layer).unwrap().0, desc.digest);

        // Ownership / modes as KubeVirt expects.
        let mut ar = tar::Archive::new(open_layer(layer, Arc::default()).unwrap());
        let entries: Vec<(String, u64, u32)> = ar
            .entries()
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (
                    e.path().unwrap().display().to_string(),
                    e.header().uid().unwrap(),
                    e.header().mode().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            entries,
            vec![
                ("disk/".into(), 107, 0o555),
                ("disk/disk.img".into(), 107, 0o444)
            ]
        );

        // Config diff_id is the uncompressed tar digest.
        let cfg: serde_json::Value = serde_json::from_slice(&img.config).unwrap();
        let mut raw = Vec::new();
        open_layer(layer, Arc::default())
            .unwrap()
            .read_to_end(&mut raw)
            .unwrap();
        assert_eq!(
            cfg["rootfs"]["diff_ids"][0],
            crate::digest::sha256_bytes(&raw)
        );
        assert!(crate::media_types::is_container_disk_config(&cfg));

        let out = d.path().join("disk.qcow2");
        assert!(extract_disk(layer, &out).unwrap());
        assert_eq!(std::fs::read(&out).unwrap(), payload);

        // Deterministic: packing again yields the same digest.
        let again = pack(&disk, "arm64", &d.path().join("out2")).unwrap();
        assert_eq!(again.layers[0].0.digest, desc.digest);
    }

    /// eStargz and parallel gzip write a layer as several gzip members, and a
    /// registry may serve it zstd compressed: the disk is found in each.
    #[test]
    fn extract_reads_every_gzip_member_and_zstd() {
        let d = tempfile::tempdir().unwrap();
        let disk = d.path().join("in");
        let payload = vec![7u8; 5000];
        std::fs::write(&disk, &payload).unwrap();
        let img = pack(&disk, "arm64", &d.path().join("out")).unwrap();
        let mut raw = Vec::new();
        open_layer(&img.layers[0].1, Arc::default())
            .unwrap()
            .read_to_end(&mut raw)
            .unwrap();
        let gz = |part: &[u8]| {
            let mut w = GzEncoder::new(Vec::new(), Compression::default());
            w.write_all(part).unwrap();
            w.finish().unwrap()
        };
        // Split after the entry of `disk/`, as eStargz does.
        let members = [gz(&raw[..512]), gz(&raw[512..])].concat();
        let zstd = zstd::stream::encode_all(&raw[..], 3).unwrap();
        for (name, blob) in [("members", members), ("zstd", zstd)] {
            let layer = d.path().join(name);
            std::fs::write(&layer, blob).unwrap();
            let dest = d.path().join(format!("{name}.qcow2"));
            assert!(extract_disk(&layer, &dest).unwrap(), "{name}");
            assert_eq!(std::fs::read(&dest).unwrap(), payload, "{name}");
        }
    }

    /// Whatever a layer holds is checked before it gets a name a later step
    /// would open, and nothing of a refused disk is left.
    #[test]
    fn extract_refuses_a_disk_that_refers_to_other_files() {
        let d = tempfile::tempdir().unwrap();
        for (i, text) in ["# Disk DescriptorFile\nversion=1\n", "KDMV"]
            .iter()
            .enumerate()
        {
            let disk = d.path().join(format!("in-{i}"));
            std::fs::write(&disk, text).unwrap();
            let out = d.path().join(format!("out-{i}"));
            let img = pack(&disk, "arm64", &out).unwrap();
            let dest = out.join("disk.qcow2");
            let err = extract_disk(&img.layers[0].1, &dest).unwrap_err();
            assert!(
                matches!(err, ImageError::Vmm(VmmError::Refused(_))),
                "{err:?}"
            );
            assert!(!dest.exists() && !dest.with_extension("partial").exists());
        }
    }

    /// A few KB of layer may say, and hold, a disk of any size: it is refused
    /// before it fills this one, and nothing of it is left.
    #[test]
    fn extract_refuses_a_disk_there_is_no_room_for() {
        let d = tempfile::tempdir().unwrap();
        let layer = d.path().join("bomb.tar");
        let mut h = tar::Header::new_gnu();
        h.set_path(CONTAINER_DISK_PATH).unwrap();
        h.set_mode(0o444);
        h.set_size(1 << 60);
        h.set_cksum();
        let mut tar = h.as_bytes().to_vec();
        tar.extend([0u8; 4096]);
        std::fs::write(&layer, tar).unwrap();
        let dest = d.path().join("disk.qcow2");
        let err = extract_disk(&layer, &dest).unwrap_err();
        assert!(
            matches!(err, ImageError::Vmm(VmmError::InsufficientDisk(_))),
            "{err:?}"
        );
        assert!(!dest.exists() && !dest.with_extension("partial").exists());
    }

    /// A layer cut short leaves no half of a disk.
    #[test]
    fn a_failed_extraction_leaves_nothing() {
        let d = tempfile::tempdir().unwrap();
        let layer = d.path().join("cut.tar.gz");
        let mut h = tar::Header::new_gnu();
        h.set_path(CONTAINER_DISK_PATH).unwrap();
        h.set_size(1 << 20);
        h.set_cksum();
        let mut gz = GzEncoder::new(Vec::new(), Compression::none());
        gz.write_all(h.as_bytes()).unwrap();
        gz.write_all(&[7; 64 << 10]).unwrap();
        let mut gz = gz.finish().unwrap();
        gz.truncate(gz.len() / 2);
        std::fs::write(&layer, gz).unwrap();
        let dest = d.path().join("disk.qcow2");
        extract_disk(&layer, &dest).unwrap_err();
        assert!(!dest.exists() && !dest.with_extension("partial").exists());
    }

    /// Sizes are the registry's word: they do not overflow the sums.
    #[test]
    fn layer_sizes_that_do_not_add_up_are_no_small_total() {
        let huge = Descriptor {
            media_type: OCI_LAYER_GZIP.into(),
            size: u64::MAX,
            ..Default::default()
        };
        let layers = [huge.clone(), huge];
        let mut p = PullProgress::new("r", &layers);
        assert_eq!(p.total, u64::MAX);
        for _ in &layers {
            p.downloaded(1);
            p.download_done(u64::MAX);
            p.extracted(1);
            p.extract_done(u64::MAX);
        }
    }

    #[test]
    fn extract_reports_missing_disk() {
        let d = tempfile::tempdir().unwrap();
        let layer = d.path().join("l.tar");
        let mut b = tar::Builder::new(std::fs::File::create(&layer).unwrap());
        let mut h = tar::Header::new_gnu();
        h.set_size(1);
        h.set_mode(0o644);
        b.append_data(&mut h, "etc/hostname", &b"x"[..]).unwrap();
        b.finish().unwrap();
        assert!(!extract_disk(&layer, &d.path().join("o")).unwrap());
    }
}
