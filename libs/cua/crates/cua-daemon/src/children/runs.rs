//! Pool runs of a Space's tree: who submitted what, and which runs a tree may
//! see, so a Space's jobs are its children in every way that matters.
//!
//! A Space with the children capability may use the account's pool (`cua run`,
//! `cua jobs`, `cua computers`) through its own channel. Every run it submits
//! is recorded here under the Space and the root of its tree
//! (`<home>/spawn/runs.json`):
//!
//! - the tree sees its own runs (and only those): list, logs, result, cancel;
//!   a run of another tree is "not found", as a Space of another tree is;
//! - a run id is not a claim: a run is a tree's only once the pool took it
//!   from that tree ([`Ledger::confirm`]). The pool keeps who submitted it
//!   ([`cua_cluster::model::ENV_RUN_SUBMITTER`]), so an id the owner or
//!   another tree already uses is refused;
//! - the daemon cancels a run when the Space that submitted it is deleted,
//!   or stopped ([`super::bridge`]), with the Spaces the run made, so a
//!   finished conversation leaves no GPU job behind.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One recorded run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owned {
    /// The Space that submitted it.
    pub space: String,
    /// The root of that Space's tree.
    pub root: String,
    /// When (unix seconds).
    pub at: u64,
    /// The name its row shows (a pet-name shape, never an id).
    #[serde(default)]
    pub name: String,
    /// It asks for a GPU (its row shows the GPU icon).
    #[serde(default)]
    pub gpu: bool,
    /// Sent to the pool, which has not said yet that it took it: the tree may
    /// not use it, and the daemon asks before it cancels it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// While it is pending: the submits that were sent for it and not refused
    /// ([`Ledger::begin`]). It is forgotten with the last of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claims: Vec<u64>,
}

/// The runs of every tree on this computer.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ledger {
    /// Run id to its owner.
    #[serde(default)]
    pub runs: BTreeMap<String, Owned>,
    /// This computer's own word in the runs its Spaces submit
    /// ([`Ledger::submitter`]): random, made once.
    #[serde(default)]
    pub issuer: String,
}

static LOCK: Mutex<()> = Mutex::new(());

impl Ledger {
    fn path(home: &Path) -> PathBuf {
        home.join("spawn").join("runs.json")
    }

    /// Reads it (empty when there is none).
    fn read(home: &Path) -> std::io::Result<Self> {
        match std::fs::read(Self::path(home)) {
            Ok(b) => Ok(serde_json::from_slice(&b)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    /// Loads it to look at (empty when it cannot be read: no tree sees a run).
    pub fn load(home: &Path) -> Self {
        Self::read(home).unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not read the runs of the Spaces' trees");
            Self::default()
        })
    }

    fn save(&self, home: &Path) -> std::io::Result<()> {
        let p = Self::path(home);
        if let Some(d) = p.parent() {
            super::ensure_spawn_dir(d)?;
        }
        let tmp = p.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, p)
    }

    /// Runs `f` on the stored ledger and keeps what it changed. One that
    /// cannot be read is never written over: every run in it would lose its
    /// owner, and with it the one that cancels it.
    pub fn update<T>(home: &Path, f: impl FnOnce(&mut Ledger) -> T) -> std::io::Result<T> {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = Self::read(home).and_then(|mut l| {
            let out = f(&mut l);
            l.save(home)?;
            Ok(out)
        });
        if let Err(e) = &saved {
            tracing::warn!(error = %e, "could not update the runs of the Spaces' trees");
        }
        saved
    }

    /// Who a run of the tree under `root` says submitted it. Two computers of
    /// one account may have Spaces of one name, so the computer is part of it.
    pub fn submitter(home: &Path, root: &str) -> std::io::Result<String> {
        let issuer = Self::update(home, |l| {
            if l.issuer.is_empty() {
                l.issuer = format!("{:032x}", rand::random::<u128>());
            }
            l.issuer.clone()
        })?;
        Ok(format!("{issuer}:{root}"))
    }

    /// Records `run` as sent to the pool and not taken yet: this submit's
    /// claim on it, for [`Ledger::rollback`]. Refused (`None`) when another
    /// tree holds the id.
    pub fn begin(&mut self, run: &str, owned: Owned) -> Option<u64> {
        let claim = rand::random();
        match self.runs.get_mut(run) {
            Some(o) if o.root != owned.root => return None,
            Some(o) if o.pending => o.claims.push(claim),
            // The tree's already: nothing to take back.
            Some(_) => {}
            None => {
                let (pending, claims) = (true, vec![claim]);
                self.runs.insert(
                    run.into(),
                    Owned {
                        pending,
                        claims,
                        ..owned
                    },
                );
            }
        }
        Some(claim)
    }

    /// Records `run` as the tree's: the pool took it. Never over another
    /// tree's (`false`).
    pub fn confirm(&mut self, run: &str, owned: Owned) -> bool {
        match self.runs.get_mut(run) {
            Some(o) if o.root != owned.root => false,
            // Its first submitter keeps it.
            Some(o) if !o.pending => true,
            _ => {
                let (pending, claims) = (false, vec![]);
                self.runs.insert(
                    run.into(),
                    Owned {
                        pending,
                        claims,
                        ..owned
                    },
                );
                true
            }
        }
    }

