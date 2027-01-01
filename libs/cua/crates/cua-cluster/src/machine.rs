//! `kind = "machine"`: a dedicated host's own Space. A machine set up as
//! dedicated (`cua host setup --dedicated`, which `cua cloud add aws` passes; a
//! cloud instance that exists only for this work) offers itself: its job
//! members run through its own cua-spacesd, like a command in any Space,
//! with the host's GPU and drivers as they are. The instance is the
//! isolation boundary; a user's own computer is never dedicated (its
//! members run in macOS VMs or containers).
//!
//! On a long-lived dedicated host, runs stay apart from each other: when
//! the host runs as root on Linux, each run gets its own user
//! (`cuaj-<hash of the run>`), which owns the run's work and data
//! directories (under `/var/lib/cua-jobs`, which other users can pass
//! through but not list); when an attempt ends, its user's processes are
//! killed, its files in `/tmp`, `/var/tmp` and `/dev/shm` removed, the
//! run's data given back to root (so whoever gets that user id next cannot
//! read it) and the user deleted, and the work directory goes. The same
//! happens after a crash, from the attempt's [`run_user::RECORD`]. What stays
//! on purpose: the run's data directory (checkpoints, for its next attempt,
//! whose new user gets it back), and the uv and Hugging Face caches every
//! run on the host shares (so a second run does not download the same
//! Python packages and models again).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use cua_spacesd_client::SpacesdClient;
use tokio_util::sync::CancellationToken;

use crate::jobdir::{self, JobDirs};
use crate::member::{self, GuestPaths, MemberCommand};
use crate::model::{JobSpec, KIND_MACHINE};
use crate::node::{ExecEnd, ExecOutcome, JobExecutor, Offers};
use crate::peers::{MemberNet, PeerRouter, route_member};

/// How to reach this host's own cua-spacesd.
#[derive(Clone, PartialEq, Eq)]
pub struct HostSpacesd {
    /// Its URL (`http://127.0.0.1:3211`).
    pub url: String,
    /// Its token.
    pub token: String,
}

impl std::fmt::Debug for HostSpacesd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostSpacesd")
            .field("url", &self.url)
            .field("token", &"<redacted>")
            .finish()
    }
}

type SpacesdFn = Arc<dyn Fn() -> Result<HostSpacesd, String> + Send + Sync>;

/// Where a dedicated host keeps its members' directories when each run
/// gets its own user.
pub const ISOLATED_ROOT: &str = "/var/lib/cua-jobs";

/// What a member's host services (`JobSpec::services`) give it when it
/// runs in this host's own Space: the host's runner started them (the
/// member reaches their loopback ports directly, it runs on this host).
#[derive(Clone, Debug, Default)]
pub struct MemberExtras {
    /// Environment for its command (`{work}`: its work directory).
    pub env: std::collections::BTreeMap<String, String>,
    /// Files written into its work directory (relative paths) before it
    /// starts.
    pub files: Vec<(String, Vec<u8>)>,
}

/// Runs job members in this host's own Space.
#[derive(Clone)]
pub struct MachineExecutor {
    dirs: JobDirs,
    spacesd: SpacesdFn,
    router: Option<Arc<dyn PeerRouter>>,
    /// A user per run (Linux, as root).
    per_run_users: bool,
    /// Members running per run user: a user goes when its run's last
    /// member here ends. Held while a user is ended, so a member of the same
    /// run that starts then waits and gets a new one.
    users: Users,
}

type Users = Arc<std::sync::Mutex<std::collections::HashMap<String, usize>>>;

fn lock_users(
    users: &Users,
) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, usize>> {
    users.lock().unwrap_or_else(|e| e.into_inner())
}

/// One running member of a run, in the count of its run's user. Dropped
/// without [`Counted::end`] (the member's task failed) it only leaves the
/// count: crash recovery then ends the user.
struct Counted {
    users: Users,
    user: String,
}

impl Counted {
    /// Counts a member in (blocking: waits for a user that is being ended).
    fn new(users: Users, user: String) -> Self {
        *lock_users(&users).entry(user.clone()).or_default() += 1;
        Self { users, user }
    }

