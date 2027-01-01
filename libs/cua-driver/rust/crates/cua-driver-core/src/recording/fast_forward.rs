// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fast-forward plan for `cua-driver recording render --fast-forward`.
//!
//! Each recorded turn, plus a short lead-in before it and a settle window
//! after it, plays at real speed. Every idle stretch between those windows
//! longer than [`MIN_SKIP_MS`] is squeezed into [`SKIP_OUTPUT_MS`] of output
//! and labelled with its real length, so a long wait stays visible as a
//! skip instead of disappearing.
//!
//! Pure arithmetic over recording-relative milliseconds; the renderer turns
//! the plan into ffmpeg `trim`/`setpts`/`concat` filters.

/// Real-speed lead-in kept before each turn starts.
pub const PRE_TURN_MS: f64 = 300.0;
/// Real-speed settle window kept after each turn ends, so the effect of an
/// action (a page load, a toast) plays at real speed.
pub const POST_TURN_MS: f64 = 1500.0;
/// Output length of one fast-forwarded idle stretch.
pub const SKIP_OUTPUT_MS: f64 = 600.0;
/// Idle stretches no longer than this play at real speed: squeezing them
/// would save almost nothing and add a label for no reason.
pub const MIN_SKIP_MS: f64 = 1000.0;

/// One recorded turn, in milliseconds from the start of the recording.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TurnSpan {
    pub start_ms: f64,
    pub end_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SegmentKind {
    /// Plays at real speed.
    RealTime,
    /// Plays in [`SKIP_OUTPUT_MS`] with a label giving its real length.
    Skip,
}

/// A contiguous stretch of the source video. `end_ms` is `None` only for a
/// final real-time segment when the video duration is unknown, meaning "to
/// the end of the video".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    pub start_ms: f64,
    pub end_ms: Option<f64>,
    pub kind: SegmentKind,
}

impl Segment {
    /// Real length of a skipped stretch.
    pub fn skipped_ms(&self) -> Option<f64> {
        match (self.kind, self.end_ms) {
            (SegmentKind::Skip, Some(end)) => Some(end - self.start_ms),
            _ => None,
        }
    }
}

/// Plan which stretches of a recording play at real speed and which are
/// fast-forwarded. `duration_ms` is the video length when known.
///
/// A recording with no turns has nothing to anchor real-speed playback, so
/// it comes back as one real-time segment and renders unchanged.
pub fn plan(turns: &[TurnSpan], duration_ms: Option<f64>) -> Vec<Segment> {
    let duration_ms = duration_ms.filter(|d| d.is_finite() && *d > 0.0);

    // Padded keep windows, sorted and merged.
    let mut windows: Vec<(f64, f64)> = turns
        .iter()
        .filter(|t| t.start_ms.is_finite() && t.end_ms.is_finite())
        .map(|t| {
            let start = t.start_ms.min(t.end_ms);
            let end = t.start_ms.max(t.end_ms);
            let mut s = (start - PRE_TURN_MS).max(0.0);
            let mut e = end + POST_TURN_MS;
            if let Some(d) = duration_ms {
                s = s.min(d);
                e = e.min(d);
            }
            (s, e)
        })
        .collect();
    windows.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(windows.len());
    for (s, e) in windows {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }

    if merged.is_empty() {
        return vec![Segment {
            start_ms: 0.0,
            end_ms: duration_ms,
            kind: SegmentKind::RealTime,
        }];
    }

    // Walk the timeline: gaps between keep windows become skips when long
    // enough, otherwise they fold into real-time playback.
    let mut segments: Vec<Segment> = Vec::new();
    let mut cursor = 0.0;
    for (s, e) in &merged {
        let gap_kind = if s - cursor > MIN_SKIP_MS {
            SegmentKind::Skip
        } else {
            SegmentKind::RealTime
        };
        push(&mut segments, cursor, *s, gap_kind);
        push(&mut segments, *s, *e, SegmentKind::RealTime);
        cursor = *e;
    }
    match duration_ms {
        Some(d) => {
            let kind = if d - cursor > MIN_SKIP_MS {
                SegmentKind::Skip
            } else {
                SegmentKind::RealTime
            };
            push(&mut segments, cursor, d, kind);
        }
        None => {
            // Unknown length: play whatever follows the last window at real
            // speed rather than guess where the video ends.
            if let Some(last) = segments
                .last_mut()
                .filter(|last| last.kind == SegmentKind::RealTime)
            {
                last.end_ms = None;
            } else {
                segments.push(Segment {
                    start_ms: cursor,
                    end_ms: None,
                    kind: SegmentKind::RealTime,
                });
            }
        }
    }
    segments
}

