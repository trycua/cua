// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `apps`, `computer` and `browser`: each command becomes the arguments of the
//! MCP tool of the same name and runs through the daemon in a named session.
//! `--json` prints the tool's own result, untouched.

use super::args::{
    AppsCommand, BrowserCommand, ComputerCommand, ControlArgs, ObserveArgs, PageArgs, PictureArgs,
    Selection, ToolArgs,
};
use super::{client, exit, terminal, usage};
use cua_driver_core::ipc::lanes::LiveGrant as Grant;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// Keep the options that were given.
fn given(fields: Value) -> Map<String, Value> {
    let Value::Object(mut fields) = fields else {
        unreachable!("tool arguments are an object")
    };
    fields.retain(|_, value| !value.is_null() && *value != json!(false));
    fields
}

pub(super) fn apps_args(command: Option<&AppsCommand>) -> Map<String, Value> {
    given(match command {
        None => json!({}),
        Some(AppsCommand::Select {
            target,
            display,
            focus,
        }) => {
            let select = match target {
                Selection::App(pid) => json!(pid),
                Selection::Desktop => json!("desktop"),
            };
            json!({"select":select, "display":display, "focus":focus})
        }
        Some(AppsCommand::Launch { name, urls, focus }) => {
            let urls = (!urls.is_empty()).then_some(urls);
            json!({"launch":name, "urls":urls, "focus":focus})
        }
        Some(AppsCommand::Open { urls, focus }) => json!({"urls":urls, "focus":focus}),
    })
}

fn control(target: &ControlArgs) -> Value {
    Value::Object(given(
        json!({"row":target.row, "name":target.name, "point":target.point}),
    ))
}

pub(super) fn computer_args(
    command: Option<&ComputerCommand>,
    observe: &ObserveArgs,
    picture: &PictureArgs,
) -> Map<String, Value> {
    let action = match command {
        None | Some(ComputerCommand::Desktop { .. }) => None,
        Some(ComputerCommand::Click(target)) => Some(json!({"click":control(target)})),
        Some(ComputerCommand::DoubleClick(target)) => Some(json!({"double_click":control(target)})),
        Some(ComputerCommand::RightClick(target)) => Some(json!({"right_click":control(target)})),
        Some(ComputerCommand::Hover { to }) => Some(json!({"hover":to})),
        Some(ComputerCommand::Drag {
            from: [x1, y1],
            to: [x2, y2],
        }) => Some(json!({"drag":[x1, y1, x2, y2]})),
        Some(ComputerCommand::Scroll {
            direction,
            amount,
            at: [x, y],
        }) => Some(json!({"scroll":{"x":x, "y":y, "direction":direction, "amount":amount}})),
        Some(ComputerCommand::Type {
            text,
            row,
            name,
            point,
            replace,
        }) => {
            let mut field = given(json!({"row":row, "name":name, "point":point}));
            Some(if field.is_empty() {
                json!({ "insert": text })
            } else {
                field.insert("value".into(), json!(text));
                json!({(if *replace { "set" } else { "type" }): field})
            })
        }
        Some(ComputerCommand::Key { key, modifiers }) if modifiers.is_empty() => {
            Some(json!({ "key": key }))
        }
        Some(ComputerCommand::Key { key, modifiers }) => {
            Some(json!({"key":{"key":key, "modifiers":modifiers}}))
        }
        Some(ComputerCommand::Shortcut { shortcut }) => Some(json!({ "shortcut": shortcut })),
        Some(ComputerCommand::Menu { path }) => Some(json!({ "menu": path })),
        Some(ComputerCommand::Expect { text }) => Some(json!({ "expect": text })),
    };
    let (target, display) = match command {
        Some(ComputerCommand::Desktop { display }) => (Some("desktop"), display.as_deref()),
        _ => (None, None),
    };
    given(json!({
        "target":target, "display":display,
        "view":observe.view, "window":observe.window,
        "actions":action.map(|action| [action]),
        "query":observe.query, "image_only":observe.image_only,
        "wait_ms":observe.wait_ms, "wait_for":observe.wait_for,
        "format":picture.format, "quality":picture.quality, "max_width":picture.max_width,
    }))
}