    /// Takes the member off; the last one's user is ended with it, and
    /// `data`, its run's data, becomes root's again.
    fn end(mut self, data: &std::path::Path) {
        let user = std::mem::take(&mut self.user);
        let mut g = lock_users(&self.users);
        if leave(&mut g, &user) {
            run_user::scrub(&user, Some(data));
        }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        if !self.user.is_empty() {
            leave(&mut lock_users(&self.users), &self.user);
        }
    }
}

/// Takes one member of `user`'s run off; whether it was the last.
fn leave(users: &mut std::collections::HashMap<String, usize>, user: &str) -> bool {
    let left = users.get(user).map_or(0, |n| n.saturating_sub(1));
    if left == 0 {
        users.remove(user);
    } else {
        users.insert(user.to_string(), left);
    }
    left == 0
}

impl std::fmt::Debug for MachineExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineExecutor")
            .field("dirs", &self.dirs)
            .field("per_run_users", &self.per_run_users)
            .finish()
    }
}

/// Whether this process can give each run its own user (Linux, as root).
pub fn can_isolate_runs() -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

impl MachineExecutor {
    /// Members in this host's own Space under the cua home `home`, through
    /// the cua-spacesd `spacesd` says (asked at each start), with the pinned
    /// `uv` first on their `PATH` (installed into the members' tools
    /// directory on first use). As root on Linux each run gets its own
    /// user, and the members' directories move to [`ISOLATED_ROOT`] (the
    /// cua home is root's own).
    pub fn new(
        home: impl Into<PathBuf>,
        spacesd: impl Fn() -> Result<HostSpacesd, String> + Send + Sync + 'static,
    ) -> Self {
        let per_run_users = can_isolate_runs();
        let dirs = if per_run_users {
            JobDirs::for_other_users(ISOLATED_ROOT)
        } else {
            JobDirs::new(home)
        };
        Self {
            dirs,
            spacesd: Arc::new(spacesd),
            router: None,
            per_run_users,
            users: Arc::default(),
        }
    }

    /// Routes gang members' peers through `router` before they start.
    pub fn with_peer_router(mut self, router: Arc<dyn PeerRouter>) -> Self {
        self.router = Some(router);
        self
    }

    /// The members' directories.
    pub fn dirs(&self) -> &JobDirs {
        &self.dirs
    }

    /// Whether each run gets its own user here.
    pub fn per_run_users(&self) -> bool {
        self.per_run_users
    }

    async fn client(&self) -> Result<SpacesdClient, String> {
        let at = (self.spacesd)()?;
        SpacesdClient::connect_url(&at.url, Some(at.token))
            .await
            .map_err(|e| format!("this computer's cua-spacesd at {}: {e}", at.url))
    }

