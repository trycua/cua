// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver recording`: `start`, `stop` and `status` drive the daemon,
//! which owns the recording; `render` works on files alone.

use super::{exit, tools, usage, Argv, VALUE_FLAGS};
use serde_json::{json, Value};

const RENDER_USAGE: &str = "Usage: cua-driver recording render <input-dir> <out.mp4> [--no-zoom] [--scale N] [--fast-forward]";

pub(super) fn run<'a>(argv: &Argv, mut words: impl Iterator<Item = &'a str>) {
    let subcommand = words.next().unwrap_or("status");
    // Rendering needs no daemon.
    if subcommand == "render" {
        return render(parse_render_args(&render_args(argv)));
    }
    let socket_path = argv.socket_or_default();
    tools::require_daemon(&socket_path, || {
        format!(
            "Cua Driver daemon is not running.\n{}",
            tools::daemon_start_hint(&socket_path)
        )
    });
    match subcommand {
        "start" => start(&socket_path, words.next(), argv.has("--video")),
        "stop" => {
            call(&socket_path, "stop", "stop_recording", json!({}));
            println!("Recording stopped.");
        }
        "status" | "" => {
            let Some(result) = call(&socket_path, "status", "get_recording_state", json!({}))
            else {
                return;
            };
            let state = structured(&result).unwrap_or(&Value::Null);
            if state["enabled"] == true {
                println!("Recording: enabled");
                println!(
                    "  output_dir: {}",
                    state["output_dir"].as_str().unwrap_or("(none)")
                );
                println!(
                    "  next_turn:  {:05}",
                    state["next_turn"].as_u64().unwrap_or(0)
                );
            } else {
                println!("Recording: disabled");
            }
        }
        other => usage(format!("Unknown recording subcommand '{other}'. Valid: start <dir> [--video], stop, status, render <input-dir> <out.mp4> [--no-zoom] [--scale N] [--fast-forward]")),
    }
}

/// Call one recording tool; a failure exits the process.
fn call(socket_path: &str, verb: &str, tool: &str, args: Value) -> Option<Value> {
    match crate::serve::send_request(socket_path, &tools::tool_request(tool, args)) {
        Ok(response) if response.ok => return response.result,
        Ok(response) => {
            if let Some(error) = response.error {
                eprintln!("{error}");
            }
        }
        Err(error) => eprintln!("recording {verb}: {error}"),
    }
    exit(1)
}

fn structured(result: &Value) -> Option<&Value> {
    result
        .get("structuredContent")
        .or_else(|| result.get("structured_content"))
}

fn start(socket_path: &str, output_dir: Option<&str>, video: bool) {
    let Some(output_dir) = output_dir else {
        usage("Usage: cua-driver recording start <output-dir> [--video]");
    };
    let output_dir = if output_dir.starts_with('~') {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        output_dir.replacen('~', &home, 1)
    } else {
        output_dir.to_owned()
    };
    if let Err(error) = std::fs::create_dir_all(&output_dir) {
        eprintln!("Failed to create output directory {output_dir}: {error}");
        exit(1);
    }

    // `recording render` reads the `recording.mp4` that `record_video` writes.
    let request = json!({ "output_dir": output_dir, "record_video": video });
    let result = call(socket_path, "start", "start_recording", request);
    println!("Recording started → {output_dir}");
    if !video {
        println!(
            "Video is off; pass --video to also write recording.mp4 for `cua-driver recording render`."
        );
    } else if let Some(warning) = result.as_ref().and_then(video_start_warning) {
        eprintln!("{warning}");
    }
    let state = tools::tool_request("get_recording_state", json!({}));
    let state = crate::serve::send_request(socket_path, &state).ok();
    let state = state.and_then(|response| response.result);
    if let Some(next_turn) = state
        .as_ref()
        .and_then(structured)
        .and_then(|state| state["next_turn"].as_u64())
    {
        println!("Next turn: {next_turn:05}");
    }
}

/// The warning for a `--video` recording whose result says video capture is
/// not running (for example, ffmpeg is missing). Per-turn recording still is.
fn video_start_warning(result: &Value) -> Option<String> {
    let state = structured(result)?;
    if state["video_active"] != false {
        return None;
    }
    // The daemon's text carries the reason and an install hint after the
    // "Recording started" line.
    let content = result["content"].as_array().into_iter().flatten();
    let text: Vec<&str> = content.filter_map(|item| item["text"].as_str()).collect();
    let text = text.join("\n");
    let detail = match text.split_once('\n').map(|(_, rest)| rest.trim()) {
        Some(rest) if !rest.is_empty() => rest.to_owned(),
        _ => format!(
            "Video capture failed (per-turn recording still running): {}",
            state["last_error"].as_str().unwrap_or("unknown")
        ),
    };
    Some(format!(
        "{detail}\nrecording.mp4 will not be written, so `cua-driver recording render` cannot use this recording."
    ))
}

