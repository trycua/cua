// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who runs a durable agent, and who takes over when that machine goes.
//!
//! A durable agent's *driver* (the loop that starts the agent, watches it
//! and re-drives it) must not live on the machine the user will close. It
//! runs on the most reliable machine that holds the agent's files, and moves
//! when that machine goes away. This module is that rule, built on the
//! Volume's ordered writes (they are atomic across machines when the
//! replicated store is on):
//!
//! ```text
//! .cua-runs/<agent>.json          the run: its task, and whether it is done
//! agents/<agent>/.cua-supervisor  the lease: holder, epoch, beat, progress
//! ```
//!
//! Every machine runs the same small loop. The *preferred* machine is the
//! most reliable one that is up and holds a copy (the same score placement
//! uses; ties by id). It takes a free lease, or a lease whose holder is
//! down, by compare-and-swap with `epoch + 1`; the old holder, if it wakes,
//! finds the epoch moved on and stops (it is fenced), and anything it wrote
//! in between merges by the order of the lease, not by luck. A laptop that
//! holds a run yields it to a clearly more reliable machine that has been
//! up and caught up for a while. Nothing here needs a clock: a holder is
//! alive while its beat keeps changing as the observer sees it.
//!
//! What a takeover says is told from facts: the new holder compares the
//! journal steps it holds with the progress the old holder last reported,
//! and says "resumed" or "restarted from step N, steps M to K are redone".

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::node::{MachineView, ReplicaNode};
use super::words::{Summary, closing_summary};
use crate::backend::{Backend, Condition};
use crate::{Error, Result};

/// The lease object's name inside an agent's home.
pub const LEASE: &str = ".cua-supervisor";
/// The folder of run records.
pub const RUNS_DIR: &str = ".cua-runs/";

/// A run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub agent: String,
    /// What to run (the driver reads it).
    pub spec: serde_json::Value,
    /// `running` or `done`.
    pub state: String,
    pub created_by: String,
    pub created_ms: u64,
    /// A line for people when it is done.
    #[serde(default)]
    pub outcome: String,
}

/// The lease.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRec {
    pub holder: String,
    pub name: String,
    pub epoch: u64,
    /// Changes at every renewal: a holder is alive while this keeps moving.
    pub beat: u64,
    /// Steps of the run the holder says are done.
    pub progress: u64,
    /// The holder before this one (for the takeover sentence).
    #[serde(default)]
    pub previous: String,
    /// The holder's CPU architecture.
    #[serde(default)]
    pub arch: String,
    /// The previous holder's.
    #[serde(default)]
    pub previous_arch: String,
}

fn lease_key(agent: &str) -> Result<String> {
    Ok(format!("{}{LEASE}", crate::path::agent_home(agent)?))
}

fn run_key(agent: &str) -> String {
    format!("{RUNS_DIR}{agent}.json")
}

/// What the new holder knows about where the run stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resume {
    /// The first holder (nothing to resume).
    pub fresh: bool,
    /// The step the previous holder last reported.
    pub reported: u64,
    /// The step this machine's copy of the journal reaches (the driver
    /// fills it in; the supervisor leaves it at the reported step until then).
    pub held: u64,
}

impl Resume {
    /// The sentence for a takeover.
    pub fn words(&self, to: &str, from: &str) -> String {
        if self.fresh {
            return format!("Started on {to}.");
        }
        if self.held >= self.reported {
            format!(
                "Resumed on {to} where {from} left off (step {}).",
                self.held
            )
        } else {
            format!(
                "Resumed on {to} from step {}; steps {} to {} had not reached it and are done again.",
                self.held,
                self.held + 1,
                self.reported
            )
        }
    }
}

/// Handed to the driver while it holds a run.
pub struct RunCtx {
    pub agent: String,
    pub epoch: u64,
    pub spec: serde_json::Value,
    pub machine: String,
    pub backend: Arc<dyn Backend>,
    pub resume: Resume,
    fenced: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
    held: Arc<AtomicU64>,
}

impl RunCtx {
    /// The run was taken from this machine (a later epoch holds it, or it
    /// was handed to a better machine): stop.
    pub fn fenced(&self) -> bool {
        self.fenced.load(Ordering::SeqCst)
    }

    /// Reports how far the run is (in steps); renewals carry it.
    pub fn report(&self, step: u64) {
        self.progress.store(step, Ordering::SeqCst);
    }

    /// Sets what this machine's journal copy reaches (call once at start).
    pub fn held_reaches(&mut self, step: u64) {
        self.resume.held = step;
        self.held.store(step, Ordering::SeqCst);
    }
}

/// How a drive ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriveEnd {
    /// The run finished; the line says how.
    Done(String),
    /// The driver stopped because it was fenced.
    Fenced,
    /// It failed; the supervisor leaves the lease to be adopted.
    Failed(String),
}

/// What actually runs the agent.
#[async_trait::async_trait]
pub trait Driver: Send + Sync + 'static {
    async fn drive(&self, ctx: RunCtx) -> DriveEnd;
}

/// Held while a run is active on this machine (a sleep assertion): dropping
/// it releases whatever it holds.
pub type AwakeToken = Box<dyn std::any::Any + Send>;

/// Keeps this machine awake for a reason people can read.
pub type Awake = Arc<dyn Fn(&str) -> AwakeToken + Send + Sync>;

/// Timing.
#[derive(Clone, Debug)]
pub struct SupervisionConfig {
    /// A lease whose beat has not changed this long is dead.
    pub ttl: Duration,
    pub tick: Duration,
    /// A machine must have been up this long (and the run's files with it)
    /// before a laptop yields the run to it.
    pub yield_after: Duration,
    /// A machine does not adopt a run of a holder it still sees up until the
    /// beat stalls; a holder it cannot see (down) is adopted after this.
    pub down_grace: Duration,
}

impl SupervisionConfig {
    pub fn standard() -> Self {
        SupervisionConfig {
            ttl: Duration::from_secs(20),
            tick: Duration::from_millis(500),
            yield_after: Duration::from_secs(120),
            down_grace: Duration::from_secs(1),
        }
    }

    pub fn fast() -> Self {
        SupervisionConfig {
            ttl: Duration::from_millis(1800),
            tick: Duration::from_millis(60),
            yield_after: Duration::from_millis(1500),
            down_grace: Duration::from_millis(100),
        }
    }
}

/// What a run looks like from here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RunView {
    pub agent: String,
    pub state: String,
    pub holder: String,
    pub holder_name: String,
    pub epoch: u64,
    pub progress: u64,
    pub running_here: bool,
    pub outcome: String,
    /// What happened at the last takeover, in plain words.
    pub note: String,
}

