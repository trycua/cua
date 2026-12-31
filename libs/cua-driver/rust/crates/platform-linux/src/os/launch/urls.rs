// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Resolve the whole request before spawning anything. In particular a bad
//! Exec line in the last handler must not leave the first URL already open.

use super::{check_argument, failed, Plan};
use crate::{
    foreign_toplevel_pid::desktop_exec_tokens,
    installed_apps::defaults::{launcher, Launcher},
};
use cua_driver_core::{
    desktop_state::{foreground::operation_deadline, spawn_blocking},
    os::Refusal,
    PreferredApp,
};
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::{io::AsyncReadExt, time::Instant};
use url::Url;

/// A file can appear as a URI (%u/%U) or a decoded absolute path (%f/%F).
struct Target {
    original: String,
    uri: String,
    path: Option<String>,
}

impl Target {
    fn new(original: String) -> Self {
        let (uri, path) = match Url::parse(&original) {
            Ok(url) if url.scheme() == "file" => (original.clone(), url.to_file_path().ok()),
            Ok(_) => (original.clone(), None),
            Err(_) => {
                let path = std::path::absolute(&original).ok();
                let uri = path.as_ref().and_then(|p| Url::from_file_path(p).ok());
                (uri.map_or_else(|| original.clone(), Into::into), path)
            }
        };
        let path = path.and_then(|p| p.into_os_string().into_string().ok());
        Self {
            original,
            uri,
            path,
        }
    }

    async fn handler(&self, deadline: Instant) -> Option<String> {
        let mime = if let Some(path) = &self.path {
            query("filetype", path, deadline).await?
        } else {
            let url = Url::parse(&self.uri).ok()?;
            if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
                return None;
            }
            format!("x-scheme-handler/{}", url.scheme())
        };
        let mut default = query("default", &mime, deadline).await;
        // Generic xdg-mime can miss the inherited text/plain association
        // for text subtypes such as text/x-log.
        if default.is_none() && mime.starts_with("text/") && mime != "text/plain" {
            default = query("default", "text/plain", deadline).await;
        }
        Some(default?.strip_suffix(".desktop")?.to_owned())
    }
}

/// A slow desktop helper cannot hold up the launch indefinitely. Only a
/// single, short answer is useful, and none of the driver's streams are shared.
async fn query(kind: &str, value: &str, deadline: Instant) -> Option<String> {
    if Instant::now() >= deadline {
        return None;
    }
    tokio::time::timeout_at(deadline, async {
        let mut child = tokio::process::Command::new("xdg-mime")
            .args(["query", kind, value])
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut text = String::new();
        child
            .stdout
            .take()?
            .take(4097)
            .read_to_string(&mut text)
            .await
            .ok()?;
        let answer = text.trim();
        (text.len() <= 4096
            && !answer.is_empty()
            && !answer.chars().any(char::is_control)
            && child.wait().await.ok()?.success())
        .then(|| answer.to_owned())
    })
    .await
    .ok()?
}

pub(super) async fn resolve(
    urls: Vec<String>,
    browser: Option<PreferredApp>,
    additional: &[String],
) -> Result<Vec<Plan>, Refusal> {
    let deadline = operation_deadline(Duration::from_secs(2)).into();
    let mut groups: Vec<(Option<String>, Vec<Target>)> = Vec::new();
    for url in urls {
        check_argument(&url)?;
        let target = Target::new(url);
        if let Some(path) = &target.path {
            check_argument(path)?;
        }
        // Core has already checked the browser against session policy. Never
        // re-query or substitute a different browser after that decision.
        let id = match &browser {
            Some(app) => Some(app.identifier.clone()),
            None => target.handler(deadline).await,
        };
        if let Some((_, targets)) = groups.last_mut().filter(|(last, _)| *last == id) {
            targets.push(target);
        } else {
            groups.push((id, vec![target]));
        }
    }
    let mut plans = Vec::new();
    for (id, targets) in groups {
        let entry = match id {
            Some(id) => spawn_blocking(move || launcher(&id))
                .await
                .map_err(Refusal::task)?,
            None => None,
        };
        if let Some(entry) = entry {
            expand(&mut plans, entry, &targets, additional)?;
        } else if browser.is_some() {
            return Err(failed(
                "The authorized browser launcher is no longer available.",
            ));
        } else {
            plans.extend(
                targets
                    .into_iter()
                    .map(|target| Plan::Open(target.original)),
            );
        }
    }
    Ok(plans)
}

