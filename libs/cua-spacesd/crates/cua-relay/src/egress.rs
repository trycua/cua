// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The relay's monthly traffic budget: a hard cap on every byte this relay
//! instance forwards between a client and a computer.
//!
//! Everything one device sends another through the relay spends it: mesh
//! packets ([`crate::mesh`]), the streams of a computer's tunnel (`/m/<id>`,
//! host mode, share links, TCP shares), which clients fall back to when the
//! mesh does not answer, and what the account's pool passes on
//! ([`crate::pool`], through [`Prepaid`]). A cap on one of them alone would
//! only move the traffic to the others.
//!
//! - **What counts.** Each forwarded chunk plus an estimate of its framing
//!   ([`wire_bytes`]), per UTC calendar month, and the network maps the mesh
//!   coordinator sends ([`crate::fair`]): each names every peer of a node, so
//!   they add up. STUN answers, the relay's own API answers and its other
//!   control messages are small, and do not count.
//! - **The reserve.** The last 1% of the cap is kept for what direct paths
//!   need once relaying stopped: path discovery, network maps, and maps that
//!   take access away ([`Class`]). They count too: the total never passes the
//!   cap.
//! - **Saved before it is spent.** With a cap, the file always names an
//!   amount at or above what was forwarded: the budget claims a block on
//!   disk first and forwards only within it. A crash can therefore lose part
//!   of a block of budget, never forget traffic. When the disk is slow the
//!   streams wait for it; when it takes no writes, relaying stops.
//! - **No lock per packet.** While less than the claimed amount is used, a
//!   reservation is one compare-and-swap on the count. The lock is for what
//!   happens now and then: a claim, the month's end, the last of the budget.
//! - **Per instance.** The count is this process's own. Several relays
//!   spend a budget each.

use std::collections::BTreeMap;
use std::future::Future as _;
use std::path::{is_separator, Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::clock::{format_period_key, next_period_start, parse_period, period_key_of, Clock};
use crate::persist::{Durable, StateFile};
use crate::storage::{store, Storage};

/// The most payload a mesh packet (the largest one with its frame header) or
/// a read of a tunnel stream reserves at a time. What is known to be larger
/// and may not be cut, a pool answer, reserves all of it ([`Prepaid`]).
pub const MAX_CHUNK: usize = cua_mesh::proto::MAX_RELAY_PACKET + 33;

/// Framing per network packet: TCP/IP headers (40 to 60 bytes), a TLS record
/// (22) and a WebSocket or yamux header.
const PACKET_OVERHEAD: u64 = 80;
/// Payload of one full network packet.
const PACKET_PAYLOAD: u64 = 1400;

/// What forwarding `payload` bytes is charged as.
pub fn wire_bytes(payload: usize) -> u64 {
    let n = payload as u64;
    n.saturating_add(n.div_ceil(PACKET_PAYLOAD).saturating_mul(PACKET_OVERHEAD))
}

/// The reserve: one part of the cap in this many.
const RESERVE_SHARE: u64 = 100;

/// Bounds of the block claimed on disk ahead of use (1% of the cap within
/// them).
const BLOCK_MIN: u64 = 16 << 20;
const BLOCK_MAX: u64 = 256 << 20;

/// Least time between two attempts to claim a block after one failed.
const CLAIM_RETRY: Duration = Duration::from_secs(1);

/// A claim not written after this long counts as failed.
const CLAIM_LATE: Duration = Duration::from_secs(30);

/// A claim not written after this long no longer keeps a map that takes access
/// away waiting ([`Budget::claims_fail`]).
pub(crate) const CLAIM_SLOW: Duration = Duration::from_secs(2);

/// How often the background task rolls the month over, retries a failed
/// write and saves an uncapped relay's count.
const TICK: Duration = Duration::from_secs(15);

/// Least time between two writes of an uncapped relay's count, which only
/// informs (nothing is refused on it).
const SAVE_EVERY: Duration = Duration::from_secs(60);

/// The refusal code clients can match on: the month's budget is used up.
pub const LIMIT_REACHED: &str = "relay_monthly_limit_reached";
/// The refusal code while usage cannot be saved.
pub const USAGE_UNSAVED: &str = "relay_usage_unsaved";

/// What a reservation is for. Each class may go further into the reserve than
/// the one before it, so the less needed one stops first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Relayed traffic: none of the reserve.
    Data,
    /// A network map with new peers: the first 40% of the reserve. Peers that
    /// know each other do without.
    Map,
    /// A path discovery packet the caller validated and rate-limited: the
    /// first 90%.
    Discovery,
    /// A network map that takes access away, or the first one of a
    /// connection, which may: all of it.
    Revocation,
}

/// The bits of a [`Tally`] that hold the amount (64 PiB a month); the ones
/// above hold its generation.
const AMOUNT_BITS: u32 = 56;
const AMOUNT_MAX: u64 = (1 << AMOUNT_BITS) - 1;

/// An amount of bytes and the generation of the count it belongs to, in one
/// word, so that a compare-and-swap covers both. A new month starts a new
/// generation, and so does a save at shutdown: what was read before it no
/// longer changes the count after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tally {
    generation: u8,
    amount: u64,
}

impl Tally {
    fn load(word: &AtomicU64) -> Self {
        Self::from_word(word.load(Ordering::Acquire))
    }

    fn from_word(word: u64) -> Self {
        Self {
            generation: (word >> AMOUNT_BITS) as u8,
            amount: word & AMOUNT_MAX,
        }
    }

    fn word(self) -> u64 {
        (u64::from(self.generation) << AMOUNT_BITS) | self.amount.min(AMOUNT_MAX)
    }

    /// The same generation with another amount.
    fn with(self, amount: u64) -> Self {
        Self { amount, ..self }
    }
}

/// Why traffic was not forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The month's budget is used up until `resets_at` (Unix seconds).
    LimitReached {
        /// The month, as [`period_key_of`] packs it.
        period: u32,
        /// When the next month starts.
        resets_at: u64,
    },
    /// The state volume does not take writes, so more traffic could not be
    /// accounted for.
    Unsaved,
    /// The next block is being claimed: room comes as soon as it is written.
    Claiming,
}

impl Refusal {
    /// The stable code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::LimitReached { .. } => LIMIT_REACHED,
            Self::Unsaved | Self::Claiming => USAGE_UNSAVED,
        }
    }

    /// What to tell a person.
    pub fn message(&self) -> String {
        match self {
            Self::LimitReached { period, .. } => format!(
                "relay monthly limit reached ({}): this relay forwards no more traffic until \
                 the next month starts (UTC). Direct connections still work.",
                format_period_key(*period)
            ),
            Self::Unsaved | Self::Claiming => {
                "the relay cannot save its usage, so it forwards no traffic for now. \
                 Direct connections still work."
                    .into()
            }
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for Refusal {}

/// Budget taken by [`Budget::reserve`].
#[derive(Debug)]
#[must_use = "settle it when less was forwarded than reserved"]
pub struct Reservation {
    generation: u8,
    bytes: u64,
}

/// The file. With a cap, `relayed_bytes` is what has been claimed: at least
/// what was forwarded, and exactly that after a clean shutdown.
#[derive(Debug, Serialize, Deserialize)]
struct Saved {
    period: String,
    relayed_bytes: u64,
}

/// The budget as reported to the operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// The UTC month, `YYYY-MM`.
    pub period: String,
    /// Bytes counted in it.
    pub used_bytes: u64,
    /// The cap (0: unlimited).
    pub cap_bytes: u64,
    /// Relayed traffic is refused until the next month.
    pub exhausted: bool,
    /// Packets, chunks and requests refused since start.
    pub refused: u64,
}

/// The tasks waiting for a claim. A [`Durable`] wakes one task; this wakes
/// them all.
#[derive(Default)]
struct Waiters(Mutex<Vec<Waker>>);

impl Waiters {
    fn add(&self, waker: &Waker) {
        let mut all = self.0.lock().expect("waiters");
        if !all.iter().any(|w| w.will_wake(waker)) {
            all.push(waker.clone());
        }
    }

    fn wake_all(&self) {
        let all = std::mem::take(&mut *self.0.lock().expect("waiters"));
        for w in all {
            w.wake();
        }
    }
}

impl Wake for Waiters {
    fn wake(self: Arc<Self>) {
        self.wake_all();
    }
}

struct Claim {
    durable: Durable,
    since: Instant,
    period: u32,
    upto: u64,
}

/// A reservation of more than half a block, which waits for its own claim.
/// Smaller ones always fit in a claim once it is written, whatever others took
/// meanwhile; a large one would find it used up, and claim again and again.
/// So it gets its bytes when the claim is written, before anyone else may use
/// it.
struct Large {
    bytes: u64,
    taken: Option<Reservation>,
}

/// A [`Large`] reservation's place in the line; gives back what it got if the
/// waiter leaves.
struct InLine<'a> {
    budget: &'a Budget,
    id: u64,
}

