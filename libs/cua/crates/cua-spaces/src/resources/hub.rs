//! The sampler, its cache and its watchers.
//!
//! One [`Hub`] per runtime. Nothing runs until somebody is interested: a
//! watcher ([`Spaces::watch_resources`]) or a poll that says a window is
//! visible ([`Spaces::resources`] with `visible`). While interest lasts, a
//! task samples every [`VISIBLE_TICK`] (a visible window) or [`HIDDEN_TICK`]
//! (only hidden watchers, for the menu bar warning), then ends.

use super::disk::{self, BaseMeasure, Footprint, LumeFacts};
use super::host::{self, HostSampler};
use super::{
    ComputerResources, DISK_MEASURE_EVERY, DiskLevel, DiskOnHost, DiskWarning, GuestUsage,
    HIDDEN_TICK, MAX_AGE, POLL_LEASE, Resources, ResourcesEvent, SpaceResources, THIS_MAC,
    VISIBLE_TICK, now_ms, summary,
};
use crate::Spaces;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

/// How long one Space gets to answer `Metrics` in a sample.
const METRICS_TIMEOUT: Duration = Duration::from_secs(3);
/// How long Lume's list is reused.
const LUME_REUSE: Duration = Duration::from_secs(30);
/// A snapshot this young is reused by whoever asks next.
const SAME_SAMPLE: Duration = Duration::from_millis(500);

/// What one sample asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measure {
    /// Measure what each Space costs this computer's disk.
    pub disk: bool,
    /// Ask each running guest what it uses (`SystemService.Metrics`).
    pub guests: bool,
}

impl Measure {
    /// Everything: what the daemon's sampler does.
    pub const ALL: Measure = Measure {
        disk: true,
        guests: true,
    };
}

/// Who wants fresh numbers, and the last snapshot.
pub(crate) struct Hub {
    shared: Mutex<Shared>,
    wake: Notify,
    tx: watch::Sender<Option<Arc<Resources>>>,
    sampler: tokio::sync::Mutex<Sampler>,
    /// What your other computers last said about your Spaces' disks there.
    pub(super) remote: super::remote::RemoteDisks,
    /// The Spaces being created here, for the relay summary
    /// ([`super::creates`]).
    pub(crate) creates: super::creates::Board,
}

#[derive(Default)]
struct Shared {
    visible: usize,
    hidden: usize,
    lease_until: Option<Instant>,
    running: bool,
    /// A caller asked for a fresh sample now (new remote disk answers or a
    /// watch turning visible), bypassing the remaining tick wait.
    refresh: bool,
    /// A watcher needs an initial snapshot younger than
    /// `VISIBLE_TICK + MAX_AGE`, even when the loop runs on `HIDDEN_TICK`.
    needs_initial: bool,
    last: Option<(Arc<Resources>, Instant)>,
}

/// What the sampling task should do next.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// Nobody is interested; `running` has been cleared.
    Stop,
    /// Take a sample now.
    Sample,
    /// Wait up to this long (or until woken) before checking again.
    Sleep(Duration),
}

impl Shared {
    /// How long until the next sample, or `None` when nobody is
    /// interested.
    fn tick(&self, now: Instant) -> Option<Duration> {
        let leased = self.lease_until.is_some_and(|t| t > now);
        if self.visible > 0 || leased {
            Some(VISIBLE_TICK)
        } else if self.hidden > 0 {
            Some(HIDDEN_TICK)
        } else {
            None
        }
    }

    /// Caps a sleep duration at `lease_until` when only a poll lease keeps the
    /// loop alive, so the task exits promptly when the lease expires.
    fn cap_sleep(&self, now: Instant, wait: Duration) -> Duration {
        if self.visible == 0
            && self.hidden == 0
            && let Some(until) = self.lease_until
        {
            wait.min(until.saturating_duration_since(now))
        } else {
            wait
        }
    }

    /// Decides the sampling task's next action and updates loop state under
    /// the `shared` lock.
    fn next_step(&mut self, now: Instant) -> Step {
        let Some(tick) = self.tick(now) else {
            self.running = false;
            self.refresh = false;
            self.needs_initial = false;
            return Step::Stop;
        };
        let age = self
            .last
            .as_ref()
            .map(|(_, at)| now.saturating_duration_since(*at));
        if age.is_some_and(|a| a < VISIBLE_TICK + MAX_AGE) {
            self.needs_initial = false;
        }
        if std::mem::take(&mut self.needs_initial) {
            self.refresh = false;
            return Step::Sample;
        }
        if self.refresh {
            if let Some(wait) = age
                .and_then(|a| SAME_SAMPLE.checked_sub(a))
                .filter(|w| !w.is_zero())
            {
                return Step::Sleep(self.cap_sleep(now, wait));
            }
            self.refresh = false;
            return Step::Sample;
        }
        let Some(age) = age else {
            return Step::Sample;
        };
        match tick.checked_sub(age) {
            Some(remaining) if !remaining.is_zero() => Step::Sleep(self.cap_sleep(now, remaining)),
            _ => Step::Sample,
        }
    }
}

trait Collector {
    fn collect(&self, st: &mut Sampler) -> impl Future<Output = Resources> + Send;
}

impl Collector for Spaces {
    fn collect(&self, st: &mut Sampler) -> impl Future<Output = Resources> + Send {
        self.collect_resources(st, Measure::ALL, false)
    }
}

struct Sampler {
    host: Arc<Mutex<HostSampler>>,
    sequence: u64,
    level: DiskLevel,
    disks: HashMap<String, Measured>,
    lume: Option<(Instant, Vec<LumeFacts>)>,
}

impl Sampler {
    fn new() -> Self {
        Sampler {
            host: Arc::new(Mutex::new(HostSampler::new())),
            sequence: 0,
            level: DiskLevel::Ok,
            disks: HashMap::new(),
            lume: None,
        }
    }
}

