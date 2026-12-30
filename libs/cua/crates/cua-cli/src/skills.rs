//! `cua skills`: recorded demonstrations that guide agents, stored under
//! `~/.cua/skills/<name>/` as `SKILL.md` (front matter `name`/`description`)
//! plus `trajectory/` (video, `events.json`, `trajectory.json`, frames).
//!
//! `record` serves a loopback WebSocket, opens the HTML5 viewer in recording
//! mode (`#autorecord=true&record_format=mp4&record_url=ws://...?token=...`),
//! receives `[u32 BE json length][json {events, metadata}][mp4]`, extracts one
//! frame per event with `ffmpeg` and captions it with a vision model.
//!
//! Any local process or web page can reach that WebSocket, and what it
//! receives becomes instructions for agents. So the handshake must carry the
//! session's random token and the Origin of the viewer page; see
//! [`RecorderAuth`].

use crate::util::{self, hint_line, internal, line};
use cua_sdk::CuaError;
use std::{
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_tungstenite::tungstenite::{
    self,
    http::{self, HeaderMap, StatusCode, header},
    protocol::frame::coding::CloseCode,
};

/// Upper bound on a received recording.
const MAX_RECORDING_BYTES: usize = 1 << 30;

/// How long a connection may take to finish the WebSocket handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Handshakes in progress at once. One more evicts the oldest, so idle
/// connections can neither pile up nor keep the viewer out.
const MAX_PENDING_HANDSHAKES: usize = 32;

/// `~/.cua/skills`.
pub fn dir() -> PathBuf {
    util::cua_home().join("skills")
}

/// `name`, `description` and body of a SKILL.md, when well-formed.
pub fn parse_front_matter(content: &str) -> Option<(String, String, String)> {
    let rest = content.strip_prefix("---\n")?;
    let (fm, body) = rest.split_once("\n---\n")?;
    let get = |k: &str| {
        fm.lines()
            .find_map(|l| l.strip_prefix(&format!("{k}:")))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    Some((get("name")?, get("description")?, body.trim().to_string()))
}

/// Summary of one skill.
pub fn info(skill_dir: &Path) -> Option<serde_json::Value> {
    let content = std::fs::read_to_string(skill_dir.join("SKILL.md")).ok()?;
    let (name, description, _) = parse_front_matter(&content)?;
    let traj: serde_json::Value =
        std::fs::read_to_string(skill_dir.join("trajectory/trajectory.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
    Some(serde_json::json!({
        "name": name,
        "description": description,
        "steps": traj["trajectory"].as_array().map(|a| a.len()).unwrap_or(0),
        "created": traj["metadata"]["created_at"],
        "path": skill_dir.display().to_string(),
    }))
}

/// All skills, sorted by directory name.
pub fn list() -> Vec<serde_json::Value> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs.iter().filter_map(|d| info(d)).collect()
}

/// A skill directory by name (no path traversal).
pub fn skill_path(name: &str) -> Result<PathBuf, CuaError> {
    // `:` would name a drive or an alternate data stream on Windows.
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(|c: char| matches!(c, '/' | '\\' | ':') || c.is_control())
    {
        return Err(CuaError::InvalidArgument(format!(
            "bad skill name {name:?}"
        )));
    }
    Ok(dir().join(name))
}

/// Whether a new skill may have this name: it becomes a directory, a file name
/// and a front matter value.
fn is_new_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A skill as JSON (`read --format json` and the MCP `skills_read`).
pub fn read_json(name: &str) -> Result<serde_json::Value, CuaError> {
    let d = skill_path(name)?;
    let content = std::fs::read_to_string(d.join("SKILL.md"))
        .map_err(|_| CuaError::NotFound(format!("skill not found: {name}")))?;
    let (n, desc, body) = parse_front_matter(&content)
        .ok_or_else(|| CuaError::InvalidArgument(format!("invalid skill file format: {name}")))?;
    let traj: serde_json::Value = std::fs::read_to_string(d.join("trajectory/trajectory.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    Ok(serde_json::json!({
        "name": n,
        "description": desc,
        "trajectory": traj.get("trajectory").cloned().unwrap_or(serde_json::json!([])),
        "skill_prompt": body,
        "trajectory_dir": d.join("trajectory").display().to_string(),
        "metadata": traj.get("metadata").cloned().unwrap_or(serde_json::json!({})),
        "content": content,
    }))
}

/// `cua skills list`.
pub fn cmd_list(json: bool, out: &mut dyn Write) -> Result<i32, CuaError> {
    let skills = list();
    if json {
        util::json_line(out, &serde_json::Value::Array(skills));
        return Ok(0);
    }
    if skills.is_empty() {
        line(out, "No skills found.");
        hint_line(
            out,
            "Record a skill with: cua skills record --sandbox <name>",
        );
        return Ok(0);
    }
    let rows: Vec<Vec<String>> = skills
        .iter()
        .map(|s| {
            let d = s["description"].as_str().unwrap_or_default();
            let short: String = d.chars().take(40).collect();
            let created = s["created"]
                .as_str()
                .map(|c| c.chars().take(10).collect())
                .unwrap_or_else(|| "-".into());
            vec![
                s["name"].as_str().unwrap_or_default().to_string(),
                if d.chars().count() > 40 {
                    format!("{short}...")
                } else {
                    short
                },
                s["steps"].to_string(),
                created,
            ]
        })
        .collect();
    util::table(out, &["NAME", "DESCRIPTION", "STEPS", "CREATED"], &rows);
    Ok(0)
}

/// `cua skills read`.
pub fn cmd_read(name: &str, format: &str, out: &mut dyn Write) -> Result<i32, CuaError> {
    let v = read_json(name)?;
    if format == "md" {
        let _ = write!(out, "{}", v["content"].as_str().unwrap_or_default());
        line(out, "");
    } else {
        let mut v = v;
        if let Some(o) = v.as_object_mut() {
            o.remove("content");
        }
        util::json_line(out, &v);
    }
    Ok(0)
}

/// `cua skills replay`: opens the recording.
pub fn cmd_replay(name: &str, out: &mut dyn Write) -> Result<i32, CuaError> {
    let d = skill_path(name)?;
    if !d.is_dir() {
        return Err(CuaError::NotFound(format!("skill not found: {name}")));
    }
    let t = d.join("trajectory");
    let video = std::fs::read_dir(&t)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "mp4"))
        .ok_or_else(|| CuaError::NotFound(format!("no video found in {}", t.display())))?;
    line(out, format!("Opening: {}", video.display()));
    util::open_browser(&format!("file://{}", video.display()));
    Ok(0)
}

