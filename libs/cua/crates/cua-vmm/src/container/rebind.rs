//! Replacing a stopped container without risking its files.
//!
//! Port bindings, the MAC address and the capabilities of a container are
//! fixed when it is created: giving a stopped sandbox other ones takes a new
//! container. The old one holds the sandbox's only copy of its files, so it is
//! left alone until the new one has them and runs:
//!
//! 1. the stopped container's filesystem is committed to an image of its own
//!    ([`REBIND_REPO`]);
//! 2. a container made from it, under a temporary name, with the old one's
//!    volumes, binds and published ports, is started (with new host ports when
//!    one is taken);
//! 3. the two trade names, and only then is the old one removed (never when
//!    something started it in the meantime) and the image untagged: the new
//!    container keeps the layers, and they go with it.
//!
//! A failure or a cancelled start before the names are traded removes the new
//! container, its egress rules and the image; the sandbox is as it was. Something
//! else may start the old container at any time until then, so its rules and the
//! egress record stay in place, and become the new one's only after the trade.

use std::collections::HashSet;
use std::future::Future;

use bollard::models::{ContainerInspectResponse, Mount, MountType, MountVolumeOptions};
use bollard::query_parameters::{RemoveImageOptions, RemoveVolumeOptions, RenameContainerOptions};

use super::*;

/// Engine repository of the images a stopped container's files are in while it
/// is replaced.
pub const REBIND_REPO: &str = "cua-vmm/rebind";

/// On a container that replaced another: the anonymous volumes it took over
/// (comma separated). The engine takes them for named ones, so they are removed
/// with the container by name.
const LABEL_VOLUMES: &str = "ai.cua.volumes";

/// What a replacement takes over from the container it replaces.
pub(super) struct Carried {
    /// The name it is created under, until it takes the sandbox's.
    pub(super) container_name: String,
    /// The key of the resolv.conf it mounts.
    pub(super) resolv_key: Option<String>,
    binds: Vec<String>,
    volumes: Vec<Mount>,
}

/// The guest path of bind `b` (`source:/target[:options]`).
fn bind_target(b: &str) -> Option<&str> {
    b.rsplit(':').find(|s| s.starts_with('/'))
}

