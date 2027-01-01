// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::backtrace::Backtrace;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tracing_subscriber::EnvFilter;

const DEFAULT_FILTER: &str =
    "info,cua_spacesd_client::input=debug,cua_spacesd_client::host_input=debug,cua_spacesd_client::geometry=debug,cua_spacesd::quic=debug";
const SECONDS_PER_DAY: u64 = 24 * 60 * 60;
const LOG_RETENTION: Duration = Duration::from_secs(14 * SECONDS_PER_DAY);
/// A panic log past this size keeps only its last half.
const MAX_PANIC_LOG_BYTES: u64 = 10 * 1024 * 1024;
const MAX_COMPONENT_LOG_BYTES: u64 = 100 * 1024 * 1024;
/// A log file past this size is followed by another one for the same day.
const MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;

pub struct DiagnosticsGuard {
    _writer: tracing_appender::non_blocking::WorkerGuard,
    path: PathBuf,
}

impl DiagnosticsGuard {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DiagnosticsGuard {
    fn drop(&mut self) {
        tracing::info!(component = "process", "RCDP process exiting");
    }
}

pub fn init(component: &str) -> Result<DiagnosticsGuard, Box<dyn Error + Send + Sync>> {
    let directory = log_directory();
    make_log_directory(&directory)?;
    archive_legacy_log(&directory, component)?;
    restrict_existing_logs(&directory, component)?;
    let path = directory.join(format!("{component}.panic.log"));
    cap_panic_log(&path)?;
    let (writer, guard) = tracing_appender::non_blocking(ComponentLog::open(directory, component)?);
    let filter =
        EnvFilter::try_from_env("CUA_ENV_LOG").unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_env_filter(filter)
        .with_target(true)
        .with_thread_ids(true)
        .with_thread_names(true)
        .with_writer(writer)
        .try_init()?;
    install_panic_hook(path.clone());
    tracing::info!(
        component,
        pid = std::process::id(),
        version = env!("CARGO_PKG_VERSION"),
        log_path = %path.display(),
        "RCDP process started"
    );
    Ok(DiagnosticsGuard {
        _writer: guard,
        path,
    })
}

/// The component's log: one file a day, continued in numbered files past
/// [`MAX_LOG_FILE_BYTES`]. Old files are dropped at every new file, so a
/// long-running process stays within the retention window and the size cap.
struct ComponentLog {
    directory: PathBuf,
    component: String,
    day: u64,
    file: File,
    bytes: u64,
}

impl ComponentLog {
    fn open(directory: PathBuf, component: &str) -> io::Result<Self> {
        let day = today();
        let (file, bytes) = open_component_file(&directory, component, day)?;
        Ok(Self {
            directory,
            component: component.to_string(),
            day,
            file,
            bytes,
        })
    }
}

impl Write for ComponentLog {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let day = today();
        if day != self.day || self.bytes >= MAX_LOG_FILE_BYTES {
            (self.file, self.bytes) = with_log_directory(&self.directory, || {
                open_component_file(&self.directory, &self.component, day)
            })?;
            self.day = day;
        }
        let written = self.file.write(buffer)?;
        self.bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Opens the day's first file with room left (other processes of the
/// component append to the same ones), then prunes the others.
fn open_component_file(directory: &Path, component: &str, day: u64) -> io::Result<(File, u64)> {
    let first = format!("{component}.log.{}", date(day));
    let mut path = directory.join(&first);
    let mut next = 1;
    let bytes = loop {
        match fs::metadata(&path) {
            Ok(metadata) if metadata.len() >= MAX_LOG_FILE_BYTES => {
                path = directory.join(format!("{first}.{next}"));
                next += 1;
            }
            Ok(metadata) => break metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => break 0,
            Err(error) => return Err(error),
        }
    };
    let file = open_private(OpenOptions::new().create(true).append(true), &path)?;
    prune_component_logs(directory, component, SystemTime::now(), Some(&path))?;
    Ok((file, bytes))
}

/// Days since the Unix epoch (UTC).
fn today() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs() / SECONDS_PER_DAY)
}