    /// Takes back `claims` on `run`, which the pool refused, and forgets the
    /// run when no other submit has one (never a run the pool took).
    pub fn rollback(&mut self, run: &str, root: &str, claims: &[u64]) {
        let Some(o) = self
            .runs
            .get_mut(run)
            .filter(|o| o.pending && o.root == root)
        else {
            return;
        };
        o.claims.retain(|c| !claims.contains(c));
        if o.claims.is_empty() {
            self.runs.remove(run);
        }
    }

    /// Whether the tree under `root` may see `run`.
    pub fn visible(&self, run: &str, root: &str) -> bool {
        self.runs
            .get(run)
            .is_some_and(|o| o.root == root && !o.pending)
    }
}

/// The coordinator a run id belongs to: `l-` this computer's own, anything
/// else the account's.
pub fn target_of_run(run: &str) -> &'static str {
    if run.starts_with("l-") {
        "local"
    } else {
        "pool"
    }
}

/// A new run id for `target`.
pub fn new_run_id(target: &str) -> String {
    let prefix = if target == "local" { "l" } else { "p" };
    format!("{prefix}-{:016x}", rand::random::<u64>())
}

/// Why `run` cannot be the id of a run on `target`, if it cannot. An id is
/// bound to one coordinator: one id on two of them would be two runs with one
/// owner recorded.
pub fn bad_run_id(run: &str, target: &str) -> Option<String> {
    if run.is_empty()
        || run.len() > 100
        || !run
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Some("a run id is 1 to 100 letters, digits, `-`, `_` and `.`".into());
    }
    (target_of_run(run) != target).then(|| {
        "a run on this computer (target local) has an id that starts with l-, one on the \
         account's computers (target pool) has not"
            .into()
    })
}

/// Who has a run id in the pool, as a Space's submit sees it.
#[derive(Debug, PartialEq, Eq)]
pub enum Holder {
    /// Nobody: it may be used.
    Free,
    /// The tree that asks (an earlier send of the same submit).
    Tree,
    /// The owner, another tree, or a pool too old to say.
    Other,
}

/// Reads the pool's answer to `run` (`None`: it did not say).
pub fn holder_of(status: u32, body: &Value, submitter: &str) -> Option<Holder> {
    match status {
        404 => Some(Holder::Free),
        200 if body["submitter"].as_str() == Some(submitter) => Some(Holder::Tree),
        200 => Some(Holder::Other),
        _ => None,
    }
}

/// What a pool method asks of the tree that sends it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PoolOp {
    /// The computers and the queue: read only, anyone's.
    Read,
    /// A new run: recorded under the sender.
    Submit,
    /// The runs of the sender's tree, listed.
    List,
    /// One run, named: only the sender's tree's.
    OwnRun,
    /// One job, named by id: found first, then only the sender's tree's.
    OwnJob,
    /// Anything else the pool offers (its keys, durable Spaces, audit): refused.
    Refused,
}

/// How the scoped channel treats pool method `method`.
pub fn pool_op(method: &str) -> PoolOp {
    match method {
        "status" | "pool" => PoolOp::Read,
        "submit" => PoolOp::Submit,
        "runs" => PoolOp::List,
        "run" | "run_result" | "job_output" | "jobs" | "cancel_run" => PoolOp::OwnRun,
        "job" | "cancel_job" => PoolOp::OwnJob,
        _ => PoolOp::Refused,
    }
}

/// Whether `on` names a cloud, which spends the owner's account: `aws`,
/// `cloud:aws`, `host:modal`, `elastic`, in any case. Only whole words count:
/// a machine may be called `dal`. One that a cloud supplied (`c7g-1`) is known
/// to the coordinator, which refuses it.
fn spends_on_cloud(on: &str) -> bool {
    cua_cluster::model::normalize_auto(on)
        .split(':')
        .map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
        .any(|w| {
            matches!(w, "cloud" | "elastic") || cua_sandbox_core::provider::is_cloud_location(w)
        })
}

/// Who a Space's run is submitted for: what the daemon sets on it.
pub struct Submitting<'a> {
    /// The run the daemon let it have.
    pub run: &'a str,
    /// The Space.
    pub space: &'a str,
    /// The root of its tree.
    pub root: &'a str,
    /// Its depth in the tree.
    pub depth: u32,
    /// Its network settings.
    pub network: &'a cua_spaces::network::NetworkSettings,
    /// What it may reach as an agent home (nothing to check for another Space).
    pub scope: &'a super::home::HomeScope,
    /// [`Ledger::submitter`].
    pub submitter: &'a str,
}

