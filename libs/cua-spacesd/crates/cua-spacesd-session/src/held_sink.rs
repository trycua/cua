// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

use std::sync::{Arc, Mutex, PoisonError};

use cua_spacesd_provider_api::{CaptureEvent, CaptureSink, PixelFormat};

/// The sink of a capture that is to replace a running one: it keeps what the
/// new capture sends until [`HeldSink::release`].
///
/// Whether the new capture starts is known only once the provider returns, and
/// until then the running one is the session's: a frame or a close it reports
/// meanwhile is not repeated. So it stays live, and the new one waits.
pub(crate) struct HeldSink<S> {
    sink: S,
    /// `None` once released.
    held: Mutex<Option<Vec<CaptureEvent>>>,
}

impl<S: CaptureSink> HeldSink<S> {
    pub(crate) fn new(sink: S) -> Arc<Self> {
        Arc::new(Self {
            sink,
            held: Mutex::new(Some(Vec::new())),
        })
    }

    pub(crate) fn sink(&self) -> &S {
        &self.sink
    }

    /// Delivers what was kept, in order, and everything after it directly.
    ///
    /// Nothing is delivered under the lock: a close stops the capture, which
    /// waits for its callbacks, and those take the lock.
    pub(crate) fn release(&self) {
        loop {
            let events = {
                let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
                match held.as_mut() {
                    Some(events) if !events.is_empty() => std::mem::take(events),
                    _ => {
                        *held = None;
                        return;
                    }
                }
            };
            for event in events {
                self.sink.on_event(event);
            }
        }
    }
}

impl<S: CaptureSink> CaptureSink for HeldSink<S> {
    fn on_event(&self, event: CaptureEvent) {
        {
            let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(events) = held.as_mut() {
                // A picture that stands on its own replaces the frames before
                // it, so raw frames do not pile up.
                if matches!(&event, CaptureEvent::Frame(frame)
                    if frame.keyframe || frame.format != PixelFormat::H264AnnexB)
                {
                    events.retain(|event| !matches!(event, CaptureEvent::Frame(_)));
                }
                events.push(event);
                return;
            }
        }
        self.sink.on_event(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_spacesd_provider_api::OwnedFrame;

    #[derive(Default)]
    struct Seen(Mutex<Vec<String>>);

    impl CaptureSink for Seen {
        fn on_event(&self, event: CaptureEvent) {
            self.0.lock().unwrap().push(match event {
                CaptureEvent::Frame(frame) => format!("frame {}", frame.capture_timestamp_us),
                CaptureEvent::TitleChanged(title) => title,
                other => format!("{other:?}"),
            });
        }
    }

    fn frame(timestamp: u64, format: PixelFormat, keyframe: bool) -> CaptureEvent {
        CaptureEvent::Frame(OwnedFrame {
            bytes: Arc::from([0u8].as_slice()),
            format,
            width_px: 1,
            height_px: 1,
            bytes_per_row: None,
            capture_timestamp_us: timestamp,
            encode_duration_us: None,
            codec_epoch: 1,
            keyframe,
        })
    }

    #[test]
    fn events_wait_for_the_release_and_keep_their_order() {
        let sink = HeldSink::new(Seen::default());
        sink.on_event(frame(1, PixelFormat::H264AnnexB, true));
        sink.on_event(frame(2, PixelFormat::H264AnnexB, false));
        sink.on_event(CaptureEvent::TitleChanged("title".into()));
        sink.on_event(frame(3, PixelFormat::H264AnnexB, true));
        sink.on_event(frame(4, PixelFormat::H264AnnexB, false));
        assert!(sink.sink().0.lock().unwrap().is_empty());
        sink.release();
        sink.on_event(CaptureEvent::Closed);
        assert_eq!(
            *sink.sink().0.lock().unwrap(),
            ["title", "frame 3", "frame 4", "Closed"]
        );
    }

    #[test]
    fn only_the_newest_raw_frame_is_kept() {
        let sink = HeldSink::new(Seen::default());
        for timestamp in 0..100 {
            sink.on_event(frame(timestamp, PixelFormat::Bgra8, false));
        }
        assert_eq!(sink.held.lock().unwrap().as_ref().unwrap().len(), 1);
        sink.release();
        assert_eq!(*sink.sink().0.lock().unwrap(), ["frame 99"]);
    }
}