/// Append a segment, folding consecutive real-time stretches into one.
fn push(segments: &mut Vec<Segment>, start: f64, end: f64, kind: SegmentKind) {
    if end <= start {
        return;
    }
    if let Some(last) = segments.last_mut() {
        if last.kind == SegmentKind::RealTime && kind == SegmentKind::RealTime {
            last.end_ms = Some(end);
            return;
        }
    }
    segments.push(Segment {
        start_ms: start,
        end_ms: Some(end),
        kind,
    });
}

/// Label drawn over a skipped stretch, such as `+18 s` or `+2.5 s`.
pub fn skip_label(skipped_ms: f64) -> String {
    let secs = skipped_ms / 1000.0;
    if secs < 9.95 {
        format!("+{secs:.1} s")
    } else {
        format!("+{:.0} s", secs.round())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(start_ms: f64, end_ms: f64) -> TurnSpan {
        TurnSpan { start_ms, end_ms }
    }

    fn real(start_ms: f64, end_ms: f64) -> Segment {
        Segment {
            start_ms,
            end_ms: Some(end_ms),
            kind: SegmentKind::RealTime,
        }
    }

    fn skip(start_ms: f64, end_ms: f64) -> Segment {
        Segment {
            start_ms,
            end_ms: Some(end_ms),
            kind: SegmentKind::Skip,
        }
    }

    #[test]
    fn idle_stretches_between_turns_become_skips() {
        // Two turns with long thinking pauses around them in a 20 s video.
        let segments = plan(
            &[turn(5000.0, 5200.0), turn(12000.0, 12400.0)],
            Some(20000.0),
        );
        assert_eq!(
            segments,
            vec![
                skip(0.0, 4700.0),
                real(4700.0, 6700.0),
                skip(6700.0, 11700.0),
                real(11700.0, 13900.0),
                skip(13900.0, 20000.0),
            ]
        );
        let skipped: f64 = segments.iter().filter_map(Segment::skipped_ms).sum();
        assert_eq!(skipped, 4700.0 + 5000.0 + 6100.0);
    }

    #[test]
    fn close_turns_and_short_gaps_play_at_real_speed() {
        // Windows overlap (merge), then a 600 ms gap stays real time.
        let segments = plan(
            &[
                turn(500.0, 600.0),
                turn(1000.0, 1200.0),
                turn(3600.0, 3700.0),
            ],
            Some(5200.0),
        );
        assert_eq!(segments, vec![real(0.0, 5200.0)]);
    }

    #[test]
    fn unknown_duration_plays_the_tail_at_real_speed() {
        let segments = plan(&[turn(5000.0, 5000.0)], None);
        assert_eq!(
            segments,
            vec![
                skip(0.0, 4700.0),
                Segment {
                    start_ms: 4700.0,
                    end_ms: None,
                    kind: SegmentKind::RealTime,
                },
            ]
        );
    }

    #[test]
    fn a_recording_without_turns_renders_unchanged() {
        assert_eq!(plan(&[], Some(9000.0)), vec![real(0.0, 9000.0)]);
    }

    #[test]
    fn turn_windows_are_clamped_to_the_video() {
        let segments = plan(&[turn(100.0, 9900.0)], Some(10000.0));
        assert_eq!(segments, vec![real(0.0, 10000.0)]);
    }

    #[test]
    fn labels_show_the_real_length() {
        assert_eq!(skip_label(2500.0), "+2.5 s");
        assert_eq!(skip_label(18_400.0), "+18 s");
    }

    #[test]
    fn labels_near_the_ten_second_boundary_never_show_a_redundant_decimal() {
        assert_eq!(skip_label(9000.0), "+9.0 s");
        assert_eq!(skip_label(9940.0), "+9.9 s");
        assert_eq!(skip_label(9950.0), "+10 s");
        assert_eq!(
            skip_label(9951.0),
            "+10 s",
            "9.951 rounds to 10.0 at one decimal place; the label must not show +10.0 s"
        );
        assert_eq!(skip_label(9999.0), "+10 s");
        assert_eq!(skip_label(10_000.0), "+10 s");
        assert_eq!(skip_label(10_499.0), "+10 s");
        assert_eq!(skip_label(10_500.0), "+11 s");
    }
}
