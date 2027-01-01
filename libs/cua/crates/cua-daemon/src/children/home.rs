//! The agent home's abilities, as this host enforces them.
//!
//! An agent home is a Space made on a person's first ask-first request and
//! reused by the next ones (image `linux:24.04-slim`): the root of their
//! tree of Spaces. It starts with the
//! narrowest reach there is, its own children, and the person widens it one
//! ability at a time:
//!
//! - **list Spaces** ([`Ability::ListSpaces`]): the Spaces the person
//!   @mentioned by name, or every Space once the person approved listing all;
//! - **spawn a child** ([`Ability::SpawnChild`]): always on for a home (the
//!   spawn capability, inside the tree's budget); it cannot widen what a
//!   child gets;
//! - **use a machine** ([`Ability::UseMachine`]): put a child on one of the
//!   person's machines (`host:<name>`), only the ones granted.
//!
//! The grants ride on the home's record as `cua.home.*` labels, written by
//! the host when it makes the home (a grant remembered for the agent, or an
//! @mention, is known by then). Labels starting with `cua.` cannot be set
//! by a Space on a child ([`super::api::Scoped::child_request`]), so a home
//! cannot hand its own reach on or widen it.
//!
//! A grant the person gives while the home runs (list all, use a machine)
//! is written by the app to `<cua home>/agent-home/grants.json`, outside
//! the home, and read with [`read_grants`] each time the home asks, so it
//! takes effect at once ([`HomeScope::with_grants`]). The app on this
//! machine writes new entries; the agent in the home cannot. The daemon
//! also drops a Space's entry with [`forget_grants`] when a new home is
//! made (a home's id comes from its name, and a name is free again once
//! its Space is deleted, so a new home with a reused name would otherwise
//! inherit the deleted home's approvals); the two writers cooperate
//! through an exclusive OS lock on `grants.json.lock` (`flock` on Unix,
//! `FILE_SHARE_NONE` open on Windows, matching the app's `home-grants.ts`)
//! and replace the file atomically through a unique sibling temp name
//! (`cua_home::write_private`: each call picks a fresh `.grants.json.<pid>.
//! <nanos>.<counter>.tmp` rather than a shared `grants.json.tmp`, so a
//! crashed attempt cannot block the next writer). A Space or machine the
//! person @mentions in a later request to the same home is written there
//! as a `mentions` entry: an @mention counts as the grant, with no card.
//!
//! [`HomeScope`] is the whole decision, pure and free of the runtime, so a
//! different home (a wasm module, say) answers the same abilities with the
//! same checks: see `AgentHomeCapabilities` in the web UI's
//! `lib/agent-home` for the interface the agent sees.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Marks a Space as an agent home.
pub const LABEL_HOME: &str = "cua.home";
/// The agent (harness id) the home was made for; grants are remembered per agent.
pub const LABEL_AGENT: &str = "cua.home.agent";
/// `all` once the person approved listing every Space; absent or `mentions` otherwise.
pub const LABEL_LIST: &str = "cua.home.list";
/// The Spaces the person @mentioned (ids or names, comma separated).
pub const LABEL_MENTIONS: &str = "cua.home.mentions";
/// The machines the agent may use (ids or names, comma separated).
pub const LABEL_MACHINES: &str = "cua.home.machines";

/// The home warming for Home's box (label `cua.hidden`): no list, count or tree shows it, and an agent's "list every Space"
/// leaves it out too, whatever it was granted.
pub fn is_warming_home<S: std::hash::BuildHasher>(
    labels: &std::collections::HashMap<String, String, S>,
) -> bool {
    labels.contains_key("cua.hidden")
}

/// Takes a home's marks off `labels`: what a copy of a home must not keep.
pub fn strip_labels(labels: &mut BTreeMap<String, String>) {
    labels.retain(|k, _| k != LABEL_HOME && !k.starts_with("cua.home.") && k != "cua.hidden");
}

/// Where the app writes what the person approved while a home runs.
pub fn grants_path(cua_home: &Path) -> PathBuf {
    cua_home.join("agent-home").join("grants.json")
}

/// What the person approved for one home while it runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grants {
    pub list_all: bool,
    pub machines: BTreeSet<String>,
    /// Spaces and machines the person @mentioned in a request to this home
    /// after it was made (ids or names): the same as naming them when it
    /// was made. An @mention counts as the grant, so no card asks.
    pub mentions: BTreeSet<String>,
}

