// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Zoom-on-click renderer. Reads a recording directory produced by
//! `start_recording`, builds an ffmpeg filter graph that applies the
//! zoom curve from `zoom`, and writes a new MP4.
//!
//! Cross-platform by construction: the only OS dep is the ffmpeg
//! subprocess, which is already cross-platform.
//!
//! Reference: `libs/cua-driver/swift/Sources/CuaDriverCore/Recording/Render/RecordingRenderer.swift`
//!
//! ## The filter graph
//!
//! The zoom is one `zoompan` filter whose `z`, `x` and `y` expressions pick
//! the zoom region at the frame's time. A recording has a region for every
//! group of clicks, so nothing here may grow with the recording except the
//! graph file: ffmpeg refuses an expression nested about 100 levels deep, and
//! an OS limits the length of an argument (to 32,767 characters for the whole
//! command line on Windows). The expressions therefore search the regions by
//! halves, and the graph always reaches ffmpeg as a file.
//!
//! The graph ends in `pad=ceil(iw/2)*2:ceil(ih/2)*2,format=yuv420p` for codec
//! compatibility.
//!
//! ## Fast-forward
//!
//! With `fast_forward`, the zoomed stream is cut into the segments that
//! [`super::fast_forward::plan`] returns: each recorded turn and
//! its settle window play at real speed, and each idle stretch is retimed to
//! a fixed short length with a `+N s` label giving its real duration. The
//! cut happens after zoompan, so zoom timing still reads source time.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::fast_forward::{self, Segment, SegmentKind};
use super::loader::{load, LoadError};
use super::video::ffmpeg::{find_ffmpeg, find_ffprobe};
use super::zoom::{generate_zoom_regions, ZoomRegion};

/// Default zoom magnification.
const DEFAULT_ZOOM_SCALE: f64 = 2.0;

#[derive(Debug, Clone)]
pub struct RenderOptions {
    /// Skip the zoom curve and re-encode the input as-is. Useful as a
    /// baseline (same resolution, same duration, no visual change) to
    /// verify the reader/writer pipeline independent of the zoom math.
    pub no_zoom: bool,
    /// Zoom scale at the peak of each region. `2.0` is 2× magnification.
    pub default_scale: f64,
    /// Play idle time between recorded turns fast, labelled with how long
    /// it really took. Off by default.
    pub fast_forward: bool,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            no_zoom: false,
            default_scale: DEFAULT_ZOOM_SCALE,
            fast_forward: false,
        }
    }
}

#[derive(Debug)]
pub struct RenderResult {
    pub output_path: PathBuf,
    pub input_duration_ms: f64,
    pub zoom_region_count: usize,
    /// Idle stretches fast-forwarded (0 unless `fast_forward`).
    pub skipped_count: usize,
    /// Real length of all fast-forwarded stretches, in ms.
    pub skipped_ms: f64,
    /// False when stretches were skipped but this ffmpeg has no `drawtext`
    /// filter, so the `+N s` labels could not be drawn.
    pub skip_labels_drawn: bool,
}