    async fn run_inner(
        &self,
        job: &JobSpec,
        space: &str,
        cancel: &CancellationToken,
        out: &mut ExecOutcome,
        extras: Option<MemberExtras>,
    ) -> Result<ExecEnd, String> {
        // This computer itself is its owner's.
        if let Some(why) = crate::model::shared_refusal(job) {
            return Err(why);
        }
        // A member that asks for host services runs only with them: never
        // without (its credentials and endpoints would be missing).
        if !job.services.is_empty() && extras.is_none() {
            return Err(format!(
                "this computer started none of the job services the member needs ({})",
                job.services.join(", ")
            ));
        }
        let extras = extras.unwrap_or_default();
        let files = extras.files;
        if let Some((bad, _)) = files
            .iter()
            .find(|(rel, _)| !crate::beneath::is_inside(rel))
        {
            return Err(format!("a job service wrote a bad path: {bad}"));
        }
        let t0 = Instant::now();
        let dirs = self.dirs.clone();
        let isolate = self.per_run_users;
        let j = job.clone();
        let user = tokio::task::spawn_blocking(move || -> Result<Option<String>, String> {
            dirs.prepare(&j, isolate)?;
            let work = dirs.work_dir(&j.job_id, j.attempt);
            for (rel, data) in &files {
                dirs.write_work_file(&j.job_id, j.attempt, rel, data)?;
            }
            if !isolate {
                return Ok(None);
            }
            let user = run_user::name(jobdir::run_of(&j));
            let data = dirs.run_data_dir(jobdir::run_of(&j));
            // First: a host that restarts at any point after this finds whose
            // the attempt was, and what that user owned.
            run_user::record(
                &dirs.attempt_dir(&j.job_id, j.attempt),
                &user,
                &jobdir::run_dir_name(jobdir::run_of(&j)),
            )?;
            run_user::ensure(&user, &work)?;
            run_user::own(&user, &[&work, &data])?;
            Ok(Some(user))
        })
        .await
        .map_err(|e| e.to_string())??;
        let client = self.client().await?;
        let target = cua_host::uv::uv_target()
            .ok_or_else(|| format!("no uv is pinned for {}", std::env::consts::OS))?;
        let tools = self.dirs.tools_dir(target);
        cua_host::uv::ensure_uv_in(&tools, target)
            .await
            .map_err(|e| format!("uv for this computer's members: {e}"))?;
        let routed = route_member(self.router.as_deref(), job, MemberNet::machine()).await?;
        if let Some(r) = &routed {
            member::note_routes(&self.dirs, job, r);
        }
        let work = self.dirs.work_dir(&job.job_id, job.attempt);
        let guest = GuestPaths {
            work: work.display().to_string(),
            data: self
                .dirs
                .run_data_dir(jobdir::run_of(job))
                .display()
                .to_string(),
            cache: self.dirs.cache_dir().display().to_string(),
            tools: tools.display().to_string(),
            path: std::env::var("PATH").unwrap_or_else(|_| member::LINUX_PATH.into()),
            python_installs: None,
        };
        let mut env = member::member_env(job, &guest, KIND_MACHINE, routed.as_ref());
        // The cache and its environments are on the same file system here.
        env.remove("UV_LINK_MODE");
        for (k, v) in &extras.env {
            env.insert(k.clone(), v.replace("{work}", &guest.work));
        }
        if let Some(u) = &user {
            env.insert("HOME".into(), guest.work.clone());
            env.insert("USER".into(), u.clone());
            env.insert("LOGNAME".into(), u.clone());
        }
        out.create_ms = t0.elapsed().as_millis() as u32;
        let t1 = Instant::now();
        let end = member::run(
            MemberCommand {
                client: &client,
                job,
                dirs: &self.dirs,
                env,
                cwd: guest.work.clone(),
                user: user.clone(),
                open_files: user.is_some(),
                as_root: false,
            },
            space,
            cancel,
        )
        .await;
        drop(routed);
        out.run_ms = t1.elapsed().as_millis() as u32;
        if !job.result_path.is_empty() && matches!(end, ExecEnd::Exited(_)) {
            match member::read_result(&self.dirs, job) {
                Ok(r) => out.result = r,
                Err(e) => out.result_error = Some(e),
            }
        }
        Ok(end)
    }

    fn end_attempt(&self, job: &JobSpec, member: Option<Counted>) {
        // Another member of the same run may still run here as its user.
        if let Some(member) = member {
            member.end(&self.dirs.run_data_dir(jobdir::run_of(job)));
        }
        self.dirs.finish(job);
    }
}

