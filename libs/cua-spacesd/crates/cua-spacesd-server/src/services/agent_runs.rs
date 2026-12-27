// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `AgentRunsService`: the records of agent runs (`~/.cua/agents/run-*`),
//! read without starting a process, so an app that polls the list never
//! looks like someone using the machine
//! ([`crate::auth::BACKGROUND_GRPC_METHODS`]).

mod dir;

use std::collections::{BinaryHeap, HashSet};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cua_proto::env::v1::agent_runs_service_server::{AgentRunsService, AgentRunsServiceServer};
use cua_proto::env::v1::*;
use tonic::{Code, Request, Response, Status};

use crate::context::ServerContext;
use crate::error::{internal, invalid, io_status, status};
use crate::filesystem::PathResolver;
use crate::process::ProcessManager;
use dir::{Dir, OpenError};

/// Run records directory under the acting user's home, one name a step
/// (`cua-agents`' `runs::RUNS_DIR`).
const RUNS_DIR: [&str; 2] = [".cua", "agents"];
/// Tag prefix of run processes (`cua-agents`' `runs::TAG_PREFIX`).
const TAG_PREFIX: &str = "cua-agent/";
/// Prefix of every run id.
const RUN_PREFIX: &str = "run-";
/// Longest run id.
const MAX_RUN_ID: usize = 64;
/// Largest `meta.json` served (it holds the prompt); a run with a larger one
/// is left out.
const MAX_META_BYTES: u64 = 4 * 1024 * 1024;
/// Largest `state.json` served; a larger one reads as none.
const MAX_STATE_BYTES: u64 = 1024 * 1024;
/// Runs in one page at most.
const MAX_PAGE_RUNS: usize = 500;
/// Names looked at in the runs directory at most. A fuller one is an error: a
/// list cut short in directory order would hide runs without saying so.
const MAX_DIR_ENTRIES: usize = 16_384;
/// Record bytes after which a page ends. With one more run of the largest
/// size a page stays under [`crate::config::MAX_MESSAGE_BYTES`].
const PAGE_BYTES: usize = 2 * 1024 * 1024;

/// The gRPC service.
pub struct AgentRunsServiceImpl {
    ctx: ServerContext,
    processes: Arc<ProcessManager>,
}

impl AgentRunsServiceImpl {
    /// Creates the service over the managed processes.
    pub fn new(ctx: ServerContext, processes: Arc<ProcessManager>) -> Self {
        Self { ctx, processes }
    }

    /// Tonic server with the driver's message limits.
    pub fn into_server(self) -> AgentRunsServiceServer<Self> {
        AgentRunsServiceServer::new(self)
            .max_decoding_message_size(crate::config::MAX_MESSAGE_BYTES as usize)
            .max_encoding_message_size(crate::config::MAX_MESSAGE_BYTES as usize)
    }

    /// The home of the user processes start as, with the `HOME` they get,
    /// and who must own what is read there (none: anyone).
    fn home(&self) -> Result<(PathBuf, Option<u32>), Status> {
        let init = self.ctx.init_state();
        #[cfg(unix)]
        let owner = match init.default_user.as_deref() {
            Some(name) => {
                let user = crate::process::spawn::lookup_user(name)
                    .map_err(|e| invalid(format!("user {name:?}: {e}")))?;
                // SAFETY: geteuid has no preconditions.
                required_owner(unsafe { libc::geteuid() }, user.uid)?
            }
            None => None,
        };
        #[cfg(not(unix))]
        let owner = None;
        let home = init
            .env
            .get("HOME")
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathResolver::new(self.ctx.clone()).home());
        Ok((home, owner))
    }
}

/// Who must own what a server running as `euid` reads for user `uid`. Root
/// can read everything, so it takes only what is the user's own: a user must
/// not get root to read a file for them.
#[cfg(unix)]
fn required_owner(euid: u32, uid: u32) -> Result<Option<u32>, Status> {
    match euid {
        0 => Ok(Some(uid)),
        _ if euid == uid => Ok(None),
        _ => Err(unreadable("they belong to a user this agent cannot act as")),
    }
}

/// Records left to the client's shell listing, which acts as the user.
fn unreadable(why: &str) -> Status {
    status(
        Code::Unimplemented,
        ErrorReason::FeatureUnsupported,
        format!("cannot read the agent run records: {why}"),
    )
}