/// Render a recording directory at `input_dir` into a polished mp4 at
/// `output_path`, which must not be the recording's own video.
pub fn render(
    input_dir: &Path,
    output_path: &Path,
    opts: &RenderOptions,
) -> anyhow::Result<RenderResult> {
    let traj =
        load(input_dir).map_err(|e: LoadError| anyhow::anyhow!("load {input_dir:?}: {e}"))?;
    // ffmpeg compares only the spelling of the two paths. Under another
    // spelling it would empty the source while still reading it.
    if is_same_file(&traj.metadata.video_path, output_path) {
        anyhow::bail!(
            "{} is the recording's own video; choose another output path",
            output_path.display()
        );
    }
    let ffmpeg = find_ffmpeg().ok_or_else(|| {
        anyhow::anyhow!(
            "ffmpeg not found on PATH. Install with: \
             winget install Gyan.FFmpeg (Windows), \
             brew install ffmpeg (macOS), \
             or apt install ffmpeg (Linux)."
        )
    })?;

    let in_dur = probe_duration_ms(&traj.metadata.video_path).unwrap_or(0.0);

    let regions = if opts.no_zoom {
        Vec::new()
    } else {
        generate_zoom_regions(&traj.clicks, opts.default_scale)
    };

    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }

    // Zoom stage, on the source timeline. Empty when there is no zoom.
    let zoom_chain = if regions.is_empty() {
        String::new()
    } else {
        // **Per-frame** smooth zoom via the `zoompan` filter. Earlier
        // attempts using `crop`'s `w`/`h` expressions silently failed
        // because the `crop` filter evaluates w/h **once at init** —
        // only x/y are evaluated per frame. zoompan was designed for
        // this exact use case (Ken Burns-style zoom): its `z`, `x`, `y`
        // expressions all evaluate every output frame.
        //
        // Knobs:
        //   - z (zoom factor): expression from `build_zoom_expression`
        //   - x, y (top-left of source crop window in input coords):
        //         expressions from `build_xy_expressions`
        //   - d=1: produce one output frame per input frame (zoompan's
        //         default is 90 which is a slideshow assumption)
        //   - fps=30: target frame rate, which `zoomed_source` gives the
        //         input too
        //   - s=WxH: output size matches input
        let video_w = traj.metadata.video_width as f64;
        let video_h = traj.metadata.video_height as f64;
        let (zoom_expr, x_expr, y_expr) = build_zoompan_expressions(
            &regions,
            video_w,
            video_h,
            traj.metadata.display_scale_factor,
        );
        let expr_dump = input_dir.join("render.expression.txt");
        let _ = std::fs::write(
            &expr_dump,
            format!("z:\n{zoom_expr}\n\nx:\n{x_expr}\n\ny:\n{y_expr}\n"),
        );
        format!(
            "zoompan=z='{z}':x='{x}':y='{y}':d=1:s={w}x{h}:fps=30",
            z = zoom_expr,
            x = x_expr,
            y = y_expr,
            w = traj.metadata.video_width,
            h = traj.metadata.video_height,
        )
    };

    let segments = if opts.fast_forward {
        fast_forward::plan(&traj.turn_spans, (in_dur > 0.0).then_some(in_dur))
    } else {
        Vec::new()
    };
    let skips: Vec<f64> = segments.iter().filter_map(Segment::skipped_ms).collect();
    let draw_labels = !skips.is_empty() && has_filter(&ffmpeg, "drawtext");
    // Without skips the stream keeps its timeline, so one chain does.
    // Fast-forward needs a graph that splits and rejoins it.
    let graph = if skips.is_empty() {
        build_zoom_graph(&zoom_chain)
    } else {
        build_fast_forward_graph(
            &zoom_chain,
            &segments,
            draw_labels.then_some(traj.metadata.video_height),
        )
    };
    let mut graph_file = tempfile::Builder::new()
        .prefix("cua-render-")
        .suffix(".filtergraph")
        .tempfile()
        .map_err(|e| anyhow::anyhow!("create filter graph file: {e}"))?;
    std::io::Write::write_all(&mut graph_file, graph.as_bytes())
        .map_err(|e| anyhow::anyhow!("write filter graph file: {e}"))?;

    // Build ffmpeg command.
    let mut cmd = Command::new(&ffmpeg);
    cmd.arg("-y")
        .arg("-loglevel")
        .arg("error")
        .arg("-i")
        .arg(&traj.metadata.video_path)
        .arg(filter_script_flag(&ffmpeg))
        .arg(graph_file.path())
        .args(["-map", "[out]"]);
    if !skips.is_empty() {
        // Constant 30 fps is set on the output, not by an `fps` filter
        // after concat: ffmpeg before 4.3 ends that filter at the
        // unscaled end and repeats the last frame up to the source length.
        cmd.args(["-r", "30"]);
    }
    cmd.arg("-c:v")
        .arg("libx264")
        .arg("-preset")
        .arg("medium") // medium is fine for off-line render
        .arg("-pix_fmt")
        .arg("yuv420p")
        .arg("-movflags")
        .arg("+faststart")
        .arg(output_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let out = cmd
        .output()
        .map_err(|e| anyhow::anyhow!("spawn ffmpeg: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("ffmpeg failed (exit {}): {stderr}", out.status);
    }

    Ok(RenderResult {
        output_path: output_path.to_owned(),
        input_duration_ms: in_dur,
        zoom_region_count: regions.len(),
        skipped_count: skips.len(),
        skipped_ms: skips.iter().sum(),
        skip_labels_drawn: skips.is_empty() || draw_labels,
    })
}

/// Whether both paths lead to one existing file, however they are spelled and
/// through any link.
fn is_same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    let identity = |path: &Path| {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).map(|file| (file.dev(), file.ino()))
    };
    #[cfg(not(unix))]
    let identity = |path: &Path| std::fs::canonicalize(path);
    matches!((identity(a), identity(b)), (Ok(a), Ok(b)) if a == b)
}

