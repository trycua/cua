// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Admission control for machine joins. After a relay restart or a network
//! blip every machine reconnects within seconds; a thousand TLS handshakes,
//! token checks and directory writes in the same moment starve the streams
//! that are already working. A token bucket admits a burst, then a steady
//! rate; the rest are told to come back after a jittered `Retry-After`
//! (HTTP 503), which the client honours ([`crate::client`]).
//!
//! One relay-wide bucket alone lets a single account that reconnects in a
//! tight loop take every token. [`JoinAdmission`] therefore holds each
//! registrant to a bucket of its own ([`Share`]) before the relay-wide one
//! is touched: a join refused there costs the other registrants nothing.

use std::collections::HashMap;
use std::hash::Hash;
use std::time::{Duration, Instant};

/// Joins per second admitted once the burst is used (`join_rate_per_sec`).
pub const DEFAULT_JOIN_RATE_PER_SEC: f64 = 250.0;
/// Joins admitted at once (`join_burst`).
pub const DEFAULT_JOIN_BURST: u32 = 500;
/// A registrant's own burst is this many joins for each machine it may have
/// connected: its whole fleet at once, and one retry each.
const SHARE_JOINS_PER_MACHINE: f64 = 2.0;
/// An empty registrant bucket is full again after this long (longer where
/// the relay-wide rate is the lower bound).
const SHARE_REFILL_SECS: f64 = 10.0;
/// Registrant buckets kept at once. Only an admitted join creates one and a
/// full one is dropped, so the default rate and burst stay well below this.
const MAX_SHARE_BUCKETS: usize = 8192;

/// A token bucket for joins. `rate <= 0` admits everything.
#[derive(Debug)]
pub struct JoinLimiter {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl JoinLimiter {
    pub fn new(rate_per_sec: f64, burst: u32, now: Instant) -> Self {
        let burst = f64::from(burst.max(1));
        Self {
            rate: rate_per_sec,
            burst,
            tokens: burst,
            last: now,
        }
    }

    /// Admits one join, or says how long until one would be.
    pub fn admit(&mut self, now: Instant) -> Result<(), Duration> {
        self.check(now)?;
        self.take();
        Ok(())
    }

    /// Whether a join would be admitted at `now`, without spending a token.
    fn check(&mut self, now: Instant) -> Result<(), Duration> {
        if self.rate <= 0.0 {
            return Ok(());
        }
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            return Ok(());
        }
        Err(Duration::from_secs_f64((1.0 - self.tokens) / self.rate))
    }

    /// Spends the token [`Self::check`] found.
    fn take(&mut self) {
        if self.rate > 0.0 {
            self.tokens -= 1.0;
        }
    }

    /// How full the bucket is at `now`, from 0 to 1.
    fn fill(&self, now: Instant) -> f64 {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        ((self.tokens + elapsed * self.rate) / self.burst).min(1.0)
    }
}

/// The part of the relay's joins one registrant may take.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Share {
    rate: f64,
    burst: u32,
}

impl Share {
    /// An account's share: sized to the machines it may have, and never more
    /// than half of the relay's burst and rate, so no account can use up
    /// what the others need.
    pub fn account(max_machines: usize, rate_per_sec: f64, burst: u32) -> Self {
        Self::sized(max_machines, rate_per_sec / 2.0, burst / 2)
    }

    /// A static token's share: sized the same way, up to the whole limit.
    /// The operator configures these tokens, and a self-hosted relay often
    /// has a single one that every machine uses.
    pub fn static_token(max_machines: usize, rate_per_sec: f64, burst: u32) -> Self {
        Self::sized(max_machines, rate_per_sec, burst)
    }

    fn sized(max_machines: usize, max_rate: f64, max_burst: u32) -> Self {
        let joins = max_machines.max(1) as f64 * SHARE_JOINS_PER_MACHINE;
        Self {
            rate: (joins / SHARE_REFILL_SECS).min(max_rate),
            burst: joins.min(f64::from(max_burst.max(1))) as u32,
        }
    }
}

/// Why a join was not admitted, and how long until one would be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Throttled {
    /// The registrant used up its own share.
    Registrant(Duration),
    /// The relay as a whole is at its join rate.
    Relay(Duration),
}

/// Admission of joins: the registrant's own bucket, then the relay's.
#[derive(Debug)]
pub struct JoinAdmission<K> {
    relay: JoinLimiter,
    /// Buckets that are not known to be full.
    shares: HashMap<K, JoinLimiter>,
    max_shares: usize,
}