impl Drop for InLine<'_> {
    fn drop(&mut self) {
        let mut s = self.budget.state.lock().expect("budget");
        let left = s.large.remove(&self.id);
        let others = !s.large.is_empty();
        drop(s);
        if let Some(unused) = left.and_then(|l| l.taken) {
            self.budget.settle(unused, 0);
        }
        if others {
            // It may have been in their way.
            self.budget.waiters.wake_all();
        }
    }
}

/// What changes now and then. The count itself is [`Budget::used`].
struct State {
    period: u32,
    /// With a cap: how much of this month is claimed on disk.
    claimed: u64,
    claim: Option<Claim>,
    claim_after: Option<Instant>,
    /// The last claim that ended could not be written.
    claim_failed: bool,
    /// Large reservations waiting for a claim, oldest first.
    large: BTreeMap<u64, Large>,
    last_large: u64,
    /// Without a cap: what the last write said, and when it was queued.
    saved: u64,
    saved_at: Instant,
    /// The month running out (and the disk refusing) is logged once.
    limit_logged: bool,
    unsaved_logged: bool,
}

#[cfg(test)]
type OnLook = Box<dyn FnMut(&Budget) + Send>;

/// This relay's monthly traffic budget. See the module docs.
pub struct Budget {
    cap: u64,
    block: u64,
    clock: Clock,
    file: StateFile,
    refused: AtomicU64,
    waiters: Arc<Waiters>,
    /// What was forwarded this month: a [`Tally`]. Traffic adds to it without
    /// the lock; a new generation starts only under it.
    used: AtomicU64,
    /// How far `used` may go without the lock: a [`Tally`], written under it.
    /// Another generation than that of `used` allows nothing.
    open_to: AtomicU64,
    /// Unix seconds at which the month ends; written under the lock.
    resets_at: AtomicU64,
    state: Mutex<State>,
    /// Tests: runs at every look at the count, as another thread might.
    #[cfg(test)]
    on_look: Mutex<Option<OnLook>>,
}

impl std::fmt::Debug for Budget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Budget").field("cap", &self.cap).finish()
    }
}

fn invalid(message: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

/// Where the count is kept: `egress_file`, or next to the state file.
pub fn count_file(egress_file: Option<&Path>, state_file: Option<&Path>) -> Option<PathBuf> {
    egress_file
        .map(Path::to_path_buf)
        .or_else(|| state_file.map(|p| p.with_extension("egress.json")))
}

/// Refuses a `path` that names no file, and a cap that has no readable count
/// there, without writing anything: for a relay that must not take over from a
/// running one only to find that it cannot start.
pub fn preflight(path: Option<&Path>, cap: u64) -> std::io::Result<()> {
    // Also without a cap, which still writes the count. An empty path reads
    // like a file that does not exist yet.
    if let Some(path) = path {
        // As written: `Path::file_name` of `new/` and `new/.` is `new`.
        let name = path
            .as_os_str()
            .as_encoded_bytes()
            .rsplit(|b| is_separator(*b as char))
            .next()
            .unwrap_or_default();
        let other = std::fs::metadata(path).is_ok_and(|m| !m.is_file());
        if matches!(name, b"" | b"." | b"..") || path.file_name().is_none() || other {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "the monthly relay usage file {path:?} is not a file: \
                     check CUA_RELAY_EGRESS_FILE and CUA_RELAY_STATE_FILE"
                ),
            ));
        }
    }
    if cap == 0 {
        return Ok(());
    }
    let Some(path) = path else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a monthly relay cap needs a file to keep its count in: \
             set CUA_RELAY_EGRESS_FILE or CUA_RELAY_STATE_FILE",
        ));
    };
    read(path).map(drop).map_err(|e| {
        invalid(format!(
            "the monthly relay usage file {} cannot be read ({e}); the cap is not \
             enforced from zero. Restore the file, or delete it to restart the count",
            path.display()
        ))
    })
}

impl Budget {
    /// Opens the budget, restoring this month's count from `path`.
    ///
    /// With a cap this fails rather than start from zero: without a `path`,
    /// on a file it cannot read, and on a volume it cannot write.
    pub fn open(
        path: Option<PathBuf>,
        cap: u64,
        clock: Clock,
        storage: Arc<Storage>,
    ) -> std::io::Result<Self> {
        preflight(path.as_deref(), cap)?;
        // The most that can be counted, so a cap above it still holds.
        let cap = cap.min(AMOUNT_MAX);
        let now = clock.unix_secs();
        let mut period = period_key_of(now);
        let mut used = 0;
        if let Some(p) = &path {
            let (files, bytes) = crate::assertion::remove_stale_temps(p)?;
            storage.temps_removed(files as u64, bytes);
            match read(p) {
                Ok(Some((saved_period, saved_used))) => {
                    if saved_period > period {
                        tracing::warn!(
                            saved_period = %format_period_key(saved_period),
                            clock_period = %format_period_key(period),
                            "the clock is behind the saved relay usage; keeping the later month"
                        );
                    }
                    if saved_period >= period {
                        period = saved_period;
                        used = saved_used.min(AMOUNT_MAX);
                    }
                }
                Ok(None) => {}
                Err(e) if cap > 0 => return Err(e),
                Err(e) => tracing::warn!(
                    path = %p.display(),
                    error = %e,
                    "monthly relay usage file unreadable; counting from 0 (no cap is set)"
                ),
            }
        }
        // The first claim is written here, so a volume that takes no writes
        // is a startup error, not a surprise once traffic flows.
        let claimed = if cap > 0 {
            used.saturating_add(BLOCK_MIN).min(cap).max(used)
        } else {
            0
        };
        if let (true, Some(p)) = (cap > 0, &path) {
            std::fs::create_dir_all(crate::handover::dir_of(p))?;
            let json = serde_json::to_vec(&Saved {
                period: format_period_key(period),
                relayed_bytes: claimed,
            })
            .map_err(std::io::Error::other)?;
            let written = crate::assertion::write_private(p, &json);
            storage.record(store::EGRESS, &written);
            written?;
        }
        let saved_at = clock.now();
        let state = State {
            period,
            claimed,
            claim: None,
            claim_after: None,
            claim_failed: false,
            large: BTreeMap::new(),
            last_large: 0,
            saved: used,
            saved_at,
            limit_logged: false,
            unsaved_logged: false,
        };
        let count = Tally {
            generation: 0,
            amount: used,
        };
        let budget = Self {
            cap,
            block: (cap / 100).clamp(BLOCK_MIN, BLOCK_MAX),
            clock,
            file: StateFile::new(path, store::EGRESS, storage),
            refused: AtomicU64::new(0),
            waiters: Arc::default(),
            used: AtomicU64::new(count.word()),
            open_to: AtomicU64::new(0),
            resets_at: AtomicU64::new(next_period_start(period)),
            state: Mutex::new(state),
            #[cfg(test)]
            on_look: Mutex::new(None),
        };
        budget.open_up(&budget.state.lock().expect("budget"));
        Ok(budget)
    }