fn string_set(v: Option<&serde_json::Value>) -> BTreeSet<String> {
    v.and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str())
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The grants kept for `space` (none when there is no file, no entry or it
/// does not read: a home then has what its labels gave it).
pub fn read_grants(cua_home: &Path, space: &str) -> Grants {
    let Ok(text) = std::fs::read_to_string(grants_path(cua_home)) else {
        return Grants::default();
    };
    let Ok(all) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Grants::default();
    };
    let Some(entry) = all.get(space) else {
        return Grants::default();
    };
    Grants {
        list_all: entry.get("list_all").and_then(|v| v.as_bool()) == Some(true),
        machines: string_set(entry.get("machines")),
        mentions: string_set(entry.get("mentions")),
    }
}

/// How long [`forget_grants`] waits for the lock before giving up, and how
/// often it tries inside that window. Matches the app writer's values in
/// `apps/cua-spaces-desktop/src/model/home-grants.ts` so a slow writer on
/// either side still lets the other through.
const LOCK_WAIT: Duration = Duration::from_secs(5);
const LOCK_POLL: Duration = Duration::from_millis(20);

/// Drops `space`'s entry from the grants file, keeping every other home's
/// entries. Writes nothing (and errors nothing) when there is no file, no
/// entry for `space`, or the file cannot be parsed as a JSON object: those
/// are the states the app writer already treats as "grants nothing", so a
/// reused name picks up the same empty scope either way. Use it just after
/// a new home's id is known and before any agent sees the Space, so the id
/// of a Space that came and went before carries no approval into its
/// namesake.
pub fn forget_grants(cua_home: &Path, space: &str) -> io::Result<()> {
    let file = grants_path(cua_home);
    let Some(dir) = file.parent() else {
        return Ok(());
    };
    cua_home::create_private_dir(dir)?;
    let lock_path = dir.join("grants.json.lock");
    let _lock = acquire_lock(&lock_path)?;
    let all = match read_grants_file(&file) {
        Ok(v) => v,
        Err(ReadErr::Absent) => return Ok(()),
        // The daemon's reader treats a malformed file as "no grants for
        // anyone", so there is nothing to drop and nothing to fix; a
        // rewrite would only paper over the damage.
        Err(ReadErr::Malformed) => return Ok(()),
        Err(ReadErr::Io(e)) => return Err(e),
    };
    let serde_json::Value::Object(mut map) = all else {
        return Ok(());
    };
    if map.remove(space).is_none() {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&serde_json::Value::Object(map))
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    cua_home::write_private(&file, &bytes)
}

enum ReadErr {
    Absent,
    Malformed,
    Io(io::Error),
}

fn read_grants_file(path: &Path) -> Result<serde_json::Value, ReadErr> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    let file = match cua_home::open_private(path, &mut opts) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ReadErr::Absent),
        Err(e) => return Err(ReadErr::Io(e)),
    };
    serde_json::from_reader(file).map_err(|_| ReadErr::Malformed)
}

/// Opens `path` (creating it 0600 if it is not there), takes an exclusive
/// lock on it, and returns a guard whose drop releases the lock. Waits up
/// to [`LOCK_WAIT`] on [`LOCK_POLL`] intervals. The app writer takes the
/// same lock the same way.
fn acquire_lock(path: &Path) -> io::Result<LockGuard> {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match try_lock(path) {
            Ok(Some(g)) => return Ok(g),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!("{} is locked by another writer", path.display()),
                    ));
                }
                std::thread::sleep(LOCK_POLL);
            }
            Err(e) => return Err(e),
        }
    }
}

struct LockGuard {
    /// Held so the `flock` is released when this guard is dropped.
    #[allow(dead_code)]
    file: std::fs::File,
}

#[cfg(unix)]
fn try_lock(path: &Path) -> io::Result<Option<LockGuard>> {
    use std::os::unix::io::AsRawFd as _;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    let file = cua_home::open_private(path, &mut opts)?;
    // SAFETY: `file` owns the descriptor for the call's duration.
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(LockGuard { file }));
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        // A signal between opens is not someone else holding the lock: let
        // `acquire_lock` try again inside its deadline.
        Some(libc::EWOULDBLOCK) | Some(libc::EINTR) => Ok(None),
        _ => Err(err),
    }
}