/// Makes the frame size even, as the codec needs, and ends every graph.
const GRAPH_TAIL: &str = "pad=ceil(iw/2)*2:ceil(ih/2)*2,format=yuv420p[out]";

/// The start of a graph: the source video, zoomed when there is a zoom chain.
///
/// zoompan emits one frame at its own fixed rate for every input frame, so
/// the recording has to be at that rate going in. Otherwise a recording that
/// holds frames only for screen changes (ScreenCaptureKit) plays too fast, and
/// the zooms miss their clicks.
fn zoomed_source(zoom_chain: &str) -> String {
    if zoom_chain.is_empty() {
        "[0:v]".to_owned()
    } else {
        format!("[0:v]fps=30,{zoom_chain},")
    }
}

/// Build the filter graph that (optionally) zooms the stream and leaves its
/// timeline alone.
fn build_zoom_graph(zoom_chain: &str) -> String {
    format!("{}{GRAPH_TAIL}", zoomed_source(zoom_chain))
}

/// Build the filter graph that cuts the (optionally zoomed) stream into
/// `segments`, retimes each skipped stretch to `SKIP_OUTPUT_MS`, and joins
/// them back together. `label_height` is the video height when `+N s`
/// labels should be drawn, `None` to leave them out.
///
/// The stream is set to a constant 30 fps with a microsecond time base
/// before the split. Without that, frames out of zoompan keep durations
/// that `setpts` does not rescale, and frame-rate conversion pads the
/// output to the unscaled end. The caller sets the output rate with `-r`.
fn build_fast_forward_graph(
    zoom_chain: &str,
    segments: &[Segment],
    label_height: Option<u32>,
) -> String {
    let n = segments.len();
    let mut graph = zoomed_source(zoom_chain);
    graph.push_str(&format!("fps=30,settb=AVTB,split={n}"));
    for i in 0..n {
        graph.push_str(&format!("[s{i}]"));
    }
    graph.push(';');
    for (i, seg) in segments.iter().enumerate() {
        let start_s = seg.start_ms / 1000.0;
        let trim = match seg.end_ms {
            Some(end) => format!("trim=start={start_s}:end={}", end / 1000.0),
            None => format!("trim=start={start_s}"),
        };
        let retime = match (seg.kind, seg.skipped_ms()) {
            (SegmentKind::Skip, Some(len)) if len > 0.0 => {
                let factor = fast_forward::SKIP_OUTPUT_MS / len;
                let mut f = format!("setpts=(PTS-STARTPTS)*{factor}");
                if let Some(h) = label_height {
                    let size = if h > 0 { (h / 14).max(16) } else { 32 };
                    f.push_str(&format!(
                        ",drawtext=text='{label}':fontsize={size}:fontcolor=white:\
                         box=1:boxcolor=black@0.6:boxborderw={pad}:\
                         x=(w-tw)/2:y=h-th-{margin}",
                        label = fast_forward::skip_label(len),
                        pad = size / 3,
                        margin = size * 2,
                    ));
                }
                f
            }
            _ => "setpts=PTS-STARTPTS".to_string(),
        };
        graph.push_str(&format!("[s{i}]{trim},{retime}[v{i}];"));
    }
    for i in 0..n {
        graph.push_str(&format!("[v{i}]"));
    }
    graph.push_str(&format!("concat=n={n}:v=1:a=0,{GRAPH_TAIL}"));
    graph
}