    /// The clock the months are read from.
    pub(crate) fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Takes the budget for forwarding `payload` bytes, before they are
    /// forwarded: concurrent callers can never pass the cap together.
    pub fn reserve(&self, class: Class, payload: usize) -> Result<Reservation, Refusal> {
        let taken = self.try_reserve(class, payload);
        if taken.is_err() {
            self.refused.fetch_add(1, Ordering::Relaxed);
        }
        taken
    }

    /// [`Budget::reserve`] for a caller that has another class to try: a
    /// refusal is not counted.
    pub(crate) fn try_reserve(&self, class: Class, payload: usize) -> Result<Reservation, Refusal> {
        if let Some(taken) = self.take_open(payload) {
            return Ok(taken);
        }
        self.take(&mut self.current(), class, payload)
    }

    /// [`Budget::reserve`] for relayed traffic that can wait: pending while
    /// the next block is being claimed.
    pub fn poll_reserve(
        &self,
        cx: &mut Context<'_>,
        payload: usize,
    ) -> Poll<Result<Reservation, Refusal>> {
        if let Some(taken) = self.take_open(payload) {
            return Poll::Ready(Ok(taken));
        }
        self.poll_taken(cx, |s| self.take(s, Class::Data, payload))
    }

    /// What `take` says, once it no longer waits for a claim.
    fn poll_taken(
        &self,
        cx: &mut Context<'_>,
        mut take: impl FnMut(&mut State) -> Result<Reservation, Refusal>,
    ) -> Poll<Result<Reservation, Refusal>> {
        let mut s = self.current();
        loop {
            let taken = take(&mut s);
            let (Err(Refusal::Claiming), Some(claim)) = (&taken, &mut s.claim) else {
                if taken.is_err() {
                    self.refused.fetch_add(1, Ordering::Relaxed);
                }
                return Poll::Ready(taken);
            };
            self.waiters.add(cx.waker());
            let waker = Waker::from(self.waiters.clone());
            match Pin::new(&mut claim.durable).poll(&mut Context::from_waker(&waker)) {
                Poll::Pending => return Poll::Pending,
                // Written since `take` looked.
                Poll::Ready(result) => self.claim_done(&mut s, result.is_ok()),
            }
        }
    }

    /// [`Budget::poll_reserve`], awaited, for any size: a large one waits for
    /// one claim made for it, or for two if one was under way.
    pub async fn reserve_when_claimed(&self, payload: usize) -> Result<Reservation, Refusal> {
        let bytes = wire_bytes(payload);
        if self.cap == 0 || bytes <= self.block / 2 {
            return std::future::poll_fn(|cx| self.poll_reserve(cx, payload)).await;
        }
        if let Some(taken) = self.take_open(payload) {
            return Ok(taken);
        }
        let place = {
            let mut s = self.current();
            s.last_large += 1;
            let id = s.last_large;
            s.large.insert(id, Large { bytes, taken: None });
            InLine { budget: self, id }
        };
        std::future::poll_fn(|cx| self.poll_taken(cx, |s| self.take_large(s, place.id))).await
    }

    /// What the [`Large`] reservation `id` got, if its turn came.
    fn take_large(&self, s: &mut State, id: u64) -> Result<Reservation, Refusal> {
        self.note_claim(s);
        self.serve_large(s);
        let used = self.look();
        let Some(large) = s.large.get_mut(&id) else {
            return Err(Refusal::Unsaved);
        };
        // A new month took the count, and with it what it had got.
        match large.taken.take() {
            Some(taken) if taken.generation == used.generation => return Ok(taken),
            _ => {}
        }
        let bytes = large.bytes;
        self.within_limit(s, Class::Data, used, bytes)?;
        // Others may use all that is claimed now before this is written.
        let waiting = s.large.values().filter(|l| l.taken.is_none());
        let waiting = waiting.fold(0u64, |sum, l| sum.saturating_add(l.bytes));
        let after = used.amount.max(s.claimed).saturating_add(waiting);
        if s.claim.is_none() && self.claim_is_due(s) {
            self.claim(s, after);
        }
        Err(self.awaiting_claim(s))
    }

    /// Gives the [`Large`] reservations what is claimed, in order.
    fn serve_large(&self, s: &mut State) {
        let claimed = s.claimed;
        let limit = self.limit(Class::Data);
        for large in s.large.values_mut().filter(|l| l.taken.is_none()) {
            let up_to = Tally::load(&self.used).with(claimed.min(limit));
            match self.take_within(up_to, large.bytes) {
                Some(taken) => large.taken = Some(taken),
                None => return,
            }
        }
    }

    /// Takes the budget without the lock, while the month goes on and there
    /// is plenty claimed. `None`: [`Budget::take`] decides.
    fn take_open(&self, payload: usize) -> Option<Reservation> {
        if self.clock.unix_secs() >= self.resets_at.load(Ordering::Acquire) {
            return None;
        }
        self.take_within(Tally::load(&self.open_to), wire_bytes(payload))
    }

