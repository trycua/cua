//! [`Spaces::build`] and the builder Space behind it: a [`BuildHost`] over
//! the Spaces runtime (a builder is a Space; its shell and file upload are
//! cua-spacesd's; its layers are pinned sandbox checkpoints).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cua_sandbox_core::NetworkMode;
use cua_sandbox_core::placement::{Kind, On, Runtime};
use cua_spacesd_client::{Command, ProcessEvent, UploadOptions, pb};

use super::engine::{self, BuildHost, BuilderSpec, ExecOutcome, ExecSpec, LineSink, RunOpts};
use super::plan::{self, Shape};
use super::recipe::{BuildOptions, BuildResult};
use super::store::{self, BuildInfo};
use crate::error::{Error, Result};
use crate::network::NetworkSettings;
use crate::spaces::{SpaceCreate, SpaceCreated, Spaces};

/// `build:<tag>` as an image: a Space made from that build (a fork of its
/// checkpoint).
pub const BUILD_IMAGE_PREFIX: &str = "build:";

/// Default vCPUs and memory of a build's machine (Spaces made from the build
/// have them).
const DEFAULT_CPUS: u32 = 2;
const DEFAULT_MEMORY_MB: u64 = 4096;
const DEFAULT_STEP_TIMEOUT: Duration = Duration::from_secs(3600);

/// The longest line of a step's output that is passed on whole.
const MAX_LINE: usize = 64 * 1024;

/// Splits one stream of a step's output into lines. One with no end (a
/// progress bar, binary output) is passed on in pieces of [`MAX_LINE`], so
/// it does not pile up here.
#[derive(Default)]
struct Lines {
    partial: Vec<u8>,
}

impl Lines {
    fn push(&mut self, data: &[u8], on_line: &mut dyn LineSink) {
        for piece in data.split_inclusive(|b| *b == b'\n') {
            self.partial.extend_from_slice(piece);
            if piece.ends_with(b"\n") {
                self.end(on_line);
                continue;
            }
            while self.partial.len() > MAX_LINE {
                // Not inside a character.
                let cut = (MAX_LINE - 3..=MAX_LINE)
                    .rev()
                    .find(|i| self.partial[*i] & 0xc0 != 0x80)
                    .unwrap_or(MAX_LINE);
                on_line.line(&String::from_utf8_lossy(&self.partial[..cut]));
                self.partial.drain(..cut);
            }
        }
    }

    /// Passes on what is left as a line.
    fn end(&mut self, on_line: &mut dyn LineSink) {
        if !self.partial.is_empty() {
            let line = String::from_utf8_lossy(&self.partial);
            on_line.line(line.trim_end_matches(['\n', '\r']));
            self.partial.clear();
        }
    }
}

fn local_name(id: &str) -> Result<String> {
    match crate::id::SpaceId::parse(id)? {
        crate::id::SpaceId::Local { name } => Ok(name),
        other => Err(Error::invalid(format!("{other} is not a local builder"))),
    }
}

#[async_trait]
impl BuildHost for Spaces {
    fn home(&self) -> &Path {
        self.home_dir()
    }

    async fn has_layer(&self, name: &str) -> bool {
        self.sandboxes().checkpoint_record(name).is_some()
    }

    async fn start_base(&self, spec: &BuilderSpec) -> Result<String> {
        let created = self.create(builder_create(spec)).await?;
        match created {
            SpaceCreated::Ready { info, .. } => Ok(info.id),
            SpaceCreated::Starting(p) => Ok(p.id),
        }
    }

    async fn start_layer(&self, layer: &str, name: &str) -> Result<String> {
        Ok(self.fork_local(layer, Some(name.to_string())).await?.id)
    }

    async fn exec(
        &self,
        builder: &str,
        spec: ExecSpec,
        on_line: &mut dyn LineSink,
    ) -> Result<ExecOutcome> {
        let space = self.space(builder).await?;
        let client = space.spacesd()?;
        let mut cmd = Command::new(spec.program).args(spec.args);
        for (k, v) in spec.env {
            cmd = cmd.env(k, v);
        }
        if let Some(cwd) = spec.cwd {
            cmd = cmd.cwd(cwd);
        }
        if let Some(user) = spec.user {
            cmd = cmd.user(user);
        }
        cmd = cmd.timeout(spec.timeout);
        let mut h = client.spawn(cmd).await?;
        // A separate stream (stdout/stderr) may interleave mid-line; lines
        // are split per stream.
        let (mut stdout, mut stderr) = (Lines::default(), Lines::default());
        loop {
            match h.next_event().await? {
                Some(ProcessEvent::Stdout { data, .. } | ProcessEvent::Pty { data, .. }) => {
                    stdout.push(&data, on_line);
                }
                Some(ProcessEvent::Stderr { data, .. }) => {
                    stderr.push(&data, on_line);
                }
                Some(ProcessEvent::Exit(st)) => {
                    stdout.end(on_line);
                    stderr.end(on_line);
                    return Ok(ExecOutcome {
                        code: st.code,
                        error: st
                            .error
                            .clone()
                            .or_else(|| st.signal.map(|s| format!("killed by {s:?}"))),
                        timed_out: st.timed_out,
                    });
                }
                None => {
                    return Ok(ExecOutcome {
                        code: None,
                        error: Some("the command's stream ended without an exit".into()),
                        timed_out: false,
                    });
                }
            }
        }
    }