/// `YYYY-MM-DD` of a day since the Unix epoch, in the Gregorian calendar.
fn date(day: u64) -> String {
    // Years start in March here, so a leap day is the last day of its year.
    let day = day + 719_468;
    let era = day / 146_097;
    let day_of_era = day % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day_of_month = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day_of_month:02}")
}

/// Makes `directory` ready for logs.
fn make_log_directory(directory: &Path) -> io::Result<()> {
    if directory == shared_log_directory() {
        create_shared_log_directory(directory)
    } else {
        create_log_directory(directory)
    }
}

/// `open`, which opens a file in `directory`, once more with the directory
/// made again when it is gone: something that tidies up removed it under a
/// running process, which would log nothing from then on.
fn with_log_directory<T>(directory: &Path, open: impl Fn() -> io::Result<T>) -> io::Result<T> {
    match open() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            make_log_directory(directory)?;
            open()
        }
        result => result,
    }
}

/// Creates the log directory; the ones it has to make are the user's only.
fn create_log_directory(directory: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(directory)
}

/// [`create_log_directory`] for the one under the system's temporary
/// directory, where another user can make it first and fill it with links to
/// this user's files: each folder of it must be a real one of this user's.
fn create_shared_log_directory(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let user = own_uid()?;
        for folder in directory.parent().into_iter().chain([directory]) {
            create_log_directory(folder)?;
            let metadata = fs::symlink_metadata(folder)?;
            if !metadata.is_dir() || metadata.uid() != user {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{} belongs to another user or is a link: remove it, or set CUA_ENV_LOG_DIR",
                        folder.display()
                    ),
                ));
            }
            if metadata.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    create_log_directory(directory)
}

/// The user this process makes files as: the owner of one it just made.
#[cfg(unix)]
fn own_uid() -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt as _;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let path = std::env::temp_dir().join(format!(".cua-log-{}-{nanos}", std::process::id()));
    let file = open_private(OpenOptions::new().write(true).create_new(true), &path)?;
    let user = file.metadata().map(|metadata| metadata.uid());
    fs::remove_file(&path)?;
    user
}

/// Opens a log file only the user can read, whatever the umask is and
/// whatever mode an older version left it with.
fn open_private(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(file)
}

/// `result`, where a file that is no longer there is fine: another process of
/// the component, starting at the same time, removed or renamed it first.
fn or_gone(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Takes other users' access away from the logs older versions wrote.
fn restrict_existing_logs(directory: &Path, component: &str) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let prefixes = [
            format!("{component}.log."),
            format!("{component}.panic.log"),
        ];
        for entry in fs::read_dir(directory)?.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_file = entry.file_type().is_ok_and(|kind| kind.is_file());
            if is_file && prefixes.iter().any(|prefix| name.starts_with(prefix)) {
                let private = fs::Permissions::from_mode(0o600);
                or_gone(fs::set_permissions(entry.path(), private))?;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (directory, component);
    Ok(())
}

/// Keeps the panic log bounded: past the cap only its last half stays.
fn cap_panic_log(path: &Path) -> std::io::Result<()> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let len = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if len <= MAX_PANIC_LOG_BYTES {
        return Ok(());
    }
    let keep = MAX_PANIC_LOG_BYTES / 2;
    let mut f = fs::File::open(path)?;
    f.seek(SeekFrom::Start(len - keep))?;
    let mut tail = Vec::with_capacity(keep as usize);
    f.take(keep).read_to_end(&mut tail)?;
    // This process's own, and a new file: never one another process is
    // writing, or what a link at this name points to.
    let tmp = path.with_extension(format!("log.{}.tmp", std::process::id()));
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    open_private(OpenOptions::new().create_new(true).write(true), &tmp)?
        .write_all(&tail)
        .and_then(|()| fs::rename(&tmp, path))
        .inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
}

