// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Small conversions shared by the services.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cua_proto::wkt;

/// `SystemTime` → protobuf `Timestamp`.
pub fn timestamp(time: SystemTime) -> wkt::Timestamp {
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => wkt::Timestamp {
            seconds: since.as_secs() as i64,
            nanos: since.subsec_nanos() as i32,
        },
        Err(before) => {
            let before = before.duration();
            let subsec = before.subsec_nanos();
            if subsec == 0 {
                wkt::Timestamp {
                    seconds: -(before.as_secs() as i64),
                    nanos: 0,
                }
            } else {
                wkt::Timestamp {
                    seconds: -(before.as_secs() as i64) - 1,
                    nanos: (1_000_000_000 - subsec) as i32,
                }
            }
        }
    }
}

/// Current time as a protobuf `Timestamp`.
pub fn now_ts() -> wkt::Timestamp {
    timestamp(SystemTime::now())
}

/// Protobuf `Timestamp` → `SystemTime` (clamped at the epoch).
pub fn system_time(ts: &wkt::Timestamp) -> SystemTime {
    if ts.seconds < 0 {
        return UNIX_EPOCH;
    }
    // Not `Duration::new`: it panics when out-of-range nanos overflow.
    since_epoch(
        Duration::from_secs(ts.seconds as u64)
            .saturating_add(Duration::from_nanos(ts.nanos.max(0) as u64)),
    )
}

/// The time `since` after the Unix epoch. A time the platform cannot hold,
/// which only a nonsensical request or file asks for, is the epoch.
pub fn since_epoch(since: Duration) -> SystemTime {
    UNIX_EPOCH.checked_add(since).unwrap_or(UNIX_EPOCH)
}

/// Time between keepalives on a stream whose client asked for none.
const DEFAULT_KEEPALIVE: Duration = Duration::from_secs(30);
/// Longest time between keepalives a client may ask for.
const MAX_KEEPALIVE: Duration = Duration::from_secs(60 * 60);

/// The keepalive interval of a stream: 30 seconds unless asked for, within
/// what an `Instant` can be advanced by.
pub fn keepalive(asked: Option<Duration>) -> Duration {
    asked
        .filter(|d| !d.is_zero())
        .unwrap_or(DEFAULT_KEEPALIVE)
        .clamp(Duration::from_millis(100), MAX_KEEPALIVE)
}

/// Optional protobuf `Duration` → `Duration`; negative or absent → `None`.
pub fn duration(value: Option<&wkt::Duration>) -> Option<Duration> {
    let value = value?;
    if value.seconds < 0 || value.nanos < 0 {
        return None;
    }
    // Not `Duration::new`: it panics when out-of-range nanos overflow.
    Some(
        Duration::from_secs(value.seconds as u64)
            .saturating_add(Duration::from_nanos(value.nanos as u64)),
    )
}

/// `Duration` → protobuf `Duration`.
pub fn proto_duration(value: Duration) -> wkt::Duration {
    wkt::Duration {
        seconds: value.as_secs() as i64,
        nanos: value.subsec_nanos() as i32,
    }
}

/// Seconds since the Unix epoch.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Lowercase hex of a SHA-256 digest.
pub fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    hex::encode(digest.as_ref())
}

/// Random URL-safe identifier with `bytes` bytes of entropy.
pub fn random_id(bytes: usize) -> String {
    use base64::Engine as _;
    use rand::RngCore as _;
    let mut buf = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

/// Constant-time byte comparison (length leaks, content does not).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq as _;
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_a_client_makes_up_do_not_panic() {
        let time = |seconds, nanos| system_time(&wkt::Timestamp { seconds, nanos });
        assert_eq!(time(5, 0), UNIX_EPOCH + Duration::from_secs(5));
        assert_eq!(time(-5, 0), UNIX_EPOCH);
        assert_eq!(time(i64::MAX, i32::MAX), UNIX_EPOCH);
        let span = duration(Some(&wkt::Duration {
            seconds: i64::MAX,
            nanos: i32::MAX,
        }));
        assert!(span.unwrap() > Duration::from_secs(i64::MAX as u64));
    }

    #[test]
    fn pre_epoch_timestamp_keeps_subsecond_precision() {
        let half_before = UNIX_EPOCH - Duration::from_millis(1500);
        let ts = timestamp(half_before);
        assert_eq!(ts.seconds, -2);
        assert_eq!(ts.nanos, 500_000_000);

        let exact = UNIX_EPOCH - Duration::from_secs(3);
        let ts = timestamp(exact);
        assert_eq!(ts.seconds, -3);
        assert_eq!(ts.nanos, 0);

        // 100ns is the finest SystemTime tick on Windows (FILETIME).
        let tiny = UNIX_EPOCH - Duration::from_nanos(100);
        let ts = timestamp(tiny);
        assert_eq!(ts.seconds, -1);
        assert_eq!(ts.nanos, 999_999_900);
    }
}