impl MachineExecutor {
    /// [`JobExecutor::run`] with what the member's host services give it
    /// (`None`: it asked for none; one that did is refused).
    pub async fn run_with(
        &self,
        job: &JobSpec,
        space: &str,
        cancel: CancellationToken,
        extras: Option<MemberExtras>,
    ) -> ExecOutcome {
        let mut out = ExecOutcome::ended(ExecEnd::Exited(0));
        let t0 = Instant::now();
        // Counted before anything can refuse the member: `end_attempt` takes
        // exactly this one off again, never another member's.
        let member = if self.per_run_users {
            let (users, user) = (self.users.clone(), run_user::name(jobdir::run_of(job)));
            match tokio::task::spawn_blocking(move || Counted::new(users, user)).await {
                Ok(member) => Some(member),
                Err(e) => {
                    out.end = ExecEnd::Error(format!("the member did not start: {e}"));
                    return out;
                }
            }
        } else {
            None
        };
        out.end = match self.run_inner(job, space, &cancel, &mut out, extras).await {
            Ok(end) => end,
            Err(e) => {
                jobdir::append(
                    &self.dirs.output_log(&job.job_id, job.attempt),
                    format!("cua: {e}\n").as_bytes(),
                );
                if out.create_ms == 0 {
                    out.create_ms = t0.elapsed().as_millis() as u32;
                }
                ExecEnd::Error(format!("the member did not start: {e}"))
            }
        };
        // The runner keeps the tail: read a little more than it keeps so
        // it can say whether it cut.
        let max = (job.max_output_bytes as usize).saturating_mul(2).max(1);
        out.stdout = self.dirs.output_tail(&job.job_id, job.attempt, max);
        let t2 = Instant::now();
        let me = self.clone();
        let j = job.clone();
        let _ = tokio::task::spawn_blocking(move || me.end_attempt(&j, member)).await;
        out.delete_ms = t2.elapsed().as_millis() as u32;
        out
    }
}

#[async_trait]
impl JobExecutor for MachineExecutor {
    async fn run(&self, job: &JobSpec, space: &str, cancel: CancellationToken) -> ExecOutcome {
        self.run_with(job, space, cancel, None).await
    }

    async fn remove_space(&self, space: &str) {
        if !crate::model::is_job_space(space) {
            return;
        }
        // A member a crash left: stop what still runs of it.
        let attempt = self.dirs.jobs_dir().join(space);
        if !attempt.is_dir() {
            return;
        }
        if let Ok(client) = self.client().await {
            let _ = client
                .signal_group(
                    cua_spacesd_client::ProcessRef::Tag(member::tag_of(space)),
                    cua_spacesd_client::pb::Signal::Kill,
                )
                .await;
        }
        if let Some((user, data)) = run_user::recorded(&attempt) {
            let data = data.map(|name| self.dirs.data_root().join(name));
            let users = self.users.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let g = lock_users(&users);
                // Members of the run that run here now keep their user; the
                // last of them ends it.
                if !g.contains_key(&user) {
                    run_user::scrub(&user, data.as_deref());
                }
            })
            .await;
        }
        let _ = crate::beneath::open_tree(&attempt.join(jobdir::WORK));
        let _ = std::fs::remove_dir_all(attempt.join(jobdir::WORK));
    }

    fn offers(&self) -> Offers {
        Offers {
            kinds: vec![KIND_MACHINE.into()],
            runtimes: vec![],
        }
    }

    fn output(&self, job_id: &str, attempt: u32, from: u64) -> Option<(Vec<u8>, u64)> {
        self.dirs.output(job_id, attempt, from)
    }

    fn progress(&self, job_id: &str, attempt: u32) -> Option<cua_proto::env::v1::HostJobProgress> {
        self.dirs.progress(job_id, attempt)
    }

    fn release(&self, job_id: &str, attempt: u32) {
        self.dirs.release(job_id, attempt);
    }

    fn stop_grace(&self) -> std::time::Duration {
        jobdir::KILL_GRACE
    }
}

/// A run's own user on a dedicated Linux host (as root).
pub mod run_user {
    use std::path::Path;
    use std::process::{Command, Stdio};

    /// Every run user's name starts with this.
    pub const PREFIX: &str = "cuaj-";
    /// The file in an attempt directory naming its run user and, on a second
    /// line, the directory of its run's data.
    pub const RECORD: &str = ".cua-user";

    /// The user of `run`: `cuaj-` and 12 hex digits of its hash (system
    /// user names are at most 32 characters).
    pub fn name(run: &str) -> String {
        use sha2::Digest as _;
        let digest = hex::encode(sha2::Sha256::digest(run.as_bytes()));
        format!("{PREFIX}{}", &digest[..12])
    }