impl<K: Eq + Hash + Clone> JoinAdmission<K> {
    pub fn new(rate_per_sec: f64, burst: u32, now: Instant) -> Self {
        Self {
            relay: JoinLimiter::new(rate_per_sec, burst, now),
            shares: HashMap::new(),
            max_shares: MAX_SHARE_BUCKETS,
        }
    }

    /// Admits one join of `who`. A refused join spends nothing: neither a
    /// relay token when `who` is over its share, nor one of `who`'s own when
    /// the relay is busy.
    pub fn admit(&mut self, who: &K, share: Share, now: Instant) -> Result<(), Throttled> {
        if self.relay.rate <= 0.0 {
            return Ok(());
        }
        if let Some(own) = self.shares.get_mut(who) {
            own.check(now).map_err(Throttled::Registrant)?;
        }
        self.relay.admit(now).map_err(Throttled::Relay)?;
        if !self.shares.contains_key(who) {
            self.make_room(now);
        }
        self.shares
            .entry(who.clone())
            .or_insert_with(|| JoinLimiter::new(share.rate, share.burst, now))
            .take();
        Ok(())
    }

    /// Keeps the map bounded. A full bucket is the same as none, so those go
    /// first; if every one is in use, the fullest goes, never the emptiest:
    /// that is the registrant being throttled.
    fn make_room(&mut self, now: Instant) {
        if self.shares.len() < self.max_shares {
            return;
        }
        self.shares.retain(|_, bucket| bucket.fill(now) < 1.0);
        if self.shares.len() < self.max_shares {
            return;
        }
        let fullest = self
            .shares
            .iter()
            .max_by(|(_, a), (_, b)| a.fill(now).total_cmp(&b.fill(now)))
            .map(|(who, _)| who.clone());
        if let Some(who) = fullest {
            self.shares.remove(&who);
        }
    }
}