/// The runs directory in `home`; none when there is none yet. Only `home`
/// itself may be reached through a link.
fn open_runs(home: &Path, owner: Option<u32>) -> Result<Option<Dir>, Status> {
    let mut path = home.to_path_buf();
    let mut opened = Dir::open(home, owner);
    for name in RUNS_DIR {
        let Ok(dir) = &opened else { break };
        path.push(name);
        opened = dir.dir(name);
    }
    match opened {
        Ok(dir) => Ok(Some(dir)),
        Err(OpenError::Missing) => Ok(None),
        Err(OpenError::Refused) => Err(unreadable(&format!(
            "{} is a link, not a directory, or another user's",
            path.display()
        ))),
        Err(OpenError::Io(e)) => Err(io_status(&e, &path)),
    }
}

fn is_run_id(name: &str) -> bool {
    name.starts_with(RUN_PREFIX)
        && name.len() <= MAX_RUN_ID
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The first `limit` run ids of `names` after `after`, in order. Holds no
/// more than that many, however many names there are.
fn first_ids(
    names: impl Iterator<Item = io::Result<String>>,
    after: &str,
    limit: usize,
) -> Result<Vec<String>, Status> {
    let mut first = BinaryHeap::with_capacity(limit + 1);
    for (seen, name) in names.enumerate() {
        if seen >= MAX_DIR_ENTRIES {
            return Err(status(
                Code::ResourceExhausted,
                ErrorReason::LimitExceeded,
                format!("the agent runs directory has more than {MAX_DIR_ENTRIES} entries"),
            ));
        }
        let name = name.map_err(|e| internal(format!("reading the agent runs directory: {e}")))?;
        if name.as_str() > after && is_run_id(&name) {
            first.push(name);
            if first.len() > limit {
                first.pop();
            }
        }
    }
    Ok(first.into_sorted_vec())
}

/// The regular file `name` in `dir`, when it has at most `max` bytes.
fn read_record(dir: &Dir, name: &str, max: u64) -> Option<Vec<u8>> {
    let file = dir.file(name)?;
    if file.metadata().ok()?.len() > max {
        return None;
    }
    // Bounded by what is read too: the file may be growing.
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= max).then_some(bytes)
}

/// One page of the runs in `home` after `after`, `alive` not set yet.
fn read_page(
    home: &Path,
    owner: Option<u32>,
    after: &str,
) -> Result<ListAgentRunsResponse, Status> {
    let mut page = ListAgentRunsResponse::default();
    let Some(root) = open_runs(home, owner)? else {
        return Ok(page);
    };
    let names = root.names().map_err(|e| io_status(&e, home))?;
    // One more than a page, to know whether another follows.
    let ids = first_ids(names, after, MAX_PAGE_RUNS + 1)?;
    let mut bytes = 0;
    for (i, run_id) in ids.iter().enumerate() {
        if i >= MAX_PAGE_RUNS || bytes >= PAGE_BYTES {
            // The last id looked at, which may have had no record: a page of
            // those must not end the list.
            page.next_run_id = ids[i - 1].clone();
            break;
        }
        let Ok(dir) = root.dir(run_id) else {
            continue;
        };
        let Some(meta_json) = read_record(&dir, "meta.json", MAX_META_BYTES) else {
            continue;
        };
        let state_json = read_record(&dir, "state.json", MAX_STATE_BYTES).unwrap_or_default();
        bytes += meta_json.len() + state_json.len();
        page.runs.push(AgentRunRecord {
            run_id: run_id.clone(),
            meta_json,
            state_json,
            alive: false,
        });
    }
    Ok(page)
}

#[tonic::async_trait]
impl AgentRunsService for AgentRunsServiceImpl {
    async fn list_agent_runs(
        &self,
        request: Request<ListAgentRunsRequest>,
    ) -> Result<Response<ListAgentRunsResponse>, Status> {
        let after = request.into_inner().after_run_id;
        if !after.is_empty() && !is_run_id(&after) {
            return Err(invalid(format!("after_run_id {after:?} is not a run id")));
        }
        let (home, owner) = self.home()?;
        let mut page = tokio::task::spawn_blocking(move || read_page(&home, owner, &after))
            .await
            .map_err(|e| internal(e.to_string()))??;
        let running: HashSet<String> = self
            .processes
            .list(false, TAG_PREFIX)
            .into_iter()
            .map(|p| p.tag)
            .collect();
        for run in &mut page.runs {
            run.alive = running.contains(&format!("{TAG_PREFIX}{}", run.run_id));
        }
        Ok(Response::new(page))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A home with an empty runs directory, and that directory.
    fn home() -> (tempfile::TempDir, PathBuf) {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".cua/agents");
        std::fs::create_dir_all(&root).unwrap();
        (home, root)
    }