fn archive_legacy_log(directory: &Path, component: &str) -> std::io::Result<()> {
    let legacy = directory.join(format!("{component}.log"));
    if !legacy.is_file() {
        return Ok(());
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    or_gone(fs::rename(
        legacy,
        directory.join(format!("{component}.log.legacy-{timestamp}")),
    ))
}

/// Drops the component's logs past the retention window, then the oldest
/// ones until a whole new file fits under the size cap. `current` stays.
fn prune_component_logs(
    directory: &Path,
    component: &str,
    now: SystemTime,
    current: Option<&Path>,
) -> std::io::Result<()> {
    let prefix = format!("{component}.log.");
    let mut files = fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with(&prefix) {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            Some((entry.path(), metadata.modified().ok()?, metadata.len()))
        })
        .collect::<Vec<_>>();
    for (path, modified, _) in &files {
        if now
            .duration_since(*modified)
            .is_ok_and(|age| age > LOG_RETENTION)
        {
            let _ = fs::remove_file(path);
        }
    }
    files.retain(|(path, _, _)| path.exists());
    files.sort_by_key(|(_, modified, _)| *modified);
    let mut total = files.iter().map(|(_, _, bytes)| *bytes).sum::<u64>();
    for (path, _, bytes) in files {
        if total <= MAX_COMPONENT_LOG_BYTES - MAX_LOG_FILE_BYTES {
            break;
        }
        if current == Some(path.as_path()) {
            continue;
        }
        if fs::remove_file(path).is_ok() {
            total = total.saturating_sub(bytes);
        }
    }
    Ok(())
}

fn log_directory() -> PathBuf {
    if let Some(path) = std::env::var_os("CUA_ENV_LOG_DIR").filter(|path| !path.is_empty()) {
        return PathBuf::from(path);
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        return PathBuf::from(home).join("Library/Logs/cua-spacesd");
    }
    #[cfg(target_os = "windows")]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|path| !path.is_empty()) {
        return PathBuf::from(local_app_data).join("cua-spacesd/Logs");
    }
    if let Some(state) = std::env::var_os("XDG_STATE_HOME").filter(|path| !path.is_empty()) {
        return PathBuf::from(state).join("cua-spacesd/logs");
    }
    shared_log_directory()
}

/// Where logs go when the environment names no place of the user's own.
fn shared_log_directory() -> PathBuf {
    std::env::temp_dir().join("cua-spacesd/logs")
}

/// Held while the panic log is written and capped: threads can panic at the
/// same time.
static PANIC_LOG: Mutex<()> = Mutex::new(());

fn install_panic_hook(path: PathBuf) {
    std::panic::set_hook(Box::new(move |panic| {
        let payload = panic
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        let location = panic
            .location()
            .map(|location| {
                format!(
                    "{}:{}:{}",
                    location.file(),
                    location.line(),
                    location.column()
                )
            })
            .unwrap_or_else(|| "unknown location".into());
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        let backtrace = Backtrace::force_capture();
        let writing = PANIC_LOG.lock().unwrap_or_else(PoisonError::into_inner);
        let open = || open_private(OpenOptions::new().create(true).append(true), &path);
        let directory = path.parent().unwrap_or(Path::new("."));
        if let Ok(mut file) = with_log_directory(directory, open) {
            let _ = writeln!(
                file,
                "{timestamp_ms} ERROR panic pid={} location={location} payload={payload:?}\n{backtrace}",
                std::process::id()
            );
            let _ = file.flush();
        }
        // A process that survives its panics never comes back to `init`.
        let _ = cap_panic_log(&path);
        drop(writing);
        tracing::error!(%location, %payload, %backtrace, "RCDP process panicked");
    }));
}

#[cfg(test)]
mod tests {
    use super::{date, log_directory, prune_component_logs};

    #[test]
    fn explicit_log_directory_wins() {
        let temporary = std::env::temp_dir().join(format!("rcdp-log-test-{}", std::process::id()));
        std::env::set_var("CUA_ENV_LOG_DIR", &temporary);
        assert_eq!(log_directory(), temporary);
        std::env::remove_var("CUA_ENV_LOG_DIR");
    }

    #[test]
    fn panic_log_is_capped() {
        let temporary =
            std::env::temp_dir().join(format!("rcdp-panic-cap-test-{}", std::process::id()));
        std::fs::create_dir_all(&temporary).unwrap();
        let p = temporary.join("host.panic.log");
        std::fs::write(&p, vec![b'p'; (super::MAX_PANIC_LOG_BYTES + 1) as usize]).unwrap();
        super::cap_panic_log(&p).unwrap();
        assert_eq!(
            std::fs::metadata(&p).unwrap().len(),
            super::MAX_PANIC_LOG_BYTES / 2
        );
        let _ = std::fs::remove_dir_all(&temporary);
    }

