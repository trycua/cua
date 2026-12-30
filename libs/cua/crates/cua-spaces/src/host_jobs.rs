//! Cluster jobs on this host: [`SpacesExecutor`] runs every job member in a
//! Space, never as a plain process of the host.
//!
//! - **A fresh Space per member attempt**, from the job's image and kind,
//!   deleted when the attempt ends: on a Mac a macOS VM (Lume, with
//!   paravirtual GPU acceleration when the job asks for an accelerator); on
//!   a Linux host a container (gVisor when the engine has it; the NVIDIA GPU
//!   through the engine, gVisor's nvproxy, when the job asks for one). With
//!   no kind and no image the host picks: a macOS VM on a Mac, a container
//!   elsewhere.
//! - **The machine's own Space** (`kind = "machine"`, [`MachineExecutor`]):
//!   only on a host set up as dedicated (a cloud instance made for this
//!   work, `cua host setup --dedicated`), and its default kind there.
//!
//! What a member needs lives outside its throwaway Space, on the host
//! ([`cua_cluster::jobdir`]): its work directory (the job's bundle, its
//! control files), the run's data directory (checkpoints across attempts),
//! the uv and Hugging Face caches and `uv` itself, mounted into the Space (a
//! container's binds, a macOS VM's shared directories). Its output streams
//! into the host's output log as the Space's cua-spacesd sends it; its
//! start barrier and heartbeat are files in the mounted work directory;
//! its result file is read from there. A gang member reaches its peers
//! over the host's Cua mesh ([`cua_cluster::peers`]).
//!
//! A job's Space is an ordinary Space (it shows in this host's list while
//! it runs) named after the job and attempt (`cj-<hash>-<attempt>`), so a
//! host that restarts mid-job finds and deletes it. It is isolated: it gets
//! nothing a Space usually gets from this machine (no Cua Volume).
//!
//! A job of an account the host is shared with (an editor,
//! [`JobSpec::shared_with`]) also gets nothing that is the owner's
//! ([`authorize_job`]): a public image pulled with nobody's login, never the
//! machine's own Space, its job services, its mesh, or a place in the tree
//! of a Space here, and run data and caches of its account's own.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cua_cluster::jobdir::{self, JobDirs};
use cua_cluster::machine::MachineExecutor;
use cua_cluster::member::{self, GuestPaths, MemberCommand};
use cua_cluster::model::shared_refusal;
use cua_cluster::model::{JobKind, KIND_MACHINE, KIND_PROCESS, process_refused};
use cua_cluster::node::{ExecEnd, ExecOutcome, JobExecutor, Offers};
use cua_cluster::peers::{GangPeers, MemberNet, PeerRouter, route_member};
use cua_cluster::{CancellationToken, JobSpec};
use cua_sandbox_core::placement::{Kind, On, Runtime};
use cua_spacesd_client::{Command, ProcessEvent, SpacesdClient};

use crate::host_spaces::{HostCaller, authorize_image, image_backend, pin_public};
use crate::{Result as SpacesResult, SpaceCreate, Spaces};

/// The host's job runner (served by the daemon as `HostJobsService`).
pub use cua_cluster::NodeJobs;
/// Whether a Space runs a cluster job. A job Space is isolated: it gets
/// nothing a Space usually gets from this machine (no Cua Volume).
pub use cua_cluster::model::is_job_space;

/// The image a member runs when its job names none, on a Mac.
pub const DEFAULT_MACOS_JOB_IMAGE: &str = "ghcr.io/trycua/macos:26";
/// The image a member runs when its job names none, elsewhere.
pub const DEFAULT_LINUX_JOB_IMAGE: &str = "ghcr.io/trycua/linux:24.04-slim";

/// Smallest macOS VM a member gets (vCPUs, MiB): a GPU member's working
/// set is about two thirds of the VM's memory.
const MACOS_MIN: (u32, u64) = (4, 8192);
/// Smallest macOS VM a member that asks for an accelerator gets.
const MACOS_GPU_MIN: (u32, u64) = (6, 16384);

/// How often the Spaces of jobs that are gone are looked for (the first look
/// is this long after the daemon starts).
const ORPHAN_SWEEP_EVERY: Duration = Duration::from_secs(30);

/// How often a running job's Space is looked at for having stopped on its own.
const SPACE_WATCH_EVERY: Duration = Duration::from_secs(3);

/// Where a macOS member sees its directories: links without spaces to the
/// shared directories (`/Volumes/My Shared Files/<name>`), since a path with
/// a space breaks the `#!` line of every console script a Python
/// environment installs there.
const MACOS_LINKS: &str = "/private/tmp/cua";

/// Where a macOS member's Python installs go (the VM's own disk).
const MACOS_PYTHON: &str = "/private/tmp/cua-python";

/// Whether `host`'s owner set this machine up as dedicated
/// (`HostPolicy.dedicated`): read from its policy at most every 2 s (the
/// runner asks on every status).
pub fn dedicated(host: cua_host::Host) -> impl Fn() -> bool + Send + Sync + 'static {
    let cache: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    move || {
        let mut g = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = *g
            && at.elapsed() < Duration::from_secs(2)
        {
            return v;
        }
        let v = host
            .policy()
            .ok()
            .flatten()
            .is_some_and(|p| p.provide_spaces && p.dedicated);
        *g = Some((Instant::now(), v));
        v
    }
}

type Flag = Arc<dyn Fn() -> bool + Send + Sync>;

/// `spec` as this host runs it for `caller`, an account it is shared with,
/// or why it does not: what the job may ask for ([`shared_refusal`]) and
/// what it may name as its image ([`authorize_image`], as for a Space).
/// `max_run_minutes` is the owner's limit (0: none).
pub(crate) fn authorize_job(
    caller: &HostCaller,
    spec: &cua_proto::env::v1::HostJobSpec,
    max_run_minutes: u32,
) -> SpacesResult<cua_proto::env::v1::HostJobSpec> {
    let mut job = JobSpec::from_pb(spec);
    job.shared_with = caller.account.clone();
    if let Some(why) = shared_refusal(&job) {
        return Err(crate::host_spaces::denied(why));
    }
    let (image, os) = authorize_image(caller, &job_image(&job))?;
    let mut spec = spec.clone();
    spec.image = image;
    // What its Space takes, so what the owner's limits count.
    spec.memory_mb = member_size(&job, os == "macos").1;
    if max_run_minutes > 0 {
        spec.timeout_secs = job.timeout_secs.min(max_run_minutes.saturating_mul(60));
    }
    Ok(spec)
}

/// Runs cluster job members in Spaces.
#[derive(Clone)]
pub struct SpacesExecutor {
    spaces: Spaces,
    offers: Offers,
    dirs: JobDirs,
    router: Option<Arc<dyn PeerRouter>>,
    machine: Option<MachineExecutor>,
    dedicated: Flag,
    /// macOS VMs this Mac runs for anything but its jobs (refreshed in the
    /// background).
    macos_others: Arc<AtomicU32>,
    /// Attempts running here (their directories are never swept).
    running: Arc<Mutex<HashSet<String>>>,
    /// One download of a guest's `uv` at a time.
    tools: Arc<tokio::sync::Mutex<()>>,
    /// Where another account's images are read (`None`: the public
    /// registries).
    registry: Option<Arc<dyn cua_image::ManifestSource>>,
}

