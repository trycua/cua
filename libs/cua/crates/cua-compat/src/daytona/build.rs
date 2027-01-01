//! Building a Dockerfile (`buildInfo` of a sandbox create or a snapshot)
//! into Cua image layers, and the build log clients read.
//!
//! The Dockerfile is parsed by [`super::dockerfile`]; its steps become an
//! `ImageBuild` (Cua's own image layers: the core builds them, caches them
//! by content and boots the result), `COPY` sources are taken from the
//! contexts clients uploaded to the gateway's object store
//! ([`super::objectstore`]).

use super::Daytona;
use super::dockerfile::{self, Step, shell_quote};
use cua_sdk::{BuildFile, ImageBuild, ImageLayer};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::sync::{Mutex, watch};

/// A Dockerfile resolved against Cua.
#[derive(Debug, Clone)]
pub(crate) struct Built {
    pub from: String,
    /// Layers to build on `from` (none for a bare `FROM`).
    pub build: Option<ImageBuild>,
    /// ENTRYPOINT + CMD as the sandbox's command.
    pub command: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    pub workdir: Option<String>,
    pub user: Option<String>,
    /// `Sandbox.buildInfo` / `Snapshot.buildInfo`.
    pub info: Value,
    /// The directory of this build alone that `build`'s files are in. It goes
    /// with the last clone, so it must outlive the upload of the files.
    pub stage: Option<Arc<TempDir>>,
}

fn rfc3339_now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// Parses `dockerfile` and turns it into [`Built`]. `hashes` name the
/// contexts `COPY` reads from, uploaded with the key whose id is `key_id`.
pub(crate) async fn resolve(
    d: &Daytona,
    key_id: &str,
    dockerfile_text: &str,
    hashes: &[String],
) -> Result<Built, String> {
    let df = dockerfile::parse(dockerfile_text)?;
    let plan = dockerfile::plan(&df, &BTreeMap::new())?;
    if plan.from.is_empty() {
        return Err("a Dockerfile must start with FROM".into());
    }
    let mut layers = Vec::new();
    let mut files = Vec::new();
    let needs_ctx = plan.steps.iter().any(|s| matches!(s, Step::Copy { .. }));
    let ctx: Vec<PathBuf> = if needs_ctx {
        d.objects.context_roots(key_id, hashes).await?
    } else {
        Vec::new()
    };
    let stage = match needs_ctx {
        true => Some(Arc::new(d.objects.stage().map_err(|e| e.to_string())?)),
        false => None,
    };
    for (i, s) in plan.steps.iter().enumerate() {
        match s {
            Step::Run(cmd) => layers.push(ImageLayer::Run {
                command: cmd.clone(),
            }),
            Step::Copy {
                source,
                dest,
                chown,
                chmod,
                unpack,
            } => {
                let (tarball, is_dir) = {
                    let stage = stage.as_ref().expect("a COPY has a stage");
                    tar_from_contexts(&ctx, source, stage.path(), i)?
                };
                let remote = format!("/tmp/.cua-ctx-{i}.tar");
                files.push(BuildFile {
                    source: tarball.display().to_string(),
                    destination: remote.clone(),
                });
                layers.push(ImageLayer::Run {
                    command: place_script(i, &remote, dest, is_dir, *unpack, source, chown, chmod),
                });
            }
        }
    }
    let command = match (&plan.entrypoint, &plan.cmd) {
        (Some(e), Some(c)) => Some(e.iter().chain(c.iter()).cloned().collect()),
        (Some(e), None) => Some(e.clone()),
        (None, Some(c)) => Some(c.clone()),
        (None, None) => None,
    };
    let build =
        (!layers.is_empty() || !files.is_empty() || !plan.ports.is_empty()).then(|| ImageBuild {
            layers,
            env: plan.env.clone().into_iter().collect(),
            ports: plan.ports.clone(),
            files,
            timeout_ms: None,
        });
    let now = rfc3339_now();
    Ok(Built {
        from: plan.from.clone(),
        build,
        command,
        env: plan.env.clone(),
        workdir: plan.workdir.clone(),
        user: plan.user.clone(),
        info: json!({
            "dockerfileContent": dockerfile_text,
            "contextHashes": hashes,
            "createdAt": now,
            "updatedAt": now,
            "snapshotRef": format!("cua-build:{}", plan.from),
        }),
        stage,
    })
}