    async fn put(&self, builder: &str, path: &str, data: Vec<u8>, mode: u32) -> Result<()> {
        let space = self.space(builder).await?;
        space
            .spacesd()?
            .upload(
                path,
                data,
                UploadOptions {
                    mode: pb::WriteMode::Overwrite,
                    permissions: mode,
                    create_parents: true,
                    ..Default::default()
                },
            )
            .await?;
        Ok(())
    }

    async fn put_file(&self, builder: &str, path: &str, host: &Path) -> Result<()> {
        let space = self.space(builder).await?;
        space
            .spacesd()?
            .upload(
                path,
                host,
                UploadOptions {
                    mode: pb::WriteMode::Overwrite,
                    permissions: 0o644,
                    create_parents: true,
                    ..Default::default()
                },
            )
            .await?;
        Ok(())
    }

    async fn save_layer(&self, builder: &str, name: &str) -> Result<()> {
        let sandbox = local_name(builder)?;
        self.sandboxes()
            .checkpoint_with(&sandbox, name, true)
            .await?;
        Ok(())
    }

    async fn drop_layer(&self, name: &str) {
        if let Err(e) = self.delete_layer(name).await {
            tracing::warn!(layer = name, "could not delete a build layer: {e}");
        }
    }

    async fn drop_builder(&self, builder: &str) {
        if let Err(e) = self.delete(builder).await {
            tracing::warn!(builder, "could not delete a builder Space: {e}");
        }
    }
}

impl Spaces {
    /// Deletes layer checkpoint `name`, unpinning it first. `false`: there
    /// is none.
    async fn delete_layer(&self, name: &str) -> Result<bool> {
        let sbx = self.sandboxes();
        if sbx.checkpoint_record(name).is_none() {
            return Ok(false);
        }
        sbx.pin_checkpoint(name, false).await?;
        sbx.delete_checkpoint(name).await?;
        Ok(true)
    }

    /// Builds an image from a Dockerfile or steps, in a Space, as pinned
    /// layer checkpoints (see [`crate::build`]). Layers already built are
    /// reused; identical builds in flight on this machine share one run. A
    /// failed step returns [`Error::Build`] with the step's command, exit
    /// code and last output; earlier layers stay cached and the builder is
    /// deleted.
    ///
    /// The result's checkpoint is a fork source (`Spaces::fork_local`,
    /// `cua sb fork`, `image = "build:<tag>"`).
    pub async fn build(&self, opts: BuildOptions) -> Result<BuildResult> {
        match &opts.on {
            None | Some(On::Local) => {}
            Some(other) => {
                return Err(Error::invalid(format!(
                    "building on {other} is not supported: a build's layers are checkpoints, and a checkpoint lives on the machine that took it. Build on that machine (run `cua build` there), or copy the checkpoint to this one with `cua sb publish` or the fork-many snapshot sync"
                )));
            }
        }
        let kind = match opts.kind {
            Kind::Auto | Kind::Vm => "vm",
            Kind::Container => "container",
            Kind::MicroVm => "microvm",
        };
        self.reap_builders().await;
        let recipe = opts.to_recipe()?;
        let shape = Shape {
            kind: kind.to_string(),
            cpus: opts.cpus.unwrap_or(DEFAULT_CPUS),
            memory_mb: opts.memory_mb.unwrap_or(DEFAULT_MEMORY_MB),
            headless: opts.headless.unwrap_or(true),
        };
        if let Some(t) = &opts.tag
            && !store::valid_tag(t)
        {
            return Err(Error::invalid(format!(
                "invalid tag {t:?}: 1-63 characters of [A-Za-z0-9._-], starting with a letter or digit"
            )));
        }
        // A tag that moved is another base: its digest is in the first key.
        let image = super::classify_base(&recipe.base)?.image;
        let digest = self.resolve_base_digest(&image, kind).await;
        let plan = Arc::new(plan::plan(
            &recipe,
            opts.context_dir.as_deref(),
            shape,
            digest.as_deref(),
        )?);
        let run_opts = RunOpts {
            tag: opts.tag.clone(),
            no_cache: opts.no_cache,
            step_timeout: opts.step_timeout.unwrap_or(DEFAULT_STEP_TIMEOUT),
            sink: opts.progress.clone(),
        };
        let flight_key = format!(
            "{}|{}|{}",
            self.home_dir().display(),
            plan.key,
            opts.no_cache
        );
        let spaces = self.clone();
        let shared_plan = plan.clone();
        // The shared run reports to the first caller only; every caller
        // applies its own tag below.
        let shared_opts = RunOpts {
            tag: None,
            ..run_opts.clone()
        };
        let (flight, leader) = engine::shared(flight_key, move || async move {
            engine::run(&spaces, &shared_plan, &shared_opts).await
        });
        if !leader && let Some(s) = &opts.progress {
            s(&engine::BuildEvent::Note {
                text: "an identical build is already running; waiting for it".into(),
            });
        }
        let mut result = flight.await.map_err(|e| match &*e {
            Error::Build {
                step,
                command,
                exit_code,
                output,
            } => Error::Build {
                step: *step,
                command: command.clone(),
                exit_code: *exit_code,
                output: output.clone(),
            },
            other => Error::Build {
                step: 0,
                command: String::new(),
                exit_code: None,
                output: other.to_string(),
            },
        })?;
        if !leader {
            // A waiter's result is the leader's, as a cache hit.
            result.cached = true;
            for s in &mut result.steps {
                s.cached = true;
                s.seconds = 0.0;
            }
        }
        if let Some(tag) = &opts.tag {
            store::set_tag(self.home_dir(), tag, &result.key)?;
            result.tag = Some(tag.clone());
        }
        Ok(result)
    }

