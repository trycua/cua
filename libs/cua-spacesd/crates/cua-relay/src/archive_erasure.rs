// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Takes erased accounts out of the audit files set aside because they were
//! oversized ([`crate::journal`]).
//!
//! Such a file can be many times larger than everything else the relay
//! keeps, so reading it must not hold up an erasure's other steps, other
//! erasures, or anything else that uses the blocking pool. An erasure only
//! [queues](Inner::request) its account here. One thread of its own
//! reads the files and takes out every account queued by then in the same
//! pass.
//!
//! The queue is saved next to the devices file until the work is done, so a
//! restart goes on with it. What was done is remembered by keyed hashes, so
//! that asking again ([`Inner::is_erased`]) answers without reading
//! the files again. Nobody is told an erasure is complete before that.
//!
//! The same file holds the accounts whose erasure is under way, with every
//! address found for them, from before the first store is erased
//! ([`Inner::begin`]) until the last one is ([`Inner::end`]). The stores are
//! where the addresses come from, so a call that finishes the job after a
//! crash finds them only here.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::devices::LineEraser;
use crate::journal;
use crate::persist::{Durable, StateFile};
use crate::storage::{store, Storage};

/// The saved queue is the devices file's path plus this suffix.
pub(crate) const FILE_SUFFIX: &str = ".audit-erasures.json";

/// What the keyed hashes of names start from.
const HASH_DOMAIN: &[u8] = b"cua-relay audit-erasure name v1\0";

/// Accounts waiting at once, and accounts being erased at once. Past it an
/// erasure stays incomplete and its caller asks again.
const MAX_PENDING: usize = 10_000;
/// Finished accounts remembered. One forgotten is looked for again.
const MAX_DONE: usize = 10_000;
/// Addresses remembered of one finished account.
const MAX_DONE_EMAILS: usize = 256;
/// Accounts taken out in one pass.
const BATCH: usize = 64;

/// An account to take out, and the addresses it was known by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Job {
    account: String,
    emails: Vec<String>,
}

impl Job {
    fn add(&mut self, emails: &[String]) {
        for email in emails {
            if !self.emails.contains(email) {
                self.emails.push(email.clone());
            }
        }
    }
}

/// An account that was taken out, its names as keyed hashes.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Done {
    account: String,
    emails: Vec<String>,
    /// The names of the files that were read.
    files: Vec<String>,
    /// This is on disk: only then is the account said to be done.
    #[serde(skip)]
    saved: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Saved {
    /// Accounts whose erasure began and has not finished.
    #[serde(default)]
    erasing: Vec<Job>,
    #[serde(default)]
    pending: Vec<Job>,
    #[serde(default)]
    done: Vec<Done>,
}

#[derive(Debug, Default)]
struct State {
    saved: Saved,
    /// The thread is there and will look at `saved` again before it ends.
    running: bool,
}

#[derive(Debug)]
pub(crate) struct Inner {
    /// The audit log's active file, whose set-aside files these are.
    audit_path: Option<PathBuf>,
    key: [u8; 32],
    file: StateFile,
    state: Mutex<State>,
    stop: AtomicBool,
    /// Tests: no pass starts while this is set.
    #[cfg(test)]
    pub(crate) paused: AtomicBool,
}

/// The queue and its thread, which stops when this is dropped.
#[derive(Debug)]
pub(crate) struct ArchiveErasures {
    pub(crate) inner: Arc<Inner>,
}

impl Drop for ArchiveErasures {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Relaxed);
    }
}

