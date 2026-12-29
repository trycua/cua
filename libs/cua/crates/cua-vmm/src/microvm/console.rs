//! Bounds on a VM's serial console. The guest writes it, so without one it
//! could fill the host's disk; and the VM outlives the process that started
//! it, so the bound cannot depend on that process alone.
//!
//! * Linux: Firecracker appends to `console.log` itself. A loop in the VM's
//!   namespace ([`guard`]) moves the file aside when it is over the limit,
//!   and ends with the namespace.
//! * macOS: `cua-vz` writes the console through a rotating file of its own.
//! * Windows: QEMU serves the console on a socket and drops it while nobody
//!   reads. Runtimes read it ([`follow`]) into a [`BoundedLog`].
//!
//! Each keeps `console.log` and one older `console.log.1`. The host's log
//! maintenance (`cua_disk::logs`) caps both once more, for VMs an older cua
//! started.

use std::path::{Path, PathBuf};

/// The most one console file holds.
pub const MAX_BYTES: u64 = crate::disk::logs::DEFAULT_MAX_BYTES;

/// How often [`guard`] looks. A serial port carries about a megabyte a
/// second at most (every byte leaves the guest), so the file stays within a
/// few megabytes of its limit.
pub const GUARD_SECS: u32 = 5;

/// Shell lines that keep `console.log` (in the working directory, written in
/// append mode) at about `max` bytes, in the background.
pub fn guard(max: u64, every_secs: u32) -> String {
    // The file is emptied whatever becomes of the copy: a full disk is when
    // this matters most.
    format!(
        "(\n\
         \x20 while sleep {every_secs}; do\n\
         \x20   n=$(wc -c <console.log) || n=0\n\
         \x20   if [ \"$n\" -gt {max} ]; then\n\
         \x20     tail -c {max} console.log >console.log.1 || :\n\
         \x20     : >console.log || :\n\
         \x20   fi\n\
         \x20 done\n\
         ) </dev/null >/dev/null 2>&1 &\n"
    )
}

/// A log file of at most `max` bytes: before a write that would pass it, its
/// contents become `<path>.1` and it starts over. It is emptied in place, so
/// it stays the same file when its directory entry moves (a claimed pool
/// member's).
pub struct BoundedLog {
    file: std::fs::File,
    older: PathBuf,
    max: u64,
}

impl BoundedLog {
    pub fn open(path: &Path, max: u64) -> std::io::Result<Self> {
        let mut older = path.as_os_str().to_owned();
        older.push(".1");
        Ok(Self {
            file: std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)?,
            older: older.into(),
            max,
        })
    }

    pub fn append(&mut self, data: &[u8]) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom, Write};
        // More than the whole file at once: its end.
        let data = &data[data.len().saturating_sub(self.max as usize)..];
        let len = self.file.metadata()?.len();
        if len + data.len() as u64 > self.max {
            self.file
                .seek(SeekFrom::Start(len.saturating_sub(self.max)))?;
            // Best effort: the limit holds without the older half.
            let _ = std::fs::File::create(&self.older).and_then(|mut older| {
                std::io::copy(&mut (&mut self.file).take(self.max), &mut older)
            });
            self.file.set_len(0)?;
        }
        self.file.seek(SeekFrom::End(0))?;
        self.file.write_all(data)
    }
}

/// Copies the console QEMU serves on the socket `sock` into `log`, in the
/// background, until the VM ends. At most one copy per VM runs in this
/// process. QEMU serves one reader at a time and queues the next, so when
/// the process that started the VM ends, another that follows it takes over.
#[cfg(windows)]
pub fn follow(sock: &Path, log: &Path) {
    use std::collections::HashSet;
    use std::sync::Mutex;
    use tokio::io::AsyncReadExt;

    static FOLLOWED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
    struct Following(PathBuf);
    impl Drop for Following {
        fn drop(&mut self) {
            if let Some(f) = FOLLOWED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                f.remove(&self.0);
            }
        }
    }

    let Ok(rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if !FOLLOWED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_default()
        .insert(sock.to_path_buf())
    {
        return;
    }
    let (following, log) = (Following(sock.to_path_buf()), log.to_path_buf());
    rt.spawn(async move {
        // QEMU opens the socket a moment after it starts.
        let mut tries = 0;
        let mut stream = loop {
            match super::qmp::connect_unix(&following.0) {
                Ok(s) => break s,
                Err(_) if tries < 500 => tries += 1,
                Err(e) => {
                    tracing::debug!(error = %e, "no console to follow");
                    return;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        let mut out = match BoundedLog::open(&log, MAX_BYTES) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(error = %e, log = %log.display(), "the console is not kept");
                return;
            }
        };
        let mut buf = vec![0u8; 16 * 1024];
        while let Ok(n) = stream.read(&mut buf).await {
            if n == 0 {
                break;
            }
            // A full disk loses console output, never the reader: the guest
            // must not wait for it.
            let _ = out.append(&buf[..n]);
        }
    });
}

/// QEMU runs microVMs on Windows only.
#[cfg(not(windows))]
pub fn follow(_sock: &Path, _log: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bounded_log_keeps_its_end_and_one_older_file() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("console.log");
        std::fs::write(&p, b"from an earlier run|").unwrap();
        let mut log = BoundedLog::open(&p, 100).unwrap();
        let mut all = b"from an earlier run|".to_vec();
        for i in 0..200 {
            let line = format!("line {i}\n");
            log.append(line.as_bytes()).unwrap();
            all.extend(line.as_bytes());
            assert!(std::fs::metadata(&p).unwrap().len() <= 100);
        }
        let older = std::fs::read(d.path().join("console.log.1")).unwrap();
        assert!(older.len() <= 100);
        // Together they are the end of what was written, nothing missing.
        let kept = [older, std::fs::read(&p).unwrap()].concat();
        assert!(kept.len() > 90 && all.ends_with(&kept));
        // One write larger than the file.
        log.append(&[b'z'; 1000]).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), [b'z'; 100]);
        assert_eq!(std::fs::read_dir(d.path()).unwrap().count(), 2);
    }

    /// The shell loop the namespace runs, against a writer that never stops.
    #[cfg(unix)]
    #[test]
    fn the_guard_bounds_a_file_somebody_else_appends_to() {
        use std::io::Write;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("console.log");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&p)
            .unwrap();
        // As in the namespace's script: `set -e`, then exec. The loop ends
        // when its directory is gone (`stop`).
        let script = format!(
            "set -e\n{}exec sleep 6\n",
            guard(1000, 1).replace("while sleep 1;", "while [ ! -f stop ] && sleep 1;")
        );
        let mut sh = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .current_dir(d.path())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        let (mut written, mut most) = (0, 0);
        while started.elapsed() < std::time::Duration::from_secs(5) {
            f.write_all(&[b'x'; 100]).unwrap();
            written += 100;
            most = most.max(std::fs::metadata(&p).unwrap().len());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::write(d.path().join("stop"), b"").unwrap();
        sh.wait().unwrap();
        // It was emptied, and the writer went on at its start.
        assert!(most < written, "{most} of {written}");
        assert!(std::fs::metadata(&p).unwrap().len() < written);
        let older = std::fs::read(d.path().join("console.log.1")).unwrap();
        assert_eq!(older, vec![b'x'; 1000]);
    }
}
