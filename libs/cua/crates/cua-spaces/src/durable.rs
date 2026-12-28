//! Durable Spaces: a Space on your machines that is created again on
//! another one, with the same name, when its machine goes away
//! (`SpaceCreate::durable`, `cua spaces create --on auto --durable`,
//! `create_space(durable=true)`).
//!
//! Whichever of your machines coordinates them keeps them (the coordinator
//! of the account's machines, which ships with Cua Spaces): this crate asks
//! it through [`PoolRequests`], which the cua daemon of Cua Spaces installs
//! ([`Spaces::set_pool`]). Without it a durable create fails and says so.
//!
//! A durable Space is otherwise a Space like any other: it is listed (with
//! [`SpaceInfo::durable`] set), found by its name, opened and used; deleting
//! it (by its name or its id) deletes it for good, wherever it is.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cua_sandbox_core::placement::On;
use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::{SpaceCreate, SpaceCreated, SpaceInfo, Spaces};

/// A request to whichever of the account's machines coordinates them:
/// `(status, body)` as it answered (HTTP-like status, JSON body).
pub trait PoolRequests: Send + Sync + 'static {
    /// One request (`durable_create`, `durable_get`, `durable_list`,
    /// `durable_delete`).
    fn request<'a>(
        &'a self,
        method: &'a str,
        params: Value,
    ) -> Pin<Box<dyn Future<Output = (u16, Value)> + Send + 'a>>;
}

/// How long a durable create waits for its first machine by default.
const READY_WITHIN: Duration = Duration::from_secs(15 * 60);
/// How long a durable create waits for a newly placed relay Space to appear in
/// the relay directory (or for the coordinator to move it to a newer copy).
const SHOW_WITHIN: Duration = Duration::from_secs(30);
/// Interval between `durable_get` polls while waiting for placement/visibility.
const POLL_EVERY: Duration = Duration::from_secs(2);

/// A durable Space's name: lower-case letters, digits, `-` and `.`, 48 at
/// most, starting with a letter or digit.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '.')
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
}

impl Spaces {
    /// Installs (or clears) what reaches the coordinator of the account's
    /// machines (the cua daemon of Cua Spaces does).
    pub fn set_pool(&self, pool: Option<Arc<dyn PoolRequests>>) {
        *self.inner.pool.write().expect("pool") = pool;
    }

    fn pool(&self) -> Result<Arc<dyn PoolRequests>> {
        self.inner
            .pool
            .read()
            .expect("pool")
            .clone()
            .ok_or_else(|| {
                Error::needs_cua_spaces("durable Spaces (kept on your machines by Cua Spaces)")
            })
    }

    async fn pool_call(&self, method: &str, params: Value) -> Result<Value> {
        let (status, body) = self.pool()?.request(method, params).await;
        if status == 200 {
            return Ok(body);
        }
        let msg = body["error"]
            .as_str()
            .unwrap_or("the coordinator of your machines failed")
            .to_string();
        Err(match status {
            400 => Error::InvalidArgument(msg),
            404 => Error::NotFound(msg),
            503 | 504 => Error::Timeout(msg),
            _ => Error::Agent(msg),
        })
    }