/// The first context that has `source`.
fn tar_from_contexts(
    roots: &[PathBuf],
    source: &str,
    stage: &Path,
    i: usize,
) -> Result<(PathBuf, bool), String> {
    let mut last = format!("COPY source {source:?} was not found in the build context");
    for r in roots {
        match tar_source(r, source, stage, i) {
            Ok(x) => return Ok(x),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Tars the `source` of a COPY (a file or a directory's contents) from the
/// build context. Refuses paths outside the context.
fn tar_source(
    root: &Path,
    source: &str,
    stage: &Path,
    i: usize,
) -> Result<(PathBuf, bool), String> {
    let rel = source.trim_start_matches("./").trim_start_matches('/');
    if rel.split('/').any(|c| c == "..") {
        return Err(format!(
            "COPY source {source:?} is outside the build context"
        ));
    }
    let full = root.join(rel);
    let real = full
        .canonicalize()
        .map_err(|_| format!("COPY source {source:?} was not found in the build context"))?;
    let real_root = root.canonicalize().map_err(|e| e.to_string())?;
    if !real.starts_with(&real_root) {
        return Err(format!(
            "COPY source {source:?} is outside the build context"
        ));
    }
    let out = stage.join(format!("ctx-{i}.tar"));
    let file = std::fs::File::create(&out).map_err(|e| e.to_string())?;
    let mut tb = tar::Builder::new(file);
    tb.follow_symlinks(false);
    let is_dir = real.is_dir();
    if is_dir {
        tb.append_dir_all(".", &real).map_err(|e| e.to_string())?;
    } else {
        tb.append_path_with_name(&real, "f")
            .map_err(|e| e.to_string())?;
    }
    tb.finish().map_err(|e| e.to_string())?;
    Ok((out, is_dir))
}

/// The script that puts a COPY's files, in `tar`, at `dest`. As in Docker they
/// belong to root unless `chown` says otherwise, and `chown` and `chmod` are
/// for what is copied: they are applied before it is put in place, so that a
/// directory the image already has, and the rest of what is in it, stay as
/// they are. Directories made on the way to `dest` get the owner too.
#[allow(clippy::too_many_arguments)]
fn place_script(
    i: usize,
    tar: &str,
    dest: &str,
    is_dir: bool,
    unpack: bool,
    source: &str,
    chown: &Option<String>,
    chmod: &Option<String>,
) -> String {
    let s = format!("/tmp/.cua-ctx-{i}");
    let d = shell_quote(dest);
    let mut sc = format!("set -e; mkdir -p {s}; tar -xof {tar} -C {s}; ");
    let is_archive = !is_dir
        && unpack
        && [".tar", ".tar.gz", ".tgz", ".tar.xz", ".tar.bz2"]
            .iter()
            .any(|e| source.ends_with(e));
    let copied = match (is_dir, is_archive) {
        (true, _) => s.clone(),
        (_, true) => format!("{s}/x"),
        _ => format!("{s}/f"),
    };
    let as_is = chown.is_none() && chmod.is_none();
    // An archive's files keep their owner and mode if it says nothing of them.
    if is_archive && !as_is {
        sc.push_str(&format!("mkdir {copied}; tar -xf {s}/f -C {copied}; "));
    }
    let mut mkdir = "mkdir -p";
    if let Some(c) = chown {
        let c = shell_quote(c);
        mkdir = "make_dir";
        sc.push_str(&format!(
            "make_dir() {{ if [ ! -d \"$1\" ]; then make_dir \"$(dirname \"$1\")\"; mkdir -p \"$1\"; chown {c} \"$1\"; fi; }}; "
        ));
        // A link's owner is its own, not that of what it names.
        sc.push_str(&format!("chown -hR {c} {copied}; "));
    }
    if let Some(m) = chmod {
        sc.push_str(&format!("chmod -R {} {copied}; ", shell_quote(m)));
    }
    if is_archive && as_is {
        sc.push_str(&format!("mkdir -p {d}; tar -xf {s}/f -C {d}; "));
    } else if is_dir || is_archive {
        // `cp -a dir/. there` also gives `there` the owner and mode of `dir`.
        sc.push_str(&format!(
            "if [ -d {d} ]; then for f in {copied}/* {copied}/.[!.]* {copied}/..?*; do if [ -e \"$f\" ] || [ -L \"$f\" ]; then cp -a \"$f\" {d}/; fi; done; else {mkdir} {d}; cp -a {copied}/. {d}/; fi; "
        ));
    } else {
        let base = shell_quote(source.rsplit('/').next().unwrap_or("f"));
        sc.push_str(&format!(
            "case {d} in */) {mkdir} {d}; cp -a {copied} {d}{base};; *) if [ -d {d} ]; then cp -a {copied} {d}/{base}; else {mkdir} \"$(dirname {d})\"; cp -a {copied} {d}; fi;; esac; "
        ));
    }
    sc.push_str(&format!("rm -rf {s} {tar}"));
    sc
}

/// A build log clients follow (`GET .../build-logs?follow=true`).
pub struct LogBuf {
    text: Mutex<String>,
    done: watch::Sender<bool>,
}

impl LogBuf {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            text: Mutex::new(String::new()),
            done: watch::channel(false).0,
        })
    }

    pub async fn line(&self, l: &str) {
        let mut t = self.text.lock().await;
        t.push_str(l);
        t.push('\n');
    }

    pub async fn finish(&self) {
        let _ = self.done.send(true);
    }

    pub async fn snapshot(&self) -> (String, bool) {
        (self.text.lock().await.clone(), *self.done.borrow())
    }

    pub fn watch(&self) -> watch::Receiver<bool> {
        self.done.subscribe()
    }
}

/// The log of build `id` (a sandbox or a snapshot id).
pub(crate) async fn log_for(d: &Daytona, id: &str) -> Arc<LogBuf> {
    let mut m = d.build_logs.lock().await;
    m.entry(id.to_string()).or_insert_with(LogBuf::new).clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_scripts_place_files_and_directories() {
        let f = place_script(
            0,
            "/tmp/.cua-ctx-0.tar",
            "/w/f.txt",
            false,
            false,
            "a/f.txt",
            &None,
            &None,
        );
        assert!(f.contains("cp -a /tmp/.cua-ctx-0/f /w/f.txt"), "{f}");
        let d = place_script(
            1,
            "/tmp/.cua-ctx-1.tar",
            "/w",
            true,
            false,
            "a",
            &Some("u:g".into()),
            &Some("755".into()),
        );
        assert!(
            d.contains("cp -a /tmp/.cua-ctx-1/. /w/") && d.contains("u:g") && d.contains("755"),
            "{d}"
        );
        let a = place_script(2, "/t.tar", "/x", false, true, "p.tar.gz", &None, &None);
        assert!(a.contains("tar -xf /tmp/.cua-ctx-2/f -C /x"), "{a}");
    }

    /// An image to copy into: `etc` is there already, with a file in it. `chown`
    /// is a stand-in that writes down what it is given, as only root may run
    /// the real one.
    #[cfg(unix)]
    struct Image {
        dir: TempDir,
        steps: usize,
    }

    #[cfg(unix)]
    impl Image {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            for d in ["ctx/conf/sub", "stage", "bin", "image/etc/sub"] {
                std::fs::create_dir_all(dir.path().join(d)).unwrap();
            }
            let image = Self { dir, steps: 0 };
            for f in ["ctx/app.conf", "ctx/conf/.hidden", "ctx/conf/sub/new"] {
                std::fs::write(image.path(f), f).unwrap();
            }
            std::fs::write(image.path("image/etc/shadow"), "secret").unwrap();
            std::fs::write(
                image.path("bin/chown"),
                "#!/bin/sh\nfor path; do :; done\necho \"$path\" >> \"$CHOWN_LOG\"\n",
            )
            .unwrap();
            image.set_mode("bin/chown", 0o755);
            image.set_mode("image/etc/shadow", 0o600);
            image.set_mode("image/etc", 0o711);
            image
        }

        fn path(&self, p: &str) -> PathBuf {
            self.dir.path().join(p)
        }

        fn mode(&self, p: &str) -> u32 {
            use std::os::unix::fs::PermissionsExt;
            let m = std::fs::metadata(self.path(p)).unwrap_or_else(|e| panic!("{p}: {e}"));
            m.permissions().mode() & 0o7777
        }

        fn set_mode(&self, p: &str, mode: u32) {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(self.path(p), PermissionsExt::from_mode(mode)).unwrap();
        }

        /// Runs the script of `COPY source dest` (`ADD` with `unpack`) and
        /// gives the paths it changed the owner of.
        fn copy(
            &mut self,
            source: &str,
            dest: &str,
            unpack: bool,
            chown: Option<&str>,
            chmod: Option<&str>,
        ) -> Vec<String> {
            let i = self.steps;
            self.steps += 1;
            let (tar, is_dir) =
                tar_source(&self.path("ctx"), source, &self.path("stage"), i).unwrap();
            let dest = format!("{}/{dest}", self.path("image").display());
            let script = place_script(
                i,
                &tar.display().to_string(),
                &dest,
                is_dir,
                unpack,
                source,
                &chown.map(Into::into),
                &chmod.map(Into::into),
            )
            .replace(
                "/tmp/.cua-ctx-",
                &format!("{}/work-", self.dir.path().display()),
            );
            let log = self.path(&format!("chown-{i}.log"));
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", self.path("bin").display()),
                )
                .env("CHOWN_LOG", &log)
                .output()
                .unwrap();
            assert!(out.status.success(), "{script}\n{out:?}");
            assert!(!self.path(&format!("work-{i}")).exists(), "{script}");
            let image = format!("{}/", self.path("image").display());
            std::fs::read_to_string(log)
                .unwrap_or_default()
                .lines()
                .map(|p| p.strip_prefix(&image).unwrap_or("(staged)").to_string())
                .collect()
        }
    }

    /// `COPY --chmod=644 app.conf /etc/` is about `app.conf`: the directory it
    /// lands in and the files beside it keep their owner and mode.
    #[cfg(unix)]
    #[test]
    fn owner_and_mode_are_set_on_what_is_copied_alone() {
        for dest in ["etc/", "etc", "etc/app.conf"] {
            let mut image = Image::new();
            let owned = image.copy("app.conf", dest, false, Some("app:app"), Some("644"));
            assert_eq!(owned, ["(staged)"], "{dest}");
            assert_eq!(image.mode("image/etc/app.conf"), 0o644, "{dest}");
            assert_eq!(image.mode("image/etc/shadow"), 0o600, "{dest}");
            assert_eq!(image.mode("image/etc"), 0o711, "{dest}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_copied_directory_leaves_the_one_it_goes_into_alone() {
        let mut image = Image::new();
        image.set_mode("ctx/conf", 0o700);
        let owned = image.copy("conf", "etc", false, Some("app:app"), Some("755"));
        assert_eq!(owned, ["(staged)"]);
        for f in ["image/etc/.hidden", "image/etc/sub", "image/etc/sub/new"] {
            assert_eq!(image.mode(f), 0o755, "{f}");
        }
        assert_eq!(image.mode("image/etc/shadow"), 0o600);
        assert_eq!(image.mode("image/etc"), 0o711);

        // Nor does it pass on the mode of its own top directory.
        image.copy("conf", "etc", false, None, None);
        assert_eq!(image.mode("image/etc"), 0o711);
    }

    #[cfg(unix)]
    #[test]
    fn an_unpacked_archive_leaves_the_directory_it_goes_into_alone() {
        let mut image = Image::new();
        let mut tar = tar::Builder::new(std::fs::File::create(image.path("ctx/a.tar")).unwrap());
        tar.append_dir_all("conf", image.path("ctx/conf")).unwrap();
        tar.finish().unwrap();
        let owned = image.copy("a.tar", "etc/", true, Some("app"), Some("750"));
        assert_eq!(owned, ["(staged)"]);
        assert_eq!(image.mode("image/etc/conf/sub/new"), 0o750);
        assert_eq!(image.mode("image/etc/shadow"), 0o600);
        assert_eq!(image.mode("image/etc"), 0o711);
    }

    /// As in Docker, a directory made for the copy is the new owner's too; the
    /// mode is for the copied files only.
    #[cfg(unix)]
    #[test]
    fn directories_made_for_a_copy_get_its_owner() {
        let mut image = Image::new();
        let owned = image.copy("app.conf", "etc/a b/c/", false, Some("app"), Some("600"));
        assert_eq!(owned.len(), 3, "{owned:?}");
        assert!(!owned.contains(&"etc".to_string()), "{owned:?}");
        assert_eq!(image.mode("image/etc/a b/c/app.conf"), 0o600);
        assert_ne!(image.mode("image/etc/a b/c"), 0o600);
        let owned = image.copy("conf", "srv/app", false, Some("app"), None);
        assert!(owned.contains(&"srv".to_string()), "{owned:?}");
        assert!(image.path("image/srv/app/sub/new").exists());
        image.copy("app.conf", "opt/./x/../y/", false, Some("app"), None);
        assert!(image.path("image/opt/y/app.conf").exists());
    }

    #[test]
    fn tar_source_stays_inside_the_context() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ctx");
        std::fs::create_dir_all(root.join("home/u")).unwrap();
        std::fs::write(root.join("home/u/f.txt"), b"x").unwrap();
        std::fs::write(dir.path().join("secret"), b"s").unwrap();
        let stage = dir.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        assert!(!tar_source(&root, "home/u/f.txt", &stage, 0).unwrap().1);
        assert!(tar_source(&root, "home/u", &stage, 1).unwrap().1);
        assert!(tar_source(&root, "../secret", &stage, 2).is_err());
        assert!(tar_source(&root, "nope", &stage, 3).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("secret"), root.join("link")).unwrap();
            assert!(tar_source(&root, "link", &stage, 4).is_err());
        }
    }
}