    /// Something that tidies up removes the log directory while a process
    /// runs: its next log file must bring the directory back.
    #[test]
    fn logging_goes_on_after_the_directory_was_removed() {
        use std::io::Write as _;
        let temporary =
            std::env::temp_dir().join(format!("rcdp-log-removed-test-{}", std::process::id()));
        std::fs::create_dir_all(&temporary).unwrap();
        let mut log = super::ComponentLog::open(temporary.clone(), "client").unwrap();
        log.write_all(b"before\n").unwrap();
        std::fs::remove_dir_all(&temporary).unwrap();
        log.bytes = super::MAX_LOG_FILE_BYTES;
        log.write_all(b"after\n").unwrap();
        let file = temporary.join(format!("client.log.{}", date(super::today())));
        assert_eq!(std::fs::read_to_string(file).unwrap(), "after\n");
        let _ = std::fs::remove_dir_all(&temporary);
    }

    /// Processes of one component start and prune at the same time: a file
    /// one of them removes under another must not stop that one from starting.
    #[test]
    fn files_that_vanish_while_starting_are_not_an_error() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let temporary =
            std::env::temp_dir().join(format!("rcdp-log-vanish-test-{}", std::process::id()));
        std::fs::create_dir_all(&temporary).unwrap();
        let done = AtomicBool::new(false);
        let failed = std::thread::scope(|scope| {
            for writer in 0..2 {
                let (temporary, done) = (&temporary, &done);
                scope.spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        let files = (0..16)
                            .map(|n| temporary.join(format!("client.log.{writer}-{n}")))
                            .collect::<Vec<_>>();
                        for file in &files {
                            std::fs::write(file, b"").unwrap();
                        }
                        for file in &files {
                            std::fs::remove_file(file).unwrap();
                        }
                    }
                });
            }
            let failed =
                (0..3_000).find_map(|_| super::restrict_existing_logs(&temporary, "client").err());
            done.store(true, Ordering::Relaxed);
            failed
        });
        assert!(failed.is_none(), "{failed:?}");
        let _ = std::fs::remove_dir_all(&temporary);
    }

    /// The same for the log an older version left: one of them moves it.
    #[test]
    fn processes_starting_together_archive_the_legacy_log_once() {
        let temporary =
            std::env::temp_dir().join(format!("rcdp-log-legacy-test-{}", std::process::id()));
        std::fs::create_dir_all(&temporary).unwrap();
        let legacy = temporary.join("client.log");
        for _ in 0..500 {
            std::fs::write(&legacy, b"old").unwrap();
            let start = std::sync::Barrier::new(4);
            let results = std::thread::scope(|scope| {
                let starts = (0..4)
                    .map(|_| {
                        scope.spawn(|| {
                            start.wait();
                            super::archive_legacy_log(&temporary, "client")
                        })
                    })
                    .collect::<Vec<_>>();
                starts
                    .into_iter()
                    .map(|start| start.join().unwrap())
                    .collect::<Vec<_>>()
            });
            assert!(results.iter().all(Result::is_ok), "{results:?}");
            assert!(!legacy.exists());
        }
        let _ = std::fs::remove_dir_all(&temporary);
    }

    #[test]
    fn component_log_pruning_ignores_unrelated_files() {
        let temporary =
            std::env::temp_dir().join(format!("rcdp-log-prune-test-{}", std::process::id()));
        std::fs::create_dir_all(&temporary).unwrap();
        let unrelated = temporary.join("keep.txt");
        std::fs::write(&unrelated, b"keep").unwrap();
        prune_component_logs(&temporary, "client", std::time::SystemTime::now(), None).unwrap();
        assert!(unrelated.exists());
    }

    #[test]
    fn log_files_are_named_by_calendar_date() {
        for (day, name) in [
            (0, "1970-01-01"),
            (11_016, "2000-02-29"),
            (11_017, "2000-03-01"),
            (19_723, "2024-01-01"),
            (20_453, "2025-12-31"),
        ] {
            assert_eq!(date(day), name);
        }
    }
}