struct Measured {
    at: Instant,
    power_state: String,
    value: Option<DiskOnHost>,
    base: Option<BaseMeasure>,
}

impl Hub {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            shared: Mutex::new(Shared::default()),
            wake: Notify::new(),
            tx: watch::channel(None).0,
            sampler: tokio::sync::Mutex::new(Sampler::new()),
            remote: Default::default(),
            creates: Default::default(),
        })
    }

    fn cached(&self) -> Option<(Arc<Resources>, Instant)> {
        self.shared.lock().expect("hub").last.clone()
    }

    /// Something new to sample: wakes the sampling task, if one runs.
    pub(super) fn wake(&self) {
        let mut s = self.shared.lock().expect("hub");
        if s.running {
            s.refresh = true;
            drop(s);
            self.wake.notify_one();
        }
    }

    fn publish(&self, snap: Arc<Resources>) {
        self.shared.lock().expect("hub").last = Some((snap.clone(), Instant::now()));
        self.tx.send_replace(Some(snap));
    }

    async fn resources_with(
        &self,
        visible: bool,
        collector: &(impl Collector + Sync),
        start_loop: impl FnOnce() + Send,
    ) -> Arc<Resources> {
        let reuse = if visible {
            VISIBLE_TICK + MAX_AGE
        } else {
            MAX_AGE
        };
        let snap = if let Some((snap, at)) = self.cached()
            && at.elapsed() < reuse
        {
            snap
        } else {
            self.sample_with(collector).await
        };
        if visible {
            self.shared.lock().expect("hub").lease_until = Some(Instant::now() + POLL_LEASE);
            start_loop();
        }
        snap
    }

    fn watch_with(self: &Arc<Self>, visible: bool, start_loop: impl FnOnce()) -> ResourceWatch {
        let now = Instant::now();
        {
            let mut s = self.shared.lock().expect("hub");
            if visible {
                s.visible += 1;
            } else {
                s.hidden += 1;
            }
            if s.last
                .as_ref()
                .is_none_or(|(_, at)| now.saturating_duration_since(*at) >= VISIBLE_TICK + MAX_AGE)
            {
                s.needs_initial = true;
            }
        }
        start_loop();
        ResourceWatch {
            rx: self.tx.subscribe(),
            hub: Arc::clone(self),
            visible,
            sent: None,
            level: DiskLevel::Ok,
            pending: VecDeque::new(),
            first: true,
        }
    }

    fn ensure_loop<F, Fut>(self: &Arc<Self>, sample: F)
    where
        F: FnMut() -> Option<Fut> + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        {
            let mut s = self.shared.lock().expect("hub");
            if s.running {
                drop(s);
                self.wake.notify_one();
                return;
            }
            s.running = true;
        }
        tokio::spawn(run_loop(Arc::clone(self), sample));
    }

    async fn sample_with(&self, collector: &(impl Collector + Sync)) -> Arc<Resources> {
        let entered = Instant::now();
        let mut st = self.sampler.lock().await;
        if let Some((snap, at)) = self.cached()
            && (at >= entered || at.elapsed() < SAME_SAMPLE)
        {
            return snap;
        }
        let snap = Arc::new(collector.collect(&mut st).await);
        self.publish(snap.clone());
        snap
    }
}

/// Clears `shared.running` if `run_loop` exits without disarming (for example
/// on `sample()` returning `None`, a panic, or task abort).
struct RunningGuard {
    hub: Arc<Hub>,
    armed: bool,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if self.armed {
            self.hub
                .shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .running = false;
        }
    }
}

async fn run_loop<F, Fut>(hub: Arc<Hub>, mut sample: F)
where
    F: FnMut() -> Option<Fut>,
    Fut: Future<Output = ()>,
{
    let mut guard = RunningGuard {
        hub: Arc::clone(&hub),
        armed: true,
    };
    loop {
        let step = hub.shared.lock().expect("hub").next_step(Instant::now());
        match step {
            Step::Stop => {
                guard.armed = false;
                return;
            }
            Step::Sample => {
                let Some(fut) = sample() else { return };
                fut.await;
            }
            Step::Sleep(delay) => {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {}
                    _ = hub.wake.notified() => {}
                }
            }
        }
    }
}

/// A subscription to [`ResourcesEvent`]s: a snapshot first, then updates
/// that moved past the thresholds, and a [`ResourcesEvent::LowDisk`] each
/// time the warning level changes. Dropping it ends the interest.
pub struct ResourceWatch {
    hub: Arc<Hub>,
    rx: watch::Receiver<Option<Arc<Resources>>>,
    visible: bool,
    /// What the receiver holds after everything sent so far.
    sent: Option<Resources>,
    level: DiskLevel,
    pending: VecDeque<ResourcesEvent>,
    first: bool,
}

impl ResourceWatch {
    /// The next event; `None` when the runtime is gone.
    pub async fn next(&mut self) -> Option<ResourcesEvent> {
        loop {
            if let Some(e) = self.pending.pop_front() {
                return Some(e);
            }
            let snap = if self.first {
                self.first = false;
                // A snapshot a moment old is the start; otherwise ask the loop
                // for an initial sample and wait for it.
                let fresh = {
                    let mut s = self.hub.shared.lock().expect("hub");
                    match &s.last {
                        Some((snap, at)) if at.elapsed() < VISIBLE_TICK + MAX_AGE => {
                            Some(Arc::clone(snap))
                        }
                        _ => {
                            s.needs_initial = true;
                            None
                        }
                    }
                };
                match fresh {
                    Some(s) => match self.rx.borrow_and_update().clone() {
                        Some(latest) if latest.sequence >= s.sequence => latest,
                        _ => s,
                    },
                    None => {
                        self.hub.wake.notify_one();
                        self.next_published().await?
                    }
                }
            } else {
                self.next_published().await?
            };
            match self.sent.as_mut() {
                None => {
                    self.level = snap.warning.level;
                    self.sent = Some((*snap).clone());
                    self.pending
                        .push_back(ResourcesEvent::Snapshot((*snap).clone()));
                }
                Some(sent) => {
                    let update = snap.update_since(sent);
                    if !update.is_empty() {
                        sent.apply(&update);
                        self.pending.push_back(ResourcesEvent::Update(update));
                    }
                    if snap.warning.level != self.level {
                        self.level = snap.warning.level;
                        self.pending
                            .push_back(ResourcesEvent::LowDisk(snap.warning));
                    }
                }
            }
        }
    }