    /// The digest of the variant of `image` this build runs: from the
    /// registry, else (offline) from this machine's image cache.
    async fn resolve_base_digest(&self, image: &str, kind: &str) -> Option<String> {
        use cua_image::Backend;
        let backend = if kind == "container" {
            Backend::Container
        } else {
            Backend::Vm
        };
        match cua_image::resolve(image, backend, std::env::consts::ARCH).await {
            Ok(r) => Some(r.digest),
            Err(e) => {
                tracing::debug!(
                    image,
                    "base digest not resolved ({e}); using the local cache"
                );
                cua_image::ImageCache::new(self.home_dir().join("images"))
                    .refs()
                    .into_iter()
                    .find(|(r, _)| r == image)
                    .map(|(_, d)| d)
            }
        }
    }

    /// Deletes builder Spaces left by builds whose process is gone (Ctrl-C,
    /// a crash).
    pub async fn reap_builders(&self) {
        for id in store::stale_builders(self.home_dir(), &cua_host::service::process_alive) {
            tracing::info!(builder = %id, "deleting the builder of a build that was cut off");
            if self.delete(&id).await.is_ok() || self.registry().get(&id).ok().flatten().is_none() {
                store::forget_builder(self.home_dir(), &id);
            }
        }
    }

    /// The builds on this machine, oldest first, with their tags.
    pub fn builds(&self) -> Result<Vec<BuildInfo>> {
        let home = self.home_dir();
        let tags = store::tags(home);
        Ok(store::load_records(home)
            .into_iter()
            .filter(|r| self.sandboxes().checkpoint_record(&r.checkpoint).is_some())
            .map(|r| BuildInfo {
                tags: tags
                    .iter()
                    .filter(|(_, k)| k.get(..12) == r.key.get(..12))
                    .map(|(t, _)| t.clone())
                    .collect(),
                base: r.config.base.clone(),
                checkpoint: r.checkpoint,
                key: r.key,
                layers: r.layers,
                created_at: r.created_at,
                config: r.config,
            })
            .collect())
    }

    /// The checkpoint a tag, a recipe key or a layer name refers to
    /// (`build:` prefix optional), when it exists on this machine.
    pub fn build_checkpoint(&self, reference: &str) -> Option<String> {
        let cp = store::resolve_ref(self.home_dir(), reference)?;
        self.sandboxes().checkpoint_record(&cp).map(|_| cp)
    }

    /// The image configuration of the build `reference` names.
    pub fn build_config(&self, reference: &str) -> Option<super::recipe::ImageConfig> {
        let home = self.home_dir();
        let r = reference
            .strip_prefix(BUILD_IMAGE_PREFIX)
            .unwrap_or(reference);
        let key = store::tags(home).get(r).cloned();
        if let Some(rec) = key.and_then(|k| store::load_record(home, &k)) {
            return Some(rec.config);
        }
        store::load_records(home)
            .into_iter()
            .find(|rec| rec.checkpoint == r || rec.key.starts_with(r) && r.len() >= 12)
            .map(|rec| rec.config)
    }