impl std::fmt::Debug for SpacesExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpacesExecutor")
            .field("offers", &self.offers)
            .field("dirs", &self.dirs)
            .finish()
    }
}

impl SpacesExecutor {
    /// Members in Spaces on this machine (offering what its runtimes
    /// create, [`detect_offers`]), with their directories under its cua
    /// home. Starts the sweep of old run data, and on a Mac the count of
    /// macOS VMs it runs for anything else.
    pub async fn local(spaces: Spaces) -> Self {
        let offers = tokio::task::spawn_blocking(detect_offers)
            .await
            .unwrap_or_default();
        let me = Self {
            dirs: JobDirs::new(spaces.home_dir()),
            spaces,
            offers,
            router: None,
            machine: None,
            dedicated: Arc::new(|| false),
            macos_others: Arc::default(),
            running: Arc::default(),
            tools: Arc::default(),
            registry: None,
        };
        me.start_background();
        me
    }

    /// Routes gang members' peers through `router` (the host's Cua mesh).
    pub fn with_peer_router(mut self, router: Arc<dyn PeerRouter>) -> Self {
        self.router = Some(router);
        self
    }

    /// Reads the images other accounts' jobs name from `registry` instead of
    /// the public registries (tests).
    pub fn with_registry(mut self, registry: Option<Arc<dyn cua_image::ManifestSource>>) -> Self {
        self.registry = registry;
        self
    }

    /// Runs `kind = "machine"` members through `machine` while `dedicated`
    /// says this host is dedicated (asked at each call).
    pub fn with_machine(
        mut self,
        machine: MachineExecutor,
        dedicated: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        self.machine = Some(machine);
        self.dedicated = Arc::new(dedicated);
        self
    }

    /// The directories of members in fresh Spaces.
    pub fn dirs(&self) -> &JobDirs {
        &self.dirs
    }