/// What `start_run` says.
#[derive(Clone, Debug, PartialEq)]
pub struct StartInfo {
    /// Where the run will go (a name from the machines list).
    pub run_on: String,
    /// The one plain paragraph about closing this machine.
    pub words: String,
}

/// What a takeover said, kept until the run ends (the words are made when
/// asked, so they use what the driver found in its copy of the journal).
struct Note {
    fresh: bool,
    reported: u64,
    held: Arc<AtomicU64>,
    to: String,
    from: String,
    /// Set when the run moved between architectures: what in the workspace
    /// was built for the old one.
    arch_change: Option<(String, Vec<String>)>,
}

impl Note {
    fn words(&self) -> String {
        Resume {
            fresh: self.fresh,
            reported: self.reported,
            held: self.held.load(Ordering::SeqCst),
        }
        .words(&self.to, &self.from)
            + &self.arch_sentence()
    }

    fn arch_sentence(&self) -> String {
        let Some((from_arch, built)) = &self.arch_change else {
            return String::new();
        };
        let what = if built.is_empty() {
            String::new()
        } else {
            format!(" ({})", built.join(", "))
        };
        format!(
            " {} is {from_arch}, so programs built there{what} are not reused here and should be built again; files, notes and the run's journal carry over as they are.",
            self.from
        )
    }
}

struct Live {
    epoch: u64,
    fenced: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
    _awake: Option<AwakeToken>,
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Default)]
struct Seen {
    etag: String,
    since: Option<Instant>,
}

struct Inner {
    node: ReplicaNode,
    backend: Arc<dyn Backend>,
    cfg: SupervisionConfig,
    driver: Arc<dyn Driver>,
    awake: Option<Awake>,
    loop_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    live: tokio::sync::Mutex<HashMap<String, Live>>,
    /// Fenced drivers on their way out, by agent.
    winding: std::sync::Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
    seen: tokio::sync::Mutex<HashMap<String, Seen>>,
    notes: std::sync::Mutex<HashMap<String, Note>>,
    progress: std::sync::Mutex<HashMap<String, Arc<AtomicU64>>>,
    stop: AtomicBool,
    stable_since: tokio::sync::Mutex<HashMap<String, Instant>>,
}

/// The supervisor of one machine.
#[derive(Clone)]
pub struct Supervision {
    inner: Arc<Inner>,
}

/// The machine that should run durable work now: the most reliable machine
/// that is up and holds a copy (any up machine when none does), ties by id.
pub fn preferred(machines: &[MachineView]) -> Option<&MachineView> {
    let pick = |only_replicas: bool| {
        machines
            .iter()
            .filter(|m| m.alive && (!only_replicas || m.replica))
            .max_by(|a, b| {
                a.facts
                    .rank
                    .cmp(&b.facts.rank)
                    .then_with(|| b.id.cmp(&a.id))
            })
    };
    pick(true).or_else(|| pick(false))
}

impl Supervision {
    pub fn new(
        node: ReplicaNode,
        backend: Arc<dyn Backend>,
        cfg: SupervisionConfig,
        driver: Arc<dyn Driver>,
        awake: Option<Awake>,
    ) -> Supervision {
        Supervision {
            inner: Arc::new(Inner {
                node,
                backend,
                cfg,
                driver,
                awake,
                loop_task: Default::default(),
                live: Default::default(),
                winding: Default::default(),
                seen: Default::default(),
                notes: Default::default(),
                progress: Default::default(),
                stop: AtomicBool::new(false),
                stable_since: Default::default(),
            }),
        }
    }

    /// Starts the loop. Calling it more than once or after `stop` is a no-op.
    pub fn spawn(&self) {
        let mut slot = self.inner.loop_task.lock().expect("loop_task");
        if slot.is_some() || self.inner.stop.load(Ordering::SeqCst) {
            return;
        }
        let me = self.inner.clone();
        *slot = Some(tokio::spawn(async move {
            while !me.stop.load(Ordering::SeqCst) {
                tokio::time::sleep(me.cfg.tick).await;
                if me.stop.load(Ordering::SeqCst) {
                    break;
                }
                if let Err(e) = me.tick().await {
                    tracing::debug!(error = %e, "supervision tick");
                }
            }
        }));
    }

    /// Stops the loop and the runs here (they are not fenced: another
    /// machine takes them when the lease goes stale).
    pub async fn stop(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        let loop_task = self.inner.loop_task.lock().expect("loop_task").take();
        if let Some(t) = loop_task {
            t.abort();
            let _ = t.await;
        }
        let all: Vec<Live> = self
            .inner
            .live
            .lock()
            .await
            .drain()
            .map(|(_, v)| v)
            .collect();
        for l in all {
            l.task.abort();
        }
        let winding = std::mem::take(&mut *self.inner.winding.lock().expect("winding"));
        for t in winding.into_values() {
            t.abort();
        }
    }

    /// Records a run with a create-only ordered write so duplicate starts
    /// cannot overwrite an existing run and an unreachable owner triggers
    /// authority acquisition instead of queueing an unordered pending write.
    /// The most reliable machine takes it on its next look; this machine does
    /// if it is the only one.
    pub async fn start_run(&self, agent: &str, spec: serde_json::Value) -> Result<StartInfo> {
        // A name the Volume would refuse fails here, not silently later.
        crate::path::agent_home(agent)?;
        let rec = RunRecord {
            agent: agent.to_string(),
            spec,
            state: "running".into(),
            created_by: self.inner.node.machine().to_string(),
            created_ms: crate::now_ms(),
            outcome: String::new(),
        };
        self.inner
            .backend
            .put(
                &run_key(agent),
                serde_json::to_vec(&rec)?,
                Condition::IfNoneMatch,
            )
            .await?;
        let machines = self.inner.node.machines().await;
        let run_on = preferred(&machines).map(|m| m.name.clone());
        let words = self.words(run_on.as_deref()).await;
        Ok(StartInfo {
            run_on: run_on.unwrap_or_default(),
            words,
        })
    }

    /// The paragraph about closing this machine for a run on `run_on`.
    pub async fn words(&self, run_on: Option<&str>) -> String {
        let s: Summary = self.inner.node.summary(run_on).await;
        closing_summary(&s)
    }