    /// Creates the durable Space `opts.name` (or returns it, when it exists
    /// with the same image and size) and waits until it runs on one of your
    /// machines (unless `opts.wait` is false).
    pub(crate) async fn create_durable(&self, opts: SpaceCreate) -> Result<SpaceCreated> {
        if !opts.volumes.is_empty() {
            return Err(Error::InvalidArgument(
                "a durable Space is created again by your machines when one goes away, with \
                 no client to serve a named volume to it: mount volumes in a Space that is \
                 not durable"
                    .into(),
            ));
        }
        match &opts.on {
            Some(On::Auto) => {}
            _ => {
                return Err(Error::InvalidArgument(
                    "a durable Space lives on your machines and moves when one goes away: \
                     create it with on=\"auto\" (`--on auto`)"
                        .into(),
                ));
            }
        }
        let name = opts
            .name
            .clone()
            .unwrap_or_else(|| format!("space-{}", crate::spaces::random_suffix()));
        if !valid_name(&name) {
            return Err(Error::InvalidArgument(format!(
                "{name:?}: a durable Space is named with lower-case letters, digits, `-` and \
                 `.` (48 at most)"
            )));
        }
        let spec = json!({
            "image": opts.image.clone().unwrap_or_default(),
            "kind": match opts.kind {
                cua_sandbox_core::placement::Kind::Auto => String::new(),
                k => k.as_str().to_string(),
            },
            "runtime": match &opts.runtime {
                cua_sandbox_core::placement::Runtime::Auto => String::new(),
                r => r.as_str().to_string(),
            },
            "cpus": opts.cpus.unwrap_or(0),
            "memory_mb": opts.memory_mb.unwrap_or(0),
            "headless": opts.headless,
        });
        let mut v = self
            .pool_call(
                "durable_create",
                json!({"name": name, "spec": spec, "wait": false}),
            )
            .await?;
        if opts.wait == Some(false) {
            return Ok(SpaceCreated::Starting(crate::spaces::PendingSpace {
                id: name,
                phase: "starting",
            }));
        }
        let deadline = Instant::now() + opts.timeout.unwrap_or(READY_WITHIN);
        let mut showing: Option<(String, Instant)> = None;
        loop {
            let space = v["space"].as_str().unwrap_or_default();
            let wait_until = if v["state"] == "running" && !space.is_empty() {
                match self.durable_info(&v).await {
                    Ok(info) => {
                        return Ok(SpaceCreated::Ready {
                            info,
                            reused: false,
                        });
                    }
                    Err(Error::NotFound(_))
                        if !space.starts_with("direct:") && self.relay_account().is_some() =>
                    {
                        let now = Instant::now();
                        let show_deadline = match &showing {
                            Some((prev, until)) if prev == space => *until,
                            _ => {
                                let until = (now + SHOW_WITHIN).min(deadline);
                                showing = Some((space.to_string(), until));
                                until
                            }
                        };
                        if now >= show_deadline {
                            return Err(Error::NotFound(format!(
                                "the durable Space {name} runs as {space}, which does not show yet"
                            )));
                        }
                        show_deadline
                    }
                    Err(e) => return Err(e),
                }
            } else {
                showing = None;
                if Instant::now() >= deadline {
                    return Err(Error::Timeout(format!(
                        "the durable Space {name} has no machine yet ({}); it keeps trying \
                         (`cua spaces ls`)",
                        v["error"]
                            .as_str()
                            .filter(|e| !e.is_empty())
                            .unwrap_or("waiting")
                    )));
                }
                deadline
            };
            let sleep_for = wait_until
                .saturating_duration_since(Instant::now())
                .min(POLL_EVERY);
            if !sleep_for.is_zero() {
                tokio::time::sleep(sleep_for).await;
            }
            v = self.pool_call("durable_get", json!({"name": name})).await?;
        }
    }

    /// The local Space id (`local:<name>`) when `space` is a `relay:<machine>`
    /// copy provided by this host.
    pub fn provided_local_id(&self, space: &str) -> Option<String> {
        let machine = space.strip_prefix("relay:")?;
        if machine.is_empty() {
            return None;
        }
        let dir = cua_host::Host::new(self.home_dir()).paths().dir.clone();
        cua_host::provided::load_provided(&dir)
            .ok()?
            .into_iter()
            .rev()
            .find(|p| p.relay_machine == machine && !p.local_space.is_empty())
            .map(|p| p.local_space)
    }

    /// [`Self::provided_local_id`], only when that local Space is in the
    /// registry (the same condition under which [`Spaces::list`] suppresses the
    /// duplicate `relay:` row).
    pub(crate) fn registered_provided_local_id(&self, space: &str) -> Option<String> {
        self.provided_local_id(space)
            .filter(|local| self.inner.registry.get(local).is_ok_and(|r| r.is_some()))
    }

    /// The `relay:<machine>` id of a Space provided by this host (`local:<name>`).
    pub(crate) fn provided_relay_id(&self, space: &str) -> Option<String> {
        if !space.starts_with("local:") {
            return None;
        }
        let dir = cua_host::Host::new(self.home_dir()).paths().dir.clone();
        cua_host::provided::load_provided(&dir)
            .ok()?
            .into_iter()
            .rev()
            .find(|p| p.local_space == space && !p.relay_machine.is_empty())
            .map(|p| format!("relay:{}", p.relay_machine))
    }