fn expand(
    plans: &mut Vec<Plan>,
    entry: Launcher,
    targets: &[Target],
    additional: &[String],
) -> Result<(), Refusal> {
    let entry = Arc::new(entry);
    let exec = entry.exec.as_deref().unwrap_or_default();
    check_argument(exec)?;
    let words = desktop_exec_tokens(exec).unwrap_or_default();
    for word in &words {
        check_argument(word)?;
    }
    // A singular field code requests one invocation per item. Keep other
    // targets together in their original order, including for %U and %F.
    let single = words.iter().any(|s| matches!(s.as_str(), "%u" | "%f"));
    for batch in targets.chunks(if single { 1 } else { targets.len() }) {
        let mut argv = arguments(&entry, &words, batch);
        if let Some(argv) = &mut argv {
            argv.extend_from_slice(additional);
            for arg in argv.iter() {
                check_argument(arg)?;
            }
        }
        plans.push(Plan::Handler {
            entry: entry.clone(),
            argv,
            urls: batch.iter().map(|target| target.original.clone()).collect(),
        });
    }
    Ok(())
}

/// Leave terminal, D-Bus-only and unsupported entries to the desktop's
/// launcher for this exact file. Never turn a target into the program.
fn arguments(entry: &Launcher, words: &[String], targets: &[Target]) -> Option<Vec<String>> {
    let (program, args) = words.split_first()?;
    if entry.terminal || program.is_empty() || program.contains('%') {
        return None;
    }
    let mut argv = vec![program.clone()];
    let mut supplied = false;
    for arg in args {
        match arg.as_str() {
            "%u" | "%U" => {
                argv.extend(targets.iter().map(|t| t.uri.clone()));
                supplied = true;
            }
            "%f" | "%F" => {
                for target in targets {
                    argv.push(target.path.clone()?);
                }
                supplied = true;
            }
            "%i" => {
                if let Some(icon) = &entry.icon {
                    argv.extend(["--icon".to_owned(), icon.clone()]);
                }
            }
            "%c" => argv.push(entry.name.clone()),
            "%k" => argv.push(entry.path.to_str()?.to_owned()),
            _ if arg.replace("%%", "").contains('%') => return None,
            _ => argv.push(arg.replace("%%", "%")),
        }
    }
    if !supplied {
        argv.extend(targets.iter().map(|t| t.original.clone()));
    }
    Some(argv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env;
    use cua_driver_core::{os::RefusalCode, wire::Operation, PreferredAppSource};
    use std::{env, fs};

    fn commands(exec: &str, urls: &[&str]) -> Result<Vec<Vec<String>>, Refusal> {
        let entry = Launcher {
            path: "/home/apps/read.desktop".into(),
            identifier: "read".into(),
            name: "Log Reader".into(),
            startup_wm_class: None,
            exec: Some(exec.into()),
            icon: Some("log".into()),
            directory: None,
            terminal: false,
        };
        let targets: Vec<_> = urls.iter().map(|s| Target::new(s.to_string())).collect();
        let mut plans = Vec::new();
        expand(&mut plans, entry, &targets, &[])?;
        Ok(plans
            .into_iter()
            .map(|plan| match plan {
                Plan::Handler {
                    argv: Some(argv), ..
                } => argv,
                _ => panic!("expected direct launch, got {plan:?}"),
            })
            .collect())
    }

    #[test]
    fn exec_substitutes_arguments_in_place_without_splitting_or_reinterpreting_them() {
        let web = [
            "http://example.test/a?x=1&y=2",
            "https://example.test/%20#test",
        ];
        let files = ["file:///tmp/log%20%25u", "/tmp/second log"];
        assert_eq!(
            commands(r#""/opt/My App" "one arg" %U --end"#, &web).unwrap(),
            [vec!["/opt/My App", "one arg", web[0], web[1], "--end"]]
        );
        assert_eq!(
            commands("web %u", &web).unwrap(),
            [["web", web[0]], ["web", web[1]]]
        );
        assert_eq!(
            commands("read %f", &files).unwrap(),
            [["read", "/tmp/log %u"], ["read", files[1]]]
        );
        assert_eq!(
            commands("read %F --end", &files).unwrap(),
            [["read", "/tmp/log %u", files[1], "--end"]]
        );
        assert_eq!(
            commands("read %U", &files).unwrap(),
            [["read", files[0], "file:///tmp/second%20log"]]
        );
        assert_eq!(
            commands("read %c %i %k 100%%", &files).unwrap(),
            [[
                "read",
                "Log Reader",
                "--icon",
                "log",
                "/home/apps/read.desktop",
                "100%",
                files[0],
                files[1]
            ]]
        );
    }

    #[test]
    fn a_desktop_entry_cannot_enable_remote_debugging() {
        for exec in [
            "browser --REMOTE-debugging-port=0 %U",
            r#"browser --remote-"debugging-pipe" %u"#,
        ] {
            let err = commands(exec, &["https://example.test"]).unwrap_err();
            assert_eq!(err.fault().unwrap().code, RefusalCode::InvalidArguments);
            assert!(err.to_string().contains("browser_prepare"));
        }
    }

    #[tokio::test]
    async fn urls_use_the_bound_browser_or_the_exact_mime_default() {
        if env::var_os("CUA_TEST_CHILD").is_none() {
            let dir = tempfile::tempdir().unwrap();
            let case =
                "os::launch::urls::tests::urls_use_the_bound_browser_or_the_exact_mime_default";
            test_env::assert_passes(&mut super::super::tests::xdg_child(
                case,
                dir.path(),
                "reader %F",
            ));
            return;
        }
        let root = std::path::PathBuf::from(env::var_os("HOME").unwrap());
        let web = vec![
            "http://example.org/a".to_owned(),
            "https://example.net/b".to_owned(),
        ];
        let browser = PreferredApp {
            identifier: "web".into(),
            name: "Bound Browser".into(),
            source: PreferredAppSource::OsDefault,
        };
        let bound = resolve(web.clone(), Some(browser.clone()), &[])
            .await
            .unwrap();
        assert!(
            matches!(&bound[..], [Plan::Handler { entry, argv: Some(argv), .. }]
            if entry.identifier == "web" && argv[1..] == web)
        );
        let scheme = resolve(web, None, &[]).await.unwrap();
        assert!(
            matches!(&scheme[..], [Plan::Handler { entry, .. }] if entry.identifier == "other")
        );
        let file = root.join("archive access.log");
        let uri = Url::from_file_path(&file).unwrap().to_string();
        let path = file.to_str().unwrap();
        let plans = resolve(vec![uri.clone(), path.into()], None, &["--extra".into()])
            .await
            .unwrap();
        assert!(
            matches!(&plans[..], [Plan::Handler { entry, argv: Some(argv), .. }]
            if entry.name == "Log Reader" && argv == &["reader", path, path, "--extra"])
        );

        // A stale authorized browser is a refusal, never a new association.
        fs::remove_file(root.join("applications/web.desktop")).unwrap();
        assert!(
            resolve(vec!["https://example.org".into()], Some(browser), &[])
                .await
                .is_err()
        );
        fs::write(
            root.join("applications/log.desktop"),
            "[Desktop Entry]\nName=Bad\nExec=reader --remote-debugging-pipe %f\n",
        )
        .unwrap();
        let tool = crate::registry::State::new().tool(Operation::Launch);
        let denied = tool
            .invoke(serde_json::json!({"urls": ["custom:one", uri]}))
            .await;
        assert_eq!(
            denied.structured_content.unwrap()["code"],
            "invalid_arguments"
        );
        assert!(
            !root.join("opened").exists(),
            "a partial batch was launched"
        );

        // An unavailable desktop ID and an unsupported protocol both fall
        // back to xdg-open, with each target passed exactly once.
        fs::remove_file(root.join("applications/log.desktop")).unwrap();
        let opened = tool
            .invoke(serde_json::json!({"urls": [uri, "custom:two"]}))
            .await;
        let app = opened.structured_content.unwrap();
        assert_eq!(app["name"], "xdg-open");
        assert!(app["pid"].is_null());
        assert_eq!(
            fs::read_to_string(root.join("opened")).unwrap(),
            format!("{uri}\ncustom:two\n")
        );

        fs::write(root.join("xdg-open"), "#!/bin/sh\nexit 4\n").unwrap();
        let failed = tool.invoke(serde_json::json!({"urls": [uri]})).await;
        assert_eq!(failed.is_error, Some(true));
        assert_eq!(
            failed.structured_content.unwrap()["reason"],
            "launch_failed"
        );
    }
}
