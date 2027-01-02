// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver recording`: `start`, `stop` and `status` drive the daemon,
//! which owns the recording; `render` works on files alone.

use super::args::{RecordingCommand, RenderArgs};
use super::{client, exit};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub(super) fn run(socket_path: &str, command: RecordingCommand) {
    if !matches!(command, RecordingCommand::Render(_)) {
        client::require_daemon(socket_path, || {
            format!(
                "Cua Driver daemon is not running.\n{}",
                client::daemon_start_hint(socket_path)
            )
        });
    }
    match command {
        RecordingCommand::Render(args) => render(args),
        RecordingCommand::Start { output_dir, video } => start(socket_path, &output_dir, video),
        RecordingCommand::Stop => {
            call(socket_path, "stop", "stop_recording", json!({}));
            println!("Recording stopped.");
        }
        RecordingCommand::Status => {
            let Some(result) = call(socket_path, "status", "get_recording_state", json!({})) else {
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
    }
}

/// Call one recording tool; a failure exits the process.
fn call(socket_path: &str, verb: &str, tool: &str, args: Value) -> Option<Value> {
    match crate::serve::send_request(socket_path, &client::tool_request(tool, args)) {
        // A tool that failed or was refused still answers, with an error result.
        Ok(response) if response.ok => match response.result {
            Some(result) if result["isError"] == true => {
                let content = result["content"].as_array().into_iter().flatten();
                let message = content.filter_map(|item| item["text"].as_str()).next();
                eprintln!("{}", message.unwrap_or("the daemon reported an error"));
            }
            result => return result,
        },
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

/// `dir` as the daemon must be told it. The daemon runs in another working
/// directory, so a relative path would name a different place there.
fn absolute_output_dir(dir: &str, home: Option<&Path>) -> Result<String, String> {
    let in_home = match dir.strip_prefix('~') {
        Some("") => Some(""),
        Some(rest) => rest.strip_prefix(std::path::is_separator),
        None => None,
    };
    let path = match in_home {
        Some(rest) => home
            .ok_or("the home directory is unknown; pass an absolute path")?
            .join(rest.trim_start_matches(std::path::is_separator)),
        None => PathBuf::from(dir),
    };
    std::path::absolute(path)
        .map_err(|error| error.to_string())?
        .into_os_string()
        .into_string()
        .map_err(|_| "its full path is not valid Unicode".to_owned())
}

fn start(socket_path: &str, output_dir: &str, video: bool) {
    let home = crate::bundle::app_paths().user_home;
    let output_dir = match absolute_output_dir(output_dir, home.as_deref()) {
        Ok(path) => path,
        Err(error) => {
            eprintln!("Cannot record to {output_dir}: {error}");
            exit(1);
        }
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
    let state = client::tool_request("get_recording_state", json!({}));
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

fn render(args: RenderArgs) {
    use cua_driver_core::recording::render::{render, RenderOptions};

    let (input_dir, output_path) = (args.input_dir.as_path(), args.out_mp4.as_path());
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
    fn an_output_directory_is_absolute_before_it_reaches_the_daemon() {
        let cwd = std::env::current_dir().unwrap();
        let home = cwd.join("home");
        for (named, expected) in [
            ("demo", cwd.join("demo")),
            ("./runs/demo", cwd.join("runs").join("demo")),
            ("~", home.clone()),
            ("~/demo", home.join("demo")),
            ("~//demo", home.join("demo")),
            // Only the shell knows other users' homes.
            ("~other/demo", cwd.join("~other").join("demo")),
            (cwd.to_str().unwrap(), cwd.clone()),
        ] {
            let resolved = absolute_output_dir(named, Some(&home)).unwrap();
            assert_eq!(Path::new(&resolved), expected, "{named}");
        }
        assert!(absolute_output_dir("~/demo", None).is_err());
        assert!(absolute_output_dir("", Some(&home)).is_err());
    }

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
}
