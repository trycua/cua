// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The ffmpeg half of desktop video: [`record`] paces a platform's own display
//! capture into one encoder, and [`Recorder`] owns such a subprocess from
//! spawn until its file is finished.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{VideoBackend, VideoMetadata};
use crate::image_utils::RgbaFrame;
use crate::process::ManagedChild;

/// A recorder that rejects its arguments or lacks a codec exits within this.
const STARTUP_PROBE: Duration = Duration::from_millis(1500);

/// How long a recorder may take to finish its file once told to stop. A
/// stalled desktop capture delays the end of its input, and a three-second
/// deadline killed encoders that went on to finalize (#3713). Stays well under
/// callers' tool-call timeouts.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// A recorder subprocess. Dropping one that has not finished kills it with
/// everything it started: the `ffmpeg` on PATH is often a package-manager shim
/// (Chocolatey) whose real encoder is a child process.
pub struct Recorder {
    name: &'static str,
    child: ManagedChild,
    /// Drains stderr, so a full pipe never blocks the recorder.
    stderr: Option<JoinHandle<Vec<u8>>>,
}

impl Recorder {
    pub fn spawn(name: &'static str, command: &mut Command) -> anyhow::Result<Self> {
        let mut child = ManagedChild::builder()
            .kill_with_owner()
            .reap_on_drop()
            .spawn(command.stdout(Stdio::null()).stderr(Stdio::piped()))
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => {
                    anyhow::anyhow!("{name} not found on PATH. Install {name} to record video.")
                }
                _ => anyhow::anyhow!("failed to start {name}: {error}"),
            })?;
        let stderr = child.take_stderr().map(|mut stderr| {
            std::thread::spawn(move || {
                let mut output = Vec::new();
                let _ = stderr.read_to_end(&mut output);
                output.split_off(output.len().saturating_sub(4096))
            })
        });
        Ok(Self {
            name,
            child,
            stderr,
        })
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Fail with the recorder's own message when it exits right away, so a
    /// recording never runs on without its video.
    pub fn probe(&mut self) -> anyhow::Result<()> {
        let deadline = Instant::now() + STARTUP_PROBE;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                let stderr = self.stderr_tail();
                anyhow::bail!("{} exited during startup ({status}): {stderr}", self.name);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    /// Wait for a recorder that was told to stop to finish its file.
    pub fn finish(mut self) -> anyhow::Result<()> {
        let deadline = Instant::now() + SHUTDOWN_TIMEOUT;
        let cause = loop {
            match self.child.try_wait()? {
                Some(status) if status.success() => return Ok(()),
                Some(status) => {
                    let cause = status
                        .code()
                        .map_or_else(|| status.to_string(), |code| format!("code {code}"));
                    break format!("exited with {cause}");
                }
                None if Instant::now() > deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break format!(
                        "shutdown timed out after {} ms",
                        SHUTDOWN_TIMEOUT.as_millis()
                    );
                }
                None => std::thread::sleep(Duration::from_millis(80)),
            }
        };
        let stderr = self.stderr_tail();
        anyhow::bail!("{} {cause}: {stderr}", self.name)
    }

    fn stderr_tail(&mut self) -> String {
        let tail = self.stderr.take().and_then(|thread| thread.join().ok());
        String::from_utf8_lossy(&tail.unwrap_or_default()).into_owned()
    }
}

/// Record what `source` captures, at up to `fps` frames a second, until the
/// returned backend stops.
///
/// ffmpeg stamps each frame with the time it arrives and fills the file to a
/// constant rate from those stamps. A capture or an encoder slower than `fps`
/// therefore costs distinct frames, never the video's length.
///
/// `source` is asked only once ffmpeg is found, so it may open a consent
/// dialog. Its first frame sets the video's size. While it fails, the video
/// holds the last frame; if it is still failing at the end, `stop` finishes the
/// file and reports why.
pub fn record(
    output_path: &Path,
    fps: u32,
    source: impl FnMut() -> anyhow::Result<RgbaFrame> + Send + 'static,
) -> anyhow::Result<Box<dyn VideoBackend>> {
    Ok(Box::new(Recording::start(output_path, fps, source)?))
}

struct Recording {
    recorder: Recorder,
    /// Resolves to the length of the video.
    pacer: JoinHandle<anyhow::Result<Duration>>,
    /// Dropped to end the pacer.
    stop: Sender<()>,
    output_path: PathBuf,
}