fn names_of(files: &[PathBuf]) -> Vec<String> {
    files
        .iter()
        .filter_map(|f| f.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .collect()
}

fn read_saved(path: &Path) -> std::io::Result<Saved> {
    match std::fs::File::open(path) {
        Ok(f) => {
            let mut saved: Saved = serde_json::from_reader(std::io::BufReader::new(f))?;
            for done in &mut saved.done {
                done.saved = true;
            }
            Ok(saved)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(e),
    }
}

impl ArchiveErasures {
    /// Goes on with what is saved at `path`. `audit_path` is the audit log's
    /// active file; without one there is nothing to do, ever. Fails when what
    /// is saved cannot be read: it can be the only record of the addresses an
    /// unfinished erasure still has to erase, so it is never replaced unread.
    pub(crate) fn open(
        path: Option<PathBuf>,
        audit_path: Option<PathBuf>,
        key: [u8; 32],
        storage: Arc<Storage>,
    ) -> std::io::Result<Self> {
        let saved = path.as_deref().map(read_saved).transpose()?;
        let this = Self {
            inner: Arc::new(Inner {
                audit_path,
                key,
                file: StateFile::new(path, store::AUDIT_ERASURES, storage),
                state: Mutex::new(State {
                    saved: saved.unwrap_or_default(),
                    running: false,
                }),
                stop: AtomicBool::new(false),
                #[cfg(test)]
                paused: AtomicBool::new(false),
            }),
        };
        this.inner.resume();
        Ok(this)
    }

    /// Waits until the saved queue is on disk (tests).
    #[cfg(test)]
    pub(crate) fn flush(&self) {
        assert!(self
            .inner
            .file
            .flush_blocking(std::time::Duration::from_secs(10)));
    }
}

/// Lets another thread start if this one panics.
struct Running<'a>(&'a Inner);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.lock().running = false;
        }
    }
}

impl Inner {
    /// Starts the thread if it is not there and has something to do: accounts
    /// that wait (after a start, or a pass that failed), or to look whether
    /// any file is left to remember finished ones for. Touches no disk.
    pub(crate) fn resume(self: &Arc<Self>) {
        let mut state = self.lock();
        if !state.saved.pending.is_empty() || !state.saved.done.is_empty() {
            self.start(&mut state);
        }
    }

    /// Records that the erasure of `account` began. Returns every address it
    /// is known by: `emails` and those of an earlier call that did not finish.
    /// No store may be erased before the write is done. Saved on each call,
    /// so that one after a failed write makes it again. Touches no disk
    /// itself.
    pub(crate) fn begin(
        &self,
        account: &str,
        emails: &[String],
    ) -> std::io::Result<(Vec<String>, Durable)> {
        let mut state = self.lock();
        let Saved {
            erasing, pending, ..
        } = &mut state.saved;
        let at = match erasing.iter().position(|j| j.account == account) {
            Some(at) => at,
            None if erasing.len() < MAX_PENDING => {
                erasing.push(Job {
                    account: account.to_owned(),
                    emails: Vec::new(),
                });
                erasing.len() - 1
            }
            None => {
                return Err(std::io::Error::other(
                    "too many account erasures have not finished",
                ))
            }
        };
        let job = &mut erasing[at];
        job.add(emails);
        // Queued by a relay that did not record the erasure itself.
        if let Some(queued) = pending.iter().find(|j| j.account == account) {
            job.add(&queued.emails);
        }
        let known = job.emails.clone();
        Ok((known, self.save(&state.saved)))
    }

    /// Forgets `account`: every store is erased, and so are the files set
    /// aside ([`Self::is_erased`]). The erasure is complete once this is
    /// written. Touches no disk itself.
    pub(crate) fn end(&self, account: &str) -> Durable {
        let mut state = self.lock();
        state.saved.erasing.retain(|j| j.account != account);
        // Left only if the files themselves are gone.
        state.saved.pending.retain(|j| j.account != account);
        self.save(&state.saved)
    }