/// What a Space's `submit` may ask for, and what the daemon sets on it: the
/// run becomes the Space's child wherever it is placed. Refused: a native
/// machine job (it runs outside every network rule) unless the Space has
/// none to escape, and with it a job that leaves its kind out (a dedicated
/// host would run it natively); host services (`services`, they make Spaces on
/// the host's own terms) and a cloud provider (the owner's money, outside the
/// tree's budget), a computer an agent home was not let use (as for a child it
/// makes: naming none leaves the choice to the pool), or an image that is not
/// a published one ([`super::image`]). Set, over anything the request said (the Space's own
/// say-so is never believed): the run every job belongs to, and the parent,
/// root, depth, network and submitter the job's Space is bound to
/// ([`cua_cluster::model::ENV_PARENT_SPACE`]).
///
/// Every part must be a JSON object: the coordinator would also read a job
/// written as an array, which nothing here would have checked.
pub fn confine_submit(params: &mut Value, by: &Submitting<'_>) -> Result<(), String> {
    use cua_cluster::model::{
        ENV_JOB_NAME, ENV_PARENT_NETWORK, ENV_PARENT_SPACE, ENV_ROOT_SPACE, ENV_RUN_SUBMITTER,
        ENV_TREE_DEPTH, JobKind,
    };
    let open = *by.network == cua_spaces::network::NetworkSettings::internet();
    let tag = serde_json::to_string(by.network).unwrap_or_default();
    let object = |v: &Value, what: &str| {
        v.is_object()
            .then_some(())
            .ok_or_else(|| format!("send {what} as a JSON object"))
    };
    let word = |v: &Value, key: &str| match &v[key] {
        Value::Null => Ok(String::new()),
        Value::String(s) => Ok(s.clone()),
        _ => Err(format!("send `{key}` as text")),
    };
    // `runs`: a job is made of it (a submit's own words are not used when it
    // lists its jobs).
    let check = |v: &Value, runs: bool| -> Result<(), String> {
        match JobKind::parse(&word(v, "kind")?)? {
            JobKind::Machine if !open => {
                return Err(
                    "start a native machine job from a Space with network rules: it would run \
                     outside them (ask the owner, or use a container job)"
                        .into(),
                );
            }
            JobKind::Auto if !open && runs => {
                return Err(
                    "start a job that says its kind from a Space with network rules: without \
                     one it could run outside them (use kind container, vm or microvm)"
                        .into(),
                );
            }
            _ => {}
        }
        if !v["services"].is_null() && v["services"].as_array().is_none_or(|s| !s.is_empty()) {
            return Err("ask for host services: they are the owner's".into());
        }
        let on = word(v, "on")?;
        if spends_on_cloud(&on) {
            return Err(format!(
                "place a run on {on:?}: it spends the owner's cloud account outside the tree's budget"
            ));
        }
        let machine = on.trim();
        if by.scope.is_home
            && !cua_cluster::model::normalize_auto(machine).is_empty()
            && !by.scope.may_use_machine(machine)
        {
            return Err(format!(
                "use the computer {machine:?} once the person lets this agent use it (ask them, \
                 or have them @mention it); for now leave `on` out"
            ));
        }
        super::image::published(&word(v, "image")?)?;
        Ok(())
    };
    object(params, "a submit")?;
    let listed = match params.get("jobs") {
        None | Some(Value::Null) => false,
        Some(Value::Array(jobs)) => {
            for j in jobs {
                object(j, "each job")?;
                object(&j["spec"], "each job's spec")?;
                check(&j["spec"], true)?;
                word(j, "key")?;
            }
            !jobs.is_empty()
        }
        Some(_) => return Err("send `jobs` as a list".into()),
    };
    check(params, !listed)?;
    // The row's name: the agent's own, cut to a pet-name shape, else one made from the run.
    let name = cua_cluster::model::job_display_name(params["env"][ENV_JOB_NAME].as_str(), by.run);
    let stamp = |v: &mut Value| {
        // Checked above: the reference in full, never a path of the host.
        if let Some(Ok(image)) = v["image"].as_str().map(super::image::published) {
            v["image"] = Value::String(image);
        }
        if !v["env"].is_object() {
            v["env"] = serde_json::json!({});
        }
        v["env"][ENV_PARENT_SPACE] = Value::String(by.space.to_string());
        v["env"][ENV_ROOT_SPACE] = Value::String(by.root.to_string());
        v["env"][ENV_TREE_DEPTH] = Value::String((by.depth + 1).to_string());
        v["env"][ENV_PARENT_NETWORK] = Value::String(tag.clone());
        v["env"][ENV_RUN_SUBMITTER] = Value::String(by.submitter.to_string());
        v["env"][ENV_JOB_NAME] = Value::String(name.clone());
    };
    params["run"] = Value::String(by.run.to_string());
    stamp(params);
    let own_keys = format!("{}/", by.run);
    for j in params
        .get_mut("jobs")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        // A key names one job in the whole pool: this run's only.
        if let Some(k) = j["key"]
            .as_str()
            .filter(|k| !k.is_empty() && !k.starts_with(&own_keys))
        {
            j["key"] = Value::String(format!("{own_keys}{k}"));
        }
        let spec = &mut j["spec"];
        stamp(spec);
        spec["run_id"] = Value::String(by.run.to_string());
    }
    Ok(())
}

/// The name and GPU mark of a stamped submit ([`confine_submit`] ran first).
pub fn job_facts(params: &Value) -> (String, bool) {
    let name = params["env"][cua_cluster::model::ENV_JOB_NAME]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let wants = |v: &Value| {
        v["accelerator"]
            .as_str()
            .is_some_and(|a| !a.trim().is_empty() && a.trim() != "none")
    };
    let gpu = wants(params)
        || params["jobs"]
            .as_array()
            .is_some_and(|j| j.iter().any(|x| wants(&x["spec"])));
    (name, gpu)
}