impl Recording {
    fn start(
        output_path: &Path,
        fps: u32,
        mut source: impl FnMut() -> anyhow::Result<RgbaFrame> + Send + 'static,
    ) -> anyhow::Result<Self> {
        let ffmpeg = find_ffmpeg().ok_or_else(|| {
            anyhow::anyhow!(
                "ffmpeg not found on PATH. Install with: \
                 winget install Gyan.FFmpeg (Windows) or \
                 apt install ffmpeg (Linux)."
            )
        })?;
        let first = source()?;
        first.dimensions()?;
        let mut command = Command::new(ffmpeg);
        command
            .args(["-y", "-hide_banner", "-loglevel", "error"])
            .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-video_size"])
            .arg(format!("{}x{}", first.width, first.height))
            // The input rate is only the resolution of the arrival stamps.
            .args(["-use_wallclock_as_timestamps", "1", "-framerate", "1000"])
            .args(["-i", "-", "-r", &fps.to_string()])
            // yuv420p needs even dimensions; pad rather than crop so the full
            // display stays in frame on odd resolutions (e.g. 1512×949 Win11).
            .args(["-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2"])
            .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "30"])
            .args(["-pix_fmt", "yuv420p", "-movflags", "+faststart"])
            .arg(output_path)
            .stdin(Stdio::piped());
        let mut recorder = Recorder::spawn("ffmpeg", &mut command)?;
        let stdin = recorder
            .child
            .take_stdin()
            .ok_or_else(|| anyhow::anyhow!("ffmpeg exposed no stdin"))?;
        let (stop, stopped) = mpsc::channel();
        let pacer = std::thread::spawn(move || pace(stdin, first, fps, source, stopped));
        recorder.probe()?;
        Ok(Self {
            recorder,
            pacer,
            stop,
            output_path: output_path.to_path_buf(),
        })
    }
}

impl VideoBackend for Recording {
    fn stop(self: Box<Self>) -> anyhow::Result<VideoMetadata> {
        drop(self.stop);
        // A pacer blocked on an encoder that stopped reading is released when
        // `finish` kills that encoder.
        let finished = self.recorder.finish();
        let captured = self
            .pacer
            .join()
            .map_err(|_| anyhow::anyhow!("the desktop video capture panicked"));
        finished?;
        Ok(VideoMetadata {
            path: self.output_path,
            duration_ms: captured??.as_millis() as u64,
            finalized: true,
        })
    }
}

/// Feed ffmpeg a frame on every tick of an `fps` clock that starts when it
/// takes the first one. Ticks missed by a slow capture are skipped, not
/// queued. Returning closes ffmpeg's input, which makes it finish the file.
fn pace(
    mut stdin: ChildStdin,
    first: RgbaFrame,
    fps: u32,
    mut source: impl FnMut() -> anyhow::Result<RgbaFrame>,
    stopped: Receiver<()>,
) -> anyhow::Result<Duration> {
    let (width, height) = (first.width, first.height);
    let period = Duration::from_secs(1) / fps;
    let mut pixels = first.into_rgba_bytes();
    let mut started = None;
    let mut length = period;
    let mut failure = None;
    // A failed write means ffmpeg exited; its status says why.
    while stdin.write_all(&pixels).is_ok() {
        let now = Instant::now();
        let elapsed = now.duration_since(*started.get_or_insert(now));
        length = elapsed + period;
        let into_tick = elapsed.as_nanos() % period.as_nanos();
        let wait = period - Duration::from_nanos(into_tick as u64);
        if stopped.recv_timeout(wait) != Err(RecvTimeoutError::Timeout) {
            break;
        }
        match source().and_then(|frame| {
            frame.dimensions()?;
            Ok(frame)
        }) {
            Ok(frame) => {
                pixels = on_canvas(frame, width, height);
                failure = None;
            }
            Err(error) => {
                if failure.is_none() {
                    tracing::warn!(target: "recording", %error, "desktop video frame failed; holding the last one");
                }
                failure = Some(error);
            }
        }
    }
    // Closed before `source`, whose own teardown may take a while.
    drop(stdin);
    match failure {
        Some(error) => anyhow::bail!("the desktop could no longer be captured: {error:#}"),
        None => Ok(length),
    }
}

/// `frame` at the size ffmpeg was started with, cropped or padded at the right
/// and bottom: a display can change size while it is recorded.
fn on_canvas(frame: RgbaFrame, width: u32, height: u32) -> Vec<u8> {
    if (frame.width, frame.height) == (width, height) {
        return frame.into_rgba_bytes();
    }
    let (to, from) = (width as usize * 4, frame.width as usize * 4);
    let mut canvas = vec![0; to * height as usize];
    for (to, from) in canvas
        .chunks_exact_mut(to)
        .zip(frame.into_rgba_bytes().chunks_exact(from))
    {
        let shared = to.len().min(from.len());
        to[..shared].copy_from_slice(&from[..shared]);
    }
    canvas
}