    /// Writes a build's image configuration into Space `id`'s registry
    /// record, so every later connection (this process, the daemon, an SDK
    /// attached to it) applies it.
    pub(crate) fn record_image_config(
        &self,
        id: &str,
        config: &super::recipe::ImageConfig,
    ) -> Result<()> {
        let registry = self.registry();
        let Some(mut record) = registry.get(id)? else {
            return Ok(());
        };
        record.image_config = serde_json::to_string(config)?;
        let credential = registry.credential(id)?.unwrap_or_default();
        registry.upsert(record, credential)
    }

    /// A Space made from a build: a fork of the build's checkpoint with the
    /// image's environment, working directory and user (`image` is
    /// `build:<tag, key or checkpoint>`). The machine is the build's: a VM
    /// fork given other vCPUs, memory or a bigger disk is resized right
    /// after the fork (it boots again from its own disk, which has every
    /// build step on it); options that would reshape it otherwise are
    /// refused, and so are any network but the default, a parent
    /// ([`refuse_network_rules`]), volumes, `reuse`, `forkable` and
    /// `relay=off`.
    pub(crate) async fn create_from_build(
        &self,
        reference: &str,
        opts: SpaceCreate,
    ) -> Result<SpaceCreated> {
        use cua_sandbox_core::progress::{Phase, Progress, report};
        let refuse = |what: &str| {
            Err(Error::invalid(format!(
                "{what} does not apply to a Space made from a build: it is a fork of the build's machine; set it when you build (cpus, memory) or run the Space after creating it"
            )))
        };
        if !matches!(opts.on, None | Some(On::Local)) {
            return Err(Error::invalid(format!(
                "build:{reference} runs on the machine that built it (local), not {}",
                opts.on.as_ref().map(|o| o.to_string()).unwrap_or_default()
            )));
        }
        refuse_network_rules(&opts, "a build")?;
        let reshape = cua_sandbox_core::Resize {
            cpus: opts.cpus,
            memory_mb: opts.memory_mb,
            disk_gb: opts.disk_gb,
            probes: Vec::new(),
        };
        if opts.gpu.is_some() {
            return refuse("gpu");
        }
        if opts.durable {
            return refuse("durable");
        }
        if !opts.services.is_empty() {
            return refuse("services");
        }
        if opts.command.is_some() {
            return refuse("command");
        }
        if !opts.mounts.is_empty() {
            return refuse("mounts");
        }
        if !opts.volumes.is_empty() {
            return refuse("volumes");
        }
        if opts.reuse {
            return refuse("reuse");
        }
        if opts.forkable {
            return refuse("forkable");
        }
        if crate::registry::asks_relay_off(&opts) {
            return refuse("relay=off");
        }
        let Some(checkpoint) = self.build_checkpoint(reference) else {
            return Err(Error::NotFound(format!(
                "build {reference} (build it first: `cua build -t {reference}`)"
            )));
        };
        let sink = opts.progress.map(|p| p.0);
        let create = async {
            report(Progress::phase(Phase::Creating));
            let info = self.fork_local(&checkpoint, opts.name.clone()).await?;
            let finish = async {
                if !reshape.is_empty() {
                    let name = info.id.strip_prefix("local:").unwrap_or(&info.id);
                    let runtime = self.sandboxes().get(name).await?.runtime_type;
                    if runtime != "qemu" {
                        return Err(Error::invalid(format!(
                            "cpus, memory and disk_gb of a Space made from a build need a VM build \
                             (this one runs on {runtime}); set them when you build instead"
                        )));
                    }
                    self.sandboxes().resize(name, &reshape).await?;
                }
                let mut config = self.build_config(reference).unwrap_or_default();
                // `env` of the create is the Space's environment, over the image's.
                config.env.extend(opts.env.clone());
                if !config.is_default() {
                    self.record_image_config(&info.id, &config)?;
                    if let Ok(space) = self.space(&info.id).await {
                        space.set_image_config(config);
                    }
                }
                self.find(&info.id).await
            };
            let info = match finish.await {
                Ok(info) => info,
                Err(e) => {
                    // Nothing half-made stays behind.
                    let _ = self.delete(&info.id).await;
                    return Err(e);
                }
            };
            report(Progress::phase(Phase::Ready));
            Ok(SpaceCreated::Ready {
                info,
                reused: false,
            })
        };
        cua_sandbox_core::progress::carry(sink, create).await
    }