    async fn next_published(&mut self) -> Option<Arc<Resources>> {
        loop {
            self.rx.changed().await.ok()?;
            if let Some(s) = self.rx.borrow_and_update().clone() {
                return Some(s);
            }
        }
    }

    /// Whether a window shows the numbers: visible watchers get a sample
    /// every [`VISIBLE_TICK`], hidden ones every [`HIDDEN_TICK`] (and still
    /// every warning change).
    pub fn set_visible(&mut self, visible: bool) {
        if visible == self.visible {
            return;
        }
        {
            let mut s = self.hub.shared.lock().expect("hub");
            if visible {
                s.hidden = s.hidden.saturating_sub(1);
                s.visible += 1;
                s.refresh = true;
            } else {
                s.visible = s.visible.saturating_sub(1);
                s.hidden += 1;
            }
        }
        self.visible = visible;
        self.hub.wake.notify_one();
    }
}

impl Drop for ResourceWatch {
    fn drop(&mut self) {
        {
            let mut s = self.hub.shared.lock().expect("hub");
            if self.visible {
                s.visible = s.visible.saturating_sub(1);
            } else {
                s.hidden = s.hidden.saturating_sub(1);
            }
        }
        self.hub.wake.notify_one();
    }
}

impl Spaces {
    /// What this Mac, its extra Spaces and your other computers use now.
    /// A snapshot a few seconds old is returned as it is. With `visible`,
    /// the call also says a window shows the numbers for the next
    /// [`POLL_LEASE`], so the daemon samples every [`VISIBLE_TICK`]: call
    /// it every 10 s while the window is visible.
    pub async fn resources(&self, visible: bool) -> crate::Result<Resources> {
        let snap = self
            .inner
            .resources
            .resources_with(visible, self, || self.ensure_resources_loop())
            .await;
        Ok((*snap).clone())
    }

    /// One sample taken now, outside the shared sampler: for a command that
    /// runs once (the CLI). Nothing is cached or kept running. With
    /// [`Measure::disk`] false the Spaces' disks are not measured (their
    /// `disk_on_host` is empty: `cua spaces ls --no-size`), and with
    /// [`Measure::guests`] false no guest is asked what it uses (`usage`
    /// is empty), which keeps a command fast when a Space does not answer.
    pub async fn resources_now(&self, ask: Measure) -> Resources {
        let mut st = Sampler::new();
        self.collect_resources(&mut st, ask, true).await
    }

    /// A subscription to resource events ([`ResourceWatch`]). `visible` says
    /// a window shows the numbers now ([`ResourceWatch::set_visible`]).
    pub fn watch_resources(&self, visible: bool) -> ResourceWatch {
        self.inner
            .resources
            .watch_with(visible, || self.ensure_resources_loop())
    }

    /// Starts the sampling task when none runs; wakes it when one does.
    fn ensure_resources_loop(&self) {
        let weak = Arc::downgrade(&self.inner);
        self.inner.resources.ensure_loop(move || {
            let inner = weak.upgrade()?;
            Some(async move {
                Spaces { inner }.sample_resources().await;
            })
        });
    }

    /// Samples now (one sample at a time; a caller that waited gets the
    /// sample taken meanwhile).
    pub(crate) async fn sample_resources(&self) -> Arc<Resources> {
        self.inner.resources.sample_with(self).await
    }

    async fn lume_facts(&self, st: &mut Sampler) -> Vec<LumeFacts> {
        if let Some((at, facts)) = &st.lume
            && at.elapsed() < LUME_REUSE
        {
            return facts.clone();
        }
        let facts = lume_facts().await;
        st.lume = Some((Instant::now(), facts.clone()));
        facts
    }