/// `cua skills delete`.
pub fn cmd_delete(name: &str, out: &mut dyn Write) -> Result<i32, CuaError> {
    let d = skill_path(name)?;
    if !d.is_dir() {
        return Err(CuaError::NotFound(format!("skill not found: {name}")));
    }
    std::fs::remove_dir_all(&d).map_err(internal)?;
    line(out, format!("Deleted skill: {name}"));
    Ok(0)
}

/// `cua skills clean`.
pub fn cmd_clean(yes: bool, out: &mut dyn Write) -> Result<i32, CuaError> {
    let skills: Vec<PathBuf> = std::fs::read_dir(dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("SKILL.md").is_file())
        .collect();
    if skills.is_empty() {
        line(out, "No skills to clean.");
        return Ok(0);
    }
    crate::errln!("Skills to delete:");
    for s in &skills {
        crate::errln!(
            "  - {}",
            s.file_name().unwrap_or_default().to_string_lossy()
        );
    }
    if !yes && !util::confirm(&format!("Delete {} skill(s)?", skills.len()), false) {
        line(out, "Cancelled.");
        return Ok(0);
    }
    for s in &skills {
        std::fs::remove_dir_all(s).map_err(internal)?;
    }
    line(out, format!("Deleted {} skill(s).", skills.len()));
    Ok(0)
}

// ----------------------------------------------------------------- record

/// Captioning settings.
#[derive(Clone)]
pub struct Captioner {
    /// `anthropic` or `openai`.
    pub provider: String,
    /// Model id.
    pub model: String,
    /// API key.
    pub api_key: String,
}

impl std::fmt::Debug for Captioner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Captioner")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

/// Where the captioning key comes from. Never the command line itself: other
/// users of the computer can read a running command's arguments, and the
/// shell keeps them in its history.
#[derive(clap::Args, Debug, Clone, Default)]
pub struct KeyArgs {
    /// Read the captioning provider's API key from this file (default: the
    /// `ANTHROPIC_API_KEY` or `OPENAI_API_KEY` environment variable).
    #[arg(long, value_name = "PATH", conflicts_with = "api_key_stdin")]
    api_key_file: Option<PathBuf>,
    /// Read the captioning provider's API key from the first line of stdin.
    #[arg(long)]
    api_key_stdin: bool,
    /// Removed: refused with what to use instead.
    #[arg(
        short = 'k',
        long,
        hide = true,
        num_args = 0..=1,
        default_missing_value = "",
        value_parser = |_: &str| Ok::<_, std::convert::Infallible>(ArgvKey)
    )]
    api_key: Option<ArgvKey>,
}

/// That a key was passed on the command line; the key itself is dropped, so
/// nothing can print it.
#[derive(Debug, Clone, Copy)]
struct ArgvKey;

fn key_env(provider: &str) -> &'static str {
    if provider == "openai" {
        "OPENAI_API_KEY"
    } else {
        "ANTHROPIC_API_KEY"
    }
}

/// The largest key file read.
const MAX_KEY_BYTES: u64 = 16 * 1024;

impl KeyArgs {
    /// Refuses the removed `--api-key <key>`.
    pub fn refuse_argv(&self, provider: &str) -> Result<(), CuaError> {
        match self.api_key {
            None => Ok(()),
            Some(ArgvKey) => Err(CuaError::InvalidArgument(format!(
                "--api-key (-k) was removed: other users of this computer can read a command's \
                 arguments. Set {}, or pass --api-key-file <PATH> or --api-key-stdin. Replace a \
                 key you passed this way",
                key_env(provider)
            ))),
        }
    }

    /// The key: the file or stdin when asked for, else the environment.
    fn read(
        &self,
        provider: &str,
        stdin: impl FnOnce() -> Result<String, CuaError>,
        env: impl FnOnce(&str) -> Option<String>,
    ) -> Result<String, CuaError> {
        self.refuse_argv(provider)?;
        if let Some(path) = &self.api_key_file {
            return only_key(&read_key_file(path)?, &path.display().to_string());
        }
        if self.api_key_stdin {
            return only_key(&stdin()?, "stdin");
        }
        let var = key_env(provider);
        env(var).filter(|k| !k.is_empty()).ok_or_else(|| {
            CuaError::ProviderNotConfigured(format!(
                "no {} API key; set {var}, or pass --api-key-file <PATH> or --api-key-stdin",
                provider.to_uppercase()
            ))
        })
    }
}

/// The text of key file `path`; warns when other users can read it.
fn read_key_file(path: &Path) -> Result<String, CuaError> {
    use std::io::Read as _;
    let bad = |e: std::io::Error| {
        CuaError::InvalidArgument(format!("--api-key-file {}: {e}", path.display()))
    };
    let file = std::fs::File::open(path).map_err(bad)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let meta = file.metadata().map_err(bad)?;
        if meta.is_file() && meta.permissions().mode() & 0o044 != 0 {
            crate::errln!(
                "warning: other users of this computer can read {}; chmod 600 it",
                path.display()
            );
        }
    }
    let mut text = String::new();
    file.take(MAX_KEY_BYTES)
        .read_to_string(&mut text)
        .map_err(bad)?;
    Ok(text)
}