    fn put(root: &Path, run: &str, file: &str, body: &[u8]) {
        std::fs::create_dir_all(root.join(run)).unwrap();
        std::fs::write(root.join(run).join(file), body).unwrap();
    }

    fn page(home: &Path, after: &str) -> ListAgentRunsResponse {
        read_page(home, None, after).unwrap()
    }

    fn ids(page: &ListAgentRunsResponse) -> Vec<&str> {
        page.runs.iter().map(|r| r.run_id.as_str()).collect()
    }

    #[test]
    fn only_run_directories_with_a_bounded_record_are_read() {
        let (home, root) = home();
        let root = root.as_path();
        put(root, "run-00000001", "meta.json", b"{\"a\":1}");
        put(root, "run-00000001", "state.json", b"{\"b\":2}");
        put(root, "run-00000002", "meta.json", b"{}");
        put(root, "run-00000003", "state.json", b"{}");
        put(root, "tools", "meta.json", b"{}");
        put(root, "run-bad name", "meta.json", b"{}");
        std::fs::write(root.join("run-file"), b"{}").unwrap();
        let big = vec![b' '; MAX_META_BYTES as usize + 1];
        put(root, "run-00000004", "meta.json", &big);
        put(root, "run-00000005", "meta.json", b"{}");
        put(
            root,
            "run-00000005",
            "state.json",
            &big[..MAX_STATE_BYTES as usize + 1],
        );

        let page = page(home.path(), "");
        assert_eq!(ids(&page), ["run-00000001", "run-00000002", "run-00000005"]);
        assert_eq!(page.runs[0].meta_json, b"{\"a\":1}");
        assert_eq!(page.runs[0].state_json, b"{\"b\":2}");
        assert!(page.runs[1].state_json.is_empty(), "no state yet");
        assert!(page.runs[2].state_json.is_empty(), "too large");
        assert!(page.next_run_id.is_empty());
    }