/// Locate `ffprobe` next to the resolved `ffmpeg`. Used by the recording
/// renderer to probe mp4 duration. ffprobe ships next to ffmpeg in every
/// distro I've seen.
pub fn find_ffprobe() -> Option<PathBuf> {
    let ffmpeg = find_ffmpeg()?;
    if ffmpeg
        .parent()
        .map(|p| p.as_os_str().is_empty())
        .unwrap_or(true)
    {
        return Some(PathBuf::from("ffprobe"));
    }
    let mut p = ffmpeg.clone();
    p.set_file_name(if cfg!(target_os = "windows") {
        "ffprobe.exe"
    } else {
        "ffprobe"
    });
    if p.exists() {
        Some(p)
    } else {
        None
    }
}

/// Locate `ffmpeg`, preferring PATH and falling back to the winget install
/// location on Windows. Shared by every subprocess-encoding video backend.
pub fn find_ffmpeg() -> Option<PathBuf> {
    if Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        return Some(PathBuf::from("ffmpeg"));
    }

    #[cfg(target_os = "windows")]
    {
        if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
            let pkg_root = PathBuf::from(local_appdata).join("Microsoft/WinGet/Packages");
            if let Ok(entries) = std::fs::read_dir(&pkg_root) {
                for e in entries.flatten() {
                    let name = e.file_name();
                    if name.to_string_lossy().starts_with("Gyan.FFmpeg") {
                        if let Ok(sub_entries) = std::fs::read_dir(e.path()) {
                            for sub in sub_entries.flatten() {
                                let cand = sub.path().join("bin").join("ffmpeg.exe");
                                if cand.exists() {
                                    return Some(cand);
                                }
                            }
                        }
                    }
                }
            }
        }
        for p in &[
            "C:/ProgramData/chocolatey/bin/ffmpeg.exe",
            "C:/tools/ffmpeg/bin/ffmpeg.exe",
        ] {
            let pb = PathBuf::from(p);
            if pb.exists() {
                return Some(pb);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        for p in &[
            "/usr/bin/ffmpeg",
            "/usr/local/bin/ffmpeg",
            "/snap/bin/ffmpeg",
        ] {
            let pb = PathBuf::from(p);
            if pb.exists() {
                return Some(pb);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        // macOS records without ffmpeg, but `recording::render` still uses it
        // on finished recordings when it is installed.
        for p in &[
            "/opt/homebrew/bin/ffmpeg",
            "/usr/local/bin/ffmpeg",
            "/usr/bin/ffmpeg",
        ] {
            let pb = PathBuf::from(p);
            if pb.exists() {
                return Some(pb);
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resized_desktop_is_cropped_or_padded_to_the_canvas() {
        let pixels = |frame: RgbaFrame, width, height| -> Vec<u8> {
            let canvas = on_canvas(frame, width, height);
            canvas.chunks_exact(4).map(|pixel| pixel[0]).collect()
        };
        let desktop = RgbaFrame {
            width: 2,
            height: 2,
            format: Default::default(),
            pixels: [1, 2, 3, 4].into_iter().flat_map(|p| [p; 4]).collect(),
        };
        assert_eq!(pixels(desktop.clone(), 2, 2), [1, 2, 3, 4]);
        assert_eq!(pixels(desktop.clone(), 3, 1), [1, 2, 0]);
        assert_eq!(pixels(desktop, 1, 3), [1, 3, 0]);
    }

    /// These run the real encoder. CI's Linux lane installs it.
    #[cfg(target_os = "linux")]
    mod with_ffmpeg {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        fn frame(width: u32, height: u32, shade: u8) -> RgbaFrame {
            RgbaFrame {
                width,
                height,
                format: Default::default(),
                pixels: vec![shade; width as usize * height as usize * 4],
            }
        }

        /// `None`, which skips the test, on a host without ffmpeg.
        fn output() -> Option<(tempfile::TempDir, PathBuf)> {
            if find_ffprobe().is_none() || find_ffmpeg().is_none() {
                eprintln!("skipping: ffmpeg and ffprobe are not installed");
                return None;
            }
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("recording.mp4");
            Some((directory, path))
        }

        /// Width, height, frames and seconds.
        fn probe_video(path: &Path) -> (u32, u32, usize, f64) {
            let output = Command::new(find_ffprobe().unwrap())
                .args(["-v", "error", "-count_frames", "-of", "csv=p=0"])
                .args([
                    "-show_entries",
                    "stream=width,height,duration,nb_read_frames",
                ])
                .arg(path)
                .output()
                .unwrap();
            let line = String::from_utf8(output.stdout).unwrap();
            let fields: Vec<&str> = line.trim().split(',').collect();
            (
                fields[0].parse().unwrap(),
                fields[1].parse().unwrap(),
                fields[3].parse().unwrap(),
                fields[2].parse().unwrap(),
            )
        }

        #[test]
        fn a_healthy_encoder_receives_every_paced_frame_at_desktop_resolution() {
            let Some((_directory, path)) = output() else {
                return;
            };
            let captured = Arc::new(AtomicUsize::new(0));
            let counter = captured.clone();
            let video = record(&path, 10, move || {
                let shade = counter.fetch_add(1, Ordering::SeqCst) as u8;
                Ok(frame(1920, 1200, shade))
            })
            .unwrap();
            std::thread::sleep(Duration::from_millis(1500));
            let metadata = video.stop().unwrap();

            let captured = captured.load(Ordering::SeqCst);
            let (width, height, frames, seconds) = probe_video(&path);
            assert_eq!((width, height), (1920, 1200));
            assert!(captured >= 15, "{captured} frames in 3 s");
            assert!(frames + 1 >= captured, "{frames} of {captured} frames");
            let reported = metadata.duration_ms as f64 / 1000.0;
            assert!(
                (seconds - reported).abs() < 0.5,
                "{seconds} s, not {reported}"
            );
        }

        #[test]
        fn a_slow_capture_costs_frames_and_not_length() {
            let Some((_directory, path)) = output() else {
                return;
            };
            let captured = Arc::new(AtomicUsize::new(0));
            let counter = captured.clone();
            let video = record(&path, 30, move || {
                std::thread::sleep(Duration::from_millis(200));
                let shade = counter.fetch_add(1, Ordering::SeqCst) as u8;
                // Odd, so the encoder has to pad it.
                Ok(frame(151, 95, shade))
            })
            .unwrap();
            std::thread::sleep(Duration::from_millis(500));
            let metadata = video.stop().unwrap();

            let captured = captured.load(Ordering::SeqCst);
            let (width, height, frames, seconds) = probe_video(&path);
            assert_eq!((width, height), (152, 96));
            assert!(
                captured < 20 && frames > 2 * captured,
                "{frames}/{captured}"
            );
            let reported = metadata.duration_ms as f64 / 1000.0;
            assert!(
                (seconds - reported).abs() < 0.5,
                "{seconds} s, not {reported}"
            );
        }

        /// A desktop that is still gone at the end would otherwise leave a
        /// healthy-looking video of its last frame.
        #[test]
        fn only_a_capture_still_failing_at_the_end_fails_the_video() {
            for (failing, expected) in [(2..5, None), (5..usize::MAX, Some("screen is gone"))] {
                let Some((_directory, path)) = output() else {
                    return;
                };
                let mut turn = 0;
                let video = record(&path, 10, move || {
                    turn += 1;
                    anyhow::ensure!(!failing.contains(&turn), "screen is gone");
                    Ok(frame(64, 48, turn as u8))
                })
                .unwrap();
                let error = video.stop().err().map(|error| error.to_string());
                match expected {
                    Some(why) => assert!(error.unwrap().contains(why)),
                    None => assert_eq!(error, None),
                }
                // Playable either way.
                assert!(probe_video(&path).2 > 0);
            }
        }

        #[test]
        fn a_wedged_encoder_is_killed_and_reported() {
            let Some((_directory, path)) = output() else {
                return;
            };
            let recording = Recording::start(&path, 30, || Ok(frame(640, 480, 0))).unwrap();
            let encoder = recording.recorder.id();
            // SAFETY: plain libc calls on this test's own child.
            assert_eq!(unsafe { libc::kill(encoder as i32, libc::SIGSTOP) }, 0);
            // Long enough for the pacer to block on the full pipe.
            std::thread::sleep(Duration::from_millis(300));

            let started = Instant::now();
            let error = Box::new(recording).stop().unwrap_err().to_string();

            assert!(error.contains("ffmpeg shutdown timed out"), "{error}");
            assert!(started.elapsed() < SHUTDOWN_TIMEOUT + Duration::from_secs(3));
            assert_ne!(unsafe { libc::kill(encoder as i32, 0) }, 0, "not reaped");
        }
    }
}