impl Carried {
    fn of(i: &ContainerInspectResponse, container_name: String) -> Self {
        let binds = i.host_config.as_ref().and_then(|h| h.binds.as_ref());
        let volumes = i
            .mounts
            .iter()
            .flatten()
            .filter(|m| m.typ.as_deref() == Some("volume"))
            .filter_map(|m| {
                Some(Mount {
                    typ: Some(MountType::VOLUME),
                    source: Some(m.name.clone().filter(|n| !n.is_empty())?),
                    target: Some(m.destination.clone()?),
                    read_only: Some(m.rw == Some(false)),
                    // As it is, also when it is empty.
                    volume_options: Some(MountVolumeOptions {
                        no_copy: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
            })
            .collect();
        Self {
            container_name,
            resolv_key: egress::resolv_bind_key(binds),
            binds: binds
                .into_iter()
                .flatten()
                .filter(|b| bind_target(b) != Some(egress::RESOLV_TARGET))
                .cloned()
                .collect(),
            volumes,
        }
    }

    /// Adds the binds and volumes to `body`, except where it mounts something
    /// itself.
    pub(super) fn apply(&self, body: &mut ContainerCreateBody) {
        let hc = body.host_config.get_or_insert_with(Default::default);
        let binds = hc.binds.get_or_insert_with(Vec::new);
        let mut taken: HashSet<String> = binds
            .iter()
            .filter_map(|b| bind_target(b))
            .map(str::to_string)
            .collect();
        for b in &self.binds {
            if bind_target(b).is_some_and(|t| taken.insert(t.to_string())) {
                binds.push(b.clone());
            }
        }
        let volumes: Vec<Mount> = self
            .volumes
            .iter()
            .filter(|v| v.target.as_ref().is_some_and(|t| !taken.contains(t)))
            .cloned()
            .collect();
        let names: Vec<&str> = volumes.iter().filter_map(|v| v.source.as_deref()).collect();
        let labels = body.labels.get_or_insert_with(Default::default);
        labels.remove(LABEL_VOLUMES);
        if !volumes.is_empty() {
            labels.insert(LABEL_VOLUMES.into(), names.join(","));
            hc.mounts.get_or_insert_with(Vec::new).extend(volumes);
        }
    }
}

/// The volumes container `i` took over ([`LABEL_VOLUMES`]) and mounts: a
/// container made from an image of it has the label too, not the volumes.
fn carried_volumes(i: &ContainerInspectResponse) -> Vec<String> {
    let label = i
        .config
        .as_ref()
        .and_then(|c| c.labels.as_ref())
        .and_then(|l| l.get(LABEL_VOLUMES))
        .map(String::as_str)
        .unwrap_or_default();
    i.mounts
        .iter()
        .flatten()
        .filter_map(|m| m.name.clone())
        .filter(|n| !n.is_empty() && label.split(',').any(|v| v == n))
        .collect()
}

/// Untags `image`; its layers stay for the container made from it.
async fn untag(docker: &Docker, image: &str) {
    let opts = RemoveImageOptions {
        force: true,
        noprune: true,
        ..Default::default()
    };
    if let Err(e) = docker.remove_image(image, Some(opts), None).await
        && !is_not_found(&e)
    {
        tracing::debug!(image, error = %e, "could not untag a replaced container's image");
    }
}

/// Removes container `id`; its volumes stay (they are the old container's).
/// Returns whether it is gone.
async fn discard(docker: &Docker, id: &str) -> bool {
    let opts = RemoveContainerOptions {
        force: true,
        ..Default::default()
    };
    if let Err(e) = docker.remove_container(id, Some(opts)).await
        && !is_not_found(&e)
    {
        tracing::warn!(container = id, error = %e, "could not remove an unused replacement container");
        return false;
    }
    true
}

/// A container made to replace another, and its egress rules.
#[derive(Default)]
struct Replacement {
    id: String,
    mac: String,
    /// The table its rules go to; `None`: it gets none.
    table: Option<String>,
    /// Its egress record, until it is the sandbox's.
    record: Option<egress::Kept>,
}

impl Replacement {
    /// Removes the container, then its rules: they stay while it may run.
    async fn discard(&self, docker: &Docker, rules: &egress::TableRemover) {
        if !discard(docker, &self.id).await {
            return;
        }
        let mut tables: Vec<String> = self.table.iter().cloned().collect();
        tables.extend(self.record.as_ref().and_then(|k| k.table.clone()));
        tables.dedup();
        rules.remove(&self.id, &tables).await;
    }
}

/// What an unfinished replacement made, removed when it is dropped.
struct Unfinished {
    docker: Docker,
    rules: egress::TableRemover,
    container: Option<Replacement>,
    image: Option<String>,
}

impl Unfinished {
    async fn drop_container(&mut self) {
        if let Some(new) = &self.container {
            new.discard(&self.docker, &self.rules).await;
            self.container = None;
        }
    }

    async fn undo(mut self) {
        self.drop_container().await;
        self.drop_image().await;
    }

    async fn drop_image(&mut self) {
        if let Some(image) = &self.image {
            untag(&self.docker, image).await;
            self.image = None;
        }
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        let (container, image) = (self.container.take(), self.image.take());
        if container.is_none() && image.is_none() {
            return;
        }
        let (docker, rules) = (self.docker.clone(), self.rules.clone());
        crate::cleanup::spawn(async move {
            if let Some(new) = container {
                new.discard(&docker, &rules).await;
            }
            if let Some(image) = image {
                untag(&docker, &image).await;
            }
        });
    }
}

/// The run a container is in: it changes with every start.
fn run_of(i: &ContainerInspectResponse) -> Option<String> {
    i.state.as_ref().and_then(|s| s.started_at.clone())
}

fn is_live(i: &ContainerInspectResponse) -> bool {
    i.state.as_ref().and_then(|s| s.running) == Some(true)
        || ContainerRuntime::status_from(i) != Status::Stopped
}

/// The two containers of a trade.
struct Trade {
    docker: Docker,
    name: String,
    old: String,
    new: String,
    /// [`run_of`] the old container when its files were read.
    run: Option<String>,
    /// The old container's anonymous volumes go with it (the new one did not
    /// take them over).
    drop_volumes: bool,
}

impl Trade {
    async fn rename(&self, id: &str, to: &str) -> Result<()> {
        let opts = RenameContainerOptions { name: to.into() };
        self.docker
            .rename_container(id, opts)
            .await
            .map_err(engine_err)
    }

    /// Gives the new container the sandbox's name and returns the one the old
    /// container has now. On an error the old one has its name and files.
    async fn swap(&self) -> Result<String> {
        let name = &self.name;
        let i = self
            .docker
            .inspect_container(&self.old, None)
            .await
            .map_err(engine_err)?;
        if is_live(&i) || run_of(&i) != self.run || !is_named(&i, name) {
            return Err(VmmError::other(format!(
                "{name} was started or renamed by something else while it was being given new \
                 ports; it was left as it is"
            )));
        }
        let aside = format!("{name}.old.{}", host::random_hex(6)?);
        self.rename(&self.old, &aside).await?;
        if let Err(e) = self.rename(&self.new, name).await {
            return Err(match self.rename(&self.old, name).await {
                Ok(()) => e,
                Err(back) => VmmError::Engine(format!(
                    "{e}; {name}'s container and its files are kept as '{aside}', which could not \
                     be renamed back: {back}"
                )),
            });
        }
        Ok(aside)
    }

    /// Removes the old container, named `aside` by now. Returns whether it is
    /// gone.
    async fn remove_old(&self, aside: &str) -> bool {
        // Not forced: the engine refuses to remove it if it was started after all.
        let opts = RemoveContainerOptions {
            force: false,
            v: self.drop_volumes,
            ..Default::default()
        };
        if let Err(e) = self.docker.remove_container(&self.old, Some(opts)).await
            && !is_not_found(&e)
        {
            tracing::warn!(container = aside, error = %e, "could not remove a replaced container");
            return false;
        }
        true
    }

    /// Puts replacement `made` in the old container's place, and only then its
    /// egress record and rules in the old one's. `seen`: the record it was made
    /// from. Returns whether the sandbox's policy or settings were changed since.
    /// On an error the old container is as it was and `made` is gone.
    async fn replace(self, mut made: Unfinished, seen: Option<egress::Kept>) -> Result<bool> {
        let aside = match self.swap().await {
            Ok(aside) => aside,
            Err(e) => {
                made.undo().await;
                return Err(e);
            }
        };
        let new = made.container.take().unwrap_or_default();
        let gone = self.remove_old(&aside).await;
        let taken = egress::take_over(&self.name, seen.as_ref(), new.record, &new.mac);
        // One that is still there may run: it keeps its rules.
        if gone {
            made.rules
                .remove(&self.name, taken.old_table.as_slice())
                .await;
        }
        made.drop_image().await;
        Ok(taken.changed)
    }
}

impl ContainerRuntime {
    /// Runs `trade`, of container `old` for `new`, to the end, also when the
    /// caller stops waiting halfway.
    async fn trade<T: Send + 'static>(
        &self,
        old: String,
        new: String,
        trade: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let done = crate::cleanup::complete_or_undo(trade, |_| async {}).await?;
        // A claim by this process stays with the sandbox.
        let mut claimed = self
            .claimed_creates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(create) = claimed.remove(&old) {
            claimed.insert(new, create);
        }
        Ok(done)
    }

    /// Commits stopped container `id` to `image` (`repo:tag`), removing the
    /// image again when the caller stops waiting.
    async fn commit_for_rebind(&self, id: &str, repo: &str, tag: &str) -> Result<()> {
        let docker = self.bulk_docker();
        let undo = self.docker.clone();
        let opts = commit_options(id, repo, tag, false);
        let image = format!("{repo}:{tag}");
        crate::cleanup::complete_or_undo(
            async move {
                docker
                    .commit_container(opts, bollard::models::ContainerConfig::default())
                    .await
            },
            move |_| async move { untag(&undo, &image).await },
        )
        .await
        .map(drop)
        .map_err(|e| bulk_err("saving the files of a stopped container", e))
    }

    /// Replaces stopped container `id` of `spec`'s sandbox by a running one with
    /// its files, volumes, binds and labels, `spec`'s ports added to its own,
    /// new host ports, and the MAC and capabilities an egress policy needs.
    /// Returns the new container's id. On an error, the old container still is
    /// the sandbox, with everything it had.
    pub(super) async fn replace_stopped(&self, spec: &StartSpec, id: &str) -> Result<String> {
        let name = &spec.name;
        let i = self
            .inspect(id)
            .await?
            .ok_or_else(|| VmmError::NotFound(name.clone()))?;
        if is_live(&i) {
            return Err(VmmError::other(format!(
                "{name} is not stopped; it can't be given new ports"
            )));
        }
        let rules = self.table_remover().await;
        let suffix = host::random_hex(6)?;
        let tag = format!("{name}.{suffix}");
        self.commit_for_rebind(id, REBIND_REPO, &tag).await?;
        let image = format!("{REBIND_REPO}:{tag}");
        let mut made = Unfinished {
            docker: self.docker.clone(),
            rules,
            container: None,
            image: Some(image.clone()),
        };

        let mut spec = spec.clone();
        for p in Self::published(&i) {
            if !spec.ports.contains(&p) {
                spec.ports.push(p);
            }
        }
        let labels = i
            .config
            .as_ref()
            .and_then(|c| c.labels.clone())
            .unwrap_or_default();
        let mut attempt = 0;
        let (new, seen) = loop {
            attempt += 1;
            let seen = match egress::kept(name) {
                Ok(k) => k,
                Err(e) => {
                    made.undo().await;
                    return Err(e);
                }
            };
            let carried = Carried::of(&i, format!("{name}.new.{suffix}"));
            let created = self
                .create(
                    name,
                    &image,
                    &spec,
                    labels.clone(),
                    None,
                    None,
                    CreateEgress::Replace(carried),
                )
                .await;
            let created = match created {
                Ok(c) => c,
                Err(e) => {
                    made.undo().await;
                    return Err(e);
                }
            };
            let new = made.container.insert(Replacement {
                table: egress::enforced(seen.as_ref())
                    .map(|_| crate::egress::engine_table(&created.mac)),
                record: seen.clone().map(|k| k.copied(false)),
                id: created.id.clone(),
                mac: created.mac,
            });
            let started = self
                .start_replacement(name, &created.id, &mut new.record)
                .await;
            let Err(e) = started else {
                break (created.id, seen);
            };
            let msg = e.to_string();
            if attempt < PORT_CONFLICT_ATTEMPTS && is_port_conflict(&msg) {
                made.drop_container().await;
                tracing::info!(name, attempt, error = %msg, "host port taken; starting with new ones");
                continue;
            }
            made.undo().await;
            return Err(e);
        };
        let trade = Trade {
            docker: self.docker.clone(),
            name: name.clone(),
            old: id.to_string(),
            new: new.clone(),
            run: run_of(&i),
            drop_volumes: false,
        };
        let changed = self
            .trade(id.to_string(), new.clone(), trade.replace(made, seen))
            .await?;
        if changed {
            // It runs under the policy from before the change.
            let policed = match egress::kept(name) {
                Ok(k) => {
                    let policy = k.map(|k| k.policy).unwrap_or_default();
                    self.police(name, &new, &policy).await
                }
                Err(e) => Err(e),
            };
            if let Err(e) = policed {
                let _ = self
                    .docker
                    .kill_container(
                        &new,
                        None::<bollard::query_parameters::KillContainerOptions>,
                    )
                    .await;
                return Err(e);
            }
        }
        Ok(new)
    }

    /// Replaces never-started container `name` (`id`, `i`) by one with `env` and
    /// `ports` added to its published ports; everything else (image,
    /// command, labels, runtime, restore annotation) is kept. Returns the
    /// new container's id; on an error the old one is as it was.
    pub(super) async fn recreate(
        &self,
        name: &str,
        id: &str,
        i: &ContainerInspectResponse,
        env: Vec<String>,
        ports: &[u16],
    ) -> Result<String> {
        let cfg = i.config.clone().unwrap_or_default();
        let mut hc = i.host_config.clone().unwrap_or_default();
        let mut bindings = hc.port_bindings.clone().unwrap_or_default();
        let mut exposed = cfg.exposed_ports.clone().unwrap_or_default();
        for p in ports {
            let key = format!("{p}/tcp");
            if !exposed.contains(&key) {
                exposed.push(key.clone());
            }
            bindings.entry(key).or_insert_with(|| {
                Some(vec![PortBinding {
                    host_ip: Some("127.0.0.1".into()),
                    host_port: Some(String::new()),
                }])
            });
        }
        hc.port_bindings = Some(bindings);
        let mut labels = cfg.labels;
        let mac = crate::egress::new_engine_mac()?;
        let networking_config = self.mac_config(name, &egress::tree_of(name)?, &mac).await?;
        if networking_config.is_some() {
            labels
                .get_or_insert_with(Default::default)
                .insert(egress::LABEL_MAC.into(), mac);
        }
        if egress::blocks(name)? {
            hc.cap_drop = Some(vec!["NET_RAW".into()]);
        }
        let body = ContainerCreateBody {
            image: cfg.image,
            env: Some(env),
            entrypoint: cfg.entrypoint,
            cmd: cfg.cmd,
            labels,
            exposed_ports: (!exposed.is_empty()).then_some(exposed),
            working_dir: cfg.working_dir,
            user: cfg.user,
            stop_signal: cfg.stop_signal,
            // Kept as created (off, see `create_body`).
            healthcheck: cfg.healthcheck.or_else(|| Some(no_healthcheck())),
            host_config: Some(hc),
            networking_config,
            ..Default::default()
        };
        let temporary = format!("{name}.new.{}", host::random_hex(6)?);
        let new = self
            .create_container_with_body(&temporary, None, body)
            .await?;
        let trade = Trade {
            docker: self.docker.clone(),
            name: name.to_string(),
            old: id.to_string(),
            new: new.clone(),
            run: run_of(i),
            drop_volumes: true,
        };
        let swapped = async move {
            let aside = trade.swap().await?;
            trade.remove_old(&aside).await;
            Ok(())
        };
        if let Err(e) = self.trade(id.to_string(), new.clone(), swapped).await {
            self.remove_force(&new).await;
            return Err(e);
        }
        Ok(new)
    }

    /// Removes the volumes deleted container `i` had taken over.
    pub(super) async fn remove_carried_volumes(&self, i: &ContainerInspectResponse) {
        for v in carried_volumes(i) {
            // Not forced: one that something else mounts stays.
            let r = self.docker.remove_volume(&v, None::<RemoveVolumeOptions>);
            if let Err(e) = r.await {
                tracing::debug!(volume = v, error = %e, "could not remove a deleted container's volume");
            }
        }
    }
}

#[cfg(all(test, unix))]
#[path = "rebind_tests.rs"]
mod tests;