/// `text` as one key, without the whitespace around it. What is wrong never
/// quotes the text.
fn only_key(text: &str, source: &str) -> Result<String, CuaError> {
    let key = text.trim();
    if key.is_empty() {
        return Err(CuaError::InvalidArgument(format!("no API key in {source}")));
    }
    if !key.chars().all(|c| c.is_ascii_graphic()) {
        return Err(CuaError::InvalidArgument(format!(
            "{source} must hold only the API key"
        )));
    }
    Ok(key.into())
}

/// The client for captioning requests. It follows no redirect: one would send
/// the provider's key (`x-api-key` is not dropped for another host) and the
/// screenshot wherever the answer points.
fn caption_http() -> reqwest::Client {
    cua_spacesd_client::transport::ensure_crypto_provider();
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("cua-cli/{}", cua_sdk::VERSION))
        .build()
        .expect("http client")
}

impl Captioner {
    /// From flags and the environment.
    pub fn resolve(provider: &str, model: Option<String>, key: &KeyArgs) -> Result<Self, CuaError> {
        let api_key = key.read(
            provider,
            || crate::providers::read_secret("Captioning API key: "),
            |var| std::env::var(var).ok(),
        )?;
        let model = model.unwrap_or_else(|| {
            if provider == "openai" {
                "gpt-4o-mini".into()
            } else {
                "claude-haiku-4-5".into()
            }
        });
        Ok(Self {
            provider: provider.into(),
            model,
            api_key,
        })
    }

    async fn caption(
        &self,
        jpeg: &[u8],
        event: &serde_json::Value,
        step: usize,
        task: &str,
    ) -> serde_json::Value {
        use base64::Engine;
        let fallback = serde_json::json!({
            "observation": "", "think": "", "action": event["type"].as_str().unwrap_or(""), "expectation": "",
        });
        let prompt = format!(
            "Describe this GUI action step. The overall task is: {task}\n\nStep {step}: {}\nEvent data: {}\n\nRespond with JSON only:\n{{\n  \"Observation\": \"Describe what you see in the screenshot\",\n  \"Think\": \"Explain the user's likely intention\",\n  \"Action\": \"Describe the action being taken\",\n  \"Expectation\": \"What should happen after this action\"\n}}",
            event["type"].as_str().unwrap_or("action"),
            event.get("data").cloned().unwrap_or(serde_json::json!({}))
        );
        let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
        let http = caption_http();
        let base = |var: &str, d: &str| {
            std::env::var(var)
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| d.into())
        };
        let text = if self.provider == "openai" {
            let r = http
                .post(format!("{}/v1/chat/completions", base("OPENAI_BASE_URL", "https://api.openai.com").trim_end_matches('/')))
                .bearer_auth(&self.api_key)
                .json(&serde_json::json!({
                    "model": self.model,
                    "messages": [{"role": "user", "content": [
                        {"type": "text", "text": prompt},
                        {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}},
                    ]}],
                    "temperature": 0.2,
                }))
                .send()
                .await;
            match r {
                Ok(r) if r.status().is_success() => util::read_json(r).await.ok().and_then(|v| {
                    v["choices"][0]["message"]["content"]
                        .as_str()
                        .map(str::to_string)
                }),
                _ => None,
            }
        } else {
            let r = http
                .post(format!("{}/v1/messages", base("ANTHROPIC_BASE_URL", "https://api.anthropic.com").trim_end_matches('/')))
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
                .json(&serde_json::json!({
                    "model": self.model,
                    "max_tokens": 1200,
                    "messages": [{"role": "user", "content": [
                        {"type": "text", "text": prompt},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": b64}},
                    ]}],
                }))
                .send()
                .await;
            match r {
                Ok(r) if r.status().is_success() => util::read_json(r).await.ok().and_then(|v| {
                    v["content"]
                        .as_array()?
                        .iter()
                        .find(|b| b["type"] == "text")?["text"]
                        .as_str()
                        .map(str::to_string)
                }),
                _ => None,
            }
        };
        let Some(text) = text else { return fallback };
        let Some(json) = text
            .find('{')
            .and_then(|a| text.rfind('}').map(|b| &text[a..=b]))
            .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
        else {
            return fallback;
        };
        let pick = |a: &str, b: &str| {
            json.get(a)
                .or(json.get(b))
                .cloned()
                .unwrap_or(serde_json::json!(""))
        };
        serde_json::json!({
            "observation": pick("Observation", "observation"),
            "think": pick("Think", "think"),
            "action": pick("Action", "action"),
            "expectation": pick("Expectation", "expectation"),
        })
    }
}

/// Parses `[u32 BE json length][json][mp4]`.
pub fn split_recording(data: &[u8]) -> Result<(serde_json::Value, &[u8]), CuaError> {
    let bad = |m: &str| CuaError::InvalidArgument(format!("recording: {m}"));
    if data.len() < 4 {
        return Err(bad("data too short"));
    }
    let n = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let json = data.get(4..4 + n).ok_or_else(|| bad("invalid format"))?;
    let mp4 = &data[4 + n..];
    if mp4.is_empty() {
        return Err(bad("no video data"));
    }
    let v = serde_json::from_slice(json).map_err(|e| bad(&format!("bad JSON: {e}")))?;
    Ok((v, mp4))
}

fn frame_at(video: &Path, seconds: f64, dest: &Path) -> bool {
    std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-ss",
            &format!("{seconds:.3}"),
            "-i",
        ])
        .arg(video)
        .args(["-frames:v", "1", "-q:v", "2"])
        .arg(dest)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
        && dest.is_file()
}