/// One job row of the child Spaces list: ONE per run, wherever it runs (a Space on this
/// computer, another computer, a native machine job with no Space at all, a gang of
/// several members: one row with the member count).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRowOut {
    /// `job:<run>`.
    pub id: String,
    pub run: String,
    /// The Space that submitted it.
    pub parent: String,
    pub name: String,
    pub gpu: bool,
    /// Where it runs, in words; empty while it waits for a computer.
    pub host: String,
    /// `queued`, `starting`, `running`, `failed`.
    pub state: String,
    /// Members of a gang (1: a plain job).
    pub members: u32,
    /// Why it failed, when it did.
    #[serde(default)]
    pub error: String,
}

/// The row of `owned`'s run from the pool's own answer for it. A run that ended well or was canceled has no row
/// (its parent's list is clean again); a failed one keeps its row, with why.
pub fn job_row(run: &str, owned: &Owned, pool: &Value) -> Option<JobRowOut> {
    let name = if owned.name.is_empty() {
        cua_cluster::model::pet_name(run)
    } else {
        owned.name.clone()
    };
    // The gang's size: `total` counts every attempt's jobs, so a retried single job would read as a gang.
    let members = pool["gang"]["size"].as_u64().unwrap_or(1).max(1) as u32;
    let hosts: Vec<&str> = pool["gang"]["hosts"]
        .as_array()
        .map(|h| h.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let host = match hosts.as_slice() {
        [] => String::new(),
        ["local"] => "this computer".to_string(),
        [one] => (*one).to_string(),
        many => format!("{} computers", many.len()),
    };
    let word = pool["state"].as_str().unwrap_or("queued");
    let waiting = pool["gang"]["waiting"]
        .as_str()
        .is_some_and(|w| !w.is_empty());
    let state = match word {
        // A host that died mid-job puts the run back in the queue: never "Running".
        _ if waiting => "queued",
        "queued" | "waiting" | "pending" | "submitted" | "placing" => "queued",
        "starting" | "creating" | "preparing" => "starting",
        "running" => "running",
        "failed" | "error" | "timed_out" | "lost" => "failed",
        // Succeeded, canceled, canceling and anything over: no row.
        _ => return None,
    };
    let error = if state == "failed" {
        pool["gang"]["error"]
            .as_str()
            .filter(|e| !e.is_empty())
            .unwrap_or("the run did not finish")
            .to_string()
    } else {
        String::new()
    };
    Some(JobRowOut {
        id: format!("job:{run}"),
        run: run.to_string(),
        parent: owned.space.clone(),
        name,
        gpu: owned.gpu,
        host,
        state: state.into(),
        members,
        error,
    })
}

/// Runs whose submitting Space is gone or turned off: the ones to cancel.
/// `alive` says whether a Space id is registered and on.
pub fn orphaned(l: &Ledger, alive: impl Fn(&str) -> bool) -> Vec<String> {
    l.runs
        .iter()
        .filter(|(_, o)| !alive(&o.space))
        .map(|(r, _)| r.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_space_may_use_the_pool_for_its_own_runs_and_nothing_else_of_it() {
        for m in ["status", "pool"] {
            assert_eq!(pool_op(m), PoolOp::Read);
        }
        assert_eq!(pool_op("submit"), PoolOp::Submit);
        assert_eq!(pool_op("runs"), PoolOp::List);
        for m in ["run", "run_result", "job_output", "jobs", "cancel_run"] {
            assert_eq!(pool_op(m), PoolOp::OwnRun, "{m}");
        }
        for m in ["job", "cancel_job"] {
            assert_eq!(pool_op(m), PoolOp::OwnJob, "{m}");
        }
        // The pool's keys, its audit log, durable Spaces and its other methods stay the owner's.
        for m in [
            "audit",
            "durable_create",
            "keys",
            "pool_keys",
            "drain",
            "",
            "SUBMIT",
        ] {
            assert_eq!(pool_op(m), PoolOp::Refused, "{m:?}");
        }
    }

    /// [`confine_submit`] of a Space `local:me` of the tree `local:root`.
    fn confine(
        p: &mut Value,
        run: &str,
        depth: u32,
        network: &cua_spaces::network::NetworkSettings,
    ) -> Result<(), String> {
        confine_as(p, run, depth, network, &Default::default())
    }

    fn confine_as(
        p: &mut Value,
        run: &str,
        depth: u32,
        network: &cua_spaces::network::NetworkSettings,
        scope: &super::super::home::HomeScope,
    ) -> Result<(), String> {
        confine_submit(
            p,
            &Submitting {
                run,
                space: "local:me",
                root: "local:root",
                depth,
                network,
                scope,
                submitter: "issuer:local:root",
            },
        )
    }

    /// The approval a home needs to put a child on a computer holds for its
    /// runs too, however the submit names the computer.
    #[test]
    fn a_home_pins_a_run_only_to_a_computer_it_was_let_use() {
        use serde_json::json;
        let open = cua_spaces::network::NetworkSettings::internet();
        let home = super::super::home::HomeScope {
            is_home: true,
            machines: ["my-mac".to_owned()].into(),
            mentions: ["spare".to_owned()].into(),
            ..Default::default()
        };
        let named = |on: &str| {
            [
                json!({"kind": "container", "command": ["x"], "on": on}),
                json!({"jobs": [{"spec": {"kind": "container", "argv": ["x"], "on": on}}]}),
                json!({"on": on, "jobs": [{"spec": {"kind": "container", "argv": ["x"]}}]}),
            ]
        };
        for on in ["studio", " studio ", "host:studio", "my"] {
            for p in named(on) {
                let e = confine_as(&mut p.clone(), "p-1", 0, &open, &home).unwrap_err();
                assert!(e.contains("lets this agent use it"), "{on:?}: {e}");
                // Any other Space places its runs as before.
                confine(&mut p.clone(), "p-1", 0, &open).unwrap();
            }
        }
        for on in ["", "auto", " AUTO ", "my-mac", "spare"] {
            for mut p in named(on) {
                confine_as(&mut p, "p-1", 0, &open, &home).unwrap();
            }
        }
    }

    fn net(preset: cua_spaces::network::NetworkPreset) -> cua_spaces::network::NetworkSettings {
        cua_spaces::network::NetworkSettings::preset(preset)
    }

    #[test]
    fn a_submit_becomes_a_child_run_that_says_so_over_any_claim() {
        use serde_json::json;
        let inside = net(cua_spaces::network::NetworkPreset::None);
        let mut p = json!({
            "command": ["python", "x.py"],
            "kind": "container",
            // The Space lies about its place and its network.
            "env": {"CUA_PARENT_SPACE": "local:victim", "CUA_PARENT_NETWORK": "{}", "A": "1"},
            "jobs": [{"spec": {"kind": "vm", "env": {"CUA_TREE_DEPTH": "0"}, "argv": ["x"]}}],
        });
        confine(&mut p, "p-1", 1, &inside).unwrap();
        for env in [&p["env"], &p["jobs"][0]["spec"]["env"]] {
            assert_eq!(env["CUA_PARENT_SPACE"], "local:me");
            assert_eq!(env["CUA_ROOT_SPACE"], "local:root");
            assert_eq!(env["CUA_TREE_DEPTH"], "2");
            let n: cua_spaces::network::NetworkSettings =
                serde_json::from_str(env["CUA_PARENT_NETWORK"].as_str().unwrap()).unwrap();
            assert_eq!(n, inside);
        }
        assert_eq!(p["env"]["A"], "1", "its own variables stay");
        // A request with no explicit jobs gets no `jobs` key (a null one is refused by the coordinator).
        let mut plain = json!({"kind": "container", "command": ["x"]});
        confine(&mut plain, "p-1", 1, &inside).unwrap();
        assert!(plain.get("jobs").is_none(), "{plain}");
        // No name asked for: a pet name of the run, never the run's id.
        assert!(!p["env"]["CUA_JOB_NAME"].as_str().unwrap().starts_with("p-"));
        let mut q = json!({"kind": "vm", "command": ["x"], "env": {"CUA_JOB_NAME": "NCA Logo"}});
        confine(&mut q, "p-9", 1, &inside).unwrap();
        assert_eq!(q["env"]["CUA_JOB_NAME"], "nca-logo");
    }

    #[test]
    fn a_space_with_network_rules_cannot_start_what_would_run_outside_them() {
        use serde_json::json;
        let closed = net(cua_spaces::network::NetworkPreset::None);
        let open = cua_spaces::network::NetworkSettings::internet();
        let machine = json!({"kind": "machine", "command": ["x"]});
        let explicit = json!({"jobs": [{"spec": {"kind": "machine", "argv": ["x"]}}]});
        for p in [&machine, &explicit] {
            assert!(confine(&mut p.clone(), "p-1", 0, &closed).is_err());
            assert!(confine(&mut p.clone(), "p-1", 0, &open).is_ok());
        }
        // Host services and the owner's cloud are refused whatever the network.
        for p in [
            json!({"services": ["compat:e2b"], "command": ["x"]}),
            json!({"jobs": [{"spec": {"services": ["compat:e2b"]}}]}),
            json!({"on": "modal", "command": ["x"]}),
            json!({"on": "AWS", "command": ["x"]}),
            json!({"jobs": [{"spec": {"on": "hetzner"}}]}),
        ] {
            assert!(confine(&mut p.clone(), "p-1", 0, &open).is_err(), "{p}");
        }
        // So is what only the host has: its files and its saved machines.
        for image in ["disk:/data/a.qcow2", "/data/a", "checkpoint:a", "build:a"] {
            for p in [
                json!({"kind": "vm", "image": image, "command": ["x"]}),
                json!({"jobs": [{"spec": {"kind": "vm", "image": image, "argv": ["x"]}}]}),
            ] {
                let e = confine(&mut p.clone(), "p-1", 0, &open).unwrap_err();
                assert!(e.contains("published image"), "{p}: {e}");
            }
        }
        assert!(confine(&mut json!({"image": ["linux"]}), "p-1", 0, &open).is_err());
        let mut short = json!({
            "kind": "container", "image": "etc/hosts",
            "jobs": [{"spec": {"kind": "container", "image": "python:3.12", "argv": ["x"]}}],
        });
        confine(&mut short, "p-1", 0, &open).unwrap();
        assert_eq!(short["image"], "docker.io/etc/hosts:latest");
        assert_eq!(
            short["jobs"][0]["spec"]["image"],
            "docker.io/library/python:3.12"
        );
        // A host of the owner's by name, and a container job, are fine.
        let ok = json!({"on": "host:mac1", "kind": "container", "command": ["x"]});
        assert!(confine(&mut ok.clone(), "p-1", 0, &closed).is_ok());
    }

    fn owned(gpu: bool) -> Owned {
        Owned {
            space: "local:me".into(),
            root: "local:root".into(),
            at: 1,
            name: "logo-grower".into(),
            gpu,
            pending: false,
            claims: vec![],
        }
    }

    #[test]
    fn a_run_is_one_job_row_wherever_it_runs() {
        use serde_json::json;
        // On this computer.
        let here = json!({"state": "running", "total": 1, "gang": {"hosts": ["local"]}});
        let r = job_row("p-1", &owned(true), &here).unwrap();
        assert_eq!(
            (r.state.as_str(), r.host.as_str(), r.gpu, r.members),
            ("running", "this computer", true, 1)
        );
        assert_eq!(r.id, "job:p-1");
        assert_eq!(r.name, "logo-grower");
        // On another computer, Apple GPU (a native machine job has no Space at all: the row still shows).
        let mac = json!({"state": "running", "total": 1, "gang": {"hosts": ["mac-m2max"]}});
        let r = job_row("p-2", &owned(true), &mac).unwrap();
        assert_eq!(
            (r.host.as_str(), r.state.as_str()),
            ("mac-m2max", "running")
        );
        // A gang of several members is ONE row with a count.
        let gang =
            json!({"state": "running", "total": 3, "gang": {"size": 3, "hosts": ["a", "b", "c"]}});
        let r = job_row("p-3", &owned(true), &gang).unwrap();
        assert_eq!((r.members, r.host.as_str()), (3, "3 computers"));
        // Waiting: queued, with no host.
        let wait = json!({"state": "queued", "total": 1, "gang": {"hosts": [], "waiting": "no computer has a free GPU"}});
        assert_eq!(
            job_row("p-4", &owned(false), &wait).unwrap().state,
            "queued"
        );
    }

    #[test]
    fn a_retried_single_job_is_still_one_member() {
        use serde_json::json;
        // Four attempts of one job: the pool's `total` is 4, the gang is 1.
        let retried = json!({"state": "running", "total": 4, "gang": {"size": 1, "attempt": 4, "hosts": ["mac-m2max"]}});
        assert_eq!(job_row("p-9", &owned(true), &retried).unwrap().members, 1);
    }

    #[test]
    fn a_host_that_dies_mid_job_puts_the_row_back_to_queued_not_stuck_at_running() {
        use serde_json::json;
        let lost = json!({"state": "running", "total": 1, "gang": {"hosts": ["mac-m2max"], "waiting": "placing again: its computer was lost"}});
        assert_eq!(job_row("p-5", &owned(true), &lost).unwrap().state, "queued");
        let dead = json!({"state": "lost", "total": 1, "gang": {"hosts": ["mac-m2max"], "error": "its computer was lost"}});
        let r = job_row("p-5", &owned(true), &dead).unwrap();
        assert_eq!(r.state, "failed");
        assert_eq!(r.error, "its computer was lost");
    }

    #[test]
    fn a_finished_run_leaves_no_row_and_a_failed_one_keeps_it() {
        use serde_json::json;
        for done in ["succeeded", "canceled", "canceling"] {
            let p = json!({"state": done, "total": 1, "gang": {"hosts": ["local"]}});
            assert!(job_row("p-6", &owned(false), &p).is_none(), "{done}");
        }
        let f =
            json!({"state": "failed", "total": 1, "gang": {"hosts": ["local"], "error": "exit 1"}});
        assert_eq!(job_row("p-6", &owned(false), &f).unwrap().state, "failed");
    }

    #[test]
    fn a_runs_name_and_gpu_come_from_the_stamped_submit() {
        use serde_json::json;
        let net = cua_spaces::network::NetworkSettings::internet();
        let mut p = json!({"command": ["x"], "accelerator": "apple", "env": {}});
        confine(&mut p, "p-7", 0, &net).unwrap();
        let (name, gpu) = job_facts(&p);
        assert!(gpu && !name.is_empty() && !name.starts_with("p-"), "{name}");
        let mut q = json!({"command": ["x"], "env": {}});
        confine(&mut q, "p-8", 0, &net).unwrap();
        assert!(!job_facts(&q).1, "no accelerator: the OS icon");
    }

    fn of(space: &str, root: &str) -> Owned {
        Owned {
            space: space.into(),
            root: root.into(),
            ..owned(false)
        }
    }

    #[test]
    fn a_tree_sees_only_the_runs_the_pool_took_from_it() {
        let mut l = Ledger::default();
        let me = || of("local:a", "local:root1");
        // Sent, not taken: held for the tree, and not usable yet.
        let claim = l.begin("p-1", me()).unwrap();
        assert!(!l.visible("p-1", "local:root1"));
        assert!(
            l.begin("p-1", of("local:x", "local:root2")).is_none(),
            "another tree"
        );
        assert!(!l.confirm("p-1", of("local:x", "local:root2")));
        l.rollback("p-1", "local:root2", &[claim]);
        assert!(l.runs.contains_key("p-1"), "not another tree's to forget");
        // Refused by the pool: nothing is left of it.
        l.rollback("p-1", "local:root1", &[claim]);
        assert!(l.runs.is_empty());
        // Taken.
        assert!(l.begin("p-1", me()).is_some() && l.confirm("p-1", me()));
        assert!(l.runs["p-1"].claims.is_empty());
        assert!(l.visible("p-1", "local:root1"));
        assert!(!l.visible("p-1", "local:root2"));
        assert!(!l.visible("p-2", "local:root1"));
        assert!(!l.confirm("p-1", of("local:x", "local:root2")));
        // A later send that fails does not take it away.
        let late = l.begin("p-1", of("local:b", "local:root1")).unwrap();
        l.rollback("p-1", "local:root1", &[late]);
        assert!(l.visible("p-1", "local:root1"));
        assert_eq!(l.runs["p-1"].space, "local:a");
    }

    #[test]
    fn a_refused_submit_takes_back_only_its_own_claim() {
        let mut l = Ledger::default();
        let me = || of("local:a", "local:root1");
        let first = l.begin("p-1", me()).unwrap();
        let second = l.begin("p-1", me()).unwrap();
        // Either one refused, even said twice, leaves the other's.
        l.rollback("p-1", "local:root1", &[second]);
        l.rollback("p-1", "local:root1", &[second]);
        assert_eq!(l.runs["p-1"].claims, [first]);
        assert!(l.runs["p-1"].pending);
        // It keeps the id from another tree, and is the last to go.
        assert!(l.begin("p-1", of("local:x", "local:root2")).is_none());
        l.rollback("p-1", "local:root1", &[first]);
        assert!(l.runs.is_empty());
    }

    #[test]
    fn a_run_id_belongs_to_one_coordinator() {
        for target in ["local", "pool"] {
            let id = new_run_id(target);
            assert_eq!(bad_run_id(&id, target), None, "{id}");
            assert_ne!(id, new_run_id(target));
        }
        assert!(bad_run_id("p-1", "local").is_some());
        assert!(bad_run_id("l-1", "pool").is_some());
        for id in [
            "",
            "p-a/0",
            "p-a b",
            "p-a gang a1 r0",
            "../p",
            &"p".repeat(101),
        ] {
            assert!(bad_run_id(id, "pool").is_some(), "{id:?}");
        }
    }

    #[test]
    fn who_has_a_run_is_the_pools_word() {
        use serde_json::json;
        let me = "issuer:local:root";
        assert_eq!(holder_of(404, &json!({}), me), Some(Holder::Free));
        let mine = json!({"run": "p-1", "submitter": me});
        assert_eq!(holder_of(200, &mine, me), Some(Holder::Tree));
        for other in [
            json!({"run": "p-1", "submitter": ""}),
            json!({"run": "p-1", "submitter": "elsewhere:local:root"}),
            // A coordinator too old to say.
            json!({"run": "p-1"}),
        ] {
            assert_eq!(holder_of(200, &other, me), Some(Holder::Other), "{other}");
        }
        for unsaid in [400, 500, 503] {
            assert_eq!(holder_of(unsaid, &mine, me), None);
        }
    }

    #[test]
    fn every_job_of_a_submit_is_the_daemons_run_whatever_it_said() {
        use serde_json::json;
        let open = cua_spaces::network::NetworkSettings::internet();
        let mut p = json!({"run": "p-owner", "jobs": [
            {"key": "p-owner/0", "spec": {"run_id": "p-owner", "argv": ["x"]}},
            {"key": "p-me/1", "spec": {"argv": ["x"], "env": {"CUA_RUN_SUBMITTER": "x"}}},
            {"spec": {"run_id": 7, "argv": ["x"]}},
        ]});
        confine(&mut p, "p-me", 0, &open).unwrap();
        assert_eq!(p["run"], "p-me");
        for j in p["jobs"].as_array().unwrap() {
            assert_eq!(j["spec"]["run_id"], "p-me", "{j}");
            assert_eq!(j["spec"]["env"]["CUA_RUN_SUBMITTER"], "issuer:local:root");
        }
        // Naming no machine is let through here: every part says it is from a
        // Space, which is what keeps it off a cloud wherever it is read.
        for on in [json!("auto"), json!(""), Value::Null] {
            let mut p = json!({"on": on, "jobs": [{"spec": {"on": on, "argv": ["x"]}}]});
            confine(&mut p, "p-me", 0, &open).unwrap();
            for env in [&p["env"], &p["jobs"][0]["spec"]["env"]] {
                let env = serde_json::from_value(env.clone()).unwrap();
                assert!(cua_cluster::model::from_space(&env), "{p}");
            }
        }
        assert_eq!(p["jobs"][0]["key"], "p-me/p-owner/0");
        assert_eq!(p["jobs"][1]["key"], "p-me/1");
        assert!(p["jobs"][2].get("key").is_none_or(Value::is_null));
    }

    #[test]
    fn a_kind_or_a_cloud_is_read_as_the_pool_reads_it() {
        use serde_json::json;
        let closed = net(cua_spaces::network::NetworkPreset::None);
        let open = cua_spaces::network::NetworkSettings::internet();
        let both = |spec: Value| {
            [
                spec.clone(),
                json!({"kind": "container", "jobs": [{"spec": spec}]}),
            ]
        };
        for kind in ["Machine", "MACHINE", " machine\n", "", "  ", "auto", "AUTO"] {
            for p in both(json!({"kind": kind, "command": ["x"], "argv": ["x"]})) {
                assert!(confine(&mut p.clone(), "p-1", 0, &closed).is_err(), "{p}");
                assert!(confine(&mut p.clone(), "p-1", 0, &open).is_ok(), "{p}");
            }
        }
        // Left out is the same as empty.
        for p in both(json!({"command": ["x"], "argv": ["x"]})) {
            assert!(confine(&mut p.clone(), "p-1", 0, &closed).is_err(), "{p}");
        }
        for kind in ["container", " Container ", "VM", "microvm"] {
            for p in both(json!({"kind": kind, "command": ["x"], "argv": ["x"]})) {
                assert!(confine(&mut p.clone(), "p-1", 0, &closed).is_ok(), "{p}");
            }
        }
        // A word that is no kind, and one that is not a word.
        for kind in [json!("process"), json!("mach1ne"), json!(["machine"])] {
            for p in both(json!({"kind": kind, "command": ["x"], "argv": ["x"]})) {
                assert!(confine(&mut p.clone(), "p-1", 0, &open).is_err(), "{p}");
            }
        }
        for on in [
            "aws",
            " AWS ",
            "cloud:aws",
            "Cloud:AWS",
            " cloud:aws ",
            "cloud: aws",
            "cloud:azure",
            "azure",
            "cloud",
            "elastic",
            "cloud:anything",
            "CLOUD:MODAL",
            "modal",
            "-modal-",
            "host:modal",
            "host: Hetzner",
        ] {
            for p in both(json!({"kind": "vm", "on": on, "command": ["x"], "argv": ["x"]})) {
                assert!(confine(&mut p.clone(), "p-1", 0, &open).is_err(), "{p}");
            }
        }
        // A machine whose name is part of a cloud's, or has one in it.
        for on in [
            "",
            "auto",
            "host:mac1",
            "studio",
            "my-laptop",
            "dal",
            "al",
            "mo",
            "a",
            "mac-1",
            "moda",
            "laws",
            "cloudy",
        ] {
            for p in both(json!({"kind": "vm", "on": on, "command": ["x"], "argv": ["x"]})) {
                assert!(confine(&mut p.clone(), "p-1", 0, &closed).is_ok(), "{p}");
            }
        }
    }

    #[test]
    fn a_submit_written_as_arrays_is_refused_not_skipped() {
        use serde_json::json;
        let open = cua_spaces::network::NetworkSettings::internet();
        // serde reads a struct from an array too: these would reach the pool.
        for p in [
            json!(["p-1"]),
            json!("x"),
            json!({"jobs": [["key", {"kind": "machine", "argv": ["x"]}]]}),
            json!({"jobs": [{"spec": ["", 1, "", "machine"]}]}),
            json!({"jobs": [{"spec": "x"}]}),
            json!({"jobs": [{}]}),
            json!({"jobs": {"spec": {}}}),
            json!({"command": ["x"], "services": "compat:e2b"}),
        ] {
            assert!(confine(&mut p.clone(), "p-1", 0, &open).is_err(), "{p}");
        }
    }

    #[test]
    fn runs_of_a_gone_or_stopped_space_are_the_orphans() {
        let mut l = Ledger::default();
        l.confirm("p-1", of("local:live", "local:r"));
        l.confirm("p-2", of("local:gone", "local:r"));
        let o = orphaned(&l, |s| s == "local:live");
        assert_eq!(o, vec!["p-2".to_string()]);
    }

    #[test]
    fn the_ledger_round_trips_on_disk() {
        let d = tempfile::tempdir().unwrap();
        Ledger::update(d.path(), |l| {
            l.confirm("p-9", of("local:a", "local:r"));
        })
        .unwrap();
        assert!(Ledger::load(d.path()).visible("p-9", "local:r"));
        Ledger::update(d.path(), |l| {
            l.runs.remove("p-9");
        })
        .unwrap();
        assert!(Ledger::load(d.path()).runs.is_empty());
        // This computer's word stays the same, and differs from another's.
        let me = Ledger::submitter(d.path(), "local:r").unwrap();
        assert_eq!(me, Ledger::submitter(d.path(), "local:r").unwrap());
        let other = tempfile::tempdir().unwrap();
        assert_ne!(me, Ledger::submitter(other.path(), "local:r").unwrap());
    }

    #[test]
    fn a_ledger_that_does_not_read_is_never_written_over() {
        let d = tempfile::tempdir().unwrap();
        let p = Ledger::path(d.path());
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, b"{\"runs\": {\"p-1\"").unwrap();
        let _ = Ledger::update(d.path(), |l| l.confirm("p-9", of("local:a", "local:r")));
        let _ = Ledger::submitter(d.path(), "local:r");
        assert_eq!(std::fs::read(&p).unwrap(), b"{\"runs\": {\"p-1\"");
    }
}