    /// One sample of everything. Degrades instead of failing: a Space that
    /// does not answer simply has no `usage`.
    async fn collect_resources(
        &self,
        st: &mut Sampler,
        ask: Measure,
        wait_remote: bool,
    ) -> Resources {
        let home = self.home_dir().to_path_buf();
        // This computer.
        let hs = st.host.clone();
        let host = tokio::task::spawn_blocking(move || hs.lock().expect("host sampler").sample())
            .await
            .unwrap_or_default();
        let paths = host::space_paths(&home);
        let volume = tokio::task::spawn_blocking(move || host::most_constrained(&paths))
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let min_free = cua_vmm::disk::CacheConfig::load().min_free;
        let warning = DiskWarning::assess(volume.free, volume.total, min_free, st.level);
        st.level = warning.level;

        // Extra Spaces: the local ones.
        let infos = self.local_space_infos();
        let facts = self.measure_disks(st, &infos, ask.disk).await;
        // Guests: only the ones that run, each asked at once, each bounded.
        let usages = futures_util::future::join_all(infos.iter().map(|info| async move {
            let off = matches!(info.power_state.as_str(), "suspended" | "stopped");
            if !ask.guests || off || info.spacesd_version.is_empty() {
                return None;
            }
            let ask = async {
                let space = self.space(&info.id).await.ok()?;
                guest_usage(&space).await
            };
            tokio::time::timeout(METRICS_TIMEOUT, ask)
                .await
                .ok()
                .flatten()
        }))
        .await;
        let mut bases = Vec::with_capacity(infos.len());
        let mut spaces: Vec<SpaceResources> = infos
            .iter()
            .zip(usages)
            .map(|(info, usage)| {
                let name = info.id.trim_start_matches("local:");
                let fp = facts.iter().find(|f| f.name == name);
                let measured = st.disks.get(&info.id);
                bases.push((
                    fp.map(|f| f.image.clone()).unwrap_or_default(),
                    measured.and_then(|m| m.base.clone()),
                ));

                // A guest that reports its own limits fills what the state
                // file did not record.
                let own = usage.filter(|u| u.memory_limited || u.disk_limited);
                SpaceResources {
                    id: info.id.clone(),
                    power_state: info.power_state.clone(),
                    cpu_allocated: fp
                        .map(|f| f.cpus)
                        .filter(|c| *c > 0)
                        .or(own.map(|u| u.cpu_count))
                        .unwrap_or(0),
                    memory_allocated: fp
                        .map(|f| f.memory)
                        .filter(|m| *m > 0)
                        .or(own.filter(|u| u.memory_limited).map(|u| u.memory_total))
                        .unwrap_or(0),
                    disk_allocated: fp
                        .map(|f| f.disk)
                        .filter(|d| *d > 0)
                        .or(own.filter(|u| u.disk_limited).and_then(|u| u.disk_total))
                        .unwrap_or(0),
                    usage,
                    disk_on_host: measured.and_then(|m| m.value),
                    base: None,
                }
            })
            .collect();
        for (s, base) in spaces.iter_mut().zip(disk::shared_bases(&bases)) {
            s.base = base;
        }

        let mut this_mac = ComputerResources {
            id: THIS_MAC.into(),
            online: true,
            sampled_at_ms: now_ms(),
            cpu_count: host.cpu_count,
            cpu_percent: host.cpu_percent,
            load_average_1m: host.load_average_1m,
            memory_total: host.memory_total,
            memory_used: host.memory_used,
            disk_total: volume.total,
            disk_free: volume.free,
            warning,
            spaces_disk_exact: true,
            ..Default::default()
        };
        totals(&mut this_mac, &spaces);
        // Your Spaces on your other computers: only what each takes on its
        // computer's disk, asked of that computer (cached; never measured
        // here).
        if ask.disk {
            spaces.extend(self.remote_space_disks(wait_remote).await);
        }

        st.sequence += 1;
        Resources {
            sequence: st.sequence,
            sampled_at_ms: this_mac.sampled_at_ms,
            warning,
            computers: self.other_computers(),
            this_mac,
            spaces,
        }
    }

    /// The Spaces this computer runs itself (`local:` ones it does not
    /// reach through another host).
    fn local_space_infos(&self) -> Vec<crate::SpaceInfo> {
        self.list()
            .unwrap_or_default()
            .into_iter()
            .filter(|i| i.id.starts_with("local:") && i.host.is_empty())
            .collect()
    }

    /// The footprints of `infos`, with each one's disk measured into
    /// `st.disks` when `measure` and it is due: new, after a power change,
    /// or older than [`DISK_MEASURE_EVERY`].
    async fn measure_disks(
        &self,
        st: &mut Sampler,
        infos: &[crate::SpaceInfo],
        measure: bool,
    ) -> Vec<Footprint> {
        let home = self.home_dir().to_path_buf();
        let lume = self.lume_facts(st).await;
        let store = self.inner.sandboxes.state().clone();
        let layout = cua_disk::Layout::new(&home);
        let lume_home = host::lume_home();
        let facts = tokio::task::spawn_blocking(move || {
            disk::footprints(&store, &layout, &lume, lume_home.as_deref())
        })
        .await
        .unwrap_or_default();
        let now = Instant::now();
        let ids: Vec<String> = infos.iter().map(|i| i.id.clone()).collect();
        st.disks.retain(|id, _| ids.contains(id));
        let mut due: Vec<(String, Footprint, String)> = Vec::new();
        for info in infos {
            let name = info.id.trim_start_matches("local:");
            let Some(fp) = facts.iter().find(|f| f.name == name) else {
                continue;
            };
            let stale = st.disks.get(&info.id).is_none_or(|m| {
                m.power_state != info.power_state || now.duration_since(m.at) >= DISK_MEASURE_EVERY
            });
            if stale && measure {
                due.push((info.id.clone(), fp.clone(), info.power_state.clone()));
            }
        }
        let (in_engine, on_disk): (Vec<_>, Vec<_>) =
            due.into_iter().partition(|(_, fp, _)| fp.engine);
        let mut measured =
            futures_util::future::join_all(on_disk.into_iter().map(|(id, fp, power)| async move {
                let (value, base) = tokio::task::spawn_blocking(move || measure_footprint(&fp))
                    .await
                    .unwrap_or((None, None));
                (id, power, value, base)
            }))
            .await;
        // Containers: the engine's own count of each one's layer, asked once
        // for all of them. An engine that is not up (never started for
        // this) keeps the last measurement.
        if !in_engine.is_empty()
            && let Some(sizes) = engine_disks(&home, &in_engine).await
        {
            measured.extend(in_engine.into_iter().map(|(id, fp, power)| {
                let (value, base) = sizes.get(&fp.name).cloned().unwrap_or((None, None));
                (id, power, value, base)
            }));
        }
        for (id, power_state, value, base) in measured {
            st.disks.insert(
                id,
                Measured {
                    at: Instant::now(),
                    power_state,
                    value,
                    base,
                },
            );
        }
        facts
    }

    /// What each Space this computer runs takes on its disk, by `local:`
    /// id: measured when due (as the sampler does), otherwise the last
    /// measurement. For a host answering another device
    /// (`GetHostSpacesRequest.disk`); asks no guest anything.
    pub(crate) async fn local_space_disks(&self) -> HashMap<String, DiskOnHost> {
        let infos = self.local_space_infos();
        let hub = self.inner.resources.clone();
        let mut st = hub.sampler.lock().await;
        self.measure_disks(&mut st, &infos, true).await;
        st.disks
            .iter()
            .filter_map(|(id, m)| m.value.map(|v| (id.clone(), v)))
            .collect()
    }