    fn start_background(&self) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let me = self.clone();
        rt.spawn(async move {
            loop {
                let m = me.clone();
                let _ = tokio::task::spawn_blocking(move || m.sweep()).await;
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        });
        let me = self.clone();
        rt.spawn(async move {
            loop {
                tokio::time::sleep(ORPHAN_SWEEP_EVERY).await;
                me.sweep_orphans().await;
            }
        });
        if cfg!(target_os = "macos") {
            let others = self.macos_others.clone();
            rt.spawn(async move {
                loop {
                    others.store(macos_vms_running().await, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            });
        }
    }

    fn sweep(&self) {
        let running = self.running.lock().expect("running").clone();
        let busy = |name: &str| running.contains(name);
        self.dirs.sweep(jobdir::KEEP, &busy);
        if let Some(m) = &self.machine {
            m.dirs().sweep(jobdir::KEEP, &busy);
        }
    }

    /// Removes the job Spaces nothing here runs in: the ones a restart of the
    /// daemon left behind (the job runner ends the jobs the ledger says were
    /// running and removes their Spaces once, at start, when the runtimes may
    /// not answer yet) and any a failed delete left. A Space a job of this
    /// process runs in is in `running` before it is created, so it is never
    /// touched. Returns how many it removed.
    pub async fn sweep_orphans(&self) -> usize {
        let Ok(all) = self.spaces.list() else {
            return 0;
        };
        let mut removed = 0;
        for info in all {
            if !is_job_space(&info.id) {
                continue;
            }
            let name = info
                .id
                .strip_prefix("local:")
                .unwrap_or(&info.id)
                .to_string();
            if self.running.lock().expect("running").contains(&name) {
                continue;
            }
            self.remove_space(&name).await;
            // Only what is gone counts: a Space a job created meanwhile (it
            // is in `running` by now) stays, and one still there is retried.
            if self
                .spaces
                .list()
                .is_ok_and(|l| l.iter().all(|i| i.id != info.id))
            {
                tracing::info!(space = %name, "removed a job Space nothing runs in");
                removed += 1;
            }
        }
        removed
    }

    fn is_dedicated(&self) -> bool {
        self.machine.is_some() && (self.dedicated)()
    }

    /// The directories that hold an attempt (the machine's own Space keeps
    /// its members elsewhere when each run gets its own user).
    fn dirs_of(&self, job_id: &str, attempt: u32) -> &JobDirs {
        match &self.machine {
            Some(m) if m.dirs().attempt_dir(job_id, attempt).is_dir() => m.dirs(),
            _ => &self.dirs,
        }
    }

    async fn run_space(
        &self,
        job: &JobSpec,
        space: &str,
        cancel: &CancellationToken,
        out: &mut ExecOutcome,
    ) -> Result<ExecEnd, String> {
        let t0 = Instant::now();
        let image = job_image(job);
        let macos = cua_host::provided::is_macos_image(&image);
        let guest_os = if macos { "macos" } else { "linux" };
        let target = cua_host::uv::uv_target_for(guest_os, std::env::consts::ARCH)
            .ok_or_else(|| format!("no uv for {guest_os} on {}", std::env::consts::ARCH))?;
        // A container's user is not this host's: what it writes to is open.
        let dirs = self.dirs.clone();
        let j = job.clone();
        tokio::task::spawn_blocking(move || dirs.prepare(&j, !macos))
            .await
            .map_err(|e| e.to_string())??;
        let shared = !job.shared_with.is_empty();
        let image = if shared {
            let runtime = Runtime::parse(&job.runtime).map_err(|e| e.to_string())?;
            let kind = Kind::parse(&job.kind).map_err(|e| e.to_string())?;
            let backend = image_backend(kind, &runtime, macos);
            tokio::select! {
                r = pin_public(self.registry.as_deref(), &image, backend) => {
                    r.map_err(|e| e.to_string())?
                }
                () = cancel.cancelled() => return Ok(ExecEnd::Canceled),
            }
        } else {
            image
        };
        let tools = self.dirs.tools_dir(target);
        {
            let _one = self.tools.lock().await;
            cua_host::uv::ensure_uv_in(&tools, target)
                .await
                .map_err(|e| format!("uv for the member's Space: {e}"))?;
        }
        let work = self.dirs.work_dir(&job.job_id, job.attempt);
        let data = self.dirs.data_dir_of(job);
        let cache = self.dirs.cache_dir_of(job);
        let guest = if macos {
            // A shared folder cannot `fsync`, which uv does for a Python
            // install: installs go on the VM's own disk.
            GuestPaths {
                python_installs: Some(MACOS_PYTHON.into()),
                ..GuestPaths::under(MACOS_LINKS, member::MACOS_PATH)
            }
        } else {
            GuestPaths::under("/cua", member::LINUX_PATH)
        };
        let mut mounts = member_mounts(&guest, work, data, &cache, tools);
        // A macOS guest sees a shared directory where macOS mounts it, and a
        // link where its paths say.
        let mut links = Vec::new();
        if macos {
            for m in &mut mounts {
                let share = cua_vmm::lume::macos_share_path(&m.host);
                links.push((std::mem::replace(&mut m.guest, share.clone()), share));
            }
        }
        // Services with slow one-time work (the compat gateway's image pull
        // and first boot) start it now, beside the member Space's own.
        #[cfg(feature = "spaces-hotspot")]
        if let Some(p) = crate::job_services::provider() {
            for name in &job.services {
                let (p, name, job) = (p.clone(), name.clone(), job.clone());
                tokio::spawn(async move { p.prepare(&name, &job).await });
            }
        }
        let id = self
            .create(job, space, &image, macos, mounts, cancel)
            .await
            .map_err(|e| match e {
                ExecEnd::Error(e) => e,
                other => format!("{other:?}"),
            });
        let id = match id {
            Ok(id) => id,
            Err(e) if cancel.is_cancelled() => {
                out.create_ms = t0.elapsed().as_millis() as u32;
                let _ = e;
                return Ok(ExecEnd::Canceled);
            }
            Err(e) => return Err(e),
        };
        let result = self
            .in_space(job, space, &id, macos, &guest, &links, cancel, out, t0)
            .await;
        let t2 = Instant::now();
        if let Err(e) = self.spaces.delete(&id).await {
            tracing::warn!(space = %id, "a job's Space was not deleted: {e}");
            self.remove_space(space).await;
        }
        out.delete_ms = t2.elapsed().as_millis() as u32;
        result
    }

    /// Everything between the member's Space being ready and its delete.
    #[allow(clippy::too_many_arguments)]
    async fn in_space(
        &self,
        job: &JobSpec,
        space: &str,
        id: &str,
        macos: bool,
        guest: &GuestPaths,
        links: &[(String, String)],
        cancel: &CancellationToken,
        out: &mut ExecOutcome,
        t0: Instant,
    ) -> Result<ExecEnd, String> {
        let sp = self
            .spaces
            .space(id)
            .await
            .map_err(|e| format!("the job's Space is not reachable: {e}"))?;
        let client = sp
            .spacesd()
            .map_err(|e| {
                format!("the job's Space runs no cua-spacesd, so it cannot run a command: {e}")
            })?
            .clone();
        if !links.is_empty() {
            link_shares(&client, links).await?;
        }
        let net = match GangPeers::of(job) {
            None => MemberNet::machine(),
            // A gang of one has no peer to reach it: when this host cannot
            // see its Space's address (a container in the built-in Linux
            // runtime's own VM on a Mac), it listens on every address there.
            Some(g) if g.peers.len() == 1 => match member_net(&client, space).await {
                Ok(n) => n,
                Err(e) => {
                    tracing::debug!(space, "a gang of one listens on 0.0.0.0: {e}");
                    MemberNet {
                        listen: std::net::Ipv4Addr::UNSPECIFIED.into(),
                        gateway: std::net::Ipv4Addr::UNSPECIFIED.into(),
                    }
                }
            },
            Some(_) => member_net(&client, space).await?,
        };
        // The mesh is the owner's.
        let router = self
            .router
            .as_deref()
            .filter(|_| job.shared_with.is_empty());
        let routed = route_member(router, job, net).await?;
        if let Some(r) = &routed {
            member::note_routes(&self.dirs, job, r);
        }
        let kind = if job.kind.is_empty() {
            if macos { "vm" } else { "container" }
        } else {
            job.kind.as_str()
        };
        let mut env = member::member_env(job, guest, kind, routed.as_ref());
        // Host services (JobSpec::services): started for this member,
        // reached through its Space's hotspot; dropped when it ends.
        let (services, job) = match self.start_services(job, &sp, guest, &mut env).await {
            Ok(v) => v,
            Err(e) => return Ok(ExecEnd::Error(e)),
        };
        let job = &job;
        out.create_ms = t0.elapsed().as_millis() as u32;
        let t1 = Instant::now();
        let run = member::run(
            MemberCommand {
                client: &client,
                job,
                dirs: &self.dirs,
                env,
                cwd: guest.work.clone(),
                user: None,
                // A container's user is not the host's, and a shared
                // folder in the built-in Linux runtime shows every file as
                // root's: what the member makes stays writable to it (and
                // removable by the host).
                open_files: !macos,
                // A Linux member on a Mac runs in the built-in Linux
                // runtime, whose shared folders make every file the Mac
                // user's (mode 0644): only the Space's root can rewrite
                // what the member wrote.
                as_root: !macos && cfg!(target_os = "macos"),
            },
            space,
            cancel,
        );
        // A Space that stops on its own (killed, out of memory) ends the job
        // now: left to the command's output stream, the host would retry
        // reaching a Space that is gone for minutes before it said so.
        let end = tokio::select! {
            end = run => end,
            why = self.space_stopped(id) => {
                let note = format!("the job's Space stopped while its command ran: {why}");
                jobdir::append(
                    &self.dirs.output_log(&job.job_id, job.attempt),
                    format!("cua: {note}\n").as_bytes(),
                );
                ExecEnd::Error(note)
            }
        };
        drop(routed);
        drop(services);
        out.run_ms = t1.elapsed().as_millis() as u32;
        if !job.result_path.is_empty() && matches!(end, ExecEnd::Exited(_)) {
            match member::read_result(&self.dirs, job) {
                Ok(r) => out.result = r,
                Err(e) => out.result_error = Some(e),
            }
        }
        Ok(end)
    }

    /// Resolves with why the job's Space `id` stopped without being asked
    /// to, as soon as it did (looked at every [`SPACE_WATCH_EVERY`]). Never
    /// resolves while it runs, and never for a Space that is not local.
    async fn space_stopped(&self, id: &str) -> String {
        loop {
            tokio::time::sleep(SPACE_WATCH_EVERY).await;
            if let Some(why) = self.spaces.unasked_stop_of(id).await {
                return why;
            }
        }
    }

    /// Starts `job`'s host services ([`crate::job_services`]): their files
    /// in the work directory, their environment, the hotspot that reaches
    /// their ports, and the command wrapped in the port forwarder. Returns
    /// what keeps them alive and the job to run.
    async fn start_services(
        &self,
        job: &JobSpec,
        sp: &crate::Space,
        guest: &GuestPaths,
        env: &mut std::collections::BTreeMap<String, String>,
    ) -> Result<(Vec<Box<dyn std::any::Any + Send + Sync>>, JobSpec), String> {
        if job.services.is_empty() {
            return Ok((vec![], job.clone()));
        }
        #[cfg(not(feature = "spaces-hotspot"))]
        {
            let _ = (sp, guest, env);
            return Err("this host serves no job services".into());
        }
        #[cfg(feature = "spaces-hotspot")]
        {
            use crate::job_services as js;
            let provider = js::provider().ok_or_else(|| {
                format!(
                    "this host serves no job services (asked for {})",
                    job.services.join(", ")
                )
            })?;
            let mut keep: Vec<Box<dyn std::any::Any + Send + Sync>> = vec![];
            let mut ports = std::collections::BTreeSet::new();
            let mut files = vec![(
                js::FORWARDER_PATH.to_string(),
                js::FORWARDER.as_bytes().to_vec(),
            )];
            for name in &job.services {
                let grant = provider.start(name, job).await?;
                ports.extend(grant.ports.iter().copied());
                for (k, v) in grant.env {
                    env.insert(k, js::expand(&v, &guest.work));
                }
                files.extend(grant.files);
                keep.push(grant.guard);
            }
            for (rel, data) in files {
                self.dirs
                    .write_work_file(&job.job_id, job.attempt, &rel, &data)?;
            }
            let hotspot = sp
                .start_hotspot(crate::hotspot::HotspotOptions {
                    socks_port: 0,
                    set_system_proxy: false,
                    bypass: vec![],
                    dialer: Some(js::loopback_dialer(ports.clone())),
                })
                .await
                .map_err(|e| format!("the job's Space cannot reach its services: {e}"))?;
            let socks = hotspot.socks_address().to_string();
            keep.push(Box::new(hotspot));
            let mut run = job.clone();
            run.argv = js::wrap(&job.argv, &guest.work, &socks, &ports);
            Ok((keep, run))
        }
    }

    /// Makes the job's Space a child of the Space its run was submitted from
    /// ([`cua_cluster::model::ENV_PARENT_SPACE`]): on this computer a real
    /// tree record (listed under it, deleted with it, its network no more
    /// open than the parent's); on another, the labels a child placed from
    /// another computer carries and the parent's network settings it sent.
    /// Another account's job only gets those settings: the Space it names is
    /// on that account's computer, and an id here is someone else's.
    fn bind_to_parent(&self, job: &JobSpec, opts: &mut SpaceCreate) {
        use cua_cluster::model::{
            ENV_PARENT_NETWORK, ENV_PARENT_SPACE, ENV_ROOT_SPACE, ENV_TREE_DEPTH,
        };
        let get = |k: &str| job.env.get(k).map(|v| v.trim()).filter(|v| !v.is_empty());
        // The job's row: one Space, a JOB badge, its name (never an id) and a GPU mark.
        {
            use cua_cluster::model::{
                ENV_JOB_NAME, LABEL_JOB, LABEL_JOB_GPU, LABEL_JOB_NAME, LABEL_JOB_RUN,
                job_display_name,
            };
            opts.labels.insert(LABEL_JOB.into(), "1".into());
            opts.labels.insert(
                LABEL_JOB_NAME.into(),
                job_display_name(get(ENV_JOB_NAME), &job.run_id),
            );
            if !job.accelerator.is_empty() {
                opts.labels.insert(LABEL_JOB_GPU.into(), "1".into());
            }
            if !job.run_id.is_empty() {
                opts.labels.insert(LABEL_JOB_RUN.into(), job.run_id.clone());
            }
        }
        let parent = get(ENV_PARENT_SPACE);
        if parent.is_none() && get(ENV_PARENT_NETWORK).is_none() {
            return;
        }
        if let Some(parent) = parent.filter(|_| job.shared_with.is_empty()) {
            if self.spaces.registry().meta(parent).is_some() {
                opts.parent = Some(parent.to_string());
                return;
            }
            opts.labels.insert("cua.parent".into(), parent.to_string());
            opts.labels.insert(
                "cua.root".into(),
                get(ENV_ROOT_SPACE).unwrap_or(parent).to_string(),
            );
            opts.labels.insert(
                "cua.depth".into(),
                get(ENV_TREE_DEPTH).unwrap_or("1").to_string(),
            );
        }
        // The parent's network, cut down from what this host would give
        // (a parent whose settings do not parse leaves the job with none).
        let asked = match get(ENV_PARENT_NETWORK) {
            Some(j) => serde_json::from_str::<cua_vmm::network::NetworkSettings>(j).ok(),
            None => None,
        };
        opts.network_settings = Some(match asked {
            Some(n) => crate::network::NetworkSettings::internet().intersect(&n),
            None => crate::network::NetworkSettings::none(),
        });
    }

    async fn create(
        &self,
        job: &JobSpec,
        space: &str,
        image: &str,
        macos: bool,
        mounts: Vec<cua_vmm::Mount>,
        cancel: &CancellationToken,
    ) -> Result<String, ExecEnd> {
        let place = |e: cua_sandbox_core::placement::PlacementError| ExecEnd::Error(e.to_string());
        let kind = Kind::parse(&job.kind).map_err(place)?;
        let mut runtime = Runtime::parse(&job.runtime).map_err(place)?;
        let gpu = !job.accelerator.is_empty();
        let (cpus, memory_mb) = member_size(job, macos);
        if macos && runtime == Runtime::Auto {
            // Lume runs macOS members (paravirtual GPU acceleration).
            runtime = Runtime::parse("lume").map_err(place)?;
        }
        let mut opts = SpaceCreate {
            image: Some(image.to_string()),
            // Another account's image is what anyone can pull, and its Space
            // never one that is there already.
            public_image: !job.shared_with.is_empty(),
            create_new: !job.shared_with.is_empty(),
            on: Some(On::Local),
            kind,
            runtime,
            name: Some(space.to_string()),
            cpus: Some(cpus),
            memory_mb: Some(memory_mb),
            wait: Some(true),
            // Cancel finds the create by the job's Space name.
            create_id: Some(space.to_string()),
            // The runtime's own GPU: paravirtual for a macOS VM, NVIDIA
            // (nvproxy under gVisor) for a container.
            gpu: gpu.then(|| "auto".to_string()),
            mounts,
            // A member's command runs through the Space's cua-spacesd, whatever the
            // image is called: wait for it (a custom job image is not "canonical",
            // so it would otherwise get one probe and the job would fail on a race).
            spacesd: Some(true),
            ..Default::default()
        };
        self.bind_to_parent(job, &mut opts);
        let created = tokio::select! {
            r = self.spaces.create(opts) => r,
            _ = cancel.cancelled() => {
                let _ = self.spaces.cancel_create(space).await;
                return Err(ExecEnd::Canceled);
            }
        };
        match created {
            Ok(c) => match c.ready() {
                Ok(info) => Ok(info.id),
                Err(p) => Err(ExecEnd::Error(format!("{} is still starting", p.id))),
            },
            Err(e) => Err(ExecEnd::Error(format!(
                "the job's Space did not start: {e}"
            ))),
        }
    }
}

/// The vCPUs and MiB a member's Space gets: what its job reserves, and on a
/// macOS VM at least [`MACOS_MIN`], or [`MACOS_GPU_MIN`] when the job asks
/// for an accelerator (the guest's GPU working set is about two thirds of
/// its memory).
fn member_size(job: &JobSpec, macos: bool) -> (u32, u64) {
    let cpus = job.millicpus.div_ceil(1000).max(1);
    if !macos {
        return (cpus, job.memory_mb);
    }
    let (c, m) = if job.accelerator.is_empty() {
        MACOS_MIN
    } else {
        MACOS_GPU_MIN
    };
    (cpus.max(c), job.memory_mb.max(m))
}

/// The image a member runs: its job's, else this host's default for its kind
/// (a macOS VM on a Mac, Linux elsewhere and for containers).
pub fn job_image(job: &JobSpec) -> String {
    if !job.image.trim().is_empty() {
        return job.image.trim().to_string();
    }
    // Only a VM (or no kind) is a macOS one: containers and microVMs are Linux.
    if cfg!(target_os = "macos") && !matches!(job.kind.as_str(), "container" | "microvm") {
        DEFAULT_MACOS_JOB_IMAGE.into()
    } else {
        DEFAULT_LINUX_JOB_IMAGE.into()
    }
}

/// The directories of this host a member's Space gets, at the paths of
/// `guest`: its work directory, its run's data and the caches of its tools,
/// each by itself, and `uv` read-only. Never a directory that holds anything
/// else (the caches' own directory, the cua home).
fn member_mounts(
    guest: &GuestPaths,
    work: PathBuf,
    data: PathBuf,
    cache: &Path,
    tools: PathBuf,
) -> Vec<cua_vmm::Mount> {
    let mount = |host: PathBuf, guest: String, read_only: bool| cua_vmm::Mount {
        host,
        guest,
        read_only,
    };
    let mut mounts = vec![
        mount(work, guest.work.clone(), false),
        mount(data, guest.data.clone(), false),
    ];
    for tool in guest.tool_caches() {
        mounts.push(mount(
            cache.join(tool),
            format!("{}/{tool}", guest.cache),
            false,
        ));
    }
    mounts.push(mount(tools, guest.tools.clone(), true));
    mounts
}

/// Makes a macOS member's links to its shared directories (waiting for
/// macOS to mount them).
async fn link_shares(client: &SpacesdClient, links: &[(String, String)]) -> Result<(), String> {
    let mut script = String::from("set -e\nmkdir -p \"$1\"\nshift\n");
    script.push_str(
        "while [ $# -gt 1 ]; do\n  i=0\n  while [ ! -d \"$2\" ]; do\n    i=$((i+1))\n    \
         [ $i -gt 240 ] && { echo \"cua: $2 never appeared\" >&2; exit 1; }\n    sleep 0.5\n  \
         done\n  ln -sfn \"$2\" \"$1\"\n  shift 2\ndone\n",
    );
    let mut cmd = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("sh")
        // The parent of the caches' links, and so of every link.
        .arg(format!("{MACOS_LINKS}/cache"))
        .timeout(Duration::from_secs(150));
    for (link, target) in links {
        cmd = cmd.arg(link.clone()).arg(target.clone());
    }
    let out = client
        .run(cmd)
        .await
        .map_err(|e| format!("linking the member's directories: {e}"))?;
    if out.success() {
        Ok(())
    } else {
        Err(format!(
            "linking the member's directories: {}",
            out.stderr_str().trim()
        ))
    }
}

/// Where a member's Space sits on this host's network: its own address
/// (a VM's from its cua-spacesd endpoint, a container's from its engine)
/// and this host's address on that network.
async fn member_net(client: &SpacesdClient, space: &str) -> Result<MemberNet, String> {
    let from_endpoint = client
        .endpoint()
        .base_url()
        .host_str()
        .and_then(|h| h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok())
        .filter(|ip| !ip.is_loopback());
    let ip = match from_endpoint {
        Some(ip) => ip,
        None => {
            let name = space.to_string();
            tokio::task::spawn_blocking(move || container_ip(&name))
                .await
                .ok()
                .flatten()
                .ok_or_else(|| format!("could not find the address of the member's Space {space}"))?
                .into()
        }
    };
    let std::net::IpAddr::V4(v4) = ip else {
        return Err(format!(
            "the member's Space has an IPv6 address only ({ip})"
        ));
    };
    let gateway = cua_cluster::sysinfo::gateway_for(v4).ok_or_else(|| {
        format!("this computer has no address on the network of its member's Space ({v4})")
    })?;
    Ok(MemberNet {
        listen: ip,
        gateway: gateway.into(),
    })
}

/// A container's address on its engine's network.
fn container_ip(name: &str) -> Option<std::net::Ipv4Addr> {
    let out = std::process::Command::new("docker")
        .args([
            "inspect",
            "-f",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}",
            name,
        ])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .find_map(|w| w.parse().ok())
}

/// Why a job from a Space with network rules does not run on the host itself.
const CONFINED_REFUSED: &str = "this job was submitted from a Space with network rules, and a \
     dedicated host's own Space would run it outside them (use kind container or vm)";

/// Whether `job` was submitted from a Space whose network rules it must stay
/// inside. Rules that are missing or cannot be read count as rules.
fn confined(job: &JobSpec) -> bool {
    use cua_cluster::model::{ENV_PARENT_NETWORK, ENV_PARENT_SPACE};
    let said = |k: &str| job.env.get(k).map(|v| v.trim()).filter(|v| !v.is_empty());
    match said(ENV_PARENT_NETWORK) {
        Some(rules) => serde_json::from_str::<crate::network::NetworkSettings>(rules)
            .map_or(true, |n| n != crate::network::NetworkSettings::internet()),
        None => said(ENV_PARENT_SPACE).is_some(),
    }
}

/// What a job runs in here: its kind, or the host's pick. A job that must stay
/// inside its parent's network rules, or that is not the owner's, is never
/// given the host itself.
fn resolve_kind(spec: &JobSpec, dedicated: bool) -> String {
    if JobKind::parse(&spec.kind) != Ok(JobKind::Auto) {
        return cua_cluster::model::normalize_auto(&spec.kind);
    }
    if dedicated && !confined(spec) && spec.shared_with.is_empty() {
        return KIND_MACHINE.into();
    }
    if cua_host::provided::is_macos_image(&job_image(spec)) {
        "vm".into()
    } else {
        "container".into()
    }
}

/// Starts `job`'s host services for a member in this host's own Space
/// (`kind = "machine"`): what keeps them alive, and their environment and
/// files (`None`: it asked for none). An `Err` fails the member before it
/// starts: a member that asks for services never runs without them.
async fn machine_services(
    job: &JobSpec,
) -> Result<
    (
        Vec<Box<dyn std::any::Any + Send + Sync>>,
        Option<cua_cluster::machine::MemberExtras>,
    ),
    String,
> {
    if job.services.is_empty() {
        return Ok((vec![], None));
    }
    #[cfg(not(feature = "spaces-hotspot"))]
    {
        Err(format!(
            "this host serves no job services (asked for {})",
            job.services.join(", ")
        ))
    }
    #[cfg(feature = "spaces-hotspot")]
    {
        let provider = crate::job_services::provider().ok_or_else(|| {
            format!(
                "this host serves no job services (asked for {})",
                job.services.join(", ")
            )
        })?;
        let mut keep: Vec<Box<dyn std::any::Any + Send + Sync>> = vec![];
        let mut extras = cua_cluster::machine::MemberExtras::default();
        for name in &job.services {
            let grant = provider.start(name, job).await?;
            extras.env.extend(grant.env);
            extras.files.extend(grant.files);
            keep.push(grant.guard);
        }
        Ok((keep, Some(extras)))
    }
}

/// macOS VMs Lume runs on this Mac that are not job members (Apple's
/// license allows two per Mac, and Apple Virtualization refuses a third).
async fn macos_vms_running() -> u32 {
    // `$LUME_API`, else this channel's own Lume (Local's is not on :7777).
    let client = cua_vmm::lume::LumeClient::new(cua_vmm::lume::LumeConfig::default().url);
    match tokio::time::timeout(Duration::from_secs(4), client.list()).await {
        Ok(Ok(vms)) => vms
            .iter()
            .filter(|v| {
                v.status == "running"
                    && v.os.eq_ignore_ascii_case("macos")
                    && !is_job_space(&v.name)
            })
            .count() as u32,
        _ => 0,
    }
}

#[async_trait]
impl JobExecutor for SpacesExecutor {
    async fn run(&self, job: &JobSpec, space: &str, cancel: CancellationToken) -> ExecOutcome {
        // Admission refuses these too; what runs checks for itself.
        if let Some(why) = shared_refusal(job) {
            return ExecOutcome::ended(ExecEnd::Error(why));
        }
        if JobKind::parse(&job.kind) == Ok(JobKind::Machine) {
            if confined(job) {
                return ExecOutcome::ended(ExecEnd::Error(CONFINED_REFUSED.into()));
            }
            return match &self.machine {
                Some(m) if self.is_dedicated() => {
                    self.running.lock().expect("running").insert(space.into());
                    // The member runs on this host itself: it reaches its
                    // services' loopback ports directly (no hotspot).
                    let out = match machine_services(job).await {
                        Ok((guards, extras)) => {
                            let out = m.run_with(job, space, cancel, extras).await;
                            drop(guards);
                            out
                        }
                        Err(e) => ExecOutcome::ended(ExecEnd::Error(e)),
                    };
                    self.running.lock().expect("running").remove(space);
                    out
                }
                _ => ExecOutcome::ended(ExecEnd::Error(
                    "this host is not dedicated, so it has no computer Space for jobs".into(),
                )),
            };
        }
        if job.kind == KIND_PROCESS {
            return ExecOutcome::ended(ExecEnd::Error(process_refused()));
        }
        self.running.lock().expect("running").insert(space.into());
        let mut out = ExecOutcome::ended(ExecEnd::Exited(0));
        let t0 = Instant::now();
        out.end = match self.run_space(job, space, &cancel, &mut out).await {
            Ok(end) => end,
            Err(mut e) => {
                if !job.shared_with.is_empty() {
                    // Where the owner's home is is not theirs to know.
                    e = e.replace(&self.dirs.home().display().to_string(), "<cua home>");
                }
                jobdir::append(
                    &self.dirs.output_log(&job.job_id, job.attempt),
                    format!("cua: {e}\n").as_bytes(),
                );
                if out.create_ms == 0 {
                    out.create_ms = t0.elapsed().as_millis() as u32;
                }
                ExecEnd::Error(e)
            }
        };
        // The runner keeps the tail: read a little more than it keeps so it
        // can say whether it cut.
        let max = (job.max_output_bytes as usize).saturating_mul(2).max(1);
        out.stdout = self.dirs.output_tail(&job.job_id, job.attempt, max);
        let dirs = self.dirs.clone();
        let j = job.clone();
        let _ = tokio::task::spawn_blocking(move || dirs.finish(&j)).await;
        self.running.lock().expect("running").remove(space);
        out
    }