    /// Deletes the build `reference` names (a tag, a recipe key or its
    /// first 12 characters): the layer checkpoints no other build uses, then
    /// its tags and its record. Returns the checkpoints deleted. A layer that
    /// can't be deleted fails the call and the record stays, since only it
    /// knows the layers; deleting again continues.
    pub async fn delete_build(&self, reference: &str) -> Result<Vec<String>> {
        let home = self.home_dir().to_path_buf();
        let r = reference
            .strip_prefix(BUILD_IMAGE_PREFIX)
            .unwrap_or(reference);
        let records = store::load_records(&home);
        let tags = store::tags(&home);
        let key = tags.get(r).cloned().or_else(|| {
            records
                .iter()
                .find(|rec| rec.checkpoint == r || (r.len() >= 12 && rec.key.starts_with(r)))
                .map(|rec| rec.key.clone())
        });
        let Some(key) = key else {
            return Err(Error::NotFound(format!("build {reference}")));
        };
        // A tag shared by nothing else names this build alone; deleting the
        // build removes every tag of it.
        let rec = store::load_record(&home, &key)
            .ok_or_else(|| Error::NotFound(format!("build {reference}")))?;
        let others: std::collections::HashSet<String> = store::load_records(&home)
            .into_iter()
            .filter(|o| o.key != rec.key)
            .flat_map(|o| o.layers)
            .collect();
        let mut deleted = Vec::new();
        for layer in rec.layers.iter().rev() {
            if others.contains(layer) {
                continue;
            }
            if self.delete_layer(layer).await? {
                deleted.push(layer.clone());
            }
        }
        store::remove_tags_of(&home, &key)?;
        store::remove_record(&home, &key);
        Ok(deleted)
    }
}

/// Refuses a create from `source` ("a build", "a checkpoint") that asks for
/// any network but the default, or for a place in a tree of Spaces. A fork
/// boots with the network its source was saved with, and rules set once it
/// runs would leave it open until then, so they cannot be enforced from its
/// first instruction; a parent's or tree's rules are such rules.
/// `network_settings` holds what [`Spaces::create`] resolved; the options it
/// resolves are checked too, so a caller that did not is refused the same way.
pub(crate) fn refuse_network_rules(opts: &SpaceCreate, source: &str) -> Result<()> {
    let default_settings = opts
        .network_settings
        .as_ref()
        .is_none_or(|s| *s == NetworkSettings::internet());
    // Blank means none, as `Spaces::create` reads it.
    let named = |v: &Option<String>| v.as_deref().is_some_and(|v| !v.trim().is_empty());
    let asked: Vec<&str> = [
        (
            !default_settings || opts.network != NetworkMode::Default,
            "network settings",
        ),
        (!opts.egress.is_empty(), "egress policy"),
        (named(&opts.parent), "parent"),
        (named(&opts.tree), "tree"),
        (opts.widen, "widen"),
    ]
    .into_iter()
    .filter_map(|(asked, what)| asked.then_some(what))
    .collect();
    if asked.is_empty() {
        return Ok(());
    }
    Err(Error::invalid(format!(
        "a Space made from {source} takes no {}: it is a fork and starts with the network its \
         source was saved with, so network rules would not hold from its start and nothing was \
         created. Create the Space from an image to restrict its network",
        asked.join(", ")
    )))
}

/// The create request of a builder Space. A build runs every step through
/// cua-spacesd, so the create always waits for it: an image that is not a
/// canonical reference (a local disk, a registry tag) would otherwise get one
/// short probe, and a guest still booting would read as "runs no cua-spacesd".
fn builder_create(spec: &BuilderSpec) -> SpaceCreate {
    let kind = match spec.kind.as_str() {
        "container" => Kind::Container,
        "microvm" => Kind::MicroVm,
        _ => Kind::Vm,
    };
    SpaceCreate {
        image: Some(spec.image.clone()),
        on: Some(On::Local),
        kind,
        runtime: Runtime::Auto,
        name: Some(spec.name.clone()),
        cpus: Some(spec.cpus),
        memory_mb: Some(spec.memory_mb),
        wait: Some(true),
        headless: spec.headless,
        forkable: true,
        spacesd: Some(true),
        ..Default::default()
    }
}

#[cfg(test)]
mod output_tests {
    use super::*;