    /// Queues `account`, known by `emails` too, to be taken out of the files
    /// set aside. Once that is written, [`Self::resume`] starts the work;
    /// [`Self::is_erased`] tells when it is done. Saved on each call, so that
    /// one after a failed write makes it again. Lists the state directory:
    /// not for an async worker.
    pub(crate) fn request(&self, account: &str, emails: &[String]) -> Durable {
        match self.files() {
            Ok(files) if files.is_empty() => return self.forget_all(&mut self.lock()),
            Ok(files) => {
                if self.done(&self.lock(), account, emails, &names_of(&files)) {
                    return Durable::ready();
                }
            }
            // Looked at again by the thread.
            Err(e) => tracing::warn!(error = %e, "audit files set aside not listed"),
        }
        let mut state = self.lock();
        let pending = &mut state.saved.pending;
        if let Some(job) = pending.iter_mut().find(|j| j.account == account) {
            job.add(emails);
        } else if pending.len() < MAX_PENDING {
            pending.push(Job {
                account: account.to_owned(),
                emails: emails.to_vec(),
            });
        } else {
            tracing::error!("too many accounts wait to be taken out of old audit files");
        }
        self.save(&state.saved)
    }

    /// Whether no file set aside names `account` or `emails` any more. Lists
    /// the state directory: not for an async worker.
    pub(crate) fn is_erased(&self, account: &str, emails: &[String]) -> std::io::Result<bool> {
        let files = self.files()?;
        Ok(files.is_empty() || self.done(&self.lock(), account, emails, &names_of(&files)))
    }

    fn start(self: &Arc<Self>, state: &mut State) {
        if state.running {
            return;
        }
        state.running = true;
        let inner = self.clone();
        let spawned = std::thread::Builder::new()
            .name("relay-audit-erase".into())
            .spawn(move || inner.work());
        if let Err(e) = spawned {
            state.running = false;
            tracing::error!(error = %e, "no thread to erase from old audit files");
        }
    }