/// Creates the directory of a new skill and its `trajectory/`, which it
/// returns: the owner's only, since a recording shows the screen. Fails on
/// anything already at `skill`, a symlink included, so what is written inside
/// cannot land elsewhere.
fn create_skill_dirs(skill: &Path) -> Result<PathBuf, CuaError> {
    if let Some(parent) = skill.parent() {
        cua_home::create_private_dirs(parent).map_err(internal)?;
    }
    let mut private = std::fs::DirBuilder::new();
    private.recursive(false);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut private, 0o700);
    private.create(skill).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => {
            CuaError::InvalidArgument(format!("skill already exists: {}", skill.display()))
        }
        _ => internal(e),
    })?;
    let traj = skill.join("trajectory");
    private.create(&traj).map_err(internal)?;
    Ok(traj)
}

/// `description` as the one line a front matter value is: a line break in it
/// would end the value, or the front matter itself.
fn front_matter_line(description: &str) -> Result<String, CuaError> {
    let one = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.is_empty() {
        return Err(CuaError::InvalidArgument(
            "the skill needs a description".into(),
        ));
    }
    Ok(one)
}

/// Turns a received recording into a skill. Returns the step count.
pub async fn process_recording(
    data: &[u8],
    name: &str,
    description: &str,
    cap: &Captioner,
) -> Result<usize, CuaError> {
    let summary = front_matter_line(description)?;
    let (rec, mp4) = split_recording(data)?;
    let events = rec["events"].as_array().cloned().unwrap_or_default();
    let metadata = rec
        .get("metadata")
        .cloned()
        .unwrap_or(serde_json::json!({}));
    let skill = skill_path(name)?;
    let traj = create_skill_dirs(&skill)?;
    let video = traj.join(format!("{name}.mp4"));
    util::write_private(&video, mp4)?;
    util::write_private(
        &traj.join("events.json"),
        &serde_json::to_vec_pretty(&serde_json::json!({"events": events, "metadata": metadata}))?,
    )?;
    let mut steps = vec![];
    for (i, ev) in events.iter().enumerate() {
        let step = i + 1;
        let at = (ev["timestamp"].as_f64().unwrap_or(0.0) / 1000.0 - 0.1).max(0.0);
        let frame = traj.join(format!("step_{step}_full.jpg"));
        if !frame_at(&video, at, &frame) {
            steps.push(serde_json::json!({
                "step_idx": step,
                "caption": {"observation": "", "think": "", "action": ev["type"], "expectation": ""},
                "raw_event": ev,
            }));
            continue;
        }
        let jpeg = std::fs::read(&frame).map_err(internal)?;
        let caption = cap.caption(&jpeg, ev, step, description).await;
        steps.push(serde_json::json!({
            "step_idx": step,
            "caption": caption,
            "raw_event": ev,
            "screenshot_full": frame.display().to_string(),
        }));
    }
    let action_of = |s: &serde_json::Value| {
        s["caption"]["action"]
            .as_str()
            .filter(|a| !a.is_empty())
            .or(s["raw_event"]["type"].as_str())
            .unwrap_or("")
            .to_string()
    };
    util::write_private(
        &traj.join("trajectory.json"),
        &serde_json::to_vec_pretty(&serde_json::json!({
            "events": events,
            "trajectory": steps,
            "metadata": {
                "task_description": description,
                "total_steps": steps.len(),
                "width": metadata["width"],
                "height": metadata["height"],
                "duration": metadata["duration"],
                "created_at": chrono::Local::now().naive_local().format("%Y-%m-%dT%H:%M:%S%.6f").to_string(),
            },
        }))?,
    )?;
    let steps_text: Vec<String> = steps
        .iter()
        .map(|s| format!("Step {}: {}", s["step_idx"], action_of(s)))
        .collect();
    let steps_md: Vec<String> = steps
        .iter()
        .map(|s| {
            let c = &s["caption"];
            format!(
                "### Step {}: {}\n\n**Context:** {}\n\n**Intent:** {}\n\n**Expected Result:** {}\n",
                s["step_idx"],
                action_of(s),
                c["observation"].as_str().unwrap_or(""),
                c["think"].as_str().unwrap_or(""),
                c["expectation"].as_str().unwrap_or("")
            )
        })
        .collect();
    let md = format!(
        "---\nname: {name}\ndescription: {summary}\n---\n\n# {name}\n\n{description}\n\n## Steps\n\n{}\n\n## Agent Prompt\n\nYou have been shown a demonstration of how to perform this task:\n{description}\n\nThe demonstration consisted of the following steps:\n{}\n\nFollow this workflow pattern, adapting as needed for the current screen state.\nTotal steps: {}\n",
        steps_md.join("\n"),
        steps_text.join("\n"),
        steps.len()
    );
    util::write_private(&skill.join("SKILL.md"), md.as_bytes())?;
    Ok(steps.len())
}

/// Who may deliver the recording: the page at the viewer's origin, with the
/// token of this session, on a loopback Host.
struct RecorderAuth {
    port: u16,
    origin: String,
    token: String,
}

impl RecorderAuth {
    /// A new session, with a fresh 256-bit token, for the viewer at `viewer`.
    fn new(viewer: &url::Url, port: u16) -> Result<Self, CuaError> {
        use base64::Engine;
        use rand::RngCore;
        if !matches!(viewer.scheme(), "http" | "https") {
            return Err(CuaError::InvalidArgument(
                "viewer URL: must be http or https".into(),
            ));
        }
        let mut token = [0u8; 32];
        rand::rng().fill_bytes(&mut token);
        Ok(Self {
            port,
            origin: viewer.origin().ascii_serialization(),
            token: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token),
        })
    }

    /// The URL the recorder connects to. An address, not `localhost`: that can
    /// resolve to `::1`, where another process may be listening.
    fn record_url(&self) -> String {
        format!("ws://127.0.0.1:{}/?token={}", self.port, self.token)
    }

    /// Checks an upgrade request; the error is the HTTP status to refuse with.
    fn check(&self, request: &http::Request<()>) -> Result<(), StatusCode> {
        let host = single(request.headers(), header::HOST);
        let host_ok = ["127.0.0.1", "localhost"]
            .iter()
            .any(|h| host == Some(format!("{h}:{}", self.port).as_bytes()));
        // The recorder is a web page, and browsers always send Origin.
        let origin = single(request.headers(), header::ORIGIN);
        if !host_ok || origin != Some(self.origin.as_bytes()) {
            return Err(StatusCode::FORBIDDEN);
        }
        let query = request.uri().query().unwrap_or_default();
        let mut tokens = url::form_urlencoded::parse(query.as_bytes())
            .filter(|(k, _)| k == "token")
            .map(|(_, v)| v);
        match (tokens.next(), tokens.next()) {
            (Some(t), None) if same_token(&t, &self.token) => Ok(()),
            _ => Err(StatusCode::UNAUTHORIZED),
        }
    }
}