    /// Whether `user` is a name [`name`] makes: only such a user's processes
    /// and files are ever removed.
    pub fn is_one(user: &str) -> bool {
        user.strip_prefix(PREFIX).is_some_and(|hash| {
            hash.len() == 12 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    }

    /// Records in `attempt` that it runs as `user`, whose run's data is the
    /// directory `data` (a name).
    pub fn record(attempt: &Path, user: &str, data: &str) -> Result<(), String> {
        use std::io::Write as _;
        let at = attempt.join(RECORD);
        crate::jobdir::private_file()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&at)
            .and_then(|mut f| f.write_all(format!("{user}\n{data}\n").as_bytes()))
            .map_err(|e| format!("{}: {e}", at.display()))
    }

    /// The run user [`record`]ed in `attempt` and the name of its run's data
    /// directory (`None` in a record of an earlier version).
    pub fn recorded(attempt: &Path) -> Option<(String, Option<String>)> {
        let text = std::fs::read_to_string(attempt.join(RECORD)).ok()?;
        let mut lines = text.lines().map(str::trim);
        let user = lines.next().filter(|u| is_one(u))?.to_string();
        let data = lines
            .next()
            .filter(|d| !d.is_empty() && !d.contains(['/', '\\']) && crate::beneath::is_inside(d))
            .map(str::to_string);
        Some((user, data))
    }

    fn run(program: &str, args: &[&str]) -> Result<(), String> {
        let out = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("{program}: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{program} {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    /// Held while a run user is added or removed. Members of one run start
    /// side by side; two `useradd`s of one name at once leave the name, its
    /// group and the ids out of step (the run's directories end up owned by
    /// an id its member does not run as).
    pub(super) static ACCOUNTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn exists(user: &str) -> bool {
        Command::new("id")
            .args(["-u", user])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Makes `user` (a system user with its own group, no login shell,
    /// `home` as its home) unless it exists.
    pub fn ensure(user: &str, home: &Path) -> Result<(), String> {
        let _one_at_a_time = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
        if exists(user) {
            return Ok(());
        }
        let home = home.display().to_string();
        run(
            "useradd",
            &[
                "--system",
                "--user-group",
                "--no-create-home",
                "--home-dir",
                &home,
                "--shell",
                "/usr/sbin/nologin",
                user,
            ],
        )
    }

    /// Gives `user` its run's directories (and only it: 0700).
    pub fn own(user: &str, dirs: &[&Path]) -> Result<(), String> {
        for d in dirs {
            let d = d.display().to_string();
            run("chown", &["-Rh", &format!("{user}:{user}"), &d])?;
            run("chmod", &["0700", &d])?;
        }
        Ok(())
    }

    /// Gives `dir` (a run's data) back to root, owner-only.
    fn disown(dir: &Path) {
        if dir.is_dir() {
            let d = dir.display().to_string();
            let _ = run("chown", &["-Rh", "0:0", &d]);
            let _ = run("chmod", &["0700", &d]);
        }
    }

    /// Ends `user`: its processes, its files in the shared temporary
    /// directories, its hold on `data` (its run's data), the user itself.
    /// In that order: once the user is gone its id is free, and the next user
    /// that gets it must own nothing of this one's.
    pub fn scrub(user: &str, data: Option<&Path>) {
        let _one_at_a_time = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
        if !is_one(user) {
            return;
        }
        let there = exists(user);
        if there {
            let _ = run("pkill", &["-KILL", "-u", user]);
            std::thread::sleep(std::time::Duration::from_millis(300));
            for tmp in ["/tmp", "/var/tmp", "/dev/shm"] {
                let _ = run("find", &[tmp, "-xdev", "-user", user, "-delete"]);
            }
        }
        if let Some(data) = data {
            disown(data);
        }
        if there {
            let _ = run("userdel", &[user]);
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn a_run_users_name_is_short_stable_and_its_own() {
            let a = super::name("acct/run-1");
            assert_eq!(a, super::name("acct/run-1"));
            assert_ne!(a, super::name("acct/run-2"));
            assert!(a.starts_with("cuaj-") && a.len() == 17, "{a}");
            assert!(super::is_one(&a));
            for other in [
                "",
                "root",
                "cuaj-",
                "cuaj-0123456789a",
                "cuaj-0123456789ab,root",
            ] {
                assert!(!super::is_one(other), "{other:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A member refused before it started takes no other member of its run
    /// off the count: the run's user (and everything it runs) goes with the
    /// last one.
    #[tokio::test]
    async fn a_refused_member_leaves_the_runs_other_members_their_user() {
        let home = tempfile::tempdir().unwrap();
        let mut exec = MachineExecutor::new(home.path(), || Err("no spacesd".into()));
        exec.dirs = JobDirs::new(home.path());
        exec.per_run_users = true;
        let job = JobSpec {
            job_id: "j-2".into(),
            attempt: 1,
            run_id: "run-1".into(),
            argv: vec!["true".into()],
            services: vec!["compat:e2b".into()],
            ..Default::default()
        };
        let user = run_user::name(jobdir::run_of(&job));
        // Another member of the run is running.
        exec.users.lock().unwrap().insert(user.clone(), 1);
        let out = exec
            .run_with(&job, "space-2", CancellationToken::new(), None)
            .await;
        assert!(matches!(out.end, ExecEnd::Error(_)), "{:?}", out.end);
        assert_eq!(exec.users.lock().unwrap().get(&user), Some(&1));
    }

    /// A crash mid-attempt leaves the run's data with a user whose id is then
    /// free: recovery takes the data back, as an attempt's own end does.
    #[cfg(unix)]
    #[tokio::test]
    async fn recovery_takes_the_runs_data_back_from_its_user() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().unwrap();
        let mut exec = MachineExecutor::new(home.path(), || Err("no spacesd".into()));
        exec.dirs = JobDirs::new(home.path());
        exec.per_run_users = true;
        let job = JobSpec {
            job_id: "j-3".into(),
            attempt: 1,
            run_id: "run-3".into(),
            argv: vec!["true".into()],
            ..Default::default()
        };
        // It gets as far as the host lets it: no spacesd runs.
        let space = crate::model::space_name(&job.job_id, job.attempt);
        let _ = exec
            .run_with(&job, &space, CancellationToken::new(), None)
            .await;
        let data = exec.dirs.run_data_dir("run-3");
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o777)).unwrap();
        exec.remove_space(&space).await;
        let mode = std::fs::metadata(&data).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{mode:o}");
    }

    /// While a run's user is being ended no member of that run starts: it
    /// would run as a user that is about to be killed and deleted.
    #[test]
    fn no_member_joins_a_run_whose_user_is_being_ended() {
        let home = tempfile::tempdir().unwrap();
        let mut exec = MachineExecutor::new(home.path(), || Err("no spacesd".into()));
        exec.dirs = JobDirs::new(home.path());
        exec.per_run_users = true;
        let job = JobSpec {
            job_id: "j-4".into(),
            attempt: 1,
            run_id: "run-4".into(),
            ..Default::default()
        };
        let user = run_user::name("run-4");
        let member = Counted::new(exec.users.clone(), user.clone());
        // Ending the user waits here.
        let accounts = run_user::ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
        let me = exec.clone();
        let ending = std::thread::spawn(move || me.end_attempt(&job, Some(member)));
        let joinable = || match exec.users.try_lock() {
            Ok(g) => !g.contains_key(&user),
            Err(_) => false,
        };
        // Long enough for the end to have reached the user.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!joinable(), "a member could join while the user is ended");
        drop(accounts);
        ending.join().unwrap();
        assert!(joinable());
    }

    #[test]
    fn a_record_names_the_user_and_only_a_data_directory_of_the_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let user = run_user::name("r");
        run_user::record(dir.path(), &user, "r-0123").unwrap();
        assert_eq!(
            run_user::recorded(dir.path()),
            Some((user.clone(), Some("r-0123".into())))
        );
        // One an earlier version wrote, and names that lead elsewhere.
        for data in ["", "..", "../x", "/etc"] {
            std::fs::write(
                dir.path().join(run_user::RECORD),
                format!("{user}\n{data}\n"),
            )
            .unwrap();
            assert_eq!(run_user::recorded(dir.path()), Some((user.clone(), None)));
        }
        std::fs::write(dir.path().join(run_user::RECORD), "root\nr\n").unwrap();
        assert_eq!(run_user::recorded(dir.path()), None);
    }
}