    /// Whether the thread is there (tests).
    #[cfg(test)]
    pub(crate) fn is_running(&self) -> bool {
        self.lock().running
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn files(&self) -> std::io::Result<Vec<PathBuf>> {
        match &self.audit_path {
            Some(path) => journal::set_aside_files(path),
            None => Ok(Vec::new()),
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn save(&self, saved: &Saved) -> Durable {
        let saved = saved.clone();
        self.file
            .replace(move |out| serde_json::to_writer(out, &saved).map_err(std::io::Error::other))
    }

    /// Forgets the queue and what was done, for when no file is set aside.
    /// The accounts being erased stay: their other stores may not be done.
    fn forget_all(&self, state: &mut State) -> Durable {
        let Saved { pending, done, .. } = &mut state.saved;
        if pending.is_empty() && done.is_empty() {
            return Durable::ready();
        }
        pending.clear();
        done.clear();
        self.save(&state.saved)
    }

    /// `name` under the audit key, which also makes the audit chain's MACs:
    /// the prefix keeps the two apart.
    fn hash(&self, name: &str) -> String {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &self.key);
        let input = [HASH_DOMAIN, name.as_bytes()].concat();
        hex::encode(ring::hmac::sign(&key, &input).as_ref())
    }

    fn done(&self, state: &State, account: &str, emails: &[String], files: &[String]) -> bool {
        // A later request that found more addresses is not covered.
        if state.saved.pending.iter().any(|j| j.account == account) {
            return false;
        }
        let account = self.hash(account);
        state
            .saved
            .done
            .iter()
            .find(|d| d.account == account)
            .is_some_and(|d| {
                d.saved
                    && emails.iter().all(|e| d.emails.contains(&self.hash(e)))
                    && files.iter().all(|f| d.files.contains(f))
            })
    }

    /// The thread: one pass after the other until nobody waits.
    fn work(&self) {
        let _running = Running(self);
        if matches!(self.files(), Ok(files) if files.is_empty()) {
            // Nobody waits for it: each erasure writes this file again before
            // it is complete, and a restart comes here again.
            self.forget_all(&mut self.lock()).detach();
        }
        loop {
            let batch: Vec<Job> = {
                let mut state = self.lock();
                if state.saved.pending.is_empty() || self.stopped() {
                    state.running = false;
                    return;
                }
                state.saved.pending.iter().take(BATCH).cloned().collect()
            };
            #[cfg(test)]
            while self.paused.load(Ordering::Relaxed) && !self.stopped() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            if self.stopped() {
                continue; // Ends above.
            }
            let result = self
                .pass(&batch)
                .and_then(|files| self.finish(&batch, &files));
            if let Err(e) = result {
                self.lock().running = false;
                if !self.stopped() {
                    // Still queued: the next request, the hourly sweep or a
                    // restart tries again.
                    tracing::error!(error = %e, "erasing accounts from old audit files failed");
                }
                return;
            }
        }
    }

    /// Takes the accounts of `batch` out of every file. Returns the files'
    /// names.
    fn pass(&self, batch: &[Job]) -> std::io::Result<Vec<String>> {
        let erasers = batch
            .iter()
            .map(|j| LineEraser::new(&j.account, &j.emails))
            .collect::<std::io::Result<Vec<_>>>()?;
        let longest = erasers.iter().map(LineEraser::longest).max().unwrap_or(0);
        let files = self.files()?;
        let mut lines = 0;
        for file in &files {
            let edited = journal::edit_in_place(
                file,
                longest,
                |line| {
                    let mut new: Option<Vec<u8>> = None;
                    for eraser in &erasers {
                        if let Some(next) = eraser.edit(new.as_deref().unwrap_or(line))? {
                            new = Some(next);
                        }
                    }
                    Ok(new)
                },
                |piece| erasers.iter().any(|e| e.names(piece)),
                || self.stopped(),
            );
            match edited {
                Ok(n) => lines += n,
                // Archived and removed meanwhile.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        tracing::info!(
            accounts = batch.len(),
            files = files.len(),
            lines,
            "accounts erased from old audit files"
        );
        Ok(names_of(&files))
    }

    /// Marks the accounts of `batch` as done in `files`, and as said to be
    /// once that is on disk. They wait again if it cannot be written.
    fn finish(&self, batch: &[Job], files: &[String]) -> std::io::Result<()> {
        let accounts: Vec<String> = batch.iter().map(|j| self.hash(&j.account)).collect();
        let written = {
            let mut state = self.lock();
            let Saved { pending, done, .. } = &mut state.saved;
            for (job, account) in batch.iter().zip(&accounts) {
                // One that was asked for with more addresses meanwhile stays.
                pending.retain(|j| j != job);
                let mut emails: Vec<String> = job.emails.iter().map(|e| self.hash(e)).collect();
                if let Some(i) = done.iter().position(|d| d.account == *account) {
                    // What an earlier pass took out of the same files is
                    // still out.
                    let earlier = done.remove(i);
                    if files.iter().all(|f| earlier.files.contains(f)) {
                        for email in earlier.emails {
                            if emails.len() < MAX_DONE_EMAILS && !emails.contains(&email) {
                                emails.push(email);
                            }
                        }
                    }
                }
                done.push(Done {
                    account: account.clone(),
                    emails,
                    files: files.to_vec(),
                    saved: false,
                });
            }
            let over = done.len().saturating_sub(MAX_DONE);
            done.drain(..over);
            self.save(&state.saved)
        };
        // On this thread of its own, with nothing locked.
        let written = written.wait_blocking();
        let mut state = self.lock();
        let Saved { pending, done, .. } = &mut state.saved;
        if let Err(e) = written {
            done.retain(|d| !accounts.contains(&d.account));
            for job in batch {
                if !pending.iter().any(|j| j.account == job.account) {
                    pending.push(job.clone());
                }
            }
            return Err(e.into());
        }
        for d in done.iter_mut().filter(|d| accounts.contains(&d.account)) {
            d.saved = true;
        }
        Ok(())
    }
}