    #[test]
    fn output_with_no_line_end_is_passed_on_in_bounded_pieces() {
        let mut got: Vec<String> = vec![];
        let mut on_line = |l: &str| got.push(l.to_string());
        let mut lines = Lines::default();
        // One byte first, so that pieces would end inside a character.
        lines.push(b"x", &mut on_line);
        let e = "\u{e9}".repeat(1000);
        for _ in 0..200 {
            lines.push(e.as_bytes(), &mut on_line);
            assert!(lines.partial.len() <= MAX_LINE);
        }
        lines.push(b"\r\n\nlast", &mut on_line);
        lines.end(&mut on_line);
        assert!(got.iter().all(|l| l.len() <= MAX_LINE));
        assert_eq!(got.concat(), format!("x{}last", e.repeat(200)));
        assert_eq!(got[got.len() - 2..], ["", "last"]);
    }

    /// A character that arrives in two chunks is still that character.
    #[test]
    fn a_character_split_across_chunks_stays_whole() {
        let mut got: Vec<String> = vec![];
        let mut on_line = |l: &str| got.push(l.to_string());
        let mut lines = Lines::default();
        lines.push(b"caf\xc3", &mut on_line);
        lines.push(b"\xa9\nnext\n", &mut on_line);
        assert_eq!(got, ["caf\u{e9}", "next"]);
    }
}

#[cfg(test)]
mod builder_create_tests {
    use super::*;

    #[test]
    fn the_builder_waits_for_spacesd_whatever_its_image() {
        let spec = BuilderSpec {
            image: "/tmp/a/local/disk.img".into(),
            kind: "vm".into(),
            name: "build-x".into(),
            cpus: 2,
            memory_mb: 2048,
            headless: true,
        };
        let c = builder_create(&spec);
        assert_eq!(c.spacesd, Some(true));
        assert!(crate::spaces::expects_spacesd(
            c.image.as_deref(),
            c.spacesd
        ));
    }
}

#[cfg(test)]
mod create_from_build_tests {
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    use cua_sandbox_core::{
        InstanceStatus, LocalEndpoints, LocalInstance, LocalRuntime, LocalStartSpec, LocalSummary,
        RuntimeError, Sandboxes,
    };

    use super::*;
    use crate::egress::EgressPolicy;
    use crate::network::NetworkPreset;

    /// A runtime that forks; every instance is one mock cua-spacesd.
    struct ForkingRuntime {
        backend: &'static str,
        /// A resize writes this file over with something unreadable.
        spoiled_by_resize: Mutex<Option<std::path::PathBuf>>,
        port: u16,
        running: Mutex<BTreeSet<String>>,
        forks: Mutex<Vec<String>>,
        /// Deleting a checkpoint fails.
        keeps_checkpoints: std::sync::atomic::AtomicBool,
    }

    type RtResult<T> = std::result::Result<T, RuntimeError>;