/// Constant-time comparison.
fn same_token(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

/// The value of a header sent exactly once.
fn single(headers: &HeaderMap, name: header::HeaderName) -> Option<&[u8]> {
    let mut values = headers.get_all(name).iter();
    match (values.next(), values.next()) {
        (Some(v), None) => Some(v.as_bytes()),
        _ => None,
    }
}

type RecorderSocket = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// The WebSocket handshake of one connection; `None` when it was refused,
/// malformed or too slow.
async fn handshake(stream: tokio::net::TcpStream, auth: &RecorderAuth) -> Option<RecorderSocket> {
    #[allow(clippy::result_large_err)] // tungstenite's callback signature
    let callback = |request: &tungstenite::handshake::server::Request,
                    response: tungstenite::handshake::server::Response| {
        match auth.check(request) {
            Ok(()) => Ok(response),
            Err(status) => {
                tracing::debug!(%status, "refused a connection to the skill recorder");
                let mut refusal = http::Response::new(None);
                *refusal.status_mut() = status;
                refusal.headers_mut().insert(
                    header::CONNECTION,
                    header::HeaderValue::from_static("close"),
                );
                Err(refusal)
            }
        }
    };
    let upgrade = tokio_tungstenite::accept_hdr_async(stream, callback);
    tokio::time::timeout(HANDSHAKE_TIMEOUT, upgrade)
        .await
        .ok()?
        .ok()
}

/// Accepts connections until one passes `auth`. Handshakes run side by side,
/// so a stray or stalled connection neither ends the session nor delays the
/// viewer.
async fn accept_recorder(
    listener: tokio::net::TcpListener,
    auth: Arc<RecorderAuth>,
) -> RecorderSocket {
    // Dropping the set aborts what is still pending.
    let mut handshakes = tokio::task::JoinSet::new();
    let mut pending: VecDeque<tokio::task::AbortHandle> = VecDeque::new();
    loop {
        tokio::select! {
            // Finished handshakes first: a flood of connections must not evict
            // or outrun the viewer.
            biased;
            Some(done) = handshakes.join_next() => {
                if let Ok(Some(ws)) = done {
                    return ws;
                }
                pending.retain(|h| !h.is_finished());
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    if pending.len() >= MAX_PENDING_HANDSHAKES
                        && let Some(oldest) = pending.pop_front()
                    {
                        oldest.abort();
                    }
                    let auth = auth.clone();
                    pending.push_back(
                        handshakes.spawn(async move { handshake(stream, &auth).await }),
                    );
                }
                // The peer went away before the accept, or file descriptors
                // ran out: neither is a reason to end the session.
                Err(e) => {
                    tracing::debug!(error = %e, "skill recorder accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
        }
    }
}

/// Receives one recording from the authenticated viewer on a loopback
/// WebSocket.
async fn receive_recording(
    listener: tokio::net::TcpListener,
    auth: RecorderAuth,
    timeout: Duration,
) -> Result<Vec<u8>, CuaError> {
    use futures_util::StreamExt;
    let fut = async {
        let mut ws = accept_recorder(listener, Arc::new(auth)).await;
        let mut data = vec![];
        // The viewer closes normally once it has sent everything. Any other
        // end leaves a recording with its last steps missing.
        let mut complete = false;
        while let Some(msg) = ws.next().await {
            match msg {
                Ok(tungstenite::Message::Binary(b)) => {
                    if data.len() + b.len() > MAX_RECORDING_BYTES {
                        return Err(CuaError::InvalidArgument("recording exceeds 1 GiB".into()));
                    }
                    data.extend_from_slice(&b);
                }
                Ok(tungstenite::Message::Close(frame)) => {
                    complete = frame.is_none_or(|f| f.code == CloseCode::Normal);
                    break;
                }
                Err(_) => break,
                Ok(_) => {}
            }
        }
        if !complete {
            return Err(CuaError::Http(format!(
                "the viewer disconnected before the whole recording arrived ({} bytes did); no \
                 skill was saved",
                data.len()
            )));
        }
        Ok(data)
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| CuaError::Timeout("recording timeout (30 minutes)".into()))?
}

/// The viewer URL in recording mode. The options go in the fragment, which the
/// viewer reads like the query: `record_url` holds the session token, and a
/// fragment is never sent to the viewer's server.
fn recording_viewer_url(mut viewer: url::Url, auth: &RecorderAuth) -> url::Url {
    let options = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("autorecord", "true")
        .append_pair("record_format", "mp4")
        .append_pair("record_url", &auth.record_url())
        .finish();
    let fragment = match viewer.fragment() {
        Some(f) if !f.is_empty() => format!("{f}&{options}"),
        _ => options,
    };
    viewer.set_fragment(Some(&fragment));
    viewer
}

/// Asks on the terminal until `accept`; an error at the end of input, where
/// asking again would never get an answer.
fn ask(
    prompt: &str,
    flag: &str,
    retry: &str,
    accept: impl Fn(&str) -> bool,
) -> Result<String, CuaError> {
    loop {
        eprint!("{}", util::printable(prompt));
        let _ = std::io::stderr().flush();
        let mut s = String::new();
        if std::io::stdin().read_line(&mut s).map_err(internal)? == 0 {
            return Err(CuaError::InvalidArgument(format!(
                "no answer on stdin; pass {flag}"
            )));
        }
        let s = s.trim();
        if accept(s) {
            return Ok(s.into());
        }
        crate::errln!("{retry}");
    }
}

/// `cua skills record`.
pub async fn cmd_record(
    viewer_url: String,
    cap: Captioner,
    name: Option<String>,
    description: Option<String>,
    out: &mut dyn Write,
) -> Result<i32, CuaError> {
    if let Some(n) = name.as_deref().filter(|n| !is_new_skill_name(n)) {
        return Err(CuaError::InvalidArgument(format!(
            "bad skill name {n:?}: use only letters, numbers, hyphens, and underscores"
        )));
    }
    // Before anything is recorded, not after.
    if let Some(d) = &description {
        front_matter_line(d)?;
    }
    let viewer = url::Url::parse(&viewer_url)
        .map_err(|e| CuaError::InvalidArgument(format!("viewer URL: {e}")))?;
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_err()
    {
        return Err(CuaError::ProviderNotConfigured(
            "ffmpeg is required for skill recording (brew install ffmpeg / apt install ffmpeg)"
                .into(),
        ));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(internal)?;
    let port = listener.local_addr().map_err(internal)?.port();
    let auth = RecorderAuth::new(&viewer, port)?;
    let u = recording_viewer_url(viewer, &auth);
    line(out, format!("Recording server started on port {port}"));
    line(
        out,
        "Recording starts when you connect; click 'Stop Recording' in the viewer when done.",
    );
    line(out, format!("Viewer: {u}"));
    let _ = out.flush();
    util::open_browser(u.as_str());
    let data = receive_recording(listener, auth, Duration::from_secs(30 * 60)).await?;
    if data.is_empty() {
        return Err(CuaError::InvalidArgument(
            "no recording data received".into(),
        ));
    }
    line(
        out,
        format!("Received {} bytes of recording data", data.len()),
    );
    let base = match name {
        Some(n) => n,
        None => ask(
            "Enter skill name: ",
            "--name",
            "Use only letters, numbers, hyphens, and underscores.",
            is_new_skill_name,
        )?,
    };
    let mut final_name = base.clone();
    let mut i = 1;
    // Not `exists`, which misses a dangling symlink.
    while skill_path(&final_name)?.symlink_metadata().is_ok() {
        final_name = format!("{base}-{i}");
        i += 1;
    }
    if final_name != base {
        line(
            out,
            format!("Skill \"{base}\" exists, using \"{final_name}\""),
        );
    }
    let description = match description {
        Some(d) => d,
        None => ask(
            "Describe what this skill demonstrates: ",
            "--description",
            "Description is required.",
            |d| !d.is_empty(),
        )?,
    };
    line(out, "Processing recording...");
    let steps = process_recording(&data, &final_name, &description, &cap).await?;
    line(
        out,
        format!(
            "Skill saved: {}",
            skill_path(&final_name)?.join("SKILL.md").display()
        ),
    );
    line(out, format!("Steps: {steps}"));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cua skills record <flags>` as the key it would use.
    fn key(flags: &[&str], stdin: &str, env: Option<&str>) -> Result<String, CuaError> {
        #[derive(clap::Parser)]
        struct P {
            #[command(flatten)]
            key: KeyArgs,
        }
        <P as clap::Parser>::parse_from([&["record"], flags].concat())
            .key
            .read(
                "anthropic",
                || Ok(stdin.into()),
                |var| {
                    assert_eq!(var, "ANTHROPIC_API_KEY");
                    env.map(str::to_string)
                },
            )
    }

    #[test]
    fn the_captioning_key_comes_from_a_file_stdin_or_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        let file = ["--api-key-file", path.to_str().unwrap()];
        std::fs::write(&path, "  sk-file\r\n").unwrap();
        assert_eq!(key(&file, "", Some("sk-env")).unwrap(), "sk-file");
        assert_eq!(
            key(&["--api-key-stdin"], "sk-stdin\n", Some("sk-env")).unwrap(),
            "sk-stdin"
        );
        assert_eq!(key(&[], "sk-stdin", Some("sk-env")).unwrap(), "sk-env");
        assert_eq!(key_env("openai"), "OPENAI_API_KEY");

        // An explicit source never falls back to the environment.
        for text in ["", " \n", "sk-one\nsk-two\n", "KEY = sk-one"] {
            std::fs::write(&path, text).unwrap();
            let e = key(&file, "", Some("sk-env")).unwrap_err().to_string();
            assert!(!e.contains("sk-"), "{e}");
        }
        std::fs::remove_file(&path).unwrap();
        assert!(key(&file, "", Some("sk-env")).is_err());
        assert!(key(&["--api-key-stdin"], "", Some("sk-env")).is_err());
        for env in [None, Some("")] {
            let e = key(&[], "sk-stdin", env).unwrap_err();
            assert!(matches!(e, CuaError::ProviderNotConfigured(_)), "{e:?}");
            assert!(e.to_string().contains("--api-key-file"), "{e}");
        }
    }

    #[test]
    fn a_captioning_key_on_the_command_line_is_refused_and_never_repeated() {
        for flags in [
            &["--api-key", "sk-argv"][..],
            &["--api-key=sk-argv"],
            &["-k", "sk-argv"],
            &["-ksk-argv"],
            &["--api-key"],
        ] {
            let e = key(flags, "sk-stdin", Some("sk-env")).unwrap_err();
            assert!(matches!(e, CuaError::InvalidArgument(_)), "{e:?}");
            let e = e.to_string();
            assert!(e.contains("--api-key-file") && !e.contains("sk-"), "{e}");
        }
    }

    /// A captioning endpoint that answers with a redirect gets no second
    /// request out of the client, so the key never reaches another host.
    #[tokio::test]
    async fn a_redirect_never_carries_the_captioning_key() {
        use axum::{Router, http::StatusCode, routing::post};
        async fn serve(app: Router) -> String {
            let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", l.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(l, app).await });
            url
        }
        let keys = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = keys.clone();
        let other = serve(Router::new().route(
            "/elsewhere",
            post(move |h: axum::http::HeaderMap| async move {
                let key = h.get("x-api-key").map(|v| v.to_str().unwrap().to_string());
                seen.lock().unwrap().extend(key);
            }),
        ))
        .await;
        let to = format!("{other}/elsewhere");
        let gateway = serve(Router::new().route(
            "/v1/messages",
            post(move || async move { (StatusCode::TEMPORARY_REDIRECT, [("location", to)]) }),
        ))
        .await;
        let r = caption_http()
            .post(format!("{gateway}/v1/messages"))
            .header("x-api-key", "test-key")
            .body("screenshot")
            .send()
            .await
            .unwrap();
        assert_eq!(*keys.lock().unwrap(), Vec::<String>::new());
        assert_eq!(r.status().as_u16(), 307);
    }

    #[test]
    fn front_matter() {
        let (n, d, b) =
            parse_front_matter("---\nname: x\ndescription: does y\n---\n\n# x\n").unwrap();
        assert_eq!((n.as_str(), d.as_str(), b.as_str()), ("x", "does y", "# x"));
        assert!(parse_front_matter("# no front matter").is_none());
    }

    #[test]
    fn recording_framing() {
        let json = br#"{"events":[]}"#;
        let mut data = (json.len() as u32).to_be_bytes().to_vec();
        data.extend(json);
        data.extend(b"MP4");
        let (v, mp4) = split_recording(&data).unwrap();
        assert!(v["events"].is_array());
        assert_eq!(mp4, b"MP4");
        assert!(split_recording(&data[..6]).is_err());
    }

    #[test]
    fn skill_names_cannot_escape() {
        assert!(skill_path("../x").is_err());
        for bad in ["", ".", "..", "/x", "a/b", "a\\b", "C:x", "a\nb", "a\0b"] {
            assert!(skill_path(bad).is_err(), "{bad:?}");
        }
        assert!(skill_path("ok-name").is_ok());
        assert!(is_new_skill_name("ok-name_1"));
        for bad in ["", "..", "a b", "a.b", "a\nb", "caf\u{e9}"] {
            assert!(!is_new_skill_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_new_skill_never_writes_into_something_already_there() {
        let home = tempfile::tempdir().unwrap();
        let skill = home.path().join("skills/demo");
        assert!(create_skill_dirs(&skill).unwrap().is_dir());
        assert!(create_skill_dirs(&skill).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for dir in [
                home.path().join("skills"),
                skill.clone(),
                skill.join("trajectory"),
            ] {
                let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
            }
            let outside = home.path().join("outside");
            std::fs::create_dir(&outside).unwrap();
            for target in [outside.clone(), home.path().join("missing")] {
                let link = home.path().join("skills/link");
                std::os::unix::fs::symlink(&target, &link).unwrap();
                assert!(create_skill_dirs(&link).is_err());
                std::fs::remove_file(&link).unwrap();
            }
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
            assert!(!home.path().join("missing").exists());
        }
    }

    const VIEWER: &str = "https://viewer.test";

    fn auth(port: u16) -> RecorderAuth {
        let viewer = url::Url::parse(&format!("{VIEWER}/viewer/#ticket=abc")).unwrap();
        RecorderAuth::new(&viewer, port).unwrap()
    }

    #[test]
    fn viewer_url_carries_the_session_in_the_fragment() {
        let viewer = url::Url::parse("https://viewer.test/viewer/?a=1#ticket=abc").unwrap();
        let auth = RecorderAuth::new(&viewer, 4321).unwrap();
        assert_eq!(auth.token.len(), 43, "32 bytes, base64url without padding");
        assert_ne!(
            auth.token,
            RecorderAuth::new(&viewer, 4321).unwrap().token,
            "one token per session"
        );
        let u = recording_viewer_url(viewer, &auth);
        assert_eq!(u.query(), Some("a=1"), "the server never sees the token");
        let options: Vec<(String, String)> =
            url::form_urlencoded::parse(u.fragment().unwrap().as_bytes())
                .into_owned()
                .collect();
        let expected = [
            ("ticket", "abc".to_string()),
            ("autorecord", "true".to_string()),
            ("record_format", "mp4".to_string()),
            (
                "record_url",
                format!("ws://127.0.0.1:4321/?token={}", auth.token),
            ),
        ];
        assert_eq!(options, expected.map(|(k, v)| (k.to_string(), v)));
    }

    #[test]
    fn origin_is_the_one_a_browser_sends() {
        for (viewer, origin) in [
            ("http://127.0.0.1:3211/viewer/", "http://127.0.0.1:3211"),
            ("http://[::1]:3211/viewer/", "http://[::1]:3211"),
            ("https://GW.example:443/a/viewer/", "https://gw.example"),
        ] {
            let viewer = url::Url::parse(viewer).unwrap();
            assert_eq!(RecorderAuth::new(&viewer, 1).unwrap().origin, origin);
        }
        // These have no origin of their own: their pages send `Origin: null`.
        for viewer in ["file:///tmp/viewer.html", "data:text/html,x"] {
            assert!(RecorderAuth::new(&url::Url::parse(viewer).unwrap(), 1).is_err());
        }
    }

    /// Sends one upgrade request and returns the status line's code.
    async fn upgrade_status(port: u16, target: &str, headers: &[(&str, &str)]) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let mut request = format!(
            "GET {target} HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
        );
        for (k, v) in headers {
            request.push_str(&format!("{k}: {v}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        // A refused connection is closed, so this ends.
        stream.read_to_string(&mut response).await.unwrap();
        response
            .split(' ')
            .nth(1)
            .and_then(|c| c.parse().ok())
            .unwrap_or_else(|| panic!("no status in {response:?}"))
    }

    /// Delivers a recording the way the viewer does.
    async fn deliver(url: &str, chunks: &[&[u8]]) {
        use futures_util::SinkExt;
        use tungstenite::client::IntoClientRequest;
        let mut request = url.into_client_request().unwrap();
        request
            .headers_mut()
            .insert(header::ORIGIN, VIEWER.parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        for chunk in chunks {
            ws.send(tungstenite::Message::Binary(chunk.to_vec().into()))
                .await
                .unwrap();
        }
        ws.close(None).await.unwrap();
    }

    type Receiving = tokio::task::JoinHandle<Result<Vec<u8>, CuaError>>;

    /// A session that is waiting for its recording: port, token, record URL.
    async fn session(timeout: Duration) -> (u16, String, String, Receiving) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let auth = auth(port);
        let (token, url) = (auth.token.clone(), auth.record_url());
        let task = tokio::spawn(receive_recording(listener, auth, timeout));
        (port, token, url, task)
    }

    #[tokio::test]
    async fn bad_tokens_are_refused_and_the_viewer_still_delivers() {
        let (port, token, url, task) = session(Duration::from_secs(30)).await;
        let host = format!("127.0.0.1:{port}");
        let headers = [("Host", host.as_str()), ("Origin", VIEWER)];
        let other = auth(port).token;
        for target in [
            "/".to_string(),
            "/?token=".to_string(),
            format!("/?token={other}"),
            format!("/?token={}", &token[..42]),
            format!("/?token={token}A"),
            format!("/?TOKEN={token}"),
            format!("/{token}"),
            // Twice, whichever comes first, and however it is spelled.
            format!("/?token={token}&token={token}"),
            format!("/?token={other}&token={token}"),
            format!("/?token={token}&%74oken={other}"),
        ] {
            assert_eq!(
                upgrade_status(port, &target, &headers).await,
                401,
                "{target}"
            );
        }
        deliver(&url, &[b"one", b"two"]).await;
        assert_eq!(task.await.unwrap().unwrap(), b"onetwo");
    }

    #[tokio::test]
    async fn bad_hosts_and_origins_are_refused_and_the_viewer_still_delivers() {
        let (port, token, url, task) = session(Duration::from_secs(30)).await;
        let target = format!("/?token={token}");
        let host = format!("127.0.0.1:{port}");
        let host = host.as_str();
        let rebound = format!("evil.test:{port}");
        let suffixed = format!("localhost.evil.test:{port}");
        let cases: Vec<Vec<(&str, &str)>> = vec![
            vec![("Host", host)],
            vec![("Host", host), ("Origin", "null")],
            vec![("Host", host), ("Origin", "https://evil.test")],
            vec![("Host", host), ("Origin", "http://viewer.test")],
            vec![("Host", host), ("Origin", "https://viewer.test:8443")],
            vec![("Host", host), ("Origin", "https://viewer.test.evil.test")],
            vec![("Host", host), ("Origin", VIEWER), ("Origin", VIEWER)],
            vec![
                ("Host", host),
                ("Origin", VIEWER),
                ("Origin", "https://evil.test"),
            ],
            vec![("Origin", VIEWER)],
            vec![("Host", "127.0.0.1"), ("Origin", VIEWER)],
            vec![("Host", "127.0.0.1:1"), ("Origin", VIEWER)],
            vec![("Host", &rebound), ("Origin", VIEWER)],
            vec![("Host", &suffixed), ("Origin", VIEWER)],
            vec![("Host", host), ("Host", host), ("Origin", VIEWER)],
            vec![("Host", host), ("Host", &rebound), ("Origin", VIEWER)],
        ];
        for headers in cases {
            assert_eq!(
                upgrade_status(port, &target, &headers).await,
                403,
                "{headers:?}"
            );
        }
        // `localhost` names the same listener.
        deliver(&url.replace("127.0.0.1", "localhost"), &[b"ok"]).await;
        assert_eq!(task.await.unwrap().unwrap(), b"ok");
    }

    #[tokio::test]
    async fn stalled_connections_do_not_keep_the_viewer_out() {
        use tokio::io::AsyncWriteExt;
        let (port, _, url, task) = session(Duration::from_secs(30)).await;
        let mut stalled = vec![];
        for i in 0..MAX_PENDING_HANDSHAKES * 2 {
            let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            if i % 2 == 0 {
                s.write_all(b"GET / HTTP/1.1\r\nHost:").await.unwrap();
            }
            stalled.push(s);
        }
        // Garbage, and a peer that leaves at once.
        let mut garbage = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        garbage.write_all(b"\x16\x03\x01\r\n\r\n").await.unwrap();
        drop(garbage);
        tokio::time::timeout(HANDSHAKE_TIMEOUT / 2, deliver(&url, &[b"ok"]))
            .await
            .expect("the viewer does not wait for stalled handshakes");
        assert_eq!(task.await.unwrap().unwrap(), b"ok");
    }

    #[tokio::test]
    async fn a_stalled_handshake_is_dropped() {
        use tokio::io::AsyncReadExt;
        let (port, _, _, task) = session(Duration::from_secs(30)).await;
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let read = tokio::time::timeout(HANDSHAKE_TIMEOUT * 2, s.read(&mut [0u8; 1])).await;
        assert_eq!(read.expect("closed by the server").unwrap(), 0);
        task.abort();
    }

    #[tokio::test]
    async fn refused_connections_do_not_extend_the_deadline() {
        let (port, _, _, task) = session(Duration::from_millis(500)).await;
        assert_eq!(upgrade_status(port, "/", &[]).await, 403);
        assert!(matches!(task.await.unwrap(), Err(CuaError::Timeout(_))));
    }
}