    /// Adds `bytes` to the count if that stays within `open_to`, which may
    /// have been read before the count moved on: then it allows nothing.
    fn take_within(&self, open_to: Tally, bytes: u64) -> Option<Reservation> {
        self.used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
                let used = Tally::from_word(word);
                let after = used.amount.saturating_add(bytes);
                (used.generation == open_to.generation && after <= open_to.amount)
                    .then(|| used.with(after).word())
            })
            .ok()?;
        Some(Reservation {
            generation: open_to.generation,
            bytes,
        })
    }

    fn take(&self, s: &mut State, class: Class, payload: usize) -> Result<Reservation, Refusal> {
        let bytes = wire_bytes(payload);
        loop {
            // Everything below is decided on this one look: the count moves on
            // meanwhile, and then the exchange fails and it is decided again.
            let used = self.look();
            let after = used.amount.saturating_add(bytes);
            if self.cap > 0 {
                self.within_limit(s, class, used, bytes)?;
                self.claimed_for(s, after)?;
            }
            // Others add to the count without the lock.
            if self
                .used
                .compare_exchange(
                    used.word(),
                    used.with(after).word(),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Ok(Reservation {
                    generation: used.generation,
                    bytes,
                });
            }
        }
    }

    /// Whether `class` may take `bytes` more on top of `used`.
    fn within_limit(
        &self,
        s: &mut State,
        class: Class,
        used: Tally,
        bytes: u64,
    ) -> Result<(), Refusal> {
        let over = used.amount.saturating_add(bytes) > self.limit(class);
        if over || (class == Class::Data && self.exhausted(used.amount)) {
            return Err(self.limit_reached(s));
        }
        Ok(())
    }

    /// Whether the count may go up to `after`, as far as the disk knows,
    /// claiming ahead as needed.
    fn claimed_for(&self, s: &mut State, after: u64) -> Result<(), Refusal> {
        self.top_up(s, after);
        if after <= s.claimed {
            return Ok(());
        }
        Err(self.awaiting_claim(s))
    }

    /// What someone hears who needs more than is claimed.
    fn awaiting_claim(&self, s: &mut State) -> Refusal {
        let now = self.clock.now();
        if s.claim
            .as_ref()
            .is_some_and(|c| now.saturating_duration_since(c.since) < CLAIM_LATE)
        {
            return Refusal::Claiming;
        }
        if !std::mem::replace(&mut s.unsaved_logged, true) {
            tracing::error!(
                alert = "relay_usage_unsaved",
                "relay usage cannot be saved; relaying stops until it can"
            );
        }
        Refusal::Unsaved
    }

    /// Whether it is no use to wait for a claim under way: the last one could
    /// not be written, or this one takes long.
    pub(crate) fn claims_fail(&self) -> bool {
        let s = self.current();
        let now = self.clock.now();
        let slow = |c: &Claim| now.saturating_duration_since(c.since) >= CLAIM_SLOW;
        s.claim_failed || s.claim.as_ref().is_some_and(slow)
    }

    /// Gives back what `reservation` took beyond the `payload` bytes that
    /// were forwarded.
    pub fn settle(&self, reservation: Reservation, payload: usize) {
        let unused = reservation.bytes.saturating_sub(wire_bytes(payload));
        if unused == 0 {
            return;
        }
        // A new generation took the count as it was: nothing to give back.
        let _ = self
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
                let used = Tally::from_word(word);
                (used.generation == reservation.generation)
                    .then(|| used.with(used.amount.saturating_sub(unused)).word())
            });
    }

    /// Whether relayed traffic is accepted now. While a claim is written for
    /// the first time it is, and waits; while one that failed is tried again
    /// it is not, until the disk has taken one.
    pub fn check(&self) -> Result<(), Refusal> {
        self.check_for(0)
    }

    /// [`Budget::check`] for `payload` bytes that are passed on whole or not
    /// at all.
    pub fn check_for(&self, payload: usize) -> Result<(), Refusal> {
        let bytes = wire_bytes(payload.max(MAX_CHUNK));
        // No look at the clock: a month that ended only makes more room.
        let (used, open_to) = (Tally::load(&self.used), Tally::load(&self.open_to));
        if self.cap == 0
            || (used.generation == open_to.generation
                && used.amount.saturating_add(bytes) <= open_to.amount)
        {
            return Ok(());
        }
        let mut s = self.current();
        let after = self.look().amount.saturating_add(bytes);
        let refusal = if after > self.limit(Class::Data) {
            self.limit_reached(&mut s)
        } else {
            match self.claimed_for(&mut s, after) {
                Ok(()) => return Ok(()),
                Err(Refusal::Claiming) if !s.claim_failed => return Ok(()),
                Err(Refusal::Claiming) => Refusal::Unsaved,
                Err(refusal) => refusal,
            }
        };
        self.refused.fetch_add(1, Ordering::Relaxed);
        Err(refusal)
    }

    /// The budget for `/metrics` and the admin status.
    pub fn snapshot(&self) -> Snapshot {
        let s = self.current();
        let used = self.used();
        Snapshot {
            period: format_period_key(s.period),
            used_bytes: used,
            cap_bytes: self.cap,
            exhausted: self.exhausted(used),
            refused: self.refused.load(Ordering::Relaxed),
        }
    }

    /// Queues the exact count, at shutdown: what was claimed and not used is
    /// given back. Never blocks; [`crate::server::Relay::flush_state`] waits
    /// for the write.
    pub fn save(&self) {
        let mut s = self.current();
        s.claim = None;
        // Nothing beyond it may be forwarded until the next claim is saved,
        // not even by those who read the count just before.
        let used = self.next_generation(|used| used);
        s.claimed = used;
        self.open_up(&s);
        self.write(&mut s, used).detach();
    }

    /// Background upkeep: the month's end, a failed write's retry, and an
    /// uncapped relay's count.
    pub fn tick(&self) {
        let mut s = self.current();
        if self.cap > 0 {
            // Traffic claims what it needs; an idle relay only settles or
            // retries what is under way.
            if s.claim.is_some() || s.claim_after.is_some() {
                let used = self.used();
                self.top_up(&mut s, used);
            }
            // Streams that wait for a claim that is late now hear it.
            drop(s);
            self.waiters.wake_all();
        } else if self.file.is_persisted()
            && (self.used() != s.saved || !self.file.last_ok())
            && self.clock.now().saturating_duration_since(s.saved_at) >= SAVE_EVERY
        {
            let used = self.used();
            self.write(&mut s, used).detach();
        }
    }

    /// Runs [`Budget::tick`] until the process ends.
    pub(crate) fn spawn(self: &Arc<Self>) {
        let budget = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                budget.tick();
            }
        });
    }

    /// Holds every save until the guard is dropped.
    #[cfg(test)]
    pub(crate) fn stall(&self) -> crate::persist::StallGuard<'_> {
        self.file.stall()
    }

    /// Runs `hook` at every look at the count.
    #[cfg(test)]
    pub(crate) fn on_look(&self, hook: impl FnMut(&Self) + Send + 'static) {
        *self.on_look.lock().expect("hook") = Some(Box::new(hook));
    }

    /// Prometheus text for `/metrics`.
    pub(crate) fn metrics(&self) -> String {
        let s = self.snapshot();
        format!(
            "# HELP cua_relay_egress_month_bytes Bytes this relay forwarded in the current UTC month, framing estimate included.\n\
             # TYPE cua_relay_egress_month_bytes gauge\n\
             cua_relay_egress_month_bytes {}\n\
             # HELP cua_relay_egress_month_cap_bytes Monthly cap on forwarded bytes (0: unlimited).\n\
             # TYPE cua_relay_egress_month_cap_bytes gauge\n\
             cua_relay_egress_month_cap_bytes {}\n\
             # HELP cua_relay_egress_cap_reached 1 while relayed traffic is refused because the month's cap is used up.\n\
             # TYPE cua_relay_egress_cap_reached gauge\n\
             cua_relay_egress_cap_reached {}\n\
             # HELP cua_relay_egress_refused_total Packets, chunks and requests refused by the monthly cap since start.\n\
             # TYPE cua_relay_egress_refused_total counter\n\
             cua_relay_egress_refused_total {}\n",
            s.used_bytes,
            s.cap_bytes,
            u8::from(s.exhausted),
            s.refused,
        )
    }

    /// How far `class` may take the count.
    fn limit(&self, class: Class) -> u64 {
        let reserve = self.reserve_bytes();
        match class {
            Class::Data => self.cap - reserve,
            Class::Map => self.cap - reserve / 10 * 6,
            Class::Discovery => self.cap - reserve / 10,
            Class::Revocation => self.cap,
        }
    }

    /// What is kept for direct paths once relayed traffic stopped.
    pub(crate) fn reserve_bytes(&self) -> u64 {
        self.cap / RESERVE_SHARE
    }

    /// The count, to decide on.
    fn look(&self) -> Tally {
        #[cfg(test)]
        {
            // Out of its place while it runs: it may look itself.
            let hook = self.on_look.lock().expect("hook").take();
            if let Some(mut hook) = hook {
                hook(self);
                *self.on_look.lock().expect("hook") = Some(hook);
            }
        }
        Tally::load(&self.used)
    }

    /// Too little is left for a full-size chunk. Deciding it on that, and not
    /// on the chunk at hand, means small ones do not keep passing after a
    /// large one was refused.
    fn exhausted(&self, used: u64) -> bool {
        self.cap > 0 && self.limit(Class::Data).saturating_sub(used) < wire_bytes(MAX_CHUNK)
    }

    fn used(&self) -> u64 {
        self.look().amount
    }

    /// Starts a new generation of the count, under the lock, at what `amount`
    /// makes of the old one, which it returns. Nothing is added without the
    /// lock until [`Budget::open_up`].
    fn next_generation(&self, amount: impl Fn(u64) -> u64) -> u64 {
        let next = |word| {
            let old = Tally::from_word(word);
            Tally {
                generation: old.generation.wrapping_add(1),
                amount: amount(old.amount),
            }
            .word()
        };
        let old = self
            .used
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| Some(next(word)));
        Tally::from_word(old.unwrap_or_else(|word| word)).amount
    }

    /// Sets how far traffic goes without the lock after `s.claimed` or the
    /// generation changed: to where the next claim is due, and not into the
    /// last of the budget.
    fn open_up(&self, s: &State) {
        let amount = if self.cap == 0 {
            AMOUNT_MAX
        } else {
            let claim_due = if s.claimed >= self.cap {
                s.claimed
            } else {
                s.claimed.saturating_sub(self.block / 2)
            };
            let last = self
                .limit(Class::Data)
                .saturating_sub(wire_bytes(MAX_CHUNK));
            claim_due.min(last)
        };
        let open_to = Tally::load(&self.used).with(amount);
        self.open_to.store(open_to.word(), Ordering::Release);
    }

    fn limit_reached(&self, s: &mut State) -> Refusal {
        if !std::mem::replace(&mut s.limit_logged, true) {
            tracing::warn!(
                alert = "relay_monthly_limit_reached",
                period = %format_period_key(s.period),
                used_bytes = self.used(),
                cap_bytes = self.cap,
                "monthly relay limit reached; refusing relayed traffic until next month"
            );
        }
        Refusal::LimitReached {
            period: s.period,
            resets_at: self.resets_at.load(Ordering::Acquire),
        }
    }

    /// The state, moved to the current month first. A clock that went back
    /// never reopens a past month.
    fn current(&self) -> MutexGuard<'_, State> {
        let mut s = self.state.lock().expect("budget");
        let now = self.clock.unix_secs();
        if now >= self.resets_at.load(Ordering::Acquire) {
            let period = period_key_of(now);
            let previous_bytes = self.next_generation(|_| 0);
            tracing::info!(
                previous = %format_period_key(s.period),
                previous_bytes,
                period = %format_period_key(period),
                "monthly relay usage starts again"
            );
            s.period = period;
            s.limit_logged = false;
            s.claim = None;
            s.claim_after = None;
            // Nothing is forwarded in the new month before its first claim
            // is on disk.
            s.claimed = 0;
            self.open_up(&s);
            self.resets_at
                .store(next_period_start(period), Ordering::Release);
            if self.cap > 0 {
                self.claim(&mut s, 0);
            } else {
                self.write(&mut s, 0).detach();
            }
        }
        s
    }

    /// Notes a finished claim, and queues the next once less than half a
    /// block is left past `after`.
    fn top_up(&self, s: &mut State, after: u64) {
        let need = after.saturating_add(self.block / 2).min(self.cap);
        if s.claimed >= need {
            return;
        }
        self.note_claim(s);
        if s.claim.is_none() && self.claim_is_due(s) && s.claimed < need {
            self.claim(s, after);
        }
    }

    fn note_claim(&self, s: &mut State) {
        if let Some(result) = s.claim.as_mut().and_then(|c| c.durable.try_result()) {
            self.claim_done(s, result.is_ok());
        }
    }

    /// Not right after one failed.
    fn claim_is_due(&self, s: &State) -> bool {
        s.claim_after.is_none_or(|at| self.clock.now() >= at)
    }

    fn claim_done(&self, s: &mut State, written: bool) {
        let Some(claim) = s.claim.take() else { return };
        s.claim_failed = !written;
        if !written {
            s.claim_after = Some(self.clock.now() + CLAIM_RETRY);
        } else if claim.period == s.period {
            s.claimed = s.claimed.max(claim.upto);
            s.unsaved_logged = false;
            // Before anyone else may use it.
            self.serve_large(s);
            self.open_up(s);
        }
    }

    /// Claims a block, or up to half a block past `after` when that is more.
    fn claim(&self, s: &mut State, after: u64) {
        let block = self.used().saturating_add(self.block);
        let upto = block
            .max(after.saturating_add(self.block / 2))
            .min(self.cap);
        s.claim_after = None;
        s.claim = Some(Claim {
            durable: self.queue(s.period, upto),
            since: self.clock.now(),
            period: s.period,
            upto,
        });
    }

    fn write(&self, s: &mut State, used: u64) -> Durable {
        s.saved = used;
        s.saved_at = self.clock.now();
        self.queue(s.period, used)
    }

    fn queue(&self, period: u32, relayed_bytes: u64) -> Durable {
        let saved = Saved {
            period: format_period_key(period),
            relayed_bytes,
        };
        self.file
            .replace(move |out| serde_json::to_writer(out, &saved).map_err(std::io::Error::other))
    }
}