    async fn remove_space(&self, space: &str) {
        if let Some(m) = &self.machine
            && m.dirs().jobs_dir().join(space).is_dir()
        {
            m.remove_space(space).await;
            return;
        }
        let id = format!("local:{space}");
        if let Err(first) = self.spaces.delete(&id).await
            && let Err(e) = self.spaces.sandboxes().delete_local_instance(space).await
        {
            // The orphan sweep ([`SpacesExecutor::sweep_orphans`]) tries again.
            tracing::warn!(space, "removing a job's Space failed: {first}; {e}");
        }
    }

    fn offers(&self) -> Offers {
        // Checked at each call: a provider installed while the daemon runs
        // is offered without a restart.
        let mut o = self.space_offers();
        if !cfg!(target_os = "macos") {
            // Every job member mounts the host's work, data, cache and tools
            // directories, which QEMU cannot do: a `vm` member here would
            // fail to start on every retry. Not offering it makes the
            // admission of a job refuse it up front. (Spaces made outside a
            // job still use QEMU: [`SpacesExecutor::space_offers`] lists it,
            // and it is what the host reports for placing Spaces and forks.)
            o.kinds.retain(|k| k != "vm");
            o.runtimes.retain(|r| r != "qemu");
        }
        o
    }

    fn space_offers(&self) -> Offers {
        let mut base = self.offers.clone();
        // QEMU installed after the daemon started (`cua runtime setup qemu`)
        // is offered without a restart: two file checks, not a re-detection.
        if cfg!(target_os = "linux") && !base.kinds.iter().any(|k| k == "vm") && linux_qemu_ready()
        {
            base.kinds.push("vm".into());
            base.runtimes.push("qemu".into());
        }
        let mut o = with_external_runtimes(
            base,
            &cua_sandbox_core::external::Registry::global().providers(),
        );
        if self.is_dedicated() {
            o.kinds.push(KIND_MACHINE.into());
        }
        o
    }