    /// Every run, as this machine sees it.
    pub async fn runs(&self) -> Result<Vec<RunView>> {
        let mut out = vec![];
        for m in self.inner.backend.list(RUNS_DIR).await? {
            let b = match self.inner.backend.get(&m.key, None).await {
                Ok((b, _)) => b,
                Err(Error::NotFound(_)) => continue,
                Err(e) => return Err(e),
            };
            let rec: RunRecord = serde_json::from_slice(&b)?;
            let lease = self.inner.read_lease(&rec.agent).await?;
            let running_here = self.inner.live.lock().await.contains_key(&rec.agent);
            out.push(RunView {
                agent: rec.agent.clone(),
                state: rec.state,
                holder: lease
                    .as_ref()
                    .map(|l| l.0.holder.clone())
                    .unwrap_or_default(),
                holder_name: lease.as_ref().map(|l| l.0.name.clone()).unwrap_or_default(),
                epoch: lease.as_ref().map_or(0, |l| l.0.epoch),
                progress: lease.as_ref().map_or(0, |l| l.0.progress),
                running_here,
                outcome: rec.outcome,
                note: self
                    .inner
                    .notes
                    .lock()
                    .expect("notes")
                    .get(&rec.agent)
                    .map(Note::words)
                    .unwrap_or_default(),
            });
        }
        Ok(out)
    }
}

/// The name of machine `id` in the machines list.
async fn machines_name(node: &ReplicaNode, id: &str) -> String {
    node.machines()
        .await
        .into_iter()
        .find(|m| m.id == id)
        .map(|m| m.name)
        .unwrap_or_else(|| id.to_string())
}