/// The option that reads a filter graph from a file. ffmpeg 7 added
/// `-/filter_complex <file>`, and later releases dropped the older
/// `-filter_complex_script <file>`, which is all that ffmpeg 6 and earlier
/// understand.
fn filter_script_flag(ffmpeg: &Path) -> &'static str {
    let version = Command::new(ffmpeg)
        .arg("-version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default();
    match ffmpeg_major_version(&version) {
        Some(major) if major < 7 => "-filter_complex_script",
        _ => "-/filter_complex",
    }
}

/// Major version from `ffmpeg -version` output, such as `6` from
/// `ffmpeg version 6.1.1-3ubuntu5` or `9` from `ffmpeg version n9.0.2-…`.
/// `None` for builds from git (`N-12345-g…`), which are current.
fn ffmpeg_major_version(version_output: &str) -> Option<u32> {
    let token = version_output.split_whitespace().nth(2)?;
    let digits: String = token
        .trim_start_matches('n')
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Whether this ffmpeg build has the named filter (`drawtext` needs
/// libfreetype, which minimal builds leave out).
fn has_filter(ffmpeg: &Path, name: &str) -> bool {
    let Ok(out) = Command::new(ffmpeg)
        .args(["-hide_banner", "-filters"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|line| line.split_whitespace().nth(1) == Some(name))
}

/// Build the three `zoompan` expressions (`z`, `x`, `y`) that drive
/// smooth per-frame zoom. zoompan's `time` variable is seconds-since-
/// stream-start; per-region branches use it the same way as the old
/// crop-expression approach.
///
/// Per-region math (in seconds — `time` is the stream-presentation
/// timestamp in seconds; we use `time` because zoompan's `t` variable
/// is overloaded):
///
/// ```text
///   in_t     = clip((time - START)/ZOOM_IN_SEC,  0, 1)
///   out_t    = clip((END - time)/ZOOM_OUT_SEC,   0, 1)
///   phase    = (during zoom-in) in_t → (during hold) 1 → (during zoom-out) out_t
///   ease     = 1 - (1-phase)^5         // quintic ease-out
///   z        = 1 + ease * (SCALE - 1)  // zoompan zoom factor
///   x        = clip(focus_x - iw/(2*z),  0, iw - iw/z)
///   y        = clip(focus_y - ih/(2*z),  0, ih - ih/z)
/// ```
///
/// zoompan semantics: `z` is the zoom factor (1 = no zoom, 2 = 2×),
/// `x` / `y` are the top-left of the source crop window in INPUT
/// coords, source crop size is `iw/z`-by-`ih/z`. Output is always
/// `s=WxH` (set in the filter args).
///
/// `regions` are in time order and do not overlap, as
/// [`generate_zoom_regions`] returns them. Outside all of them the zoom is 1,
/// anchored at the origin.
fn build_zoompan_expressions(
    regions: &[ZoomRegion],
    video_w: f64,
    video_h: f64,
    points_to_pixels: f64,
) -> (String, String, String) {
    let (mut z, mut x, mut y) = (Vec::new(), Vec::new(), Vec::new());
    for region in regions {
        let start_s = region.start_ms / 1000.0;
        let end_s = region.end_ms / 1000.0;
        let (zoom_in_ms, zoom_out_ms) = region.effective_durations();
        let zoom_in_s = (zoom_in_ms / 1000.0).max(1e-3);
        let zoom_out_s = (zoom_out_ms / 1000.0).max(1e-3);
        let in_end_s = start_s + zoom_in_s;
        let out_start_s = end_s - zoom_out_s;

        // Focus in pixels.
        let fx_px = region.focus_x * points_to_pixels;
        let fy_px = region.focus_y * points_to_pixels;
        let peak_scale = region.scale;

        // Phase + ease + scale_at_t expressed in zoompan's `time` var.
        let in_t = format!("max(0,min(1,(time-{start_s})/{zoom_in_s}))");
        let out_t = format!("max(0,min(1,({end_s}-time)/{zoom_out_s}))");
        let phase = format!("if(lt(time,{in_end_s}),{in_t},if(gt(time,{out_start_s}),{out_t},1))");
        let ease = format!("(1-pow(1-({phase}),5))");
        let region_z = format!("(1+{ease}*({peak_scale}-1))");
        // x = clip(focus - iw/(2*z), 0, iw - iw/z)
        let region_x =
            format!("max(0,min({video_w}-{video_w}/{region_z},{fx_px}-{video_w}/(2*{region_z})))");
        let region_y =
            format!("max(0,min({video_h}-{video_h}/{region_z},{fy_px}-{video_h}/(2*{region_z})))");

        let within = |value: &str, outside: &str| {
            let expr = format!("if(between(time,{start_s},{end_s}),{value},{outside})");
            (start_s, expr)
        };
        z.push(within(&region_z, "1"));
        x.push(within(&region_x, "0"));
        y.push(within(&region_y, "0"));
    }

    (
        select_by_time(&z).unwrap_or_else(|| "1".into()),
        select_by_time(&x).unwrap_or_else(|| "0".into()),
        select_by_time(&y).unwrap_or_else(|| "0".into()),
    )
}

/// Join `(start_s, expression)` branches, in time order, into one expression
/// that evaluates the last branch started by `time`, or the first before any
/// has. Halving the branches at each `if` keeps the nesting logarithmic.
/// `None` without branches.
fn select_by_time(branches: &[(f64, String)]) -> Option<String> {
    if let [(_, only)] = branches {
        return Some(only.clone());
    }
    let (earlier, later) = branches.split_at(branches.len() / 2);
    let (start_s, _) = later.first()?;
    let (earlier, later) = (select_by_time(earlier)?, select_by_time(later)?);
    Some(format!("if(lt(time,{start_s}),{earlier},{later})"))
}

/// Use ffprobe to get the input video duration in ms. Falls back to 0
/// when ffprobe isn't available; the renderer still produces output
/// but fast-forward plays whatever follows the last turn at real speed.
fn probe_duration_ms(video_path: &Path) -> Option<f64> {
    let ffprobe = find_ffprobe()?;
    let out = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(video_path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let secs: f64 = s.trim().parse().ok()?;
    Some(secs * 1000.0)
}

#[cfg(test)]
mod tests {
    use super::super::zoom::ClickEvent;
    use super::fast_forward::{plan, TurnSpan};
    use super::*;

    #[test]
    fn fast_forward_graph_retimes_and_labels_each_skip() {
        let segments = plan(
            &[TurnSpan {
                start_ms: 5000.0,
                end_ms: 5200.0,
            }],
            Some(20000.0),
        );
        let graph = build_fast_forward_graph("zoompan=z='1'", &segments, Some(720));
        assert_eq!(
            graph,
            "[0:v]fps=30,zoompan=z='1',fps=30,settb=AVTB,split=3[s0][s1][s2];\
             [s0]trim=start=0:end=4.7,setpts=(PTS-STARTPTS)*0.1276595744680851,\
             drawtext=text='+4.7 s':fontsize=51:fontcolor=white:box=1:boxcolor=black@0.6:\
             boxborderw=17:x=(w-tw)/2:y=h-th-102[v0];\
             [s1]trim=start=4.7:end=6.7,setpts=PTS-STARTPTS[v1];\
             [s2]trim=start=6.7:end=20,setpts=(PTS-STARTPTS)*0.045112781954887216,\
             drawtext=text='+13 s':fontsize=51:fontcolor=white:box=1:boxcolor=black@0.6:\
             boxborderw=17:x=(w-tw)/2:y=h-th-102[v2];\
             [v0][v1][v2]concat=n=3:v=1:a=0,pad=ceil(iw/2)*2:ceil(ih/2)*2,format=yuv420p[out]"
        );
    }

    #[test]
    fn graph_file_flag_follows_the_ffmpeg_version() {
        assert_eq!(
            ffmpeg_major_version("ffmpeg version 6.1.1-3ubuntu5 Copyright (c) 2000-2023"),
            Some(6)
        );
        assert_eq!(
            ffmpeg_major_version("ffmpeg version n9.0.2-17-g2a571b6068-20260930 Copyright"),
            Some(9)
        );
        assert_eq!(
            ffmpeg_major_version("ffmpeg version 7.0.2-static https://example"),
            Some(7)
        );
        assert_eq!(
            ffmpeg_major_version("ffmpeg version N-118000-g1234abcd Copyright"),
            None
        );
    }

    #[test]
    fn fast_forward_graph_without_drawtext_still_retimes() {
        let segments = plan(
            &[TurnSpan {
                start_ms: 5000.0,
                end_ms: 5200.0,
            }],
            None,
        );
        let graph = build_fast_forward_graph("", &segments, None);
        assert_eq!(
            graph,
            "[0:v]fps=30,settb=AVTB,split=2[s0][s1];\
             [s0]trim=start=0:end=4.7,setpts=(PTS-STARTPTS)*0.1276595744680851[v0];\
             [s1]trim=start=4.7,setpts=PTS-STARTPTS[v1];\
             [v0][v1]concat=n=2:v=1:a=0,pad=ceil(iw/2)*2:ceil(ih/2)*2,format=yuv420p[out]"
        );
    }

    /// Clicks far enough apart that each has its own zoom region.
    fn separate_clicks(count: u32) -> Vec<ClickEvent> {
        (0..count)
            .map(|i| ClickEvent {
                t_ms: 2000.0 + 4000.0 * f64::from(i),
                x: f64::from(i % 160),
                y: f64::from(i % 120),
            })
            .collect()
    }

    fn nesting(expression: &str) -> usize {
        let (mut depth, mut deepest) = (0_usize, 0);
        for byte in expression.bytes() {
            match byte {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {}
            }
            deepest = deepest.max(depth);
        }
        assert_eq!(depth, 0, "unbalanced: {expression}");
        deepest
    }

    #[test]
    fn zoom_expressions_stay_shallow_however_many_clicks_there_are() {
        for count in [1, 2, 3, 100, 5000] {
            let regions = generate_zoom_regions(&separate_clicks(count), 2.0);
            assert_eq!(regions.len(), count as usize);
            let (z, x, y) = build_zoompan_expressions(&regions, 160.0, 120.0, 1.0);
            for expression in [z, x, y] {
                // ffmpeg stops at 100.
                let depth = nesting(&expression);
                assert!(depth < 40, "{count} clicks nest {depth} deep");
            }
        }
    }

    #[test]
    fn branches_are_searched_by_halves() {
        let branches: Vec<_> = (0..5).map(|i| (f64::from(i), format!("b{i}"))).collect();
        assert_eq!(select_by_time(&branches[..0]), None);
        assert_eq!(select_by_time(&branches[..1]).unwrap(), "b0");
        assert_eq!(
            select_by_time(&branches).unwrap(),
            "if(lt(time,2),if(lt(time,1),b0,b1),if(lt(time,3),b2,if(lt(time,4),b3,b4)))"
        );
    }

    #[test]
    fn only_a_zoomed_graph_changes_the_frame_rate() {
        assert_eq!(
            build_zoom_graph("zoompan=z='1'"),
            "[0:v]fps=30,zoompan=z='1',pad=ceil(iw/2)*2:ceil(ih/2)*2,format=yuv420p[out]"
        );
        assert_eq!(
            build_zoom_graph(""),
            "[0:v]pad=ceil(iw/2)*2:ceil(ih/2)*2,format=yuv420p[out]"
        );
    }

    /// Runs the real ffmpeg. ScreenCaptureKit records no frames while the
    /// screen is still, and a recording can also be faster than 30 fps.
    #[test]
    fn a_zoomed_recording_keeps_its_length_at_any_frame_rate() {
        let Some(ffmpeg) = find_ffmpeg().filter(|_| find_ffprobe().is_some()) else {
            eprintln!("skipping: ffmpeg and ffprobe are not installed");
            return;
        };
        for source in [
            // Six seconds with no frames between the first and the last.
            "testsrc=size=160x120:rate=30:duration=6,select='lt(t,1)+gt(t,5)'",
            "testsrc=size=160x120:rate=60:duration=6",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let made = Command::new(&ffmpeg)
                .args(["-v", "error", "-f", "lavfi", "-i", source])
                .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
                // Older ffmpeg fills gaps with repeated frames for MP4.
                .args(["-f", "matroska"])
                .arg(root.join("recording.mp4"))
                .status()
                .unwrap();
            assert!(made.success());
            std::fs::write(
                root.join("session.json"),
                r#"{"video":{"width":160,"height":120}}"#,
            )
            .unwrap();
            let turn = root.join("turn-00001");
            std::fs::create_dir(&turn).unwrap();
            std::fs::write(
                turn.join("action.json"),
                r#"{"tool":"click","arguments":{"x":40,"y":30},"t_ms_from_session_start":5200}"#,
            )
            .unwrap();

            let output = root.join("rendered.mp4");
            let done = render(root, &output, &RenderOptions::default()).unwrap();
            assert_eq!(done.zoom_region_count, 1);
            let rendered_ms = probe_duration_ms(&output).unwrap();
            assert!(
                (rendered_ms - 6000.0).abs() < 150.0,
                "{source}: {rendered_ms} ms"
            );
        }
    }

    /// With ffmpeg installed the source is a real video, which an unguarded
    /// render would replace.
    #[test]
    fn a_render_never_replaces_its_own_source_video() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("demo");
        std::fs::create_dir(&root).unwrap();
        let source = root.join("recording.mp4");
        if let Some(ffmpeg) = find_ffmpeg() {
            let made = Command::new(ffmpeg)
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg("testsrc=size=160x120:rate=30:duration=1")
                .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
                .arg(&source)
                .status()
                .unwrap();
            assert!(made.success());
        } else {
            std::fs::write(&source, "video").unwrap();
        }
        std::fs::write(
            root.join("session.json"),
            r#"{"video":{"width":160,"height":120}}"#,
        )
        .unwrap();
        let original = std::fs::read(&source).unwrap();

        #[allow(unused_mut)]
        let mut outputs = vec![root.join("../demo/recording.mp4"), source.clone()];
        #[cfg(unix)]
        {
            let symlink = directory.path().join("symlink.mp4");
            std::os::unix::fs::symlink(&source, &symlink).unwrap();
            let hard_link = directory.path().join("hard-link.mp4");
            std::fs::hard_link(&source, &hard_link).unwrap();
            outputs.extend([symlink, hard_link]);
        }
        for output in outputs {
            let result = render(&root, &output, &RenderOptions::default());
            assert!(
                std::fs::read(&source).unwrap() == original,
                "rendering to {} changed the recording",
                output.display()
            );
            let error = result.unwrap_err().to_string();
            assert!(error.contains("the recording's own video"), "{error}");
        }

        // A copy, or a path with no file yet, is a separate output.
        let copy = directory.path().join("copy.mp4");
        std::fs::copy(&source, &copy).unwrap();
        assert!(!is_same_file(&source, &copy));
        assert!(!is_same_file(&source, &root.join("new.mp4")));
    }

    /// Runs the real ffmpeg. CI's Linux lane installs it.
    #[test]
    fn a_recording_with_hundreds_of_clicks_renders() {
        let Some(ffmpeg) = find_ffmpeg().filter(|_| find_ffprobe().is_some()) else {
            eprintln!("skipping: ffmpeg and ffprobe are not installed");
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let made = Command::new(ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc=size=160x120:rate=30:duration=4")
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
            .arg(root.join("recording.mp4"))
            .status()
            .unwrap();
        assert!(made.success());
        std::fs::write(
            root.join("session.json"),
            r#"{"video":{"width":160,"height":120}}"#,
        )
        .unwrap();
        for (i, click) in separate_clicks(300).iter().enumerate() {
            let turn = root.join(format!("turn-{:05}", i + 1));
            std::fs::create_dir(&turn).unwrap();
            let action = serde_json::json!({
                "tool": "click",
                "arguments": {"x": click.x, "y": click.y},
                "t_ms_from_session_start": click.t_ms,
            });
            std::fs::write(turn.join("action.json"), action.to_string()).unwrap();
        }

        // Fast-forward squeezes the 1.7 s before the first click into 0.6 s.
        for (fast_forward, length_ms) in [(false, 4000.0), (true, 2900.0)] {
            let output = root.join(format!("rendered-{fast_forward}.mp4"));
            let options = RenderOptions {
                fast_forward,
                ..RenderOptions::default()
            };
            let done = render(root, &output, &options).unwrap();
            assert_eq!(done.zoom_region_count, 300);
            assert_eq!(done.skipped_count, usize::from(fast_forward));
            let rendered_ms = probe_duration_ms(&output).unwrap();
            assert!((rendered_ms - length_ms).abs() < 150.0, "{rendered_ms} ms");
        }
    }
}