/// The `Retry-After` seconds for a refused join: the wait until a token is
/// there, plus up to `spread` more so the refused do not all return together.
/// At least one second (the header is whole seconds).
pub fn retry_after_secs(wait: Duration, spread: Duration, unit_random: f64) -> u64 {
    let extra = spread.as_secs_f64() * unit_random.clamp(0.0, 1.0);
    (wait.as_secs_f64() + extra).ceil().max(1.0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_is_admitted_then_the_rate() {
        let t0 = Instant::now();
        let mut l = JoinLimiter::new(100.0, 10, t0);
        for _ in 0..10 {
            assert!(l.admit(t0).is_ok());
        }
        let wait = l.admit(t0).unwrap_err();
        assert!(
            wait <= Duration::from_millis(10) && wait > Duration::ZERO,
            "{wait:?}"
        );
        // 50 ms later: five more.
        let t1 = t0 + Duration::from_millis(50);
        for _ in 0..5 {
            assert!(l.admit(t1).is_ok());
        }
        assert!(l.admit(t1).is_err());
    }

    #[test]
    fn the_bucket_never_holds_more_than_the_burst() {
        let t0 = Instant::now();
        let mut l = JoinLimiter::new(100.0, 10, t0);
        let later = t0 + Duration::from_secs(3600);
        for _ in 0..10 {
            assert!(l.admit(later).is_ok());
        }
        assert!(l.admit(later).is_err());
    }

    #[test]
    fn no_rate_means_no_limit() {
        let t0 = Instant::now();
        let mut l = JoinLimiter::new(0.0, 1, t0);
        for _ in 0..10_000 {
            assert!(l.admit(t0).is_ok());
        }
    }

    #[test]
    fn a_thousand_at_once_settle_at_the_rate() {
        // 1,000 machines at t0; 250/s with a burst of 500: 500 admitted at once,
        // the rest as the bucket refills, all within about two seconds.
        let t0 = Instant::now();
        let mut l = JoinLimiter::new(250.0, 500, t0);
        let mut pending: Vec<usize> = (0..1000).collect();
        let mut now = t0;
        let mut admitted_at_t0 = 0;
        let mut rounds = 0;
        while !pending.is_empty() {
            let mut next = Vec::new();
            for m in pending {
                match l.admit(now) {
                    Ok(()) => {
                        if now == t0 {
                            admitted_at_t0 += 1;
                        }
                    }
                    Err(_) => next.push(m),
                }
            }
            pending = next;
            now += Duration::from_millis(100);
            rounds += 1;
            assert!(rounds < 100, "never settled");
        }
        assert_eq!(admitted_at_t0, 500);
        assert!(now - t0 <= Duration::from_secs(3), "{:?}", now - t0);
    }

    #[test]
    fn a_noisy_account_is_held_to_its_share_and_starves_nobody() {
        let t0 = Instant::now();
        let mut joins = JoinAdmission::new(250.0, 500, t0);
        let share = Share::account(32, 250.0, 500);
        let mut now = t0;
        let mut admitted = 0;
        // 5,000 attempts a second for ten seconds.
        for i in 0..50_000 {
            now = t0 + Duration::from_micros(200 * i);
            match joins.admit(&"noisy", share, now) {
                Ok(()) => admitted += 1,
                Err(Throttled::Registrant(_)) => {}
                Err(busy) => panic!("the relay's own bucket was drained: {busy:?}"),
            }
            // Someone else's whole fleet gets in at any moment.
            if i == 25_000 {
                for _ in 0..32 {
                    assert_eq!(joins.admit(&"quiet", share, now), Ok(()));
                }
            }
        }
        // The burst of 64, and 6.4 a second.
        assert!((120..=130).contains(&admitted), "{admitted}");
        assert_eq!(joins.admit(&"another", share, now), Ok(()));
    }

    #[test]
    fn a_join_the_relay_refuses_does_not_spend_the_accounts_own_token() {
        let t0 = Instant::now();
        let mut joins = JoinAdmission::new(1.0, 2, t0);
        let share = Share {
            rate: 0.001,
            burst: 2,
        };
        assert_eq!(joins.admit(&"a", share, t0), Ok(()));
        assert_eq!(joins.admit(&"b", share, t0), Ok(()));
        for _ in 0..10 {
            assert!(matches!(
                joins.admit(&"a", share, t0),
                Err(Throttled::Relay(_))
            ));
        }
        let later = t0 + Duration::from_secs(2);
        assert_eq!(joins.admit(&"a", share, later), Ok(()));
        assert!(matches!(
            joins.admit(&"a", share, later),
            Err(Throttled::Registrant(_))
        ));
    }

    #[test]
    fn shares_follow_the_machine_limit_within_the_relays() {
        let share = Share::account(32, 250.0, 500);
        assert_eq!((share.rate, share.burst), (6.4, 64));
        // A large machine limit: half of the relay for an account, all of it
        // for a static token.
        let share = Share::account(100_000, 250.0, 500);
        assert_eq!((share.rate, share.burst), (125.0, 250));
        let share = Share::static_token(100_000, 250.0, 500);
        assert_eq!((share.rate, share.burst), (250.0, 500));
        // Never so small that nothing gets in.
        assert_eq!(Share::account(0, 250.0, 1).burst, 1);
    }

    #[test]
    fn no_rate_means_no_share_either() {
        let t0 = Instant::now();
        let mut joins = JoinAdmission::new(0.0, 1, t0);
        let share = Share::account(1, 0.0, 1);
        for _ in 0..10_000 {
            assert_eq!(joins.admit(&"a", share, t0), Ok(()));
        }
        assert!(joins.shares.is_empty());
    }

    #[test]
    fn the_buckets_are_bounded_and_a_throttled_one_is_kept() {
        let t0 = Instant::now();
        let mut joins = JoinAdmission::new(1_000_000.0, 1_000_000, t0);
        joins.max_shares = 100;
        let share = Share::account(1, 1_000_000.0, 1_000_000);
        assert_eq!(joins.admit(&0, share, t0), Ok(()));
        assert_eq!(joins.admit(&0, share, t0), Ok(()));
        for who in 1..10_000 {
            assert_eq!(joins.admit(&who, share, t0), Ok(()));
            assert!(joins.shares.len() <= 100);
        }
        assert!(matches!(
            joins.admit(&0, share, t0),
            Err(Throttled::Registrant(_))
        ));
        // Refilled buckets are all dropped once room is needed.
        let later = t0 + Duration::from_secs(60);
        assert_eq!(joins.admit(&10_000, share, later), Ok(()));
        assert_eq!(joins.shares.len(), 1);
    }

    #[test]
    fn retry_after_is_whole_seconds_and_spread() {
        assert_eq!(
            retry_after_secs(Duration::from_millis(5), Duration::ZERO, 0.0),
            1
        );
        assert_eq!(
            retry_after_secs(Duration::from_millis(5), Duration::from_secs(4), 1.0),
            5
        );
        assert_eq!(
            retry_after_secs(Duration::from_secs(2), Duration::from_secs(4), 0.5),
            4
        );
        let spread: std::collections::BTreeSet<u64> = (0..=10)
            .map(|i| {
                retry_after_secs(
                    Duration::from_millis(100),
                    Duration::from_secs(5),
                    f64::from(i) / 10.0,
                )
            })
            .collect();
        assert!(spread.len() >= 5, "{spread:?}");
    }
}