/// A body the relay passes on from another device, with the budget for all of
/// it taken before its first byte leaves: at the limit, or when the disk takes
/// no claims, the request is refused and no body breaks off. What was not sent
/// when it is dropped is given back.
pub struct Prepaid<B> {
    inner: B,
    sent: usize,
    /// Taken when this is dropped.
    reserved: Option<Reservation>,
    budget: Arc<Budget>,
}

impl<B> Prepaid<B> {
    /// Passes on `inner`, for which `reserved` was taken from `budget`.
    pub fn new(inner: B, reserved: Reservation, budget: Arc<Budget>) -> Self {
        Self {
            inner,
            sent: 0,
            reserved: Some(reserved),
            budget,
        }
    }
}

impl Prepaid<()> {
    /// What was kept for a body that is known only now.
    pub(crate) fn into_reserved(mut self) -> Option<Reservation> {
        self.reserved.take()
    }
}

impl<B> Drop for Prepaid<B> {
    fn drop(&mut self) {
        if let Some(reserved) = self.reserved.take() {
            self.budget.settle(reserved, self.sent);
        }
    }
}

impl<B: http_body::Body<Data = Bytes> + Unpin> http_body::Body for Prepaid<B> {
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, Self::Error>>> {
        let polled = Pin::new(&mut self.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &polled {
            self.sent += frame.data_ref().map_or(0, Bytes::len);
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// The month and count in the file at `path`; `None` when there is no file.
fn read(path: &Path) -> std::io::Result<Option<(u32, u64)>> {
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let saved: Saved = serde_json::from_slice(&raw).map_err(|e| invalid(e.to_string()))?;
    let period = parse_period(&saved.period)
        .ok_or_else(|| invalid(format!("{:?} is not a month", saved.period)))?;
    Ok(Some((period, saved.relayed_bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;
    /// Small enough to spend in a test, large enough to hold full chunks.
    const CAP: u64 = 64 * MIB;

    struct Fixture {
        _dir: tempfile::TempDir,
        path: PathBuf,
        clock: Clock,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                path: dir.path().join("egress.json"),
                _dir: dir,
                clock: Clock::default(),
            }
        }

        fn open(&self, cap: u64) -> std::io::Result<Budget> {
            Budget::open(
                Some(self.path.clone()),
                cap,
                self.clock.clone(),
                Arc::default(),
            )
        }

        fn save(&self, period: &str, relayed_bytes: u64) {
            let saved = Saved {
                period: period.into(),
                relayed_bytes,
            };
            std::fs::write(&self.path, serde_json::to_vec(&saved).unwrap()).unwrap();
        }

        fn saved(&self) -> Saved {
            serde_json::from_slice(&std::fs::read(&self.path).unwrap()).unwrap()
        }

        fn month(&self) -> String {
            crate::clock::period_of(self.clock.unix_secs())
        }
    }

    fn flush(b: &Budget) {
        assert!(b.file.flush_blocking(Duration::from_secs(10)));
    }

    /// Spends until the budget refuses, letting claims reach the disk.
    fn spend_all(b: &Budget) -> Refusal {
        loop {
            match b.reserve(Class::Data, MAX_CHUNK) {
                Ok(_) => {}
                Err(Refusal::Claiming) => flush(b),
                Err(limit) => return limit,
            }
        }
    }

    #[test]
    fn framing_is_charged_per_packet() {
        assert_eq!(wire_bytes(0), 0);
        assert_eq!(wire_bytes(1), 81);
        assert_eq!(wire_bytes(1400), 1480);
        assert_eq!(wire_bytes(1401), 1401 + 160);
        assert_eq!(wire_bytes(usize::MAX), u64::MAX);
    }

    #[test]
    fn concurrent_reservations_never_pass_the_cap() {
        let f = Fixture::new();
        let b = f.open(CAP).unwrap();
        let taken = AtomicU64::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| loop {
                    match b.reserve(Class::Data, MAX_CHUNK) {
                        Ok(r) => {
                            taken.fetch_add(r.bytes, Ordering::Relaxed);
                        }
                        Err(Refusal::Claiming) => flush(&b),
                        Err(refusal) => {
                            assert_eq!(refusal.code(), LIMIT_REACHED);
                            return;
                        }
                    }
                });
            }
        });
        let s = b.snapshot();
        assert_eq!(s.used_bytes, taken.into_inner());
        assert!(s.exhausted);
        assert!(s.used_bytes <= CAP - CAP / RESERVE_SHARE);
        assert!(s.used_bytes + wire_bytes(MAX_CHUNK) > CAP - CAP / RESERVE_SHARE);
        // Small chunks are refused like large ones.
        assert!(b.reserve(Class::Data, 1).is_err());
    }

    /// What every relayed packet and chunk does takes no lock, so connections
    /// do not wait for each other: with a cap and room, and without one.
    #[test]
    fn traffic_within_the_claim_takes_no_lock() {
        for cap in [CAP, 0] {
            let f = Fixture::new();
            let b = Arc::new(f.open(cap).unwrap());
            let held = b.state.lock().unwrap();
            let (done, spent) = std::sync::mpsc::channel();
            let other = b.clone();
            std::thread::spawn(move || {
                let mut cx = Context::from_waker(Waker::noop());
                assert_eq!(other.check(), Ok(()));
                let all = other.reserve(Class::Data, MAX_CHUNK).unwrap();
                let Poll::Ready(Ok(part)) = other.poll_reserve(&mut cx, MAX_CHUNK) else {
                    panic!("no room");
                };
                other.settle(part, 1000);
                done.send(all.bytes + wire_bytes(1000)).unwrap();
            });
            let spent = spent.recv_timeout(Duration::from_secs(10));
            drop(held);
            assert_eq!(spent, Ok(b.snapshot().used_bytes), "cap {cap}");
        }
    }

    /// A sender that read how far it may go just before a save gave the claim
    /// back, or before the month ended, does not go on with it.
    #[test]
    fn what_was_allowed_before_a_save_or_a_new_month_is_void_after_it() {
        let f = Fixture::new();
        let b = f.open(CAP).unwrap();
        let before = Tally::load(&b.open_to);
        let held = b.take_within(before, 1000).unwrap();
        b.save();
        flush(&b);
        assert!(b.take_within(before, 1000).is_none());
        b.settle(held, 0);
        assert_eq!(b.used(), f.saved().relayed_bytes);

        let held = loop {
            match b.reserve(Class::Data, 1000) {
                Ok(held) => break held,
                Err(_) => flush(&b),
            }
        };
        let before = Tally::load(&b.open_to);
        f.clock.advance(Duration::from_secs(32 * 86_400));
        assert_eq!(b.snapshot().used_bytes, 0);
        assert!(b.take_within(before, 1000).is_none());
        b.settle(held, 0);
        assert_eq!(b.snapshot().used_bytes, 0);
    }

    #[test]
    fn a_count_keeps_its_generation_apart() {
        let t = Tally {
            generation: 255,
            amount: AMOUNT_MAX,
        };
        assert_eq!(Tally::from_word(t.word()), t);
        assert_eq!(Tally::from_word(t.with(u64::MAX).word()), t);
        // A cap too large to count to still stops at what can be counted.
        let f = Fixture::new();
        f.save(&f.month(), u64::MAX);
        let b = f.open(u64::MAX).unwrap();
        assert!(b.snapshot().exhausted);
        assert!(b.reserve(Class::Data, 1).is_err());
        // Without a cap the count stays there, and nothing is refused.
        let b = f.open(0).unwrap();
        assert!(b.reserve(Class::Data, 1).is_ok());
        assert_eq!(b.snapshot().used_bytes, AMOUNT_MAX);
    }

    #[test]
    fn discovery_goes_on_at_the_limit_but_never_past_the_cap() {
        let f = Fixture::new();
        let b = f.open(CAP).unwrap();
        let limit = spend_all(&b);
        assert_eq!(limit.code(), LIMIT_REACHED);
        assert!(limit.message().contains("relay monthly limit reached"));
        let before = b.snapshot().used_bytes;
        assert!(b.reserve(Class::Discovery, 200).is_ok());
        assert_eq!(b.snapshot().used_bytes, before + wire_bytes(200));
        while b.reserve(Class::Discovery, 687).is_ok() {}
        assert!(b.snapshot().used_bytes <= CAP);
    }

    #[test]
    fn what_was_not_forwarded_is_given_back_and_reopens_the_budget() {
        let f = Fixture::new();
        let b = f.open(CAP).unwrap();
        let held = b.reserve(Class::Data, MAX_CHUNK).unwrap();
        spend_all(&b);
        b.settle(held, 0);
        // The refusal was never latched: there is room for one more again.
        assert!(b.check().is_ok());
        assert!(b.reserve(Class::Data, MAX_CHUNK).is_ok());
        assert!(b.check().is_err());
    }

    #[test]
    fn the_file_is_never_behind_what_was_forwarded() {
        let f = Fixture::new();
        let b = f.open(CAP).unwrap();
        for _ in 0..600 {
            if b.reserve(Class::Data, MAX_CHUNK).is_err() {
                flush(&b);
            }
            // What a crash at this point would leave.
            assert!(f.saved().relayed_bytes >= b.snapshot().used_bytes);
        }
        // A clean stop gives back what was claimed and not used.
        b.save();
        flush(&b);
        let used = b.snapshot().used_bytes;
        assert_eq!(f.saved().relayed_bytes, used);
        drop(b);
        assert_eq!(f.open(CAP).unwrap().snapshot().used_bytes, used);
    }

    #[tokio::test]
    async fn streams_wait_for_a_slow_disk_and_hear_of_a_stuck_one() {
        let f = Fixture::new();
        let b = Arc::new(f.open(CAP).unwrap());
        let reserve = || {
            let b = b.clone();
            tokio::spawn(std::future::poll_fn(move |cx| {
                b.poll_reserve(cx, MAX_CHUNK).map_ok(|_| ())
            }))
        };
        let stall = b.file.stall();
        while b.reserve(Class::Data, MAX_CHUNK).is_ok() {}
        assert_eq!(
            b.reserve(Class::Data, MAX_CHUNK).err(),
            Some(Refusal::Claiming)
        );
        assert!(b.snapshot().used_bytes <= BLOCK_MIN);
        // New streams are still let in: they wait like these.
        assert!(b.check().is_ok());
        let waiting: Vec<_> = (0..3).map(|_| reserve()).collect();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(waiting.iter().all(|w| !w.is_finished()));
        drop(stall);
        for w in waiting {
            let done = tokio::time::timeout(Duration::from_secs(10), w).await;
            assert_eq!(done.expect("woken").unwrap(), Ok(()));
        }

        // No claim left under way that the next stall would miss.
        flush(&b);
        let _stall = b.file.stall();
        while b.reserve(Class::Data, MAX_CHUNK).is_ok() {}
        let waiting = reserve();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!waiting.is_finished());
        f.clock.advance(CLAIM_LATE);
        b.tick();
        let done = tokio::time::timeout(Duration::from_secs(10), waiting).await;
        assert_eq!(done.expect("woken").unwrap(), Err(Refusal::Unsaved));
        assert_eq!(b.check(), Err(Refusal::Unsaved));
    }