    #[test]
    fn no_runs_directory_is_no_runs() {
        let dir = tempfile::tempdir().unwrap();
        let none = ListAgentRunsResponse::default();
        assert_eq!(page(dir.path(), ""), none);
        std::fs::create_dir(dir.path().join(".cua")).unwrap();
        assert_eq!(page(dir.path(), ""), none);
        assert_eq!(page(&dir.path().join("no-home"), ""), none);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_runs_directory_is_refused() {
        use std::os::unix::fs::symlink;
        // Somewhere else, with a run that would be served.
        let (outside, runs) = home();
        put(&runs, "run-secret", "meta.json", b"secret");
        assert_eq!(ids(&page(outside.path(), "")), ["run-secret"]);

        let refused = |home: &Path| {
            let error = read_page(home, None, "").unwrap_err();
            assert_eq!(error.code(), Code::Unimplemented, "{error}");
        };
        let cua = tempfile::tempdir().unwrap();
        symlink(outside.path().join(".cua"), cua.path().join(".cua")).unwrap();
        refused(cua.path());

        let agents = tempfile::tempdir().unwrap();
        std::fs::create_dir(agents.path().join(".cua")).unwrap();
        symlink(&runs, agents.path().join(".cua/agents")).unwrap();
        refused(agents.path());

        // The home itself may be reached through a link.
        let base = tempfile::tempdir().unwrap();
        symlink(outside.path(), base.path().join("home")).unwrap();
        assert_eq!(ids(&page(&base.path().join("home"), "")), ["run-secret"]);
    }

    #[cfg(unix)]
    #[test]
    fn links_and_pipes_are_never_read() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::symlink;
        let (home, root) = home();
        let outside = home.path().join("outside");
        put(home.path(), "outside", "meta.json", b"secret");
        put(home.path(), "outside", "state.json", b"secret");
        symlink(&outside, root.join("run-linkdir")).unwrap();
        std::fs::create_dir(root.join("run-linkmeta")).unwrap();
        symlink(
            outside.join("meta.json"),
            root.join("run-linkmeta/meta.json"),
        )
        .unwrap();
        put(&root, "run-linkstate", "meta.json", b"{}");
        symlink(
            outside.join("state.json"),
            root.join("run-linkstate/state.json"),
        )
        .unwrap();
        std::fs::create_dir(root.join("run-pipe")).unwrap();
        let pipe = root.join("run-pipe/meta.json");
        let c = std::ffi::CString::new(pipe.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        std::fs::create_dir_all(root.join("run-dir/meta.json")).unwrap();
        put(&root, "run-real", "meta.json", b"{}");

        let page = page(home.path(), "");
        assert_eq!(ids(&page), ["run-linkstate", "run-real"]);
        assert!(page.runs[0].state_json.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn root_reads_only_what_the_user_owns() {
        assert_eq!(required_owner(0, 501).unwrap(), Some(501));
        assert_eq!(required_owner(0, 0).unwrap(), Some(0));
        assert_eq!(required_owner(501, 501).unwrap(), None);
        for uid in [0, 502] {
            let error = required_owner(501, uid).unwrap_err();
            assert_eq!(error.code(), Code::Unimplemented);
        }

        use std::os::unix::fs::MetadataExt as _;
        let (home, root) = home();
        put(&root, "run-1", "meta.json", b"{}");
        let me = std::fs::metadata(home.path()).unwrap().uid();
        let mine = read_page(home.path(), Some(me), "").unwrap();
        assert_eq!(ids(&mine), ["run-1"]);
        let error = read_page(home.path(), Some(me.wrapping_add(1)), "").unwrap_err();
        assert_eq!(error.code(), Code::Unimplemented);
    }

    #[test]
    fn the_first_ids_are_found_in_any_order() {
        // 0..1000 in an order that is neither rising nor falling.
        let names = || (0..1000).map(|i| Ok(format!("run-{:04}", i * 387 % 1000)));
        let want = |from: usize| -> Vec<String> {
            (from..from + 5).map(|i| format!("run-{i:04}")).collect()
        };
        assert_eq!(first_ids(names(), "", 5).unwrap(), want(0));
        assert_eq!(first_ids(names(), "run-0499", 5).unwrap(), want(500));
        assert_eq!(first_ids(names(), "run-0997", 5).unwrap().len(), 2);
        assert!(first_ids(names(), "run-0999", 5).unwrap().is_empty());
    }

    #[test]
    fn a_directory_with_too_many_entries_is_an_error() {
        // Any entry counts, not only runs: each one costs a look.
        let names = |n: usize| (0..n).map(|i| Ok(format!("other-{i}")));
        assert!(first_ids(names(MAX_DIR_ENTRIES), "", 5).unwrap().is_empty());
        let error = first_ids(names(MAX_DIR_ENTRIES + 1), "", 5).unwrap_err();
        assert_eq!(error.code(), Code::ResourceExhausted);
    }

    #[test]
    fn pages_cover_every_run_once() {
        let (home, root) = home();
        let total = MAX_PAGE_RUNS + 3;
        for i in (0..total).rev() {
            put(&root, &format!("run-{i:08x}"), "meta.json", b"{}");
        }
        let first = page(home.path(), "");
        let want: Vec<String> = (0..MAX_PAGE_RUNS).map(|i| format!("run-{i:08x}")).collect();
        assert_eq!(ids(&first), want);
        assert_eq!(first.next_run_id, want[MAX_PAGE_RUNS - 1]);
        let rest = page(home.path(), &first.next_run_id);
        assert_eq!(rest.runs.len(), 3);
        assert!(rest.next_run_id.is_empty());

        // A page ends by size too, and always fits one message.
        let (home, root) = self::home();
        for i in 0..3 {
            let body = vec![b' '; MAX_META_BYTES as usize];
            put(&root, &format!("run-{i}"), "meta.json", &body);
        }
        let first = page(home.path(), "");
        assert_eq!(ids(&first), ["run-0"]);
        assert_eq!(ids(&page(home.path(), &first.next_run_id)), ["run-1"]);
        const {
            assert!(
                PAGE_BYTES as u64 + MAX_META_BYTES + MAX_STATE_BYTES
                    < crate::config::MAX_MESSAGE_BYTES as u64
            )
        };
    }

    #[test]
    fn a_page_of_runs_without_a_record_does_not_end_the_list() {
        let (home, root) = home();
        for i in 0..MAX_PAGE_RUNS {
            std::fs::create_dir(root.join(format!("run-{i:08x}"))).unwrap();
        }
        put(&root, "run-real", "meta.json", b"{}");
        let first = page(home.path(), "");
        assert!(first.runs.is_empty());
        assert_eq!(first.next_run_id, format!("run-{:08x}", MAX_PAGE_RUNS - 1));
        let rest = page(home.path(), &first.next_run_id);
        assert_eq!(ids(&rest), ["run-real"]);
        assert!(rest.next_run_id.is_empty());
    }
}