    /// Your other computers, from the summary each published in its relay
    /// machine record. Reads the machine list already fetched
    /// ([`Spaces::relay_machines`]): no relay call of its own.
    pub fn other_computers(&self) -> Vec<ComputerResources> {
        let own = self.this_relay_machine_id();
        let cache = self.inner.relay_cache.lock().expect("relay cache");
        cache
            .iter()
            .filter(|m| own.as_deref() != Some(m.id.as_str()))
            .filter_map(|m| {
                let value = m.meta.get(summary::META_KEY)?;
                summary::decode(&m.id, &m.name, m.online, value)
            })
            .collect()
    }
}

/// The extra-Space totals of a computer.
pub(crate) fn totals(c: &mut ComputerResources, spaces: &[SpaceResources]) {
    c.spaces_count = spaces.len() as u32;
    c.spaces_disk_exact = true;
    for s in spaces {
        let running = s.power_state == "running" || (s.power_state.is_empty() && s.usage.is_some());
        if running {
            c.spaces_running += 1;
            c.spaces_cpu_allocated += s.cpu_allocated;
            c.spaces_memory_allocated += s.memory_allocated;
            c.spaces_memory_used += s.usage.map(|u| u.memory_used).unwrap_or(0);
        }
        if let Some(d) = &s.disk_on_host {
            match d.bytes {
                Some(b) => c.spaces_disk_bytes += b,
                None => {
                    c.spaces_disk_bytes += d.allocated;
                    c.spaces_disk_exact = false;
                }
            }
        }
    }
}

/// How long the container engine gets to say what its containers hold.
const ENGINE_TIMEOUT: Duration = Duration::from_secs(20);

/// What a running guest reports about its own processor, memory and storage
/// (`SystemService.Metrics`, which needs the stream feature); a build without
/// it knows nothing of the guest's own limits.
#[cfg(feature = "spaces-stream")]
async fn guest_usage(space: &crate::Space) -> Option<GuestUsage> {
    space.usage().await.ok().map(GuestUsage::from)
}

#[cfg(not(feature = "spaces-stream"))]
async fn guest_usage(_space: &crate::Space) -> Option<GuestUsage> {
    None
}

/// What each container Space in `due` costs, by sandbox name, from the
/// engine this computer's Linux Spaces use when it already runs (never
/// started for this). `None` when it does not answer.
async fn engine_disks(
    home: &std::path::Path,
    due: &[(String, Footprint, String)],
) -> Option<HashMap<String, (Option<DiskOnHost>, Option<BaseMeasure>)>> {
    let engine = cua_disk::docker::connect().await?;
    let tag = cua_vmm::container::home_tag_for(home);
    let ask = async {
        let containers = engine.containers().await.ok()?;
        let volumes: Vec<String> = due
            .iter()
            .flat_map(|(_, fp, _)| disk::container_volumes(&fp.name, &tag, &containers))
            .collect();
        let sizes = if volumes.is_empty() {
            HashMap::new()
        } else {
            engine.volume_sizes(&volumes).await.unwrap_or_default()
        };
        // The image each runs: its layers are the base its Spaces share.
        let images = engine.images().await.unwrap_or_default();
        Some(
            due.iter()
                .filter_map(|(_, fp, _)| {
                    let d = disk::container_disk(&fp.name, &tag, &containers, &sizes)?;
                    let base =
                        disk::container_image(&fp.name, &tag, &containers).map(|id| BaseMeasure {
                            key: id.to_string(),
                            bytes: images.iter().find(|i| i.id == id).map(|i| i.size),
                        });
                    Some((fp.name.clone(), (Some(d), base)))
                })
                .collect(),
        )
    };
    tokio::time::timeout(ENGINE_TIMEOUT, ask)
        .await
        .ok()
        .flatten()
}

/// What the Space with `fp` costs this computer's disk (its own data), and
/// the base it shares.
fn measure_footprint(fp: &Footprint) -> (Option<DiskOnHost>, Option<BaseMeasure>) {
    let Some(dir) = fp.dir.as_deref() else {
        return (None, None);
    };
    let value = disk::measure(dir).or_else(|| {
        // Lume's directory is somewhere else: only Lume's own count, which
        // clones count in full.
        (fp.reported > 0).then_some(DiskOnHost {
            bytes: None,
            allocated: fp.reported,
            shares_space: true,
        })
    });
    (value, base_of(fp, value.as_ref()))
}

/// The base a VM's disk shares: an APFS clone's shared blocks (Lume), a
/// qcow2 overlay's backing image (QEMU). Other runtimes keep their base
/// apart and are not counted.
fn base_of(fp: &Footprint, own: Option<&DiskOnHost>) -> Option<BaseMeasure> {
    if fp.image_key.is_empty() {
        return None;
    }
    let bytes = match fp.runtime.as_str() {
        "lume" => own.and_then(disk::shared_blocks),
        "qemu" => {
            let dir = fp.dir.as_deref()?;
            let state: cua_vmm::qemu::QemuState =
                serde_json::from_slice(&std::fs::read(dir.join("state.json")).ok()?).ok()?;
            let backing = disk::qcow2_backing_file(&state.disk)?;
            Some(cua_vmm::disk::allocated_size(&backing))
        }
        _ => return None,
    };
    Some(BaseMeasure {
        key: fp.image_key.clone(),
        bytes,
    })
}