    #[cfg(unix)]
    #[test]
    fn failed_writes_stop_relaying_and_are_retried() {
        let f = Fixture::new();
        let b = f.open(CAP).unwrap();
        // A directory in the file's place: renames onto it fail, whoever runs
        // the test.
        std::fs::remove_file(&f.path).unwrap();
        std::fs::create_dir(&f.path).unwrap();
        let mut refused = 0;
        for _ in 0..1000 {
            if b.reserve(Class::Data, MAX_CHUNK).is_err() {
                refused += 1;
            }
        }
        assert!(refused > 0);
        assert!(b.snapshot().used_bytes <= BLOCK_MIN);
        flush(&b);
        assert_eq!(
            b.reserve(Class::Data, MAX_CHUNK).err(),
            Some(Refusal::Unsaved)
        );
        // Nor are new requests let in while the write is tried again.
        for _ in 0..3 {
            f.clock.advance(CLAIM_RETRY);
            assert_eq!(b.check(), Err(Refusal::Unsaved));
            flush(&b);
            assert_eq!(b.check(), Err(Refusal::Unsaved));
        }
        std::fs::remove_dir(&f.path).unwrap();
        f.clock.advance(CLAIM_RETRY);
        assert_eq!(
            b.reserve(Class::Data, MAX_CHUNK).err(),
            Some(Refusal::Claiming)
        );
        flush(&b);
        assert!(b.reserve(Class::Data, MAX_CHUNK).is_ok());
        assert_eq!(b.check(), Ok(()));
    }