    fn kind_of(&self, spec: &JobSpec) -> String {
        resolve_kind(spec, self.is_dedicated())
    }

    fn kind_limit(&self, kind: &str) -> Option<(u32, String)> {
        if kind != "vm" || !cfg!(target_os = "macos") {
            return None;
        }
        let others = self.macos_others.load(Ordering::Relaxed);
        let max = cua_host::provided::MACOS_VM_LICENSE_LIMIT.saturating_sub(others);
        Some((
            max,
            format!(
                "this Mac runs {} macOS VMs already ({others} for something else): {}",
                cua_host::provided::MACOS_VM_LICENSE_LIMIT,
                cua_host::provided::MACOS_LIMIT_REASON
            ),
        ))
    }

    fn output(&self, job_id: &str, attempt: u32, from: u64) -> Option<(Vec<u8>, u64)> {
        self.dirs_of(job_id, attempt).output(job_id, attempt, from)
    }

    fn progress(&self, job_id: &str, attempt: u32) -> Option<cua_proto::env::v1::HostJobProgress> {
        self.dirs_of(job_id, attempt).progress(job_id, attempt)
    }

    fn release(&self, job_id: &str, attempt: u32) {
        self.dirs_of(job_id, attempt).release(job_id, attempt);
    }

    fn stop_grace(&self) -> Duration {
        jobdir::KILL_GRACE
    }
}

/// The bytes of a stream or result file handed on for `job`: one more than
/// it may deliver, so the runner's own cut ([`cua_cluster::model::tail`])
/// sees that there was more and says so.
fn kept_bytes(job: &JobSpec) -> usize {
    (job.max_output_bytes as usize).saturating_add(1)
}

/// Appends `data` to `buf`, dropping the start once it holds more than twice
/// `keep`; the last `keep` bytes always stay.
fn push_tail(buf: &mut Vec<u8>, data: &[u8], keep: usize) {
    buf.extend_from_slice(data);
    if buf.len() > keep.saturating_mul(2) {
        let cut = buf.len() - keep;
        buf.drain(..cut);
    }
}

/// Runs `job`'s command through a Space's cua-spacesd, keeping the tail of
/// each stream in `out`; stops it on `cancel` or after its timeout (the
/// guest's own timeout first, this one as the backstop). For elastic
/// providers' sandboxes, which have no host directories to mount.
pub async fn run_command(
    client: &SpacesdClient,
    job: &JobSpec,
    cancel: &CancellationToken,
    out: &mut ExecOutcome,
) -> ExecEnd {
    let timeout = Duration::from_secs(u64::from(job.timeout_secs));
    let mut cmd = Command::new(&job.argv[0])
        .args(job.argv[1..].iter().cloned())
        .timeout(timeout);
    for (k, v) in &job.env {
        cmd = cmd.env(k, v);
    }
    let mut handle = match client.spawn(cmd).await {
        Ok(h) => h,
        Err(e) => return ExecEnd::Error(format!("the command did not start: {e}")),
    };
    let keep = kept_bytes(job);
    let deadline = tokio::time::Instant::now() + timeout + Duration::from_secs(30);
    loop {
        let event = tokio::select! {
            e = handle.next_event() => e,
            _ = cancel.cancelled() => {
                let _ = handle.kill().await;
                return ExecEnd::Canceled;
            }
            _ = tokio::time::sleep_until(deadline) => {
                let _ = handle.kill().await;
                return ExecEnd::TimedOut;
            }
        };
        match event {
            Ok(Some(ProcessEvent::Stdout { data, .. })) => push_tail(&mut out.stdout, &data, keep),
            Ok(Some(ProcessEvent::Stderr { data, .. })) => push_tail(&mut out.stderr, &data, keep),
            Ok(Some(ProcessEvent::Pty { data, .. })) => push_tail(&mut out.stdout, &data, keep),
            Ok(Some(ProcessEvent::Exit(status))) => {
                if status.timed_out {
                    return ExecEnd::TimedOut;
                }
                if let Some(code) = status.code {
                    return ExecEnd::Exited(code);
                }
                if let Some(e) = status.error {
                    // The supervisor could not run it ("executable not
                    // found"): the job's own failure, not the host's.
                    out.stderr.extend_from_slice(e.as_bytes());
                    return ExecEnd::Exited(127);
                }
                // Killed by a signal.
                return ExecEnd::Exited(128 + status.signal.map_or(9, |s| s as i32));
            }
            Ok(None) => {
                return ExecEnd::Error("the command's output ended without an exit".into());
            }
            Err(e) => return ExecEnd::Error(format!("lost the command: {e}")),
        }
    }
}

/// Reads `job`'s result file (its tail, [`kept_bytes`]) into `out`, through
/// the sandbox's cua-spacesd (elastic providers' sandboxes).
pub async fn read_result(client: &SpacesdClient, job: &JobSpec, out: &mut ExecOutcome) {
    match crate::bounded::read_tail(client, &job.result_path, kept_bytes(job)).await {
        Ok(tail) => out.result = tail,
        Err(e) => out.result_error = Some(format!("result file {}: {e}", job.result_path)),
    }
}

/// `offers` plus the external runtime providers installed on this machine
/// ([`cua_sandbox_core::external`]): each one's runtime word, and the kind
/// it presents as when not offered yet. Unchanged without providers.
pub fn with_external_runtimes(
    mut offers: Offers,
    providers: &[std::sync::Arc<cua_sandbox_core::external::ExternalProvider>],
) -> Offers {
    for p in providers {
        let kind = p.kind.as_str().to_string();
        if !offers.kinds.contains(&kind) {
            offers.kinds.push(kind);
        }
        let runtime = p.name().to_string();
        if !offers.runtimes.contains(&runtime) {
            offers.runtimes.push(runtime);
        }
    }
    offers
}

/// Whether this Linux machine can run QEMU VMs now: KVM and a QEMU for its
/// architecture where the runtime looks for it.
fn linux_qemu_ready() -> bool {
    std::path::Path::new("/dev/kvm").exists()
        && ["qemu-system-x86_64", "qemu-system-aarch64"]
            .iter()
            .any(|b| cua_vmm::host::which(b).is_some())
}

/// What this machine's runtimes create: containers with Docker (`runc`,
/// and `gvisor` when Docker has `runsc`), VMs with QEMU and KVM (Linux) or
/// Lume (macOS), microVMs with Firecracker and KVM when this build knows
/// the kind.
pub fn detect_offers() -> Offers {
    let ok = |cmd: &str, args: &[&str]| {
        std::process::Command::new(cmd)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    // Where the runtimes themselves look (`PATH`, the usual install
    // directories and cua's own `bin`, where `cua runtime setup qemu` puts
    // QEMU): a daemon's `PATH` is short, and a QEMU it installed must count.
    let on_path = |bin: &str| cua_vmm::host::which(bin).is_some();
    let mut kinds = Vec::new();
    let mut runtimes = Vec::new();
    if let Some(info) = ok("docker", &["info", "--format", "{{json .Runtimes}}"]) {
        kinds.push("container".to_string());
        if info.contains("runsc") {
            runtimes.push("gvisor".to_string());
        }
        runtimes.push("runc".to_string());
    }
    let kvm = std::path::Path::new("/dev/kvm").exists();
    if cfg!(target_os = "macos") {
        // A Mac without its own Docker runs Linux Spaces on the built-in
        // runtime (Docker and gVisor in a VM it starts on demand).
        if !kinds.iter().any(|k| k == "container")
            && cua_vmm::managed::LinuxSource::current().allows_builtin()
        {
            kinds.push("container".into());
            runtimes.push("gvisor".into());
        }
        kinds.push("vm".into());
        runtimes.push("lume".into());
        if cua_vmm::containerization::install::supported_host() && Kind::parse("microvm").is_ok() {
            kinds.push("microvm".into());
            runtimes.push("containerization".into());
        }
    } else if kvm && linux_qemu_ready() {
        kinds.push("vm".into());
        runtimes.push("qemu".into());
    }
    if kvm && on_path("firecracker") && Kind::parse("microvm").is_ok() {
        kinds.push("microvm".into());
        runtimes.push("firecracker".into());
    }
    kinds.dedup();
    Offers { kinds, runtimes }
}

#[cfg(test)]
mod external_offers_tests {
    use super::*;
    use cua_sandbox_core::external::ExternalProvider;
    use std::sync::Arc;

    fn provider(name: &str, kind: Kind) -> Arc<ExternalProvider> {
        Arc::new(ExternalProvider {
            manifest: serde_json::from_value(serde_json::json!({
                "protocol": 1, "name": name, "kind": kind.as_str()
            }))
            .unwrap(),
            path: format!("/x/cua-runtime-{name}").into(),
            kind,
        })
    }

    #[test]
    fn a_node_advertises_its_external_runtimes_and_nothing_more_without() {
        let base = Offers {
            kinds: vec!["container".into()],
            runtimes: vec!["gvisor".into(), "runc".into()],
        };
        assert_eq!(with_external_runtimes(base.clone(), &[]), base);
        let offers = with_external_runtimes(
            base,
            &[
                provider("acme", Kind::Vm),
                provider("beta", Kind::Container),
            ],
        );
        assert_eq!(offers.kinds, ["container", "vm"]);
        assert_eq!(offers.runtimes, ["gvisor", "runc", "acme", "beta"]);
    }

    #[test]
    fn a_job_without_an_image_runs_this_hosts_default() {
        let mut job = JobSpec::default();
        let want = if cfg!(target_os = "macos") {
            DEFAULT_MACOS_JOB_IMAGE
        } else {
            DEFAULT_LINUX_JOB_IMAGE
        };
        assert_eq!(job_image(&job), want);
        job.image = " ghcr.io/trycua/linux:24.04 ".into();
        assert_eq!(job_image(&job), "ghcr.io/trycua/linux:24.04");
        // A container is Linux wherever it runs.
        let job = JobSpec {
            kind: "container".into(),
            ..Default::default()
        };
        assert_eq!(job_image(&job), DEFAULT_LINUX_JOB_IMAGE);
    }
}

#[cfg(test)]
mod confined_kind_tests {
    use super::*;
    use cua_cluster::model::{ENV_PARENT_NETWORK, ENV_PARENT_SPACE};

    fn job(kind: &str, env: &[(&str, &str)]) -> JobSpec {
        JobSpec {
            kind: kind.into(),
            image: "ghcr.io/trycua/linux:24.04".into(),
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_job_with_parent_network_rules_never_gets_a_dedicated_host_itself() {
        let tag = |n: &crate::network::NetworkSettings| serde_json::to_string(n).unwrap();
        let closed = tag(&crate::network::NetworkSettings::none());
        let open = tag(&crate::network::NetworkSettings::internet());
        for env in [
            vec![
                (ENV_PARENT_SPACE, "local:a"),
                (ENV_PARENT_NETWORK, &*closed),
            ],
            vec![(ENV_PARENT_NETWORK, &*closed)],
            // Rules that cannot be read, or that the submitter did not send.
            vec![(ENV_PARENT_SPACE, "local:a"), (ENV_PARENT_NETWORK, "{oops")],
            vec![(ENV_PARENT_SPACE, "local:a")],
        ] {
            for kind in ["", "  ", "auto"] {
                let j = job(kind, &env);
                assert!(confined(&j), "{env:?}");
                assert_eq!(resolve_kind(&j, true), "container", "{kind:?} {env:?}");
            }
        }
        // The owner's own job, and one from a Space with no rules, as before.
        for env in [
            vec![],
            vec![(ENV_PARENT_SPACE, "local:a"), (ENV_PARENT_NETWORK, &*open)],
        ] {
            let mut j = job("", &env);
            assert!(!confined(&j), "{env:?}");
            assert_eq!(resolve_kind(&j, true), KIND_MACHINE);
            assert_eq!(resolve_kind(&j, false), "container");
            // Nor does another account's.
            j.shared_with = "bob".into();
            assert_eq!(resolve_kind(&j, true), "container");
        }
    }

    #[tokio::test]
    async fn a_dedicated_host_refuses_a_confined_machine_job_however_it_is_spelled() {
        let home = tempfile::tempdir().unwrap();
        let exec = SpacesExecutor::local(Spaces::builder().home(home.path()).build()).await;
        let closed = serde_json::to_string(&crate::network::NetworkSettings::none()).unwrap();
        for kind in ["machine", "Machine", " MACHINE "] {
            let j = job(kind, &[(ENV_PARENT_NETWORK, &*closed)]);
            let out = exec.run(&j, "cj-x-1", CancellationToken::new()).await;
            assert_eq!(
                format!("{:?}", out.end),
                format!("{:?}", ExecEnd::Error(CONFINED_REFUSED.into())),
                "{kind:?}"
            );
        }
    }
}

#[cfg(test)]
mod member_size_tests {
    use super::*;

    #[test]
    fn a_gpu_member_on_a_mac_gets_the_gpu_vm_size() {
        let job = JobSpec {
            millicpus: 2000,
            memory_mb: 4096,
            ..Default::default()
        };
        assert_eq!(member_size(&job, true), MACOS_MIN);
        let gpu = JobSpec {
            accelerator: "gpu".into(),
            ..job.clone()
        };
        assert_eq!(member_size(&gpu, true), MACOS_GPU_MIN);
        // From the wire too: the host learns the accelerator from the spec.
        let wire = JobSpec::from_pb(&gpu.to_pb());
        assert_eq!(member_size(&wire, true), (6, 16384));
        // Elsewhere the job's own reservation; a bigger one wins on a Mac.
        assert_eq!(member_size(&gpu, false), (2, 4096));
        let big = JobSpec {
            millicpus: 8000,
            memory_mb: 32768,
            ..gpu
        };
        assert_eq!(member_size(&big, true), (8, 32768));
    }
}

#[cfg(test)]
pub(crate) mod result_tests {
    use super::*;

    /// A guest whose spacesd is `guest`, behind a proxy that counts the
    /// bytes this host received.
    pub(crate) async fn metered(
        guest: std::net::SocketAddr,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let received = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = received.clone();
        tokio::spawn(async move {
            while let Ok((host, _)) = listener.accept().await {
                let count = count.clone();
                let guest = tokio::net::TcpStream::connect(guest).await.unwrap();
                let (mut from_host, mut to_host) = host.into_split();
                let (mut from_guest, mut to_guest) = guest.into_split();
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut from_host, &mut to_guest).await;
                });
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    while let Ok(n @ 1..) = from_guest.read(&mut buf).await {
                        count.fetch_add(n, std::sync::atomic::Ordering::SeqCst);
                        if to_host.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (url, received)
    }

    #[tokio::test]
    async fn only_the_tail_of_a_result_file_leaves_the_guest() {
        let guest = cua_spacesd_client::testing::MockServer::start(Default::default()).await;
        let mut file = vec![b'x'; 24 << 20];
        file.extend_from_slice(b"the end");
        guest.state.put_file("/r", file);
        guest.state.put_file("/short", b"all of it".to_vec());
        let (url, received) = metered(guest.addr).await;
        let client = SpacesdClient::connect(cua_spacesd_client::ConnectOptions::new(
            cua_spacesd_client::Endpoint::parse(&url).unwrap(),
        ))
        .await
        .unwrap();
        let read = |path: &str, max_output_bytes: u32| {
            let job = JobSpec {
                result_path: path.into(),
                max_output_bytes,
                ..Default::default()
            };
            let client = client.clone();
            async move {
                let mut out = ExecOutcome {
                    end: ExecEnd::Exited(0),
                    stdout: vec![],
                    stderr: vec![],
                    result: vec![],
                    result_error: None,
                    create_ms: 0,
                    run_ms: 0,
                    delete_ms: 0,
                };
                read_result(&client, &job, &mut out).await;
                (String::from_utf8(out.result).unwrap(), out.result_error)
            }
        };
        // One byte more than the job may deliver: the runner cuts it and
        // reports the cut.
        let cut = |(text, _): (String, Option<String>), max: usize| {
            let (kept, truncated) = cua_cluster::model::tail(text.into_bytes(), max);
            (String::from_utf8(kept).unwrap(), truncated)
        };
        let long = read("/r", 9).await;
        assert_eq!(long, ("xxxthe end".into(), None));
        assert_eq!(cut(long, 9), ("xxthe end".into(), true));
        assert_eq!(cut(read("/r", 0).await, 0), (String::new(), true));
        // A file that fits exactly is whole.
        assert_eq!(cut(read("/short", 9).await, 9), ("all of it".into(), false));
        assert_eq!(read("/short", 1024).await, ("all of it".into(), None));
        let (none, error) = read("/missing", 9).await;
        assert!(none.is_empty() && error.unwrap().contains("/missing"));
        let received = received.load(Ordering::SeqCst);
        assert!(received < 1 << 20, "{received} bytes for a 9 byte tail");
    }

    /// Output whose start was dropped is reported as cut, also when the
    /// stream ends right after the drop.
    #[test]
    fn output_that_lost_its_start_is_reported_as_cut() {
        let job = JobSpec {
            max_output_bytes: 4,
            ..Default::default()
        };
        let run = |chunks: &[&[u8]]| {
            let mut buf = vec![];
            for c in chunks {
                push_tail(&mut buf, c, kept_bytes(&job));
            }
            assert!(buf.len() <= 2 * kept_bytes(&job));
            cua_cluster::model::tail(buf, 4)
        };
        assert_eq!(run(&[b"0123456789ab"]), (b"89ab".to_vec(), true));
        assert_eq!(run(&[b"01234567", b"89ab"]), (b"89ab".to_vec(), true));
        assert_eq!(run(&[b"01", b"23"]), (b"0123".to_vec(), false));
    }
}