pub(super) fn browser_args(
    command: Option<&BrowserCommand>,
    page: &PageArgs,
    picture: &PictureArgs,
) -> Map<String, Value> {
    let at = |point: &Option<[f64; 2]>| match point {
        Some([x, y]) => (Some(*x), Some(*y)),
        None => (None, None),
    };
    let step = match command {
        None | Some(BrowserCommand::Tabs) => None,
        Some(BrowserCommand::Navigate { url }) => Some(json!({ "navigate": url })),
        Some(BrowserCommand::Click(target)) => {
            let (x, y) = at(&target.point);
            Some(json!({"click":given(json!({"selector":target.selector, "x":x, "y":y}))}))
        }
        Some(BrowserCommand::Type {
            text,
            selector,
            replace,
        }) => Some(
            json!({"type":given(json!({"text":text, "selector":selector, "replace":replace}))}),
        ),
        Some(BrowserCommand::Scroll {
            direction,
            amount,
            at: point,
        }) => {
            let (x, y) = at(point);
            let fields = json!({"direction":direction, "amount":amount, "x":x, "y":y});
            Some(json!({"scroll":given(fields)}))
        }
        Some(BrowserCommand::Eval { code }) => Some(json!({ "eval": code })),
        Some(BrowserCommand::Cdp { method, params }) => {
            Some(Value::Object(given(json!({"cdp":method, "params":params}))))
        }
        Some(BrowserCommand::Tab { id }) => Some(json!({ "tab": id })),
    };
    given(json!({
        "pid":page.pid, "app":page.app, "window_id":page.window_id,
        "profile":page.profile, "tab":page.tab, "query":page.query, "image":page.image,
        "steps":step.map(|step| [step]),
        "format":picture.format, "quality":picture.quality, "max_width":picture.max_width,
    }))
}

/// `--args` replaces the tool's other options instead of mixing with them.
fn tool_args(call: &ToolArgs, built: Map<String, Value>) -> Result<Value, String> {
    let Some(text) = call.args.as_deref() else {
        return Ok(Value::Object(built));
    };
    if !built.is_empty() {
        return Err("--args holds every argument of the tool. Leave out its other options".into());
    }
    let text = if text == "-" {
        std::io::read_to_string(std::io::stdin()).map_err(|e| format!("reading stdin: {e}"))?
    } else {
        text.to_owned()
    };
    // PowerShell prepends a byte order mark to what it pipes.
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("--args is not JSON: {e}"))?;
    if !value.is_object() {
        return Err("--args needs a JSON object".into());
    }
    Ok(value)
}

/// Run one tool call and print its result.
pub(super) fn run(
    tool: &str,
    call: &ToolArgs,
    picture: Option<&PictureArgs>,
    focus: bool,
    built: Map<String, Value>,
) {
    let args = tool_args(call, built).unwrap_or_else(|error| usage(format!("error: {error}")));
    let foreground = picture.is_some_and(|picture| picture.foreground);
    let grant = Grant {
        foreground: foreground && tool == "computer",
        allow_foreground: foreground || focus,
        // The display is selected by name, in this session, by this caller.
        desktop: true,
        ..Grant::default()
    };
    let session = terminal::session(call.session.as_deref())
        .unwrap_or_else(|error| usage(format!("error: {error}")));
    let socket = call.socket.path();
    client::require_daemon(&socket, || {
        format!(
            "Cua Driver daemon is not running on {socket}.\n{}",
            client::daemon_start_hint(&socket)
        )
    });
    let result =
        cua_driver_live::call_tool(&socket, &session, grant, tool, &args).unwrap_or_else(|error| {
            eprintln!("cua-driver {tool}: {error:#}");
            exit(1)
        });
    let out = picture.and_then(|picture| picture.out.as_deref());
    let saved = match (image(&result), out) {
        // With --json the picture is in the result already.
        (None, None) => None,
        (Some(_), None) if call.json => None,
        (None, Some(_)) => Some(Err("the result has no screenshot".to_owned())),
        (Some(image), out) => Some(save(image, out, &session)),
    };
    if call.json {
        println!("{result}");
    } else {
        for text in texts(&result) {
            println!("{text}");
        }
        if let Some(Ok(path)) = &saved {
            println!("Screenshot: {}", path.display());
        }
    }
    let failed = result["isError"] == true;
    // A failed call already says why it has no picture.
    if let Some(Err(error)) = saved.filter(|_| !failed || image(&result).is_some()) {
        eprintln!("The {tool} command ran, but its screenshot was not saved: {error}");
        exit(1);
    }
    if failed {
        exit(1);
    }
}

fn content(result: &Value) -> impl Iterator<Item = &Value> {
    result["content"].as_array().into_iter().flatten()
}

fn texts(result: &Value) -> impl Iterator<Item = &str> {
    content(result).filter_map(|item| item["text"].as_str())
}

/// The base64 data and MIME type of the result's picture.
fn image(result: &Value) -> Option<(&str, &str)> {
    content(result).find_map(|item| Some((item["data"].as_str()?, item["mimeType"].as_str()?)))
}