    /// A body is charged for what left of it, whoever stops reading.
    #[tokio::test]
    async fn a_prepaid_body_is_charged_for_what_was_sent() {
        use http_body_util::BodyExt as _;
        let f = Fixture::new();
        let b = Arc::new(f.open(CAP).unwrap());
        let chunks: [&[u8]; 2] = [&[7; 1000], &[7; 50_000]];
        let body = || {
            let all = chunks.map(|c| Ok::<_, std::io::Error>(Bytes::from_static(c)));
            let inner = axum::body::Body::from_stream(futures_util::stream::iter(all));
            let reserved = b.reserve(Class::Data, 51_000).unwrap();
            Prepaid::new(inner, reserved, b.clone())
        };
        drop(body());
        assert_eq!(b.snapshot().used_bytes, 0);
        let mut cut = body();
        assert!(cut.frame().await.unwrap().is_ok());
        assert_eq!(b.snapshot().used_bytes, wire_bytes(51_000));
        drop(cut);
        assert_eq!(b.snapshot().used_bytes, wire_bytes(1000));
        assert_eq!(body().collect().await.unwrap().to_bytes().len(), 51_000);
        assert_eq!(
            b.snapshot().used_bytes,
            wire_bytes(1000) + wire_bytes(51_000)
        );
    }