#[cfg(windows)]
fn try_lock(path: &Path) -> io::Result<Option<LockGuard>> {
    use std::os::windows::fs::OpenOptionsExt as _;
    // A symlink or reparse point at the lock's path is refused so it never
    // redirects the open onto another file. An absent path opens below.
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .write(true)
        .create(true)
        .truncate(false)
        // `share_mode(0)` is FILE_SHARE_NONE: exclusive-by-open, the same
        // handling Node's `UV_FS_O_EXLOCK` uses on Windows in the app writer.
        .share_mode(0);
    match opts.open(path) {
        Ok(file) => Ok(Some(LockGuard { file })),
        Err(e) => match e.raw_os_error() {
            // ERROR_SHARING_VIOLATION (32) and ERROR_LOCK_VIOLATION (33):
            // another writer holds it, so `acquire_lock` keeps trying.
            Some(32) | Some(33) => Ok(None),
            _ => Err(e),
        },
    }
}

#[cfg(not(any(unix, windows)))]
fn try_lock(_path: &Path) -> io::Result<Option<LockGuard>> {
    // Neither the daemon nor the app writer ships to exotic targets.
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "agent-home grants are not managed on this platform",
    ))
}

/// What an agent home can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ability {
    ListSpaces,
    SpawnChild,
    UseMachine,
}

/// What one agent home may reach beyond its own tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HomeScope {
    /// The Space is an agent home. Any other Space is unchanged by this module.
    pub is_home: bool,
    /// The agent that runs in it.
    pub agent: String,
    /// The person approved listing every Space.
    pub list_all: bool,
    /// Spaces named (@mentioned): listable, whatever `list_all` says.
    pub mentions: BTreeSet<String>,
    /// Machines the agent may place children on.
    pub machines: BTreeSet<String>,
}