    fn provided_relay_map(&self) -> HashMap<String, String> {
        let dir = cua_host::Host::new(self.home_dir()).paths().dir.clone();
        cua_host::provided::load_provided(&dir)
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !p.local_space.is_empty() && !p.relay_machine.is_empty())
            .map(|p| (p.local_space, format!("relay:{}", p.relay_machine)))
            .collect()
    }

    /// Picks `key` from `list`, falling back to its deduplicated `local:` row
    /// when `key` is a `relay:<machine>` provided by this host.
    pub(crate) fn pick_listed(
        mut list: Vec<SpaceInfo>,
        key: &str,
        local: Option<&str>,
    ) -> Option<SpaceInfo> {
        let idx = list
            .iter()
            .position(|i| i.id == key)
            .or_else(|| local.and_then(|l| list.iter().position(|i| i.id == l)))?;
        Some(list.swap_remove(idx))
    }

    /// The Space a durable view is now, registered and marked.
    async fn durable_info(&self, v: &Value) -> Result<SpaceInfo> {
        let name = v["name"].as_str().unwrap_or_default().to_string();
        let space = v["space"].as_str().unwrap_or_default().to_string();
        self.remember_durable(&name, &space);
        let local = self.registered_provided_local_id(&space);
        if space.starts_with("direct:") {
            // On a machine added by address: registered with its token.
            let token = v["token"].as_str().unwrap_or_default();
            self.add(&space, Some(token.to_string()), Some(name.clone()))
                .await?;
        } else if local.is_none() {
            // On the relay: known once the directory lists it (on the host
            // that provides it locally, `list()` shows the local row and hides
            // the duplicate relay entry).
            if let Err(e) = self.relay_machines().await
                && matches!(e.tag(), "unauthenticated" | "permission_denied")
            {
                return Err(e);
            }
        }
        let mut info =
            Self::pick_listed(self.list()?, &space, local.as_deref()).ok_or_else(|| {
                Error::NotFound(format!(
                    "the durable Space {name} runs as {space}, which does not show yet"
                ))
            })?;
        info.durable = name.clone();
        info.name = name;
        Ok(info)
    }

    fn remember_durable(&self, name: &str, space: &str) {
        let mut g = self.inner.durable.lock().expect("durable");
        g.retain(|(n, _)| n != name);
        if !space.is_empty() {
            g.push((name.to_string(), space.to_string()));
        }
    }

    /// The durable Spaces as the coordinator keeps them (and this runtime
    /// remembers, so lists and names resolve without asking). Empty when
    /// there is no coordinator to ask.
    pub async fn durable_spaces(&self) -> Result<Vec<Value>> {
        if self.inner.pool.read().expect("pool").is_none() {
            return Ok(vec![]);
        }
        let v = self.pool_call("durable_list", Value::Null).await?;
        let all = v["spaces"].as_array().cloned().unwrap_or_default();
        *self.inner.durable.lock().expect("durable") = all
            .iter()
            .filter_map(|d| {
                let space = d["space"].as_str().filter(|s| !s.is_empty())?;
                Some((d["name"].as_str()?.to_string(), space.to_string()))
            })
            .collect();
        Ok(all)
    }

    /// The durable Space `key` names (its name, the id it runs as now, or its
    /// local provided Space id on the host running it).
    pub(crate) fn durable_of(&self, key: &str) -> Option<(String, String)> {
        let alias = self.provided_relay_id(key);
        self.inner
            .durable
            .lock()
            .expect("durable")
            .iter()
            .find(|(n, s)| n == key || s == key || alias.as_deref() == Some(s.as_str()))
            .cloned()
    }

    /// Marks the durable ones among `infos`.
    pub(crate) fn mark_durable(&self, infos: &mut [SpaceInfo]) {
        let entries = self.inner.durable.lock().expect("durable").clone();
        if entries.is_empty() {
            return;
        }
        let provided = self.provided_relay_map();
        for i in infos {
            let alias = provided.get(&i.id);
            if let Some((n, _)) = entries
                .iter()
                .find(|(_, s)| *s == i.id || alias.is_some_and(|a| a == s))
            {
                i.durable = n.clone();
                // Shown by its durable name, whichever copy it is now.
                i.name = n.clone();
            }
        }
    }

    /// Deletes the durable Space `name` for good, wherever it runs.
    pub(crate) async fn delete_durable(&self, name: &str) -> Result<String> {
        self.pool_call("durable_delete", json!({"name": name}))
            .await?;
        let space = self.durable_of(name).map(|(_, s)| s);
        self.remember_durable(name, "");
        if let Some(s) = space {
            let instance = self.inner.registry.meta(&s).map(|m| m.instance_id);
            let _ = self.inner.registry.remove(&s);
            if let Some(instance) = instance.filter(|i| !i.is_empty()) {
                self.retire_instance(&s, &instance, crate::instance::SpaceEnd::Deleted)
                    .await;
            }
            if let Ok(id) = crate::SpaceId::parse(&s) {
                self.forget_trust(&id, None);
            }
            let _ = self.relay_machines().await;
        }
        Ok(format!(
            "Deleted the durable Space {name} (it is not created again)."
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A coordinator that keeps one durable Space on `relay:space-1`.
    #[derive(Default)]
    struct FakePool {
        asked: Mutex<Vec<(String, Value)>>,
    }

    impl PoolRequests for FakePool {
        fn request<'a>(
            &'a self,
            method: &'a str,
            params: Value,
        ) -> Pin<Box<dyn Future<Output = (u16, Value)> + Send + 'a>> {
            self.asked
                .lock()
                .unwrap()
                .push((method.to_string(), params.clone()));
            let view = json!({"name": "research", "state": "running", "generation": 2,
                              "space": "relay:space-0123456789abcdef"});
            Box::pin(async move {
                match method {
                    "durable_list" => (200, json!({"spaces": [view]})),
                    "durable_delete" => (200, json!({"name": "research", "deleted": true})),
                    _ => (404, json!({"error": "no such request"})),
                }
            })
        }
    }

    fn spaces() -> (tempfile::TempDir, Spaces) {
        let dir = tempfile::tempdir().unwrap();
        let s = Spaces::builder().home(dir.path()).build();
        (dir, s)
    }

    #[tokio::test]
    async fn a_durable_space_needs_auto_and_the_coordinator() {
        let (_d, s) = spaces();
        let local = SpaceCreate {
            durable: true,
            ..Default::default()
        };
        let e = s.create(local).await.unwrap_err();
        assert!(matches!(e, Error::InvalidArgument(_)), "{e}");
        let auto = SpaceCreate {
            durable: true,
            on: Some(On::Auto),
            name: Some("research".into()),
            ..Default::default()
        };
        let e = s.create(auto.clone()).await.unwrap_err();
        assert!(matches!(e, Error::HostCapabilityMissing { .. }), "{e}");
        let bad = SpaceCreate {
            name: Some("Research".into()),
            ..auto
        };
        s.set_pool(Some(Arc::new(FakePool::default())));
        assert!(matches!(
            s.create(bad).await.unwrap_err(),
            Error::InvalidArgument(_)
        ));
    }

    #[tokio::test]
    async fn its_name_finds_it_and_deleting_it_deletes_it_for_good() {
        let (_d, s) = spaces();
        let pool = Arc::new(FakePool::default());
        s.set_pool(Some(pool.clone()));
        assert_eq!(s.durable_spaces().await.unwrap().len(), 1);
        assert_eq!(
            s.resolve("research").unwrap().to_string(),
            "relay:space-0123456789abcdef"
        );
        let msg = s.delete("research").await.unwrap();
        assert!(msg.contains("not created again"), "{msg}");
        // By its current id too: still the durable delete, never only the
        // copy (which the coordinator would create again).
        s.delete("relay:space-0123456789abcdef").await.unwrap();
        let deletes: Vec<Value> = pool
            .asked
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _)| m == "durable_delete")
            .map(|(_, p)| p.clone())
            .collect();
        assert_eq!(deletes, vec![json!({"name": "research"}); 2]);
    }

    #[test]
    fn durable_names() {
        assert!(valid_name("research"));
        assert!(valid_name("build-01.mac"));
        assert!(!valid_name("Research"));
        assert!(!valid_name("-x"));
        assert!(!valid_name(&"a".repeat(49)));
    }

    async fn mock_relay(machines: Arc<Mutex<Value>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let body = json!({ "machines": machines.lock().unwrap().clone() }).to_string();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        url
    }

    struct DynamicPool {
        view: Mutex<Value>,
        asked: Mutex<Vec<String>>,
    }

    impl PoolRequests for DynamicPool {
        fn request<'a>(
            &'a self,
            method: &'a str,
            _params: Value,
        ) -> Pin<Box<dyn Future<Output = (u16, Value)> + Send + 'a>> {
            self.asked.lock().unwrap().push(method.to_string());
            let view = self.view.lock().unwrap().clone();
            Box::pin(async move {
                match method {
                    "durable_create" | "durable_get" => (200, view),
                    "durable_list" => (200, json!({"spaces": [view]})),
                    "durable_delete" => (200, json!({"name": view["name"], "deleted": true})),
                    _ => (404, json!({"error": "no such request"})),
                }
            })
        }
    }

    /// On the host that provides a durable Space, `Spaces::list` deduplicates
    /// the `relay:<machine>` entry into `local:<copy>`. `create`, `list`,
    /// `resolve`, `find` and `delete` must all treat that local copy as the
    /// durable Space instead of failing with "does not show yet" (#6257).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_durable_space_provided_by_this_host_creates_lists_and_deletes() {
        let (dir, s) = spaces();
        let relay_id = "space-ebce253338e56802";
        let relay_space = format!("relay:{relay_id}");
        let local_space = "local:fmcheck-1a2b";
        s.registry()
            .upsert(
                cua_proto::daemon::v1::Space {
                    id: local_space.into(),
                    name: "fmcheck-1a2b".into(),
                    ..Default::default()
                },
                Default::default(),
            )
            .unwrap();
        let host_dir = cua_host::Host::new(dir.path()).paths().dir.clone();
        std::fs::create_dir_all(&host_dir).unwrap();
        cua_host::provided::update_provided(&host_dir, |all| {
            all.push(cua_host::provided::ProvidedSpace {
                relay_machine: relay_id.into(),
                local_space: local_space.into(),
                name: "fmcheck-1a2b".into(),
                ..Default::default()
            });
        })
        .unwrap();
        let machines = Arc::new(Mutex::new(json!([
            {"id": relay_id, "name": "fmcheck-1a2b", "online": true}
        ])));
        let url = mock_relay(machines).await;
        s.set_relay(Some(crate::relay::RelayAccount::new(
            &url,
            Arc::new(crate::relay::StaticToken("t".into())),
        )));
        let pool = Arc::new(DynamicPool {
            view: Mutex::new(json!({
                "name": "fmcheck",
                "state": "running",
                "generation": 1,
                "space": relay_space,
            })),
            asked: Mutex::default(),
        });
        s.set_pool(Some(pool.clone()));

        let created = s
            .create(SpaceCreate {
                durable: true,
                on: Some(On::Auto),
                name: Some("fmcheck".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .ready()
            .unwrap();
        assert_eq!(created.id, local_space);
        assert_eq!(created.durable, "fmcheck");
        assert_eq!(created.name, "fmcheck");

        // Listed once (as the local copy) and marked with its durable name.
        let listed = s.list_all().await.unwrap();
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(
            (
                listed[0].id.as_str(),
                listed[0].name.as_str(),
                listed[0].durable.as_str()
            ),
            (local_space, "fmcheck", "fmcheck")
        );

        // Durable name resolves to the local copy; canonical relay id stays
        // canonical; `find` succeeds for every spelling.
        assert_eq!(s.resolve("fmcheck").unwrap().to_string(), local_space);
        assert_eq!(s.resolve(&relay_space).unwrap().to_string(), relay_space);
        for key in ["fmcheck", local_space, relay_space.as_str()] {
            let found = s.find(key).await.unwrap();
            assert_eq!(found.id, local_space, "key={key}");
            assert_eq!(found.durable, "fmcheck", "key={key}");
        }

        // Deleting the local copy id deletes the durable Space for good.
        let msg = s.delete(local_space).await.unwrap();
        assert!(msg.contains("not created again"), "{msg}");
        assert!(
            pool.asked
                .lock()
                .unwrap()
                .iter()
                .any(|m| m == "durable_delete")
        );
    }

    /// When a remote relay durable Space is not in the directory yet (or the
    /// coordinator moves it to a newer generation while `create` polls),
    /// `create` retries `durable_get` within the deadline and picks up the new
    /// copy instead of failing immediately on the stale id.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn durable_create_retries_until_remote_relay_space_shows_or_moves() {
        let (_dir, s) = spaces();
        let machines = Arc::new(Mutex::new(json!([])));
        let url = mock_relay(machines.clone()).await;
        s.set_relay(Some(crate::relay::RelayAccount::new(
            &url,
            Arc::new(crate::relay::StaticToken("t".into())),
        )));
        let pool = Arc::new(DynamicPool {
            view: Mutex::new(json!({
                "name": "research",
                "state": "running",
                "generation": 1,
                "space": "relay:space-1111111111111111",
            })),
            asked: Mutex::default(),
        });
        s.set_pool(Some(pool.clone()));

        // Short timeout when the machine never shows fails with NotFound.
        let err = s
            .create(SpaceCreate {
                durable: true,
                on: Some(On::Auto),
                name: Some("research".into()),
                timeout: Some(Duration::from_millis(50)),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(matches!(err, Error::NotFound(_)), "{err}");

        // Move to generation 2 and publish it in the relay directory shortly
        // after `create` starts polling.
        let pool_bg = pool.clone();
        let machines_bg = machines.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            *pool_bg.view.lock().unwrap() = json!({
                "name": "research",
                "state": "running",
                "generation": 2,
                "space": "relay:space-2222222222222222",
            });
            *machines_bg.lock().unwrap() = json!([
                {"id": "space-2222222222222222", "name": "research-2222", "online": true}
            ]);
        });
        let created = s
            .create(SpaceCreate {
                durable: true,
                on: Some(On::Auto),
                name: Some("research".into()),
                timeout: Some(Duration::from_secs(10)),
                ..Default::default()
            })
            .await
            .unwrap()
            .ready()
            .unwrap();
        assert_eq!(created.id, "relay:space-2222222222222222");
        assert_eq!(created.durable, "research");
        assert_eq!(created.name, "research");
    }

    async fn mock_relay_status(status: &'static str, body: Value) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let body = body.to_string();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let body = body.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = sock.read(&mut buf).await;
                    let reply = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(reply.as_bytes()).await;
                });
            }
        });
        url
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn durable_create_aborts_immediately_on_relay_auth_errors() {
        for (status, expected_tag) in [
            ("401 Unauthorized", "unauthenticated"),
            ("403 Forbidden", "permission_denied"),
        ] {
            let (_dir, s) = spaces();
            let url = mock_relay_status(status, json!({"error": "denied"})).await;
            s.set_relay(Some(crate::relay::RelayAccount::new(
                &url,
                Arc::new(crate::relay::StaticToken("t".into())),
            )));
            let pool = Arc::new(DynamicPool {
                view: Mutex::new(json!({
                    "name": "research",
                    "state": "running",
                    "generation": 1,
                    "space": "relay:space-1111111111111111",
                })),
                asked: Mutex::default(),
            });
            s.set_pool(Some(pool.clone()));

            let started = Instant::now();
            let err = s
                .create(SpaceCreate {
                    durable: true,
                    on: Some(On::Auto),
                    name: Some("research".into()),
                    timeout: Some(Duration::from_secs(30)),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert_eq!(err.tag(), expected_tag, "status={status} err={err}");
            assert_eq!(
                *pool.asked.lock().unwrap(),
                vec!["durable_create"],
                "must not poll durable_get on {status}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "elapsed {:?} for {status}",
                started.elapsed()
            );
        }
    }

    #[test]
    fn provided_lookups_prefer_newest_entry() {
        let (dir, s) = spaces();
        let host_dir = cua_host::Host::new(dir.path()).paths().dir.clone();
        std::fs::create_dir_all(&host_dir).unwrap();
        cua_host::provided::update_provided(&host_dir, |all| {
            all.push(cua_host::provided::ProvidedSpace {
                relay_machine: "space-old".into(),
                local_space: "local:copy-a".into(),
                name: "copy-a".into(),
                ..Default::default()
            });
            all.push(cua_host::provided::ProvidedSpace {
                relay_machine: "space-new".into(),
                local_space: "local:copy-a".into(),
                name: "copy-a".into(),
                ..Default::default()
            });
            all.push(cua_host::provided::ProvidedSpace {
                relay_machine: "space-shared".into(),
                local_space: "local:first".into(),
                name: "first".into(),
                ..Default::default()
            });
            all.push(cua_host::provided::ProvidedSpace {
                relay_machine: "space-shared".into(),
                local_space: "local:second".into(),
                name: "second".into(),
                ..Default::default()
            });
        })
        .unwrap();
        assert_eq!(
            s.provided_relay_id("local:copy-a").as_deref(),
            Some("relay:space-new")
        );
        assert_eq!(
            s.provided_local_id("relay:space-shared").as_deref(),
            Some("local:second")
        );
    }
}