/// The words after `recording render`, options included, without the global
/// value options such as `--socket`.
fn render_args(args: &[String]) -> Vec<String> {
    let mut args = args.iter();
    let mut skipped = 0;
    let mut out = Vec::new();
    while let Some(arg) = args.next() {
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        if VALUE_FLAGS.contains(&arg.as_str()) {
            args.next();
        } else if skipped < 2 {
            skipped += usize::from(!arg.starts_with('-'));
        } else if !VALUE_FLAGS.contains(&name) {
            out.push(arg.clone());
        }
    }
    out
}

#[derive(Debug, PartialEq)]
struct RenderArgs {
    positionals: Vec<String>,
    no_zoom: bool,
    scale: f64,
    fast_forward: bool,
}

fn parse_render_args(args: &[String]) -> RenderArgs {
    let mut parsed = RenderArgs {
        positionals: Vec::new(),
        no_zoom: false,
        scale: 2.0,
        fast_forward: false,
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let scale = match arg.as_str() {
            "--scale" => args.next().map(String::as_str),
            _ => arg.strip_prefix("--scale="),
        };
        match arg.as_str() {
            "--no-zoom" => parsed.no_zoom = true,
            "--fast-forward" => parsed.fast_forward = true,
            word if !word.starts_with('-') => parsed.positionals.push(word.to_owned()),
            _ => {}
        }
        if let Some(scale) = scale.and_then(|scale| scale.parse().ok()) {
            parsed.scale = scale;
        }
    }
    parsed
}

fn render(args: RenderArgs) {
    use cua_driver_core::recording::render::{render, RenderOptions};

    let path = |index: usize| {
        let path = args.positionals.get(index).filter(|path| !path.is_empty());
        path.map(std::path::Path::new)
    };
    let Some(input_dir) = path(0) else {
        usage(RENDER_USAGE);
    };
    let Some(output_path) = path(1) else {
        eprintln!("{RENDER_USAGE}");
        usage("(second positional argument is the output path)");
    };
    println!(
        "Rendering {} -> {}{}{}",
        input_dir.display(),
        output_path.display(),
        if args.no_zoom {
            " (no-zoom baseline)"
        } else {
            ""
        },
        if args.fast_forward {
            " (fast-forward)"
        } else {
            ""
        }
    );
    let options = RenderOptions {
        no_zoom: args.no_zoom,
        default_scale: args.scale,
        fast_forward: args.fast_forward,
    };
    let done = render(input_dir, output_path, &options).unwrap_or_else(|error| {
        eprintln!("Render failed: {error}");
        exit(1);
    });
    println!("✅ Wrote {}", done.output_path.display());
    println!("   input_duration_ms: {:.0}", done.input_duration_ms);
    println!("   zoom_region_count: {}", done.zoom_region_count);
    if args.fast_forward {
        println!(
            "   fast_forwarded: {} stretches, {:.1} s",
            done.skipped_count,
            done.skipped_ms / 1000.0
        );
        if !done.skip_labels_drawn {
            eprintln!(
                "warning: this ffmpeg has no drawtext filter, so skipped stretches carry no '+N s' label"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_reports_video_that_did_not_start() {
        let failed = json!({
            "content": [{"type": "text", "text": "✅ Recording started -> /tmp/demo\n\n⚠️ Video capture failed (per-turn JSON+screenshot still running):\nffmpeg not found"}],
            "structuredContent": {"enabled": true, "video_active": false, "last_error": "ffmpeg not found"}
        });
        let warning = video_start_warning(&failed).expect("warning");
        assert!(warning.contains("Video capture failed"), "{warning}");
        assert!(warning.contains("ffmpeg not found"), "{warning}");
        assert!(!warning.contains("Recording started"), "{warning}");

        let no_text = json!({
            "structuredContent": {"video_active": false, "last_error": "x11grab refused"}
        });
        let warning = video_start_warning(&no_text).expect("warning");
        assert!(warning.contains("x11grab refused"), "{warning}");

        let active = json!({"structuredContent": {"video_active": true}});
        assert_eq!(video_start_warning(&active), None);
    }

    #[test]
    fn render_options_survive_the_global_parser() {
        let split =
            |line: &str| -> Vec<String> { line.split_whitespace().map(str::to_owned).collect() };
        let tail = render_args(&split(
            "--socket /s recording render in --scale 2.5 out.mp4 --fast-forward --no-zoom --socket=/t",
        ));
        assert_eq!(
            tail,
            split("in --scale 2.5 out.mp4 --fast-forward --no-zoom")
        );
        let mut expected = RenderArgs {
            positionals: split("in out.mp4"),
            no_zoom: true,
            scale: 2.5,
            fast_forward: true,
        };
        assert_eq!(parse_render_args(&tail), expected);
        expected.no_zoom = false;
        expected.fast_forward = false;
        expected.scale = 3.0;
        assert_eq!(parse_render_args(&split("in out.mp4 --scale=3")), expected);
    }
}