fn words(v: Option<&String>) -> BTreeSet<String> {
    v.map(|s| {
        s.split(',')
            .map(|w| w.trim().to_owned())
            .filter(|w| !w.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

impl HomeScope {
    /// Reads a Space's labels. A Space without `cua.home` is no home.
    pub fn from_labels(labels: &BTreeMap<String, String>) -> Self {
        if labels.get(LABEL_HOME).map(String::as_str) != Some("1") {
            return Self::default();
        }
        Self {
            is_home: true,
            agent: labels.get(LABEL_AGENT).cloned().unwrap_or_default(),
            list_all: labels.get(LABEL_LIST).map(String::as_str) == Some("all"),
            mentions: words(labels.get(LABEL_MENTIONS)),
            machines: words(labels.get(LABEL_MACHINES)),
        }
    }

    /// The labels a host puts on a new home (the inverse of [`Self::from_labels`]).
    pub fn to_labels(&self) -> BTreeMap<String, String> {
        let mut l = BTreeMap::new();
        if !self.is_home {
            return l;
        }
        l.insert(LABEL_HOME.into(), "1".into());
        if !self.agent.is_empty() {
            l.insert(LABEL_AGENT.into(), self.agent.clone());
        }
        if self.list_all {
            l.insert(LABEL_LIST.into(), "all".into());
        }
        if !self.mentions.is_empty() {
            l.insert(LABEL_MENTIONS.into(), join(&self.mentions));
        }
        if !self.machines.is_empty() {
            l.insert(LABEL_MACHINES.into(), join(&self.machines));
        }
        l
    }

    /// Adds what the person approved while the home runs. It only widens a
    /// home that is one.
    pub fn with_grants(mut self, g: Grants) -> Self {
        if self.is_home {
            self.list_all |= g.list_all;
            self.machines.extend(g.machines);
            self.mentions.extend(g.mentions);
        }
        self
    }

    /// May the home see this Space (outside its own tree) in a listing?
    pub fn may_list(&self, id: &str, name: &str) -> bool {
        self.is_home
            && (self.list_all || self.mentions.contains(id) || self.mentions.contains(name))
    }

    /// May the home put a child on this machine? A machine named in
    /// `machines` or @mentioned counts as granted.
    pub fn may_use_machine(&self, machine: &str) -> bool {
        self.is_home && (self.machines.contains(machine) || self.mentions.contains(machine))
    }

    /// Whether `ability` is available at all with no further question
    /// (spawning is; listing everything and machines are not).
    pub fn has(&self, ability: Ability) -> bool {
        match ability {
            Ability::SpawnChild => self.is_home,
            Ability::ListSpaces => self.is_home && self.list_all,
            Ability::UseMachine => self.is_home && !self.machines.is_empty(),
        }
    }
}

fn join(s: &BTreeSet<String>) -> String {
    s.iter().cloned().collect::<Vec<_>>().join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).into(), (*v).into()))
            .collect()
    }

    #[test]
    fn a_space_without_the_mark_is_no_home() {
        let s = HomeScope::from_labels(&labels(&[(LABEL_LIST, "all")]));
        assert!(!s.is_home && !s.may_list("a", "a") && !s.has(Ability::SpawnChild));
    }

    #[test]
    fn a_new_home_sees_only_what_is_mentioned() {
        let s = HomeScope::from_labels(&labels(&[
            (LABEL_HOME, "1"),
            (LABEL_MENTIONS, "studio, local:ci"),
        ]));
        assert!(s.is_home);
        assert!(s.may_list("x", "studio") && s.may_list("local:ci", "whatever"));
        assert!(!s.may_list("other", "other"));
        assert!(!s.has(Ability::ListSpaces));
    }

    #[test]
    fn listing_all_is_the_persons_approval() {
        let s = HomeScope::from_labels(&labels(&[(LABEL_HOME, "1"), (LABEL_LIST, "all")]));
        assert!(s.may_list("any", "any") && s.has(Ability::ListSpaces));
    }

    #[test]
    fn a_machine_needs_a_grant_or_a_mention() {
        let s = HomeScope::from_labels(&labels(&[
            (LABEL_HOME, "1"),
            (LABEL_MACHINES, "my-mac"),
            (LABEL_MENTIONS, "spare"),
        ]));
        assert!(s.may_use_machine("my-mac") && s.may_use_machine("spare"));
        assert!(!s.may_use_machine("other"));
    }

    #[test]
    fn a_grant_given_while_it_runs_widens_a_home_and_only_a_home() {
        let home = HomeScope::from_labels(&labels(&[(LABEL_HOME, "1")]));
        let g = Grants {
            list_all: true,
            machines: ["my-mac".to_owned()].into(),
            ..Default::default()
        };
        let s = home.with_grants(g.clone());
        assert!(s.may_list("any", "any") && s.may_use_machine("my-mac"));
        let plain = HomeScope::default().with_grants(g);
        assert!(
            !plain.is_home && !plain.may_list("any", "any") && !plain.may_use_machine("my-mac")
        );
    }

    #[test]
    fn the_grants_file_is_read_per_space_and_a_bad_one_grants_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_grants(dir.path(), "local:h"), Grants::default());
        std::fs::create_dir_all(grants_path(dir.path()).parent().unwrap()).unwrap();
        std::fs::write(
            grants_path(dir.path()),
            r#"{"local:h":{"list_all":true,"machines":["m-air"," ",7]},"local:o":{"list_all":false}}"#,
        )
        .unwrap();
        let g = read_grants(dir.path(), "local:h");
        assert!(g.list_all);
        assert_eq!(g.machines, BTreeSet::from(["m-air".to_owned()]));
        assert_eq!(read_grants(dir.path(), "local:o"), Grants::default());
        assert_eq!(read_grants(dir.path(), "local:none"), Grants::default());
        std::fs::write(grants_path(dir.path()), "not json").unwrap();
        assert_eq!(read_grants(dir.path(), "local:h"), Grants::default());
    }

    #[test]
    fn a_space_mentioned_after_the_home_was_made_is_listable_and_a_machine_usable_with_no_card() {
        let home = HomeScope::from_labels(&labels(&[(LABEL_HOME, "1")]));
        assert!(!home.may_list("local:ci", "ci") && !home.may_use_machine("studio"));
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(grants_path(dir.path()).parent().unwrap()).unwrap();
        std::fs::write(
            grants_path(dir.path()),
            r#"{"local:h":{"mentions":["local:ci","ci","studio",""," ",4]}}"#,
        )
        .unwrap();
        let g = read_grants(dir.path(), "local:h");
        assert_eq!(
            g.mentions,
            BTreeSet::from(["local:ci".to_owned(), "ci".to_owned(), "studio".to_owned()])
        );
        let s = home.with_grants(g);
        // By id or by name, with the daemon reading the file each time (no restart).
        assert!(s.may_list("local:ci", "x") && s.may_list("y", "ci"));
        assert!(s.may_use_machine("studio"));
        assert!(!s.may_list("other", "other") && !s.has(Ability::ListSpaces));
        // A mention never lists everything.
        assert!(!s.list_all);
    }

    #[test]
    fn forgetting_grants_writes_nothing_when_there_is_no_file_or_no_entry() {
        let dir = tempfile::tempdir().unwrap();
        // No file at all: silent success and no file appears.
        forget_grants(dir.path(), "local:h").unwrap();
        assert!(!grants_path(dir.path()).exists());

        std::fs::create_dir_all(grants_path(dir.path()).parent().unwrap()).unwrap();
        std::fs::write(
            grants_path(dir.path()),
            r#"{"local:other":{"list_all":true}}"#,
        )
        .unwrap();
        let before = std::fs::metadata(grants_path(dir.path()))
            .unwrap()
            .modified()
            .unwrap();
        // Give the mtime room to change on filesystems whose resolution is coarse.
        std::thread::sleep(std::time::Duration::from_millis(20));
        // No entry for the Space: no rewrite.
        forget_grants(dir.path(), "local:none").unwrap();
        let after = std::fs::metadata(grants_path(dir.path()))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(before, after, "the file was rewritten unnecessarily");
        assert_eq!(
            std::fs::read_to_string(grants_path(dir.path())).unwrap(),
            r#"{"local:other":{"list_all":true}}"#
        );
    }

    #[test]
    fn forgetting_grants_drops_only_that_spaces_entry() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(grants_path(dir.path()).parent().unwrap()).unwrap();
        std::fs::write(
            grants_path(dir.path()),
            r#"{"local:h":{"list_all":true,"machines":["m-air"]},
                 "local:keep":{"list_all":false,"machines":["m-keep"]}}"#,
        )
        .unwrap();
        forget_grants(dir.path(), "local:h").unwrap();
        // The deleted home's scope is gone; the other home's is unchanged.
        assert_eq!(read_grants(dir.path(), "local:h"), Grants::default());
        let kept = read_grants(dir.path(), "local:keep");
        assert!(!kept.list_all);
        assert_eq!(kept.machines, BTreeSet::from(["m-keep".to_owned()]));
        // Parsed as JSON, the file holds one key: the survivor.
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(grants_path(dir.path())).unwrap())
                .unwrap();
        let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, vec!["local:keep".to_owned()]);
    }

    #[test]
    fn forgetting_grants_leaves_a_malformed_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(grants_path(dir.path()).parent().unwrap()).unwrap();
        std::fs::write(grants_path(dir.path()), "not json").unwrap();
        forget_grants(dir.path(), "local:h").unwrap();
        // The damaged bytes are still there: the daemon already reads them as
        // "grants nothing" and a silent rewrite would hide the damage.
        assert_eq!(
            std::fs::read_to_string(grants_path(dir.path())).unwrap(),
            "not json"
        );
        // An array is valid JSON but not the object the writer makes: also
        // left alone.
        std::fs::write(grants_path(dir.path()), "[]").unwrap();
        forget_grants(dir.path(), "local:h").unwrap();
        assert_eq!(
            std::fs::read_to_string(grants_path(dir.path())).unwrap(),
            "[]"
        );
    }

    #[cfg(unix)]
    #[test]
    fn forgetting_grants_makes_the_agent_home_dir_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        forget_grants(dir.path(), "local:h").unwrap();
        let home_dir = dir.path().join("agent-home");
        assert!(home_dir.is_dir());
        let mode = std::fs::metadata(&home_dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn forgetting_grants_refuses_a_grants_file_that_is_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(grants_path(dir.path()).parent().unwrap()).unwrap();
        let outside = dir.path().join("outside.json");
        std::fs::write(&outside, r#"{"local:h":{"list_all":true}}"#).unwrap();
        std::os::unix::fs::symlink(&outside, grants_path(dir.path())).unwrap();
        // A symlink at the last component is refused (`O_NOFOLLOW`), so the
        // write does not escape the agent-home directory.
        assert!(forget_grants(dir.path(), "local:h").is_err());
        // The target is untouched.
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            r#"{"local:h":{"list_all":true}}"#
        );
    }

    #[test]
    fn labels_round_trip() {
        let s = HomeScope {
            is_home: true,
            agent: "claude-code".into(),
            list_all: true,
            mentions: ["a".to_owned()].into(),
            machines: ["m".to_owned()].into(),
        };
        assert_eq!(HomeScope::from_labels(&s.to_labels()), s);
    }
}

#[cfg(test)]
mod warming_tests {
    use super::is_warming_home;
    use std::collections::HashMap;

    #[test]
    fn the_warming_home_is_not_listed_to_an_agent() {
        let warming: HashMap<String, String> = [("cua.hidden".to_string(), "home".to_string())]
            .into_iter()
            .collect();
        assert!(is_warming_home(&warming));
        assert!(!is_warming_home(&HashMap::new()));
    }
}