/// What `lume serve` says about its VMs, when it already answers (macOS
/// only; never started).
async fn lume_facts() -> Vec<LumeFacts> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let client = cua_vmm::lume::LumeClient::new(cua_vmm::lume::LumeConfig::default().url);
    let read = async {
        if !client.reachable().await {
            return Vec::new();
        }
        client.list().await.unwrap_or_default()
    };
    tokio::time::timeout(Duration::from_secs(2), read)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|v| LumeFacts {
            cpus: v.cpu_count,
            memory: v.memory_size,
            disk_total: cua_vmm::lume::client::disk_total_bytes(&v.disk_size).unwrap_or(0),
            reported: v
                .disk_size
                .get("allocated")
                .and_then(|a| a.as_u64())
                .unwrap_or(0),
            name: v.name,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeCollector {
        count: AtomicUsize,
        delay: Duration,
        gate: Option<(Notify, Notify)>,
    }

    impl FakeCollector {
        fn new(delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                count: AtomicUsize::new(0),
                delay,
                gate: None,
            })
        }

        fn gated() -> Arc<Self> {
            Arc::new(Self {
                count: AtomicUsize::new(0),
                delay: Duration::ZERO,
                gate: Some((Notify::new(), Notify::new())),
            })
        }

        fn count(&self) -> usize {
            self.count.load(Ordering::SeqCst)
        }
    }

    impl Collector for FakeCollector {
        async fn collect(&self, st: &mut Sampler) -> Resources {
            self.count.fetch_add(1, Ordering::SeqCst);
            if let Some((entered, release)) = &self.gate {
                entered.notify_one();
                release.notified().await;
            }
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            st.sequence += 1;
            Resources {
                sequence: st.sequence,
                ..Default::default()
            }
        }
    }

    fn start_loop(hub: &Arc<Hub>, collector: &Arc<FakeCollector>) {
        let weak = Arc::downgrade(hub);
        let collector = Arc::clone(collector);
        hub.ensure_loop(move || {
            let hub = weak.upgrade()?;
            let collector = Arc::clone(&collector);
            Some(async move {
                hub.sample_with(collector.as_ref()).await;
            })
        });
    }

    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn resources_visible_does_not_take_an_immediate_duplicate_sample() {
        let hub = Hub::new();
        let collector = FakeCollector::new(SAME_SAMPLE + Duration::from_millis(300));

        let polled = hub
            .resources_with(true, collector.as_ref(), || start_loop(&hub, &collector))
            .await;
        assert_eq!(polled.sequence, 1);
        assert_eq!(collector.count(), 1);

        tokio::time::advance(Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(collector.count(), 1);

        let again = hub.resources_with(false, collector.as_ref(), || {}).await;
        assert_eq!(again.sequence, 1);
        assert_eq!(collector.count(), 1);

        // Next periodic sample runs once VISIBLE_TICK has elapsed.
        tokio::time::advance(VISIBLE_TICK - Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(collector.count(), 2);

        tokio::time::advance(Duration::from_secs(1)).await;
        settle().await;
        let next = hub.resources_with(false, collector.as_ref(), || {}).await;
        assert_eq!(next.sequence, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn resources_visible_delayed_loop_start_past_same_sample_skips_duplicate() {
        let hub = Hub::new();
        let collector = FakeCollector::new(Duration::ZERO);

        let polled = hub.resources_with(true, collector.as_ref(), || {}).await;
        assert_eq!(polled.sequence, 1);

        // Simulate the spawned loop only starting past SAME_SAMPLE.
        let delay = SAME_SAMPLE + Duration::from_millis(300);
        tokio::time::advance(delay).await;
        start_loop(&hub, &collector);
        settle().await;
        assert_eq!(collector.count(), 1);

        let again = hub.resources_with(false, collector.as_ref(), || {}).await;
        assert_eq!(again.sequence, 1);

        tokio::time::advance(VISIBLE_TICK - delay).await;
        settle().await;
        assert_eq!(collector.count(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn resources_visible_cached_hit_and_lease_renewal_do_not_resample_early() {
        let hub = Hub::new();
        let collector = FakeCollector::new(Duration::ZERO);
        let step = SAME_SAMPLE + Duration::from_millis(300);

        let first = hub.resources_with(false, collector.as_ref(), || {}).await;
        assert_eq!(first.sequence, 1);
        assert!(!hub.shared.lock().unwrap().running);

        tokio::time::advance(step).await;
        let hit = hub
            .resources_with(true, collector.as_ref(), || start_loop(&hub, &collector))
            .await;
        assert_eq!(hit.sequence, 1);
        tokio::time::advance(step).await;
        settle().await;
        assert_eq!(collector.count(), 1);

        let renewed = hub
            .resources_with(true, collector.as_ref(), || start_loop(&hub, &collector))
            .await;
        assert_eq!(renewed.sequence, 1);
        tokio::time::advance(step).await;
        settle().await;
        assert_eq!(collector.count(), 1);

        tokio::time::advance(VISIBLE_TICK - step * 3).await;
        settle().await;
        assert_eq!(collector.count(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_sample_waiter_reuses_sample_published_while_waiting() {
        let hub = Hub::new();
        let collector = FakeCollector::gated();

        let hub_a = Arc::clone(&hub);
        let col_a = Arc::clone(&collector);
        let task_a = tokio::spawn(async move { hub_a.sample_with(col_a.as_ref()).await });
        collector.gate.as_ref().unwrap().0.notified().await;

        let mut fut_b = Box::pin(hub.sample_with(collector.as_ref()));
        assert!(fut_b.as_mut().now_or_never().is_none());

        collector.gate.as_ref().unwrap().1.notify_one();
        let snap_a = task_a.await.unwrap();
        assert_eq!(snap_a.sequence, 1);

        // Even if the waiter resumes after SAME_SAMPLE, it reuses snap_a.
        tokio::time::advance(SAME_SAMPLE + Duration::from_millis(300)).await;
        let snap_b = fut_b.await;
        assert_eq!(snap_b.sequence, 1);
        assert_eq!(collector.count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn watch_started_while_sample_in_flight_does_not_duplicate_after_delay() {
        let hub = Hub::new();
        let collector = FakeCollector::gated();

        let hub_a = Arc::clone(&hub);
        let col_a = Arc::clone(&collector);
        let task_a = tokio::spawn(async move { hub_a.sample_with(col_a.as_ref()).await });
        collector.gate.as_ref().unwrap().0.notified().await;

        let mut watch = hub.watch_with(true, || {});
        collector.gate.as_ref().unwrap().1.notify_one();
        assert_eq!(task_a.await.unwrap().sequence, 1);

        tokio::time::advance(SAME_SAMPLE + Duration::from_millis(300)).await;
        start_loop(&hub, &collector);
        settle().await;
        assert_eq!(collector.count(), 1);
        assert!(!hub.shared.lock().unwrap().needs_initial);

        let before = Instant::now();
        let Some(ResourcesEvent::Snapshot(snap)) = watch.next().await else {
            panic!("expected initial snapshot");
        };
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(snap.sequence, 1);
        assert_eq!(collector.count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn watch_samples_promptly_when_empty_or_stale_and_honors_wake_and_visibility() {
        let hub = Hub::new();
        let collector = FakeCollector::new(Duration::ZERO);
        let step = SAME_SAMPLE + Duration::from_millis(300);

        let before = Instant::now();
        let mut watch = hub.watch_with(true, || start_loop(&hub, &collector));
        let Some(ResourcesEvent::Snapshot(snap)) = watch.next().await else {
            panic!("expected initial snapshot");
        };
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(snap.sequence, 1);
        assert_eq!(collector.count(), 1);

        // Hiding a watch does not resample; showing it again refreshes.
        tokio::time::advance(step).await;
        watch.set_visible(false);
        settle().await;
        assert_eq!(collector.count(), 1);

        watch.set_visible(true);
        settle().await;
        assert_eq!(collector.count(), 2);

        // An explicit wake (new remote disk answers) triggers a sample.
        tokio::time::advance(step).await;
        hub.wake();
        settle().await;
        assert_eq!(collector.count(), 3);

        tokio::time::advance(step).await;
        drop(watch);
        settle().await;
        assert!(!hub.shared.lock().unwrap().running);
        assert_eq!(collector.count(), 3);

        // A hidden watch started with a snapshot older than VISIBLE_TICK + MAX_AGE
        // samples immediately instead of waiting for HIDDEN_TICK.
        tokio::time::advance(VISIBLE_TICK + MAX_AGE + Duration::from_secs(1)).await;
        let before = Instant::now();
        let mut hidden = hub.watch_with(false, || start_loop(&hub, &collector));
        let Some(ResourcesEvent::Snapshot(snap)) = hidden.next().await else {
            panic!("expected fresh snapshot for hidden watch");
        };
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(snap.sequence, 4);
        assert_eq!(collector.count(), 4);

        // A second hidden watch within the reuse window shares that snapshot.
        tokio::time::advance(step).await;
        let before = Instant::now();
        let mut hidden2 = hub.watch_with(false, || start_loop(&hub, &collector));
        let Some(ResourcesEvent::Snapshot(snap2)) = hidden2.next().await else {
            panic!("expected cached snapshot for second hidden watch");
        };
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(snap2.sequence, 4);
        assert_eq!(collector.count(), 4);

        // If a hidden watch was created while the snapshot was still fresh
        // and only polled once it went stale, next() wakes the loop itself.
        let mut hidden3 = hub.watch_with(false, || start_loop(&hub, &collector));
        tokio::time::advance(VISIBLE_TICK + MAX_AGE).await;
        let before = Instant::now();
        let Some(ResourcesEvent::Snapshot(snap3)) = hidden3.next().await else {
            panic!("expected refreshed snapshot after snapshot expired");
        };
        assert_eq!(before.elapsed(), Duration::ZERO);
        assert_eq!(snap3.sequence, 5);
        assert_eq!(collector.count(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn hidden_loop_transitions_to_visible_tick_and_exits_when_lease_expires() {
        let hub = Hub::new();
        let collector = FakeCollector::new(Duration::ZERO);

        let hidden = hub.watch_with(false, || start_loop(&hub, &collector));
        settle().await;
        assert_eq!(collector.count(), 1);

        // Snapshot is still within VISIBLE_TICK + MAX_AGE for the poll,
        // but older than VISIBLE_TICK so the loop refreshes promptly.
        tokio::time::advance(VISIBLE_TICK + Duration::from_secs(2)).await;
        let polled = hub
            .resources_with(true, collector.as_ref(), || start_loop(&hub, &collector))
            .await;
        assert_eq!(polled.sequence, 1);
        settle().await;
        assert_eq!(collector.count(), 2);

        // Dropping the watch while leased does not force a sample.
        tokio::time::advance(SAME_SAMPLE + Duration::from_millis(300)).await;
        drop(hidden);
        settle().await;
        assert_eq!(collector.count(), 2);
        assert!(hub.shared.lock().unwrap().running);

        tokio::time::advance(POLL_LEASE).await;
        settle().await;
        assert!(!hub.shared.lock().unwrap().running);
    }

    #[tokio::test(start_paused = true)]
    async fn run_loop_clears_running_on_none_and_abort() {
        let hub = Hub::new();
        let collector = FakeCollector::new(Duration::ZERO);
        let _watch = hub.watch_with(true, || {
            hub.ensure_loop(|| Option::<std::future::Ready<()>>::None);
        });
        settle().await;
        assert!(!hub.shared.lock().unwrap().running);

        start_loop(&hub, &collector);
        settle().await;
        assert!(hub.shared.lock().unwrap().running);
        assert_eq!(collector.count(), 1);

        // Aborting a task mid-sample also clears running so a new loop can start.
        let hub = Hub::new();
        let gated = FakeCollector::gated();
        let _watch = hub.watch_with(true, || {});
        hub.shared.lock().unwrap().running = true;
        let hub_task = Arc::clone(&hub);
        let hub_sample = Arc::clone(&hub);
        let col_sample = Arc::clone(&gated);
        let handle = tokio::spawn(run_loop(hub_task, move || {
            let hub = Arc::clone(&hub_sample);
            let collector = Arc::clone(&col_sample);
            Some(async move {
                hub.sample_with(collector.as_ref()).await;
            })
        }));
        gated.gate.as_ref().unwrap().0.notified().await;
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
        assert!(!hub.shared.lock().unwrap().running);

        let fresh = FakeCollector::new(Duration::ZERO);
        start_loop(&hub, &fresh);
        settle().await;
        assert!(hub.shared.lock().unwrap().running);
        assert_eq!(fresh.count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn wake_while_stopped_does_not_force_duplicate_on_later_visible_poll() {
        let hub = Hub::new();
        let collector = FakeCollector::new(Duration::ZERO);
        let step = SAME_SAMPLE + Duration::from_millis(300);

        hub.wake();
        assert!(!hub.shared.lock().unwrap().refresh);

        let polled = hub
            .resources_with(true, collector.as_ref(), || start_loop(&hub, &collector))
            .await;
        assert_eq!(polled.sequence, 1);
        tokio::time::advance(step).await;
        settle().await;
        assert_eq!(collector.count(), 1);

        // A wake after a non-visible poll while stopped also does not queue a refresh.
        let hub = Hub::new();
        let collector = FakeCollector::new(Duration::ZERO);
        let first = hub.resources_with(false, collector.as_ref(), || {}).await;
        assert_eq!(first.sequence, 1);
        assert!(!hub.shared.lock().unwrap().running);

        hub.wake();
        assert!(!hub.shared.lock().unwrap().refresh);

        tokio::time::advance(step).await;
        let second = hub
            .resources_with(true, collector.as_ref(), || start_loop(&hub, &collector))
            .await;
        assert_eq!(second.sequence, 1);
        tokio::time::advance(step).await;
        settle().await;
        assert_eq!(collector.count(), 1);

        tokio::time::advance(VISIBLE_TICK - step * 2).await;
        settle().await;
        assert_eq!(collector.count(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn wake_within_same_sample_defers_until_same_sample_elapses() {
        let hub = Hub::new();
        let collector = FakeCollector::new(Duration::ZERO);
        let _hidden = hub.watch_with(false, || start_loop(&hub, &collector));
        settle().await;
        assert_eq!(collector.count(), 1);

        let early = Duration::from_millis(100);
        tokio::time::advance(early).await;
        hub.wake();
        settle().await;
        assert_eq!(collector.count(), 1);
        assert!(hub.shared.lock().unwrap().refresh);

        let almost = SAME_SAMPLE - early - Duration::from_millis(1);
        tokio::time::advance(almost).await;
        settle().await;
        assert_eq!(collector.count(), 1);
        assert!(hub.shared.lock().unwrap().refresh);

        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        assert_eq!(collector.count(), 2);
        assert!(!hub.shared.lock().unwrap().refresh);
        let (latest, _) = hub.cached().expect("cached snapshot");
        assert_eq!(latest.sequence, 2);
        assert_eq!(hub.tx.borrow().as_ref().map(|s| s.sequence), Some(2));
    }

    #[tokio::test(start_paused = true)]
    async fn watch_next_returns_newer_snapshot_published_into_tx_before_borrow() {
        let hub = Hub::new();
        let snap1 = Arc::new(Resources {
            sequence: 1,
            ..Default::default()
        });
        let snap2 = Arc::new(Resources {
            sequence: 2,
            ..Default::default()
        });
        hub.publish(Arc::clone(&snap1));

        let mut watch = hub.watch_with(true, || {});
        // Simulate a concurrent publish updating tx after next() reads snap1
        // from shared.last and drops the lock, before borrow_and_update().
        hub.tx.send_replace(Some(Arc::clone(&snap2)));

        let Some(ResourcesEvent::Snapshot(got)) = watch.next().now_or_never().flatten() else {
            panic!("expected immediate initial snapshot");
        };
        assert_eq!(got.sequence, 2);
        assert!(watch.next().now_or_never().is_none());

        // If shared.last already advanced past tx, keep the newer snapshot.
        hub.tx.send_replace(Some(Arc::clone(&snap1)));
        hub.shared.lock().unwrap().last = Some((Arc::clone(&snap2), Instant::now()));
        let mut watch2 = hub.watch_with(true, || {});
        let Some(ResourcesEvent::Snapshot(got2)) = watch2.next().now_or_never().flatten() else {
            panic!("expected immediate initial snapshot");
        };
        assert_eq!(got2.sequence, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn lease_only_loop_caps_sleep_and_exits_at_lease_expiry() {
        let hub = Hub::new();
        let collector = FakeCollector::new(Duration::ZERO);

        // Offset the lease end from VISIBLE_TICK so the final sleep is capped.
        let first = hub.resources_with(false, collector.as_ref(), || {}).await;
        assert_eq!(first.sequence, 1);

        let offset = Duration::from_secs(3);
        tokio::time::advance(offset).await;
        let polled = hub
            .resources_with(true, collector.as_ref(), || start_loop(&hub, &collector))
            .await;
        assert_eq!(polled.sequence, 1);

        assert_eq!(POLL_LEASE, VISIBLE_TICK * 3);
        for wait in [VISIBLE_TICK - offset, VISIBLE_TICK, VISIBLE_TICK] {
            tokio::time::advance(wait).await;
            settle().await;
        }
        assert_eq!(collector.count(), 4);
        assert!(hub.shared.lock().unwrap().running);

        tokio::time::advance(offset - Duration::from_millis(1)).await;
        settle().await;
        assert!(hub.shared.lock().unwrap().running);
        assert_eq!(collector.count(), 4);

        tokio::time::advance(Duration::from_millis(1)).await;
        settle().await;
        assert!(!hub.shared.lock().unwrap().running);
        assert_eq!(collector.count(), 4);

        // Deferred refresh waits are also capped at lease_until when lease-only.
        let now = Instant::now();
        let mut shared = Shared {
            lease_until: Some(now + Duration::from_millis(100)),
            refresh: true,
            last: Some((Arc::new(Resources::default()), now)),
            ..Default::default()
        };
        assert_eq!(
            shared.next_step(now),
            Step::Sleep(Duration::from_millis(100))
        );
        assert!(shared.refresh);
    }
}