impl Inner {
    async fn read_lease(&self, agent: &str) -> Result<Option<(LeaseRec, String)>> {
        let k = lease_key(agent)?;
        match self.backend.get(&k, None).await {
            Ok((b, meta)) => {
                let l: LeaseRec = serde_json::from_slice(&b)?;
                Ok(Some((l, meta.etag)))
            }
            Err(Error::NotFound(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn tick(self: &Arc<Self>) -> Result<()> {
        let machines = self.node.machines().await;
        let me = self.node.machine().to_string();
        let pref = preferred(&machines).map(|m| m.id.clone());
        for m in self.backend.list(RUNS_DIR).await? {
            if self.stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let b = match self.backend.get(&m.key, None).await {
                Ok((b, _)) => b,
                Err(Error::NotFound(_)) => continue,
                Err(e) => {
                    tracing::warn!(key = %m.key, error = %e, "supervision: could not read run record");
                    continue;
                }
            };
            let rec = match serde_json::from_slice::<RunRecord>(&b) {
                Ok(rec) => rec,
                Err(e) => {
                    tracing::warn!(key = %m.key, error = %e, "supervision: could not decode run record");
                    continue;
                }
            };
            if rec.state == "done" {
                self.fence_here(&rec.agent).await;
                continue;
            }
            // The driver this machine was told to stop must be gone before
            // the run can start here again.
            if self.winding_down(&rec.agent) {
                continue;
            }
            self.look(&rec, &machines, &me, pref.as_deref()).await;
        }
        Ok(())
    }

    /// Whether `agent`'s fenced driver is still on its way out here.
    fn winding_down(&self, agent: &str) -> bool {
        let mut winding = self.winding.lock().expect("winding");
        winding.retain(|_, t| !t.is_finished());
        winding.contains_key(agent)
    }

    async fn look(
        self: &Arc<Self>,
        rec: &RunRecord,
        machines: &[MachineView],
        me: &str,
        pref: Option<&str>,
    ) {
        let agent = &rec.agent;
        let lease = match self.read_lease(agent).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(agent, error = %e, "supervision: could not read lease");
                return;
            }
        };
        let running_here = self.live.lock().await.contains_key(agent);
        match lease {
            None => {
                if pref == Some(me) {
                    let l = LeaseRec {
                        holder: me.to_string(),
                        name: self.node.name().to_string(),
                        epoch: 1,
                        beat: 0,
                        progress: 0,
                        previous: String::new(),
                        arch: String::new(),
                        previous_arch: String::new(),
                    };
                    self.claim(rec, l, Condition::IfNoneMatch, true).await;
                }
            }
            Some((l, etag)) => {
                // Observe the beat on this machine's own clock.
                let (dead, quiet_for) = {
                    let mut seen = self.seen.lock().await;
                    let s = seen.entry(agent.clone()).or_default();
                    if s.etag != etag {
                        s.etag = etag.clone();
                        s.since = Some(Instant::now());
                    }
                    let q = s.since.map_or(Duration::ZERO, |t| t.elapsed());
                    (q >= self.cfg.ttl, q)
                };
                if l.holder == me {
                    if !running_here {
                        // Either another machine handed the lease to us
                        // (beat == 0, previous != me) or this process
                        // restarted while holding the run. Preserve the
                        // handoff origin in the former case.
                        let handed = l.beat == 0 && !l.previous.is_empty() && l.previous != me;
                        let (previous, previous_arch) = if handed {
                            (l.previous.clone(), l.previous_arch.clone())
                        } else {
                            (me.to_string(), l.arch.clone())
                        };
                        let next = LeaseRec {
                            epoch: l.epoch + 1,
                            beat: 0,
                            previous,
                            previous_arch,
                            ..l.clone()
                        };
                        self.claim(rec, next, Condition::IfMatch(etag), false).await;
                        return;
                    }
                    self.renew(rec, &l, &etag, machines, me, pref).await;
                    return;
                }
                // Someone else holds it. If this machine runs it, it is
                // fenced.
                if running_here {
                    tracing::info!(
                        agent,
                        epoch = l.epoch,
                        "supervision: this machine was fenced"
                    );
                    self.fence_here(agent).await;
                    return;
                }
                if pref != Some(me) {
                    return;
                }
                // Confirmed down, not merely slow: a holder that is only
                // late keeps its run until its beat stalls for the whole ttl.
                let holder_down = machines
                    .iter()
                    .find(|m| m.id == l.holder)
                    .is_none_or(|m| m.down);
                // The preferred machine takes a run whose holder is down
                // (after a short grace) or whose beat stopped.
                let take = dead || (holder_down && quiet_for >= self.cfg.down_grace);
                if take {
                    let next = LeaseRec {
                        holder: me.to_string(),
                        name: self.node.name().to_string(),
                        epoch: l.epoch + 1,
                        beat: 0,
                        progress: l.progress,
                        previous: l.holder.clone(),
                        arch: String::new(),
                        previous_arch: l.arch.clone(),
                    };
                    self.claim(rec, next, Condition::IfMatch(etag), false).await;
                }
            }
        }
    }

    /// Takes the lease with `cond` and starts the driver.
    async fn claim(
        self: &Arc<Self>,
        rec: &RunRecord,
        mut l: LeaseRec,
        cond: Condition,
        fresh: bool,
    ) {
        if self.stop.load(Ordering::SeqCst) {
            return;
        }
        // The holder's own architecture goes into the lease.
        l.arch = self
            .node
            .machines()
            .await
            .into_iter()
            .find(|m| m.is_me)
            .map(|m| super::roles::normalize_arch(&m.facts.arch))
            .unwrap_or_default();
        let Ok(k) = lease_key(&rec.agent) else { return };
        let Ok(bytes) = serde_json::to_vec(&l) else {
            return;
        };
        match self.backend.put(&k, bytes, cond).await {
            Ok(_) => {}
            Err(_) => return,
        }
        let note = Resume {
            fresh,
            reported: l.progress,
            held: l.progress,
        };
        tracing::info!(agent = %rec.agent, epoch = l.epoch, "supervision: this machine runs the agent now");
        self.start_driver(rec, l, note).await;
    }

    async fn start_driver(self: &Arc<Self>, rec: &RunRecord, l: LeaseRec, resume: Resume) {
        let from_name = machines_name(&self.node, &l.previous).await;
        let arch_change =
            if !l.previous_arch.is_empty() && !l.arch.is_empty() && l.previous_arch != l.arch {
                let keys = self
                    .backend
                    .list(&crate::path::agent_home(&rec.agent).unwrap_or_default())
                    .await
                    .map(|v| v.into_iter().map(|m| m.key).collect::<Vec<_>>())
                    .unwrap_or_default();
                Some((
                    l.previous_arch.clone(),
                    super::roles::arch_specific(keys, 4),
                ))
            } else {
                None
            };
        // Hold `live` across the stop check, spawn and insert so `stop()`
        // cannot drain before `insert`, and a driver that ends immediately
        // cannot remove its entry before it is inserted.
        let mut live = self.live.lock().await;
        if self.stop.load(Ordering::SeqCst) || live.contains_key(&rec.agent) {
            return;
        }
        let fenced = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicU64::new(l.progress));
        self.progress
            .lock()
            .expect("progress")
            .insert(rec.agent.clone(), progress.clone());
        let awake = self
            .awake
            .as_ref()
            .map(|f| f(&format!("Cua: the durable agent {} is running", rec.agent)));
        let held = Arc::new(AtomicU64::new(resume.held));
        let epoch = l.epoch;
        let ctx = RunCtx {
            agent: rec.agent.clone(),
            epoch,
            spec: rec.spec.clone(),
            machine: self.node.machine().to_string(),
            backend: self.backend.clone(),
            resume: resume.clone(),
            fenced: fenced.clone(),
            progress,
            held: held.clone(),
        };
        let to = self.node.name().to_string();
        self.notes.lock().expect("notes").insert(
            rec.agent.clone(),
            Note {
                fresh: resume.fresh,
                reported: resume.reported,
                held,
                to,
                from: from_name,
                arch_change,
            },
        );
        let driver = self.driver.clone();
        let me = self.clone();
        let agent = rec.agent.clone();
        let fenced_done = fenced.clone();
        let rec2 = rec.clone();
        let task = tokio::spawn(async move {
            let end = driver.drive(ctx).await;
            match end {
                DriveEnd::Done(outcome) => {
                    if fenced_done.load(Ordering::SeqCst) {
                        return;
                    }
                    let mut done = rec2.clone();
                    done.state = "done".into();
                    done.outcome = outcome;
                    match serde_json::to_vec(&done) {
                        Ok(b) => {
                            if let Err(e) =
                                me.backend.put(&run_key(&agent), b, Condition::None).await
                            {
                                tracing::warn!(agent = %agent, error = %e, "supervision: could not record run completion");
                                me.remove_live_epoch(&agent, epoch).await;
                            }
                        }
                        Err(e) => {
                            tracing::warn!(agent = %agent, error = %e, "supervision: could not encode run completion");
                            me.remove_live_epoch(&agent, epoch).await;
                        }
                    }
                }
                DriveEnd::Fenced => {
                    me.remove_live_epoch(&agent, epoch).await;
                }
                DriveEnd::Failed(why) => {
                    tracing::warn!(agent = %agent, %why, "supervision: the driver failed");
                    // Remove only this epoch's entry so a stale driver cannot
                    // clear a newer epoch, and the next tick can re-drive.
                    me.remove_live_epoch(&agent, epoch).await;
                }
            }
        });
        live.insert(
            rec.agent.clone(),
            Live {
                epoch,
                fenced,
                task,
                _awake: awake,
            },
        );
    }

    async fn remove_live_epoch(&self, agent: &str, epoch: u64) {
        let mut live = self.live.lock().await;
        if live.get(agent).is_some_and(|l| l.epoch == epoch) {
            live.remove(agent);
        }
    }

    /// Fences the driver of `agent` here and lets it wind down on a task of
    /// its own: the tick that found it goes on to renew the other leases,
    /// which would run out behind a slow driver.
    async fn fence_here(&self, agent: &str) {
        let Some(l) = self.live.lock().await.remove(agent) else {
            return;
        };
        l.fenced.store(true, Ordering::SeqCst);
        // Give the driver a moment to stop at a step boundary; abort it if
        // the grace window expires or if this wait is cancelled.
        let abort = AbortOnDrop(l.task.abort_handle());
        let grace = self.cfg.ttl;
        let wait = tokio::spawn(async move {
            let _abort = abort;
            // The computer stays awake until the driver is done.
            let Live { task, _awake, .. } = l;
            let _ = tokio::time::timeout(grace, task).await;
        });
        self.winding
            .lock()
            .expect("winding")
            .insert(agent.to_string(), wait);
    }

    /// The holder's tick: renew by compare-and-swap, and hand the run to a
    /// clearly better machine when this one is a laptop.
    async fn renew(
        self: &Arc<Self>,
        rec: &RunRecord,
        l: &LeaseRec,
        etag: &str,
        machines: &[MachineView],
        me: &str,
        pref: Option<&str>,
    ) {
        // A driver that ended (failed) is not running here any more: handled
        // by the caller through `running_here`.
        let progress = self
            .progress
            .lock()
            .expect("progress")
            .get(&rec.agent)
            .map_or(l.progress, |p| p.load(Ordering::SeqCst));
        let mut next = LeaseRec {
            beat: l.beat + 1,
            progress,
            ..l.clone()
        };
        // Yield to a clearly better machine that has been up for a while.
        if let (Some(p), Some(mine)) = (pref, machines.iter().find(|m| m.id == me))
            && p != me
            && mine.facts.rank + super::roles::STEP_RANK
                <= machines
                    .iter()
                    .find(|m| m.id == p)
                    .map_or(0, |m| m.facts.rank)
            && machines.iter().any(|m| m.id == p && m.stable)
        {
            let since = {
                let mut s = self.stable_since.lock().await;
                *s.entry(rec.agent.clone()).or_insert_with(Instant::now)
            };
            if since.elapsed() >= self.cfg.yield_after {
                let target = machines.iter().find(|m| m.id == p).expect("pref");
                next = LeaseRec {
                    holder: target.id.clone(),
                    name: target.name.clone(),
                    epoch: l.epoch + 1,
                    beat: 0,
                    progress,
                    previous: me.to_string(),
                    arch: super::roles::normalize_arch(&target.facts.arch),
                    previous_arch: l.arch.clone(),
                };
                if let Ok(k) = lease_key(&rec.agent)
                    && let Ok(b) = serde_json::to_vec(&next)
                    && self
                        .backend
                        .put(&k, b, Condition::IfMatch(etag.to_string()))
                        .await
                        .is_ok()
                {
                    tracing::info!(agent = %rec.agent, to = %target.name, "supervision: handed the run to a more reliable machine");
                    self.stable_since.lock().await.remove(&rec.agent);
                    self.fence_here(&rec.agent).await;
                }
                return;
            }
        } else {
            self.stable_since.lock().await.remove(&rec.agent);
        }
        let Ok(k) = lease_key(&rec.agent) else { return };
        let Ok(b) = serde_json::to_vec(&next) else {
            return;
        };
        match self
            .backend
            .put(&k, b, Condition::IfMatch(etag.to_string()))
            .await
        {
            Ok(_) => {}
            Err(Error::Precondition(_)) => {
                // Someone changed the lease: if it is not ours any more, we
                // are fenced; the next look decides.
            }
            Err(_) => {
                // The owner is out of reach: the run goes on (its files are
                // saved here and sync later); the beat just does not move.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use tokio::sync::Notify;

    use super::*;
    use crate::backend::{ObjectMeta, VersionInfo};
    use crate::fs::FsBackend;
    use crate::replica::simnet::SimNet;
    use crate::replica::{Config, Facts, Member};

    struct HookBackend {
        inner: FsBackend,
        list_gate: Option<(Arc<Notify>, Arc<Notify>)>,
        fail_put_key: Option<String>,
    }

    #[async_trait::async_trait]
    impl Backend for HookBackend {
        fn kind(&self) -> &'static str {
            self.inner.kind()
        }
        async fn put(&self, key: &str, bytes: Vec<u8>, cond: Condition) -> Result<ObjectMeta> {
            if self.fail_put_key.as_deref() == Some(key) {
                return Err(Error::Backend("injected put failure".into()));
            }
            self.inner.put(key, bytes, cond).await
        }
        async fn get(&self, key: &str, version: Option<&str>) -> Result<(Vec<u8>, ObjectMeta)> {
            self.inner.get(key, version).await
        }
        async fn head(&self, key: &str) -> Result<Option<ObjectMeta>> {
            self.inner.head(key).await
        }
        async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
            if let Some((entered, release)) = &self.list_gate {
                entered.notify_one();
                release.notified().await;
            }
            self.inner.list(prefix).await
        }
        async fn delete(&self, key: &str, cond: Condition) -> Result<()> {
            self.inner.delete(key, cond).await
        }
        async fn versions(&self, key: &str) -> Result<Vec<VersionInfo>> {
            self.inner.versions(key).await
        }
    }

    struct TrackedAwake {
        active: Arc<AtomicUsize>,
        dropped: Arc<Notify>,
    }

    impl Drop for TrackedAwake {
        fn drop(&mut self) {
            self.active.fetch_sub(1, Ordering::SeqCst);
            self.dropped.notify_waiters();
        }
    }

    fn tracked_awake() -> (Awake, Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<Notify>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(Notify::new());
        let (c, a, d) = (calls.clone(), active.clone(), dropped.clone());
        let awake: Awake = Arc::new(move |_| {
            c.fetch_add(1, Ordering::SeqCst);
            a.fetch_add(1, Ordering::SeqCst);
            Box::new(TrackedAwake {
                active: a.clone(),
                dropped: d.clone(),
            })
        });
        (awake, calls, active, dropped)
    }

    async fn test_node(id: &str, arch: &str) -> (tempfile::TempDir, ReplicaNode, FsBackend) {
        let dir = tempfile::tempdir().unwrap();
        let store = FsBackend::new(dir.path().join("data"));
        let net = SimNet::new();
        let (tr, _rx) = net.join(id);
        let facts = Facts {
            rank: 9000,
            free_disk: 500 << 30,
            arch: arch.into(),
            ..Default::default()
        };
        let member = Member {
            id: id.into(),
            name: id.into(),
            facts: facts.clone(),
            last_seen_ms: 0,
        };
        let node = ReplicaNode::open(
            Config::fast(),
            id,
            id,
            dir.path(),
            store.clone(),
            Arc::new(tr),
            vec![member],
        )
        .await
        .unwrap();
        node.set_facts(facts);
        (dir, node, store)
    }

    struct ImmediateFail {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Driver for ImmediateFail {
        async fn drive(&self, _ctx: RunCtx) -> DriveEnd {
            self.calls.fetch_add(1, Ordering::SeqCst);
            DriveEnd::Failed("boom".into())
        }
    }

    struct HangDriver {
        active: Arc<AtomicUsize>,
        started: Arc<Notify>,
        dropped: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl Driver for HangDriver {
        async fn drive(&self, _ctx: RunCtx) -> DriveEnd {
            struct Guard(Arc<AtomicUsize>, Arc<Notify>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                    self.1.notify_waiters();
                }
            }
            self.active.fetch_add(1, Ordering::SeqCst);
            let _guard = Guard(self.active.clone(), self.dropped.clone());
            self.started.notify_waiters();
            std::future::pending::<DriveEnd>().await
        }
    }

    struct GatedDone {
        started: Arc<Notify>,
        release: Arc<Notify>,
        finished: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl Driver for GatedDone {
        async fn drive(&self, _ctx: RunCtx) -> DriveEnd {
            self.started.notify_waiters();
            self.release.notified().await;
            self.finished.notify_waiters();
            DriveEnd::Done("ok".into())
        }
    }

    struct GatedEnd {
        started: Arc<Notify>,
        release: Arc<Notify>,
        end: DriveEnd,
    }

    #[async_trait::async_trait]
    impl Driver for GatedEnd {
        async fn drive(&self, _ctx: RunCtx) -> DriveEnd {
            self.started.notify_waiters();
            self.release.notified().await;
            self.end.clone()
        }
    }

    struct ImmediateDone;

    #[async_trait::async_trait]
    impl Driver for ImmediateDone {
        async fn drive(&self, _ctx: RunCtx) -> DriveEnd {
            DriveEnd::Done("ok".into())
        }
    }

    impl Inner {
        /// Fences the driver of `agent` and waits until it is gone.
        async fn drop_live(&self, agent: &str) {
            self.fence_here(agent).await;
            let wait = self.winding.lock().unwrap().remove(agent);
            if let Some(wait) = wait {
                wait.await.unwrap();
            }
        }
    }

    fn sample_rec(agent: &str, spec: serde_json::Value) -> RunRecord {
        RunRecord {
            agent: agent.into(),
            spec,
            state: "running".into(),
            created_by: "studio".into(),
            created_ms: 1,
            outcome: String::new(),
        }
    }

    fn sample_lease(holder: &str, epoch: u64) -> LeaseRec {
        LeaseRec {
            holder: holder.into(),
            name: holder.into(),
            epoch,
            beat: 0,
            progress: 0,
            previous: String::new(),
            arch: "amd64".into(),
            previous_arch: String::new(),
        }
    }

    fn fresh_resume() -> Resume {
        Resume {
            fresh: true,
            reported: 0,
            held: 0,
        }
    }

    #[tokio::test]
    async fn start_run_rejects_duplicate_and_preserves_original_spec() {
        let (_dir, node, store) = test_node("studio", "amd64").await;
        let driver = Arc::new(ImmediateDone);
        let sup = Supervision::new(
            node,
            Arc::new(store.clone()),
            SupervisionConfig::fast(),
            driver,
            None,
        );

        sup.start_run("ada", serde_json::json!({"v": 1}))
            .await
            .unwrap();
        let err = sup
            .start_run("ada", serde_json::json!({"v": 2}))
            .await
            .unwrap_err();
        assert_eq!(err.tag(), "precondition_failed", "{err}");

        let (bytes, _) = store.get(&run_key("ada"), None).await.unwrap();
        let mut rec: RunRecord = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(rec.spec, serde_json::json!({"v": 1}));
        assert_eq!(rec.state, "running");

        // A finished run also cannot be overwritten by a duplicate start_run.
        rec.state = "done".into();
        rec.outcome = "finished".into();
        store
            .put(
                &run_key("ada"),
                serde_json::to_vec(&rec).unwrap(),
                Condition::None,
            )
            .await
            .unwrap();
        let err = sup
            .start_run("ada", serde_json::json!({"v": 3}))
            .await
            .unwrap_err();
        assert_eq!(err.tag(), "precondition_failed", "{err}");
    }

    #[tokio::test]
    async fn start_driver_immediate_failure_does_not_leak_and_respects_epoch() {
        let (_dir, node, store) = test_node("studio", "amd64").await;
        let calls = Arc::new(AtomicUsize::new(0));
        let (awake, _, active, dropped) = tracked_awake();
        let sup = Supervision::new(
            node,
            Arc::new(store),
            SupervisionConfig::fast(),
            Arc::new(ImmediateFail {
                calls: calls.clone(),
            }),
            Some(awake),
        );
        let rec = sample_rec("ada", serde_json::json!({}));

        for epoch in 1..=50 {
            let notified = dropped.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            sup.inner
                .start_driver(&rec, sample_lease("studio", epoch), fresh_resume())
                .await;
            if active.load(Ordering::SeqCst) > 0 {
                tokio::time::timeout(Duration::from_secs(2), notified)
                    .await
                    .expect("awake token dropped after immediate failure");
            }
            assert_eq!(active.load(Ordering::SeqCst), 0);
            assert!(!sup.inner.live.lock().await.contains_key("ada"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 50);

        // A stale epoch cleanup must not remove a newer epoch's live entry.
        let started = Arc::new(Notify::new());
        let hang_dropped = Arc::new(Notify::new());
        let hang_active = Arc::new(AtomicUsize::new(0));
        let (_dir2, node2, store2) = test_node("studio", "amd64").await;
        let sup2 = Supervision::new(
            node2,
            Arc::new(store2),
            SupervisionConfig::fast(),
            Arc::new(HangDriver {
                active: hang_active,
                started: started.clone(),
                dropped: hang_dropped,
            }),
            None,
        );
        let wait_start = started.notified();
        tokio::pin!(wait_start);
        wait_start.as_mut().enable();
        sup2.inner
            .start_driver(&rec, sample_lease("studio", 5), fresh_resume())
            .await;
        tokio::time::timeout(Duration::from_secs(2), wait_start)
            .await
            .unwrap();
        sup2.inner.remove_live_epoch("ada", 4).await;
        assert!(sup2.inner.live.lock().await.contains_key("ada"));
        sup2.stop().await;
    }

    #[tokio::test]
    async fn stop_blocks_in_flight_start_driver_and_late_spawn() {
        let (_dir, node, store) = test_node("studio", "amd64").await;
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let backend = Arc::new(HookBackend {
            inner: store,
            list_gate: Some((entered.clone(), release.clone())),
            fail_put_key: None,
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let (awake, awake_calls, active, _) = tracked_awake();
        let sup = Supervision::new(
            node,
            backend,
            SupervisionConfig::fast(),
            Arc::new(ImmediateFail {
                calls: calls.clone(),
            }),
            Some(awake),
        );
        let rec = sample_rec("ada", serde_json::json!({}));
        let mut lease = sample_lease("studio", 2);
        lease.previous = "laptop".into();
        lease.previous_arch = "arm64".into();

        let wait_enter = entered.notified();
        let inner = sup.inner.clone();
        let start = tokio::spawn(async move {
            inner.start_driver(&rec, lease, fresh_resume()).await;
        });
        tokio::time::timeout(Duration::from_secs(2), wait_enter)
            .await
            .unwrap();

        sup.stop().await;
        sup.spawn();
        assert!(sup.inner.loop_task.lock().unwrap().is_none());

        release.notify_one();
        start.await.unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(awake_calls.load(Ordering::SeqCst), 0);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert!(sup.inner.live.lock().await.is_empty());
    }

    #[tokio::test]
    async fn drop_live_aborts_unresponsive_driver_on_timeout() {
        let (_dir, node, store) = test_node("studio", "amd64").await;
        let active = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let dropped = Arc::new(Notify::new());
        let mut cfg = SupervisionConfig::fast();
        cfg.ttl = Duration::from_millis(30);
        let sup = Supervision::new(
            node,
            Arc::new(store),
            cfg,
            Arc::new(HangDriver {
                active: active.clone(),
                started: started.clone(),
                dropped: dropped.clone(),
            }),
            None,
        );
        let wait_start = started.notified();
        tokio::pin!(wait_start);
        wait_start.as_mut().enable();
        sup.inner
            .start_driver(
                &sample_rec("ada", serde_json::json!({})),
                sample_lease("studio", 1),
                fresh_resume(),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(2), wait_start)
            .await
            .unwrap();
        assert_eq!(active.load(Ordering::SeqCst), 1);

        let wait_drop = dropped.notified();
        tokio::pin!(wait_drop);
        wait_drop.as_mut().enable();
        sup.inner.drop_live("ada").await;
        if active.load(Ordering::SeqCst) > 0 {
            tokio::time::timeout(Duration::from_secs(2), wait_drop)
                .await
                .expect("unresponsive driver aborted on timeout");
        }
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert!(sup.inner.live.lock().await.is_empty());
    }

    #[tokio::test]
    async fn drop_live_releases_live_lock_while_awaiting_driver() {
        let (_dir, node, store) = test_node("studio", "amd64").await;
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mut cfg = SupervisionConfig::fast();
        cfg.ttl = Duration::from_secs(30);
        let sup = Supervision::new(
            node,
            Arc::new(store),
            cfg,
            Arc::new(GatedEnd {
                started: started.clone(),
                release: release.clone(),
                end: DriveEnd::Done("ok".into()),
            }),
            None,
        );
        sup.start_run("ada", serde_json::json!({})).await.unwrap();
        let wait_start = started.notified();
        tokio::pin!(wait_start);
        wait_start.as_mut().enable();
        sup.inner
            .start_driver(
                &sample_rec("ada", serde_json::json!({})),
                sample_lease("studio", 1),
                fresh_resume(),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(2), wait_start)
            .await
            .unwrap();

        let fenced = sup
            .inner
            .live
            .lock()
            .await
            .get("ada")
            .unwrap()
            .fenced
            .clone();
        let inner = sup.inner.clone();
        let drop_task = tokio::spawn(async move {
            inner.drop_live("ada").await;
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !fenced.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drop_live sets fenced before awaiting driver");
        assert!(!drop_task.is_finished());

        {
            let guard = sup
                .inner
                .live
                .try_lock()
                .expect("live lock must be released while drop_live awaits driver");
            assert!(guard.is_empty());
        }
        let runs = tokio::time::timeout(Duration::from_secs(2), sup.runs())
            .await
            .expect("runs must not block while drop_live awaits driver")
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert!(!runs[0].running_here);

        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), drop_task)
            .await
            .expect("drop_live exits once driver stops")
            .unwrap();
    }

    #[tokio::test]
    async fn drop_live_does_not_deadlock_when_driver_fails() {
        let (_dir, node, store) = test_node("studio", "amd64").await;
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let mut cfg = SupervisionConfig::fast();
        cfg.ttl = Duration::from_secs(30);
        let sup = Supervision::new(
            node,
            Arc::new(store),
            cfg,
            Arc::new(GatedEnd {
                started: started.clone(),
                release: release.clone(),
                end: DriveEnd::Failed("boom".into()),
            }),
            None,
        );
        let wait_start = started.notified();
        tokio::pin!(wait_start);
        wait_start.as_mut().enable();
        sup.inner
            .start_driver(
                &sample_rec("ada", serde_json::json!({})),
                sample_lease("studio", 1),
                fresh_resume(),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(2), wait_start)
            .await
            .unwrap();

        let fenced = sup
            .inner
            .live
            .lock()
            .await
            .get("ada")
            .unwrap()
            .fenced
            .clone();
        let inner = sup.inner.clone();
        let drop_task = tokio::spawn(async move {
            inner.drop_live("ada").await;
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !fenced.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("drop_live sets fenced before awaiting driver");

        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), drop_task)
            .await
            .expect("drop_live must not deadlock when driver returns Failed")
            .unwrap();
        assert!(sup.inner.live.lock().await.is_empty());
    }

    #[tokio::test]
    async fn direct_fenced_return_clears_live_and_awake_token() {
        let (_dir, node, store) = test_node("studio", "amd64").await;
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (awake, _, active, dropped) = tracked_awake();
        let sup = Supervision::new(
            node,
            Arc::new(store.clone()),
            SupervisionConfig::fast(),
            Arc::new(GatedEnd {
                started: started.clone(),
                release: release.clone(),
                end: DriveEnd::Fenced,
            }),
            Some(awake),
        );
        sup.start_run("ada", serde_json::json!({})).await.unwrap();
        let wait_start = started.notified();
        tokio::pin!(wait_start);
        wait_start.as_mut().enable();
        sup.inner
            .start_driver(
                &sample_rec("ada", serde_json::json!({})),
                sample_lease("studio", 1),
                fresh_resume(),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(2), wait_start)
            .await
            .unwrap();
        assert_eq!(active.load(Ordering::SeqCst), 1);
        assert!(sup.inner.live.lock().await.contains_key("ada"));

        let wait_drop = dropped.notified();
        tokio::pin!(wait_drop);
        wait_drop.as_mut().enable();
        release.notify_one();
        if active.load(Ordering::SeqCst) > 0 {
            tokio::time::timeout(Duration::from_secs(2), wait_drop)
                .await
                .expect("live entry and awake token cleared after direct Fenced return");
        }
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert!(sup.inner.live.lock().await.is_empty());

        let (bytes, _) = store.get(&run_key("ada"), None).await.unwrap();
        let rec: RunRecord = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(rec.state, "running");
    }

    #[tokio::test]
    async fn fenced_done_is_ignored_and_failed_done_put_clears_live() {
        let (_dir, node, store) = test_node("studio", "amd64").await;
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let finished = Arc::new(Notify::new());
        let sup = Supervision::new(
            node,
            Arc::new(store.clone()),
            SupervisionConfig::fast(),
            Arc::new(GatedDone {
                started: started.clone(),
                release: release.clone(),
                finished: finished.clone(),
            }),
            None,
        );
        sup.start_run("ada", serde_json::json!({})).await.unwrap();
        let wait_start = started.notified();
        tokio::pin!(wait_start);
        wait_start.as_mut().enable();
        sup.inner
            .start_driver(
                &sample_rec("ada", serde_json::json!({})),
                sample_lease("studio", 1),
                fresh_resume(),
            )
            .await;
        tokio::time::timeout(Duration::from_secs(2), wait_start)
            .await
            .unwrap();

        let wait_done = finished.notified();
        tokio::pin!(wait_done);
        wait_done.as_mut().enable();
        let live = sup.inner.live.lock().await.remove("ada").unwrap();
        live.fenced.store(true, Ordering::SeqCst);
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), wait_done)
            .await
            .unwrap();
        live.task.await.unwrap();

        let (bytes, _) = store.get(&run_key("ada"), None).await.unwrap();
        let rec: RunRecord = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(rec.state, "running");

        // When recording Done fails, the live entry and awake token are cleared
        // so the supervisor does not keep renewing a finished driver.
        let (_dir2, node2, store2) = test_node("studio", "amd64").await;
        let (awake, _, active, dropped) = tracked_awake();
        let backend = Arc::new(HookBackend {
            inner: store2,
            list_gate: None,
            fail_put_key: Some(run_key("ada")),
        });
        let sup2 = Supervision::new(
            node2,
            backend,
            SupervisionConfig::fast(),
            Arc::new(ImmediateDone),
            Some(awake),
        );
        let wait_drop = dropped.notified();
        tokio::pin!(wait_drop);
        wait_drop.as_mut().enable();
        sup2.inner
            .start_driver(
                &sample_rec("ada", serde_json::json!({})),
                sample_lease("studio", 1),
                fresh_resume(),
            )
            .await;
        if active.load(Ordering::SeqCst) > 0 {
            tokio::time::timeout(Duration::from_secs(2), wait_drop)
                .await
                .expect("live entry cleared after failed Done put");
        }
        assert!(sup2.inner.live.lock().await.is_empty());
    }

    #[tokio::test]
    async fn handoff_claim_preserves_previous_holder_and_arch() {
        let (_dir, node, store) = test_node("studio", "x86_64").await;
        let started = Arc::new(Notify::new());
        let sup = Supervision::new(
            node,
            Arc::new(store.clone()),
            SupervisionConfig::fast(),
            Arc::new(HangDriver {
                active: Arc::new(AtomicUsize::new(0)),
                started: started.clone(),
                dropped: Arc::new(Notify::new()),
            }),
            None,
        );
        sup.start_run("ada", serde_json::json!({})).await.unwrap();
        store
            .put(
                "agents/ada/target/debug/ada",
                b"bin".to_vec(),
                Condition::None,
            )
            .await
            .unwrap();
        let handed = LeaseRec {
            holder: "studio".into(),
            name: "studio".into(),
            epoch: 3,
            beat: 0,
            progress: 5,
            previous: "laptop".into(),
            arch: "amd64".into(),
            previous_arch: "arm64".into(),
        };
        store
            .put(
                &lease_key("ada").unwrap(),
                serde_json::to_vec(&handed).unwrap(),
                Condition::None,
            )
            .await
            .unwrap();

        let wait_start = started.notified();
        tokio::pin!(wait_start);
        wait_start.as_mut().enable();
        sup.inner.tick().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), wait_start)
            .await
            .unwrap();

        let (lease, _) = sup.inner.read_lease("ada").await.unwrap().unwrap();
        assert_eq!(lease.epoch, 4);
        assert_eq!(lease.previous, "laptop");
        assert_eq!(lease.previous_arch, "arm64");
        assert_eq!(lease.arch, "amd64");
        let note = &sup.runs().await.unwrap()[0].note;
        assert!(
            note.starts_with("Resumed on studio where laptop left off"),
            "{note}"
        );
        assert!(note.contains("laptop is arm64"), "{note}");

        // After a renewal (beat >= 1), losing the local live entry is a
        // self-restart and records this machine as the previous holder.
        let mut renewed = lease.clone();
        renewed.beat = 2;
        store
            .put(
                &lease_key("ada").unwrap(),
                serde_json::to_vec(&renewed).unwrap(),
                Condition::None,
            )
            .await
            .unwrap();
        if let Some(l) = sup.inner.live.lock().await.remove("ada") {
            l.task.abort();
        }
        let wait_restart = started.notified();
        tokio::pin!(wait_restart);
        wait_restart.as_mut().enable();
        sup.inner.tick().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), wait_restart)
            .await
            .unwrap();
        let (restarted, _) = sup.inner.read_lease("ada").await.unwrap().unwrap();
        assert_eq!(restarted.epoch, 5);
        assert_eq!(restarted.previous, "studio");
        assert_eq!(restarted.previous_arch, "amd64");
        sup.stop().await;
    }

    #[tokio::test]
    async fn runs_surfaces_corrupt_run_record_and_lease_errors() {
        let (_dir, node, store) = test_node("studio", "amd64").await;
        let sup = Supervision::new(
            node,
            Arc::new(store.clone()),
            SupervisionConfig::fast(),
            Arc::new(ImmediateDone),
            None,
        );
        store
            .put(&run_key("ada"), b"{bad".to_vec(), Condition::None)
            .await
            .unwrap();
        let err = sup.runs().await.unwrap_err();
        assert_eq!(err.tag(), "backend", "{err}");

        store
            .put(
                &run_key("ada"),
                serde_json::to_vec(&sample_rec("ada", serde_json::json!({}))).unwrap(),
                Condition::None,
            )
            .await
            .unwrap();
        store
            .put(
                &lease_key("ada").unwrap(),
                b"{bad".to_vec(),
                Condition::None,
            )
            .await
            .unwrap();
        let err = sup.runs().await.unwrap_err();
        assert_eq!(err.tag(), "backend", "{err}");
    }

    /// One driver that takes its time to stop must not cost the other runs
    /// here their leases: the tick goes on while it winds down.
    #[tokio::test]
    async fn a_slow_driver_winding_down_does_not_stall_the_tick() {
        let (_dir, node, store) = test_node("studio", "amd64").await;
        let active = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let dropped = Arc::new(Notify::new());
        let mut cfg = SupervisionConfig::fast();
        cfg.ttl = Duration::from_secs(60);
        let sup = Supervision::new(
            node,
            Arc::new(store.clone()),
            cfg,
            Arc::new(HangDriver {
                active: active.clone(),
                started: started.clone(),
                dropped: dropped.clone(),
            }),
            None,
        );
        let save = async |agent: &str, state: &str| {
            let mut rec = sample_rec(agent, serde_json::json!({}));
            rec.state = state.into();
            let b = serde_json::to_vec(&rec).unwrap();
            store
                .put(&run_key(agent), b, Condition::None)
                .await
                .unwrap();
        };
        let tick = async || {
            tokio::time::timeout(Duration::from_secs(5), sup.inner.tick())
                .await
                .expect("the tick does not wait for a driver")
                .unwrap();
        };
        let wait_start = started.notified();
        tokio::pin!(wait_start);
        wait_start.as_mut().enable();
        save("ada", "running").await;
        tick().await;
        tokio::time::timeout(Duration::from_secs(2), wait_start)
            .await
            .unwrap();

        // Ada's run ended elsewhere; bob's comes after it in the same tick.
        save("ada", "done").await;
        save("bob", "running").await;
        tick().await;
        {
            let live = sup.inner.live.lock().await;
            assert!(!live.contains_key("ada"));
            assert!(live.contains_key("bob"));
        }

        // A run that comes back waits for its old driver to be gone.
        save("ada", "running").await;
        tick().await;
        assert!(!sup.inner.live.lock().await.contains_key("ada"));

        sup.stop().await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while active.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("stopping ends the driver that was winding down too");
    }
}