/// Write the picture to `out`, or to the session's own file, which each
/// command replaces. Only this user can read it.
fn save((data, mime): (&str, &str), out: Option<&Path>, session: &str) -> Result<PathBuf, String> {
    use base64::Engine as _;
    use sha2::{Digest as _, Sha256};
    use std::io::Write as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|error| format!("it is not valid base64: {error}"))?;
    let path = out.map(Path::to_owned).unwrap_or_else(|| {
        let key = format!("{:x}", Sha256::digest(session.as_bytes()));
        let extension = if mime == "image/jpeg" { "jpg" } else { "png" };
        crate::bundle::app_paths()
            .state_dir
            .join("views")
            .join(format!("{}.{extension}", &key[..16]))
    });
    let failed = |error: std::io::Error| format!("writing {}: {error}", path.display());
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    if out.is_none() {
        std::fs::create_dir_all(directory).map_err(failed)?;
    }
    // Created readable by its owner only, and never seen half written.
    let mut file = tempfile::NamedTempFile::new_in(directory).map_err(failed)?;
    file.write_all(&bytes).map_err(failed)?;
    file.persist(&path).map_err(|error| failed(error.error))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::super::{parse, Cmd};
    use super::*;

    /// The tool and the arguments a command line stands for.
    fn request(words: &[&str]) -> (&'static str, Value) {
        let (cli, _) = parse(words.iter().map(|word| (*word).to_owned()).collect())
            .unwrap_or_else(|error| panic!("{words:?}: {error}"));
        let (tool, call, built) = match cli.command.expect("a command") {
            Cmd::Apps { call, command } => ("apps", call, apps_args(command.as_ref())),
            Cmd::Computer {
                call,
                picture,
                observe,
                command,
            } => (
                "computer",
                call,
                computer_args(command.as_ref(), &observe, &picture),
            ),
            Cmd::Browser {
                call,
                picture,
                page,
                command,
            } => (
                "browser",
                call,
                browser_args(command.as_ref(), &page, &picture),
            ),
            other => panic!("{other:?}"),
        };
        (tool, tool_args(&call, built).unwrap())
    }

    /// Word for word what an MCP client sends, and every one of them valid for
    /// the schema that client is given.
    #[test]
    fn each_command_is_the_mcp_call_of_the_same_name() {
        let tools = cua_driver_live::tool_list();
        let schema = |name: &str| {
            let tools = tools["tools"].as_array().unwrap();
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            jsonschema::validator_for(&tool["inputSchema"]).unwrap()
        };
        for (words, tool, expected) in [
            (&["apps"][..], "apps", json!({})),
            (
                &["apps", "select", "844", "--focus"],
                "apps",
                json!({"select":844, "focus":true}),
            ),
            (
                &["apps", "select", "desktop", "--display", "2"],
                "apps",
                json!({"select":"desktop", "display":"2"}),
            ),
            (
                &[
                    "apps",
                    "launch",
                    "Google Chrome",
                    "--url",
                    "https://a.test",
                    "--url",
                    "https://b.test",
                ],
                "apps",
                json!({"launch":"Google Chrome", "urls":["https://a.test", "https://b.test"]}),
            ),
            (
                &["apps", "open", "https://a.test"],
                "apps",
                json!({"urls":["https://a.test"]}),
            ),
            (
                &["computer", "--query", "Compose|Send", "--max-width", "900"],
                "computer",
                json!({"query":"Compose|Send", "max_width":900}),
            ),
            (
                &["computer", "--image-only"],
                "computer",
                json!({"image_only":true}),
            ),
            (
                &[
                    "computer",
                    "desktop",
                    "--display",
                    "2",
                    "--format",
                    "jpeg",
                    "--quality",
                    "60",
                ],
                "computer",
                json!({"target":"desktop", "display":"2", "format":"jpeg", "quality":60}),
            ),
            (
                &["computer", "click", "--row", "4"],
                "computer",
                json!({"actions":[{"click":{"row":4}}]}),
            ),
            (
                &["computer", "click", "--name", "4", "--view", "7"],
                "computer",
                json!({"view":7, "actions":[{"click":{"name":"4"}}]}),
            ),
            (
                &["computer", "double-click", "--point", "148,218"],
                "computer",
                json!({"actions":[{"double_click":{"point":[148,218]}}]}),
            ),
            (
                &[
                    "computer",
                    "right-click",
                    "--row",
                    "0",
                    "--wait-for",
                    "window",
                ],
                "computer",
                json!({"actions":[{"right_click":{"row":0}}], "wait_for":"window"}),
            ),
            (
                &["computer", "type", "Hello"],
                "computer",
                json!({"actions":[{"insert":"Hello"}]}),
            ),
            (
                &["computer", "type", "Hello", "--row", "2"],
                "computer",
                json!({"actions":[{"type":{"row":2, "value":"Hello"}}]}),
            ),
            (
                &["computer", "type", "Ada", "--name", "Name", "--replace"],
                "computer",
                json!({"actions":[{"set":{"name":"Name", "value":"Ada"}}]}),
            ),
            (
                &["computer", "key", "enter"],
                "computer",
                json!({"actions":[{"key":"enter"}]}),
            ),
            (
                &["computer", "shortcut", "save"],
                "computer",
                json!({"actions":[{"shortcut":"save"}]}),
            ),
            (
                &["computer", "hover", "80,40", "--wait-ms", "2000"],
                "computer",
                json!({"actions":[{"hover":[80,40]}], "wait_ms":2000}),
            ),
            (
                &["computer", "drag", "1,2", "3,4"],
                "computer",
                json!({"actions":[{"drag":[1,2,3,4]}]}),
            ),
            (
                &["computer", "scroll", "down", "3", "--at", "5,6"],
                "computer",
                json!({"actions":[{"scroll":{"x":5,"y":6,"direction":"down","amount":3}}]}),
            ),
            (
                &["computer", "expect", "Sent"],
                "computer",
                json!({"actions":[{"expect":"Sent"}]}),
            ),
            (
                &[
                    "computer",
                    "--args",
                    r#"{"view":1,"actions":[{"key":"tab"},{"insert":"x"}]}"#,
                ],
                "computer",
                json!({"view":1, "actions":[{"key":"tab"},{"insert":"x"}]}),
            ),
            (&["browser"], "browser", json!({})),
            (
                &[
                    "browser",
                    "tabs",
                    "--app",
                    "Google Chrome",
                    "--profile",
                    "existing",
                ],
                "browser",
                json!({"app":"Google Chrome", "profile":"existing"}),
            ),
            (
                &[
                    "browser",
                    "navigate",
                    "https://github.com",
                    "--profile",
                    "isolated",
                ],
                "browser",
                json!({"profile":"isolated", "steps":[{"navigate":"https://github.com"}]}),
            ),
            (
                &["browser", "click", "--selector", "#go", "--image"],
                "browser",
                json!({"image":true, "steps":[{"click":{"selector":"#go"}}]}),
            ),
            (
                &["browser", "click", "--point", "1.5,2"],
                "browser",
                json!({"steps":[{"click":{"x":1.5, "y":2.0}}]}),
            ),
            (
                &["browser", "type", "", "--selector", "#n", "--replace"],
                "browser",
                json!({"steps":[{"type":{"text":"", "selector":"#n", "replace":true}}]}),
            ),
            (
                &["browser", "scroll", "down"],
                "browser",
                json!({"steps":[{"scroll":{"direction":"down"}}]}),
            ),
            (
                &["browser", "eval", "1 + 1"],
                "browser",
                json!({"steps":[{"eval":"1 + 1"}]}),
            ),
            (
                &["browser", "cdp", "Page.reload", r#"{"ignoreCache":true}"#],
                "browser",
                json!({"steps":[{"cdp":"Page.reload", "params":{"ignoreCache":true}}]}),
            ),
            (
                &["browser", "tab", "t2"],
                "browser",
                json!({"steps":[{"tab":"t2"}]}),
            ),
        ] {
            let (name, args) = request(words);
            assert_eq!((name, &args), (tool, &expected), "{words:?}");
            let errors: Vec<_> = schema(tool)
                .iter_errors(&args)
                .map(|error| error.to_string())
                .collect();
            assert!(errors.is_empty(), "{words:?}: {errors:?}");
        }
        // A chord is the one thing the CLI can say that the schema leaves out.
        let (_, chord) = request(&["computer", "key", "end", "--modifiers", "cmd,shift"]);
        assert_eq!(
            chord,
            json!({"actions":[{"key":{"key":"end", "modifiers":["cmd","shift"]}}]})
        );
    }

    #[test]
    fn raw_arguments_do_not_mix_with_options() {
        let call = |args: &str| ToolArgs {
            args: Some(args.into()),
            ..Default::default()
        };
        let options = given(json!({"query":"x"}));
        assert!(tool_args(&call("{}"), options).is_err());
        for bad in ["[]", "1", "{", ""] {
            assert!(tool_args(&call(bad), Map::new()).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_picture_goes_where_asked_and_only_its_owner_can_read_it() {
        let directory = tempfile::tempdir().unwrap();
        let out = directory.path().join("shot.png");
        let result = json!({"content":[
            {"type":"text","text":"done"},
            {"type":"image","data":"Zmlyc3Q=","mimeType":"image/png"}
        ]});
        assert_eq!(texts(&result).collect::<Vec<_>>(), ["done"]);
        let picture = image(&result).unwrap();
        assert_eq!(save(picture, Some(&out), "s").unwrap(), out);
        assert_eq!(std::fs::read(&out).unwrap(), b"first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&out).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
        // A failed save leaves the earlier file as it was.
        assert!(save(("not base64!", "image/png"), Some(&out), "s").is_err());
        assert_eq!(std::fs::read(&out).unwrap(), b"first");
        let missing = directory.path().join("missing").join("shot.png");
        assert!(save(picture, Some(&missing), "s").is_err());
    }
}