    #[async_trait]
    impl LocalRuntime for ForkingRuntime {
        fn backend(&self) -> String {
            self.backend.into()
        }
        async fn resize(
            &self,
            name: &str,
            _: &cua_sandbox_core::Resize,
        ) -> RtResult<LocalInstance> {
            if let Some(path) = self.spoiled_by_resize.lock().unwrap().take() {
                std::fs::write(path, "{").unwrap();
            }
            self.resume(name).await
        }
        async fn start(&self, spec: &LocalStartSpec) -> RtResult<LocalInstance> {
            self.resume(&spec.name).await
        }
        async fn stop(&self, name: &str) -> RtResult<()> {
            self.running.lock().unwrap().remove(name);
            Ok(())
        }
        async fn resume(&self, name: &str) -> RtResult<LocalInstance> {
            self.running.lock().unwrap().insert(name.into());
            Ok(LocalInstance {
                name: name.into(),
                backend: self.backend.into(),
                status: InstanceStatus::Running,
                endpoints: self.endpoints(name).await?,
            })
        }
        async fn checkpoint(&self, _: &str, _: &str) -> RtResult<()> {
            Ok(())
        }
        async fn delete_checkpoint(&self, _: &str, _: &str) -> RtResult<()> {
            if self
                .keeps_checkpoints
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(RuntimeError::Other("the engine is busy".into()));
            }
            Ok(())
        }
        async fn fork(&self, _: &str, new_name: &str) -> RtResult<()> {
            self.forks.lock().unwrap().push(new_name.into());
            Ok(())
        }
        async fn list(&self) -> RtResult<Vec<LocalSummary>> {
            Ok(vec![])
        }
        async fn status(&self, name: &str) -> RtResult<InstanceStatus> {
            if self.running.lock().unwrap().contains(name) {
                Ok(InstanceStatus::Running)
            } else {
                Err(RuntimeError::NotFound(name.into()))
            }
        }
        async fn delete(&self, name: &str) -> RtResult<()> {
            self.stop(name).await
        }
        async fn endpoints(&self, _: &str) -> RtResult<LocalEndpoints> {
            Ok(LocalEndpoints {
                host: "127.0.0.1".into(),
                ports: [(3211u16, self.port)].into(),
                ..Default::default()
            })
        }
    }

    fn from_build() -> SpaceCreate {
        SpaceCreate {
            image: Some("build:app".into()),
            on: Some(On::Local),
            name: Some("from-build".into()),
            ..Default::default()
        }
    }

    fn deny_all() -> EgressPolicy {
        EgressPolicy {
            deny: vec!["0.0.0.0/0".into()],
            ..Default::default()
        }
    }

    const LAYER: &str = "build-0123456789ab";

    struct Fixture {
        _guest: cua_spacesd_client::testing::MockServer,
        _dirs: (tempfile::TempDir, tempfile::TempDir),
        rt: Arc<ForkingRuntime>,
        spaces: Spaces,
    }

    impl Fixture {
        fn assert_nothing_made(&self, what: &str) {
            assert!(self.rt.forks.lock().unwrap().is_empty(), "{what}: forked");
            assert!(self.rt.running.lock().unwrap().is_empty(), "{what}: runs");
            let made = self.spaces.registry().get("local:from-build").unwrap();
            assert!(made.is_none(), "{what}: registered");
        }
    }

    /// The build `app`, which exists and forks (as checkpoint [`LAYER`] too),
    /// and a Space `local:parent` with no network. Nothing runs.
    async fn fixture(backend: &'static str) -> Fixture {
        let guest = cua_spacesd_client::testing::MockServer::start(Default::default()).await;
        let (home, state) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let rt = Arc::new(ForkingRuntime {
            backend,
            spoiled_by_resize: Mutex::default(),
            port: guest.addr.port(),
            running: Mutex::default(),
            forks: Mutex::default(),
            keeps_checkpoints: Default::default(),
        });
        let spaces = Spaces::builder()
            .home(home.path())
            .sandboxes(
                Sandboxes::builder()
                    .local(rt.clone())
                    .state_dir(state.path())
                    .build(),
            )
            .build();
        spaces
            .create(SpaceCreate {
                on: Some(On::Local),
                image: Some("cua-e2e-local/linux:docker-local-arm64".into()),
                spacesd: Some(true),
                name: Some("builder".into()),
                timeout: Some(Duration::from_secs(20)),
                ..Default::default()
            })
            .await
            .unwrap();
        spaces.save_layer("local:builder", LAYER).await.unwrap();
        spaces.drop_builder("local:builder").await;
        let key = "0123456789abcdef";
        store::save_record(
            home.path(),
            &store::BuildRecord {
                key: key.into(),
                checkpoint: LAYER.into(),
                layers: vec![LAYER.into()],
                config: Default::default(),
                created_at: "2026-01-01T00:00:00Z".into(),
            },
        )
        .unwrap();
        store::set_tag(home.path(), "app", key).unwrap();
        assert!(spaces.build_checkpoint("app").is_some());
        spaces
            .registry()
            .update_meta("local:parent", |m| {
                m.network = Some(NetworkSettings::none())
            })
            .unwrap();
        let f = Fixture {
            _guest: guest,
            _dirs: (home, state),
            rt,
            spaces,
        };
        f.assert_nothing_made("fixture");
        f
    }

    /// A create with network rules fails before anything is forked, from a
    /// build and from a checkpoint, through [`Spaces::create`] and directly;
    /// the same create without them works (so it is the rules that were
    /// refused).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn network_rules_are_refused_and_no_space_is_left() {
        let f = fixture("fake").await;
        let settings = |s| SpaceCreate {
            network_settings: Some(s),
            ..from_build()
        };
        let cases = [
            (
                "network settings",
                SpaceCreate {
                    network: NetworkMode::None,
                    ..from_build()
                },
            ),
            (
                "egress policy",
                SpaceCreate {
                    egress: deny_all(),
                    ..from_build()
                },
            ),
            ("network settings", settings(NetworkSettings::none())),
            (
                "network settings",
                settings(NetworkSettings::preset(NetworkPreset::Lan)),
            ),
            (
                "network settings",
                settings(NetworkSettings::preset(NetworkPreset::Custom)),
            ),
            (
                "egress policy",
                SpaceCreate {
                    egress: deny_all(),
                    ..settings(NetworkSettings::internet())
                },
            ),
            // The parent has no network; its child asks for nothing itself.
            (
                "parent",
                SpaceCreate {
                    parent: Some("local:parent".into()),
                    ..from_build()
                },
            ),
            (
                "widen",
                SpaceCreate {
                    parent: Some("local:parent".into()),
                    widen: true,
                    ..from_build()
                },
            ),
            (
                "tree",
                SpaceCreate {
                    tree: Some("computer/local:root".into()),
                    ..from_build()
                },
            ),
        ];
        let checkpoint = format!("checkpoint:{LAYER}");
        for (what, opts) in cases {
            let from_checkpoint = SpaceCreate {
                image: Some(checkpoint.clone()),
                ..opts.clone()
            };
            for (from, made) in [
                ("a build", f.spaces.create(opts.clone()).await),
                ("a build", f.spaces.create_from_build("app", opts).await),
                (
                    "a checkpoint",
                    f.spaces.create(from_checkpoint.clone()).await,
                ),
                (
                    "a checkpoint",
                    f.spaces.create_from_checkpoint(from_checkpoint).await,
                ),
            ] {
                let Err(e) = made else {
                    panic!("{what} from {from}: created");
                };
                let e = e.to_string();
                assert!(
                    e.contains(&format!("a Space made from {from} takes no")) && e.contains(what),
                    "{what} from {from}: {e}"
                );
                f.assert_nothing_made(what);
            }
        }

        f.spaces.create(from_build()).await.unwrap();
        assert_eq!(*f.rt.forks.lock().unwrap(), ["from-build"]);
        f.spaces
            .create(SpaceCreate {
                image: Some(checkpoint),
                name: Some("from-checkpoint".into()),
                ..from_build()
            })
            .await
            .unwrap();
        assert_eq!(
            *f.rt.forks.lock().unwrap(),
            ["from-build", "from-checkpoint"]
        );
    }

    /// What a Space made from a build cannot have is refused, not dropped.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn options_a_fork_cannot_have_are_refused() {
        let f = fixture("fake").await;
        let volume: crate::named_volumes::VolumeMount =
            serde_json::from_value(serde_json::json!({ "name": "data", "path": "/data" })).unwrap();
        for (what, opts) in [
            (
                "relay=off",
                SpaceCreate {
                    relay: Some(false),
                    ..from_build()
                },
            ),
            (
                "relay=off",
                SpaceCreate {
                    labels: [(crate::registry::RELAY_LABEL.into(), "off".into())].into(),
                    ..from_build()
                },
            ),
            (
                "volumes",
                SpaceCreate {
                    volumes: vec![volume],
                    ..from_build()
                },
            ),
            (
                "reuse",
                SpaceCreate {
                    reuse: true,
                    ..from_build()
                },
            ),
            (
                "forkable",
                SpaceCreate {
                    forkable: true,
                    ..from_build()
                },
            ),
        ] {
            let Err(e) = f.spaces.create(opts).await else {
                panic!("{what}: created");
            };
            assert!(
                e.to_string().contains(&format!("{what} does not apply")),
                "{what}: {e}"
            );
            f.assert_nothing_made(what);
        }
        // Asking for what it has anyway is fine.
        f.spaces
            .create(SpaceCreate {
                relay: Some(true),
                parent: Some(" ".into()),
                ..from_build()
            })
            .await
            .unwrap();
    }

    /// The fork runs when its image configuration is recorded: failing that,
    /// it is deleted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_fork_whose_configuration_is_not_recorded_is_deleted() {
        let f = fixture("qemu").await;
        *f.rt.spoiled_by_resize.lock().unwrap() = Some(f.spaces.registry().credentials_path());
        let made = f
            .spaces
            .create(SpaceCreate {
                cpus: Some(3),
                env: [("A".into(), "1".into())].into(),
                ..from_build()
            })
            .await;
        assert!(made.is_err());
        assert!(f.rt.spoiled_by_resize.lock().unwrap().is_none(), "resized");
        assert_eq!(*f.rt.forks.lock().unwrap(), ["from-build"]);
        assert!(f.rt.running.lock().unwrap().is_empty(), "left running");
        assert!(f.spaces.sandboxes().get("from-build").await.is_err());
    }

    /// A build whose layer can't be deleted is not reported as deleted: it
    /// stays listed, and deleting it again removes the layer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_build_whose_layer_stays_is_kept_until_it_goes() {
        let f = fixture("fake").await;
        let keeps = &f.rt.keeps_checkpoints;
        keeps.store(true, std::sync::atomic::Ordering::SeqCst);
        let e = f.spaces.delete_build("app").await.unwrap_err();
        assert!(e.to_string().contains("the engine is busy"), "{e}");
        assert_eq!(f.spaces.builds().unwrap().len(), 1);
        keeps.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(f.spaces.delete_build("app").await.unwrap(), [LAYER]);
        assert!(f.spaces.sandboxes().checkpoint_record(LAYER).is_none());
        assert!(f.spaces.builds().unwrap().is_empty());
        assert!(matches!(
            f.spaces.delete_build("app").await,
            Err(Error::NotFound(_))
        ));
    }
}