    /// Claims of one block never make room for more than a block.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reservation_larger_than_a_block_is_claimed_at_once() {
        const LARGE: usize = 5 * BLOCK_MIN as usize;
        let f = Fixture::new();
        let b = Arc::new(f.open(1024 * MIB).unwrap());
        assert_eq!(b.block, BLOCK_MIN);
        for _ in 0..2 {
            let b = b.clone();
            let large = tokio::spawn(async move { b.reserve_when_claimed(LARGE).await.is_ok() });
            let done = tokio::time::timeout(Duration::from_secs(10), large).await;
            assert!(done.expect("waits for ever").unwrap());
        }
        assert_eq!(b.snapshot().used_bytes, 2 * wire_bytes(LARGE));
        assert!(f.saved().relayed_bytes >= b.snapshot().used_bytes);
        // And where nothing waits for the claim, trying again is enough.
        assert_eq!(b.reserve(Class::Data, LARGE).err(), Some(Refusal::Claiming));
        flush(&b);
        assert!(b.reserve(Class::Data, LARGE).is_ok());
        // More than the month has left is refused, with room for less.
        let left = (b.limit(Class::Data) - b.used()) as usize;
        for refused in [b.check_for(left), b.reserve(Class::Data, left).map(drop)] {
            assert_eq!(refused.unwrap_err().code(), LIMIT_REACHED);
        }
        assert!(b.check().is_ok());
    }

    fn large(b: &Budget, payload: usize) -> Reservation {
        loop {
            match b.reserve(Class::Data, payload) {
                Ok(taken) => return taken,
                Err(Refusal::Claiming) => flush(b),
                Err(refusal) => panic!("{refusal:?}"),
            }
        }
    }

    /// Others give back what they did not send and take it again without the
    /// lock, between any two looks at the count: whoever then needs more than is
    /// claimed waits for a claim, and does not hear that the disk fails.
    #[test]
    fn a_healthy_disk_is_not_called_broken_whenever_others_spend() {
        const LARGE: usize = 12 * MIB as usize;
        type Ask = fn(&Budget) -> Result<(), Refusal>;
        let asks: [Ask; 2] = [
            |b| {
                let taken = b.reserve(Class::Data, LARGE)?;
                assert_eq!(taken.bytes, wire_bytes(LARGE));
                Ok(())
            },
            |b| b.check_for(LARGE),
        ];
        let moments = (0..5).flat_map(|back| (back + 1..6).map(move |again| (back, again)));
        for (back, again) in moments {
            for ask in asks {
                let f = Fixture::new();
                let b = f.open(1024 * MIB).unwrap();
                // Enough is claimed for it, but for what others hold.
                let unsent = large(&b, 2 * LARGE);
                b.settle(unsent, 0);
                let take_all = |b: &Budget| -> Vec<_> {
                    std::iter::from_fn(|| b.take_open(MAX_CHUNK)).collect()
                };
                let mut held = take_all(&b);
                let mut looks = 0;
                *b.on_look.lock().unwrap() = Some(Box::new(move |b: &Budget| {
                    if looks == back {
                        for unsent in held.drain(..) {
                            b.settle(unsent, 0);
                        }
                    } else if looks == again {
                        held = take_all(b);
                    }
                    looks += 1;
                }));
                let heard = ask(&b);
                assert_ne!(heard, Err(Refusal::Unsaved), "{back} {again}");
                *b.on_look.lock().unwrap() = None;
                assert_eq!(large(&b, LARGE).bytes, wire_bytes(LARGE));
            }
        }
    }

    /// Others take every byte they can, before and after each claim is
    /// written: the large one still gets what was claimed for it.
    #[test]
    fn a_large_reservation_waits_for_its_own_claim_only() {
        const LARGE: usize = 40 * MIB as usize;
        let f = Fixture::new();
        let b = f.open(1024 * MIB).unwrap();
        let spend = || while b.reserve(Class::Data, MAX_CHUNK).is_ok() {};
        let mut cx = Context::from_waker(Waker::noop());
        let mut waiting = std::pin::pin!(b.reserve_when_claimed(LARGE));
        let mut stall = b.file.stall();
        let mut claims = 0;
        let taken = loop {
            if let Poll::Ready(taken) = waiting.as_mut().poll(&mut cx) {
                break taken.unwrap();
            }
            claims += 1;
            assert!(claims <= 2, "claims again and again");
            spend();
            drop(stall);
            flush(&b);
            stall = b.file.stall();
            spend();
        };
        assert_eq!(taken.bytes, wire_bytes(LARGE));
        assert!(b.used() <= f.saved().relayed_bytes);
        assert!(f.saved().relayed_bytes <= wire_bytes(LARGE) + 3 * b.block);
        drop(stall);
    }

    /// Its sender left while it waited: nothing stays taken, and the next in
    /// line gets its turn.
    #[test]
    fn a_large_reservation_that_is_given_up_takes_nothing() {
        const LARGE: usize = 40 * MIB as usize;
        let f = Fixture::new();
        let b = f.open(1024 * MIB).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = Box::pin(b.reserve_when_claimed(LARGE));
        let mut second = Box::pin(b.reserve_when_claimed(LARGE));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        flush(&b);
        b.reserve(Class::Data, MAX_CHUNK).map(drop).unwrap();
        drop(first);
        let taken = loop {
            match second.as_mut().poll(&mut cx) {
                Poll::Ready(taken) => break taken.unwrap(),
                Poll::Pending => flush(&b),
            }
        };
        drop(second);
        b.settle(taken, 0);
        assert_eq!(b.used(), wire_bytes(MAX_CHUNK));
        assert!(b.state.lock().unwrap().large.is_empty());
    }

    /// What peers need least stops first, and revocations never before the cap.
    #[test]
    fn the_reserve_keeps_room_for_what_matters_more() {
        let f = Fixture::new();
        let b = f.open(1024 * MIB).unwrap();
        let mut spent = Vec::new();
        for class in [Class::Data, Class::Map, Class::Discovery, Class::Revocation] {
            loop {
                match b.reserve(class, 1000) {
                    Ok(_) => {}
                    Err(Refusal::Claiming) => flush(&b),
                    Err(refusal) => {
                        assert_eq!(refusal.code(), LIMIT_REACHED);
                        break;
                    }
                }
            }
            spent.push(b.used());
        }
        assert!(spent.windows(2).all(|s| s[0] < s[1]), "{spent:?}");
        assert!(spent[3] <= b.cap && spent[3] + wire_bytes(1000) > b.cap);
    }

    #[test]
    fn a_capped_relay_does_not_start_without_a_count_it_can_trust() {
        let f = Fixture::new();
        let err = Budget::open(None, CAP, f.clock.clone(), Arc::default()).unwrap_err();
        assert!(err.to_string().contains("CUA_RELAY_EGRESS_FILE"), "{err}");
        for bad in [
            "not json",
            "",
            r#"{"period":"2027-13","relayed_bytes":1}"#,
            r#"{"period":"2027-01","relayed_bytes":-1}"#,
            r#"{"period":"2027-01"}"#,
        ] {
            std::fs::write(&f.path, bad).unwrap();
            assert!(preflight(Some(&f.path), CAP).is_err(), "{bad}");
            assert!(f.open(CAP).is_err(), "{bad}");
            // The evidence stays for the operator.
            assert_eq!(std::fs::read_to_string(&f.path).unwrap(), bad);
            // Uncapped, the count only informs.
            assert_eq!(f.open(0).unwrap().snapshot().used_bytes, 0, "{bad}");
        }
        // A volume that takes no writes is a startup error as well.
        std::fs::remove_file(&f.path).unwrap();
        let blocked = f._dir.path().join("file");
        std::fs::write(&blocked, "").unwrap();
        let path = Some(blocked.join("egress.json"));
        assert!(Budget::open(path, CAP, f.clock.clone(), Arc::default()).is_err());
    }

    /// None of these is a count that does not exist yet.
    #[test]
    fn a_path_that_names_no_file_is_refused_before_anything_is_locked() {
        let f = Fixture::new();
        let directory = f._dir.path().to_str().unwrap();
        for cap in [0, CAP] {
            for bad in [
                "", "/", ".", "..", "state/", "state/.", "state//.", "state/./", "state/..",
                directory,
            ] {
                let e = preflight(Some(Path::new(bad)), cap).expect_err(bad);
                assert!(e.to_string().contains("CUA_RELAY_EGRESS_FILE"), "{e}");
            }
            assert!(preflight(Some(&f.path), cap).is_ok());
            assert!(preflight(Some(Path::new("./.count")), cap).is_ok());
            for good in ["no-such-count.json", "no-such-dir/count.json"] {
                assert!(preflight(Some(Path::new(good)), cap).is_ok(), "{good}");
            }
        }
    }

    #[test]
    fn a_new_month_starts_at_zero_and_a_past_one_never_returns() {
        let f = Fixture::new();
        f.save("2020-01", CAP);
        assert_eq!(f.open(CAP).unwrap().snapshot().used_bytes, 0);
        // The clock is behind the file (before it was set after a boot).
        f.save("2999-12", 1234);
        let s = f.open(CAP).unwrap().snapshot();
        assert_eq!((s.period.as_str(), s.used_bytes), ("2999-12", 1234));
        assert_eq!(f.saved().period, "2999-12");

        f.save(&f.month(), 5000);
        let b = f.open(CAP).unwrap();
        assert_eq!(b.snapshot().used_bytes, 5000);
        let held = b.reserve(Class::Data, MAX_CHUNK).unwrap();
        let Refusal::LimitReached { resets_at, .. } = spend_all(&b) else {
            panic!("not the limit");
        };
        f.clock.advance(Duration::from_secs(
            resets_at.saturating_sub(f.clock.unix_secs()),
        ));
        assert!(b.check().is_ok());
        let s = b.snapshot();
        assert_eq!((s.period, s.used_bytes), (f.month(), 0));
        // Its first claim is on disk before anything is forwarded.
        flush(&b);
        assert_eq!(f.saved().period, f.month());
        assert!(b.reserve(Class::Data, 1000).is_ok());
        // Last month's reservation does not touch this month's count.
        b.settle(held, 0);
        assert_eq!(b.snapshot().used_bytes, wire_bytes(1000));
    }

    /// Threads spend across the month's end: the new month is not refused
    /// for what the old one used.
    #[test]
    fn a_rollover_under_load_leaves_the_new_month_open() {
        let f = Fixture::new();
        let b = f.open(CAP).unwrap();
        spend_all(&b);
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    for _ in 0..20 {
                        if let Ok(r) = b.reserve(Class::Data, 1000) {
                            b.settle(r, 500);
                        }
                    }
                });
            }
            f.clock.advance(Duration::from_secs(32 * 86_400));
        });
        assert!(b.check().is_ok());
        assert!(b.snapshot().used_bytes <= 80 * wire_bytes(500));
    }

    #[test]
    fn an_uncapped_relay_counts_and_saves_now_and_then() {
        let f = Fixture::new();
        let b = f.open(0).unwrap();
        assert!(!f.path.exists());
        assert!(b.reserve(Class::Data, 1000).is_ok());
        b.tick();
        flush(&b);
        assert!(!f.path.exists());
        f.clock.advance(SAVE_EVERY);
        b.tick();
        flush(&b);
        assert_eq!(f.saved().relayed_bytes, wire_bytes(1000));
        assert!(b.check().is_ok());
    }
}
