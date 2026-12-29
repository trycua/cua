//! Which Space an id stands for right now.
//!
//! A Space's id names a place: `local:<name>` and `direct:<host:port>` are
//! used again as soon as another Space takes the name or the address, and a
//! relay machine id is chosen by whoever registers it. What must never pass
//! from one Space to the next (a Keyvault grant, rule or delivered login)
//! is bound to its *instance id* instead: 128 random bits made for this one
//! Space and dropped with it.
//!
//! - A local Space's is in its sandbox's own record, written when the
//!   sandbox is made (created or forked) and removed with it, whichever
//!   program deletes it.
//! - Every other Space's is in the registry ([`crate::registry::SpaceMeta`]).
//!
//! When a Space ends, [`SpaceRetirement`] is told, so what was bound to it
//! is closed too. Nothing depends on that for safety: the next Space has
//! another instance id whether or not the cleanup ran.

use std::sync::Arc;

use crate::{Error, Result, SpaceId, Spaces};

/// How a Space ended for this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpaceEnd {
    /// It was deleted, with everything in it.
    Deleted,
    /// It is about to be forgotten here but keeps running. It still answers
    /// while [`SpaceRetirement::retire`] runs.
    Forgotten,
    /// It can't be reached from here any more (its host was removed, or it
    /// left the relay directory) and may keep running.
    Unreachable,
}

/// Closes what is bound to a Space that ends (the daemon's Keyvault).
#[async_trait::async_trait]
pub trait SpaceRetirement: Send + Sync {
    /// `space` (its canonical id) ended; `instance` is its instance id.
    async fn retire(&self, space: &str, instance: &str, end: SpaceEnd);

    /// `space` was removed or deleted from here: what was learned to
    /// recognise it by (its sealing key) goes too, and whatever is added at
    /// its id next is trusted anew. Never called because a listing left it
    /// out, or because it was added again: the relay or the network decides
    /// those. `instance` is the instance id it had, if any.
    fn removed(&self, space: &str, instance: Option<&str>);
}

impl Spaces {
    /// Wires in (or clears) what is told when a Space ends.
    pub fn set_space_retirement(&self, retirement: Option<Arc<dyn SpaceRetirement>>) {
        *self.inner.retirement.write().expect("space retirement") = retirement;
    }

    /// The Space's instance id (see [`crate::instance`]), giving one to a
    /// Space from before they existed. An error when there is no such Space:
    /// its id is never an answer.
    pub fn instance_id(&self, id: &SpaceId) -> Result<String> {
        let canonical = id.to_string();
        let registry = &self.inner.registry;
        match id {
            SpaceId::Local { name } => {
                let id = self.inner.sandboxes.state().ensure_instance_id(name)?;
                if id.is_none() && registry.get(&canonical)?.is_some() {
                    return Err(Error::invalid(format!(
                        "{canonical} was not made by Cua on this computer (or was deleted), so \
                         it can't be told apart from another one with its name"
                    )));
                }
                id
            }
            SpaceId::Relay { machine_id }
                if self
                    .inner
                    .relay_cache
                    .lock()
                    .expect("relay cache")
                    .iter()
                    .any(|m| &m.id == machine_id) =>
            {
                Some(registry.ensure_instance_id(&canonical)?)
            }
            // The relay just said it has no such machine: whatever registers
            // under the id next is another Space, so none is named now.
            SpaceId::Relay { .. }
                if self
                    .inner
                    .relay_confirmed
                    .load(std::sync::atomic::Ordering::Acquire) =>
            {
                self.recorded_instance_id(id)
            }
            _ if registry.get(&canonical)?.is_some() => {
                Some(registry.ensure_instance_id(&canonical)?)
            }
            _ => None,
        }
        .ok_or(Error::NotFound(canonical))
    }

    /// The instance id already recorded for `id`, if any.
    pub(crate) fn recorded_instance_id(&self, id: &SpaceId) -> Option<String> {
        match id {
            SpaceId::Local { name } => self
                .inner
                .sandboxes
                .state()
                .load(name)
                .and_then(|s| s.instance_id().map(str::to_string)),
            _ => self
                .inner
                .registry
                .meta(&id.to_string())
                .map(|m| m.instance_id)
                .filter(|i| !i.is_empty()),
        }
    }

    /// The Space whose instance id is `instance`, if it still exists.
    pub fn space_of_instance(&self, instance: &str) -> Option<SpaceId> {
        if instance.is_empty() {
            return None;
        }
        let local = self
            .inner
            .sandboxes
            .state()
            .list_all()
            .into_iter()
            .find(|s| s.instance_id() == Some(instance))
            .map(|s| SpaceId::Local {
                name: s.name().to_string(),
            });
        local.or_else(|| {
            self.inner
                .registry
                .all_meta()
                .into_iter()
                .find(|(_, m)| m.instance_id == instance)
                .and_then(|(id, _)| SpaceId::parse(&id).ok())
        })
    }

    /// Tells the retirement hook, if one is wired in, that a Space ended.
    pub(crate) async fn retire_instance(&self, space: &str, instance: &str, end: SpaceEnd) {
        let hook = self
            .inner
            .retirement
            .read()
            .expect("space retirement")
            .clone();
        if let Some(hook) = hook {
            hook.retire(space, instance, end).await;
        }
    }

    /// Tells the retirement hook that `id` was removed or deleted from here
    /// ([`SpaceRetirement::removed`]).
    pub(crate) fn forget_trust(&self, id: &SpaceId, instance: Option<&str>) {
        let hook = self
            .inner
            .retirement
            .read()
            .expect("space retirement")
            .clone();
        if let Some(hook) = hook {
            hook.removed(&id.to_string(), instance);
        }
    }

    /// Ends `id`'s instance while the Space still answers: it is about to be
    /// forgotten here (or replaced by another at the same address).
    pub(crate) async fn end_instance(&self, id: &SpaceId) -> Result<()> {
        let Some(instance) = self.recorded_instance_id(id) else {
            return Ok(());
        };
        let canonical = id.to_string();
        self.retire_instance(&canonical, &instance, SpaceEnd::Forgotten)
            .await;
        self.inner.registry.end_instance(&canonical)?;
        Ok(())
    }

    /// Ends the instances of relay machines the directory (`listed`, just
    /// read) no longer has, recorded in the registry or not: a machine
    /// registered later under the same id is another Space.
    ///
    /// This sees only what a read of the directory shows. The relay gives a
    /// machine no identity of its registration ([`cua_host::relay::Machine`]
    /// has the id its owner chose and the time of its current session, which
    /// every reconnect changes), so one removed and registered again under
    /// its id between two reads is not told apart here.
    pub(crate) fn end_unlisted_relay_instances(&self, listed: &[crate::relay::RelayMachine]) {
        let registry = &self.inner.registry;
        let unlisted = |id: &str| {
            id.strip_prefix("relay:")
                .is_some_and(|m| !listed.iter().any(|l| l.id == m))
        };
        if !registry
            .all_meta()
            .iter()
            .any(|(id, m)| !m.instance_id.is_empty() && unlisted(id))
        {
            return;
        }
        let ended = registry.update_all_meta(|all| {
            all.iter_mut()
                .filter(|(id, m)| !m.instance_id.is_empty() && unlisted(id))
                .map(|(id, m)| (id.clone(), std::mem::take(&mut m.instance_id)))
                .collect::<Vec<_>>()
        });
        match ended {
            Ok(ended) if !ended.is_empty() => {
                let spaces = self.clone();
                tokio::spawn(async move {
                    for (id, instance) in ended {
                        spaces
                            .retire_instance(&id, &instance, SpaceEnd::Unreachable)
                            .await;
                    }
                });
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("unlisted relay Spaces not ended: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Ended(Mutex<Vec<(String, String, SpaceEnd)>>);

    #[async_trait::async_trait]
    impl SpaceRetirement for Ended {
        async fn retire(&self, space: &str, instance: &str, end: SpaceEnd) {
            let row = (space.to_string(), instance.to_string(), end);
            self.0.lock().unwrap().push(row);
        }

        fn removed(&self, space: &str, _: Option<&str>) {
            panic!("{space} was not removed by anyone");
        }
    }

    fn list(spaces: &Spaces, ids: &[&str]) {
        let rows = ids.iter().map(|id| crate::relay::RelayMachine {
            id: id.to_string(),
            ..Default::default()
        });
        *spaces.inner.relay_cache.lock().unwrap() = rows.collect();
    }

    #[tokio::test]
    async fn a_relay_machine_id_registered_again_is_another_space() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = Spaces::builder().home(dir.path()).build();
        let ended = Arc::new(Ended::default());
        spaces.set_space_retirement(Some(ended.clone()));
        let id = SpaceId::parse("relay:machine-one").unwrap();
        // Not listed, not recorded: no identity, and none made up.
        assert!(matches!(spaces.instance_id(&id), Err(Error::NotFound(_))));

        list(&spaces, &["machine-one", "machine-two"]);
        let first = spaces.instance_id(&id).unwrap();
        assert_ne!(first, "machine-one");
        assert_eq!(spaces.instance_id(&id).unwrap(), first);
        assert_eq!(spaces.space_of_instance(&first), Some(id.clone()));
        let other = spaces
            .instance_id(&SpaceId::parse("relay:machine-two").unwrap())
            .unwrap();

        // The directory no longer has it: it ends, the other one stays.
        list(&spaces, &["machine-two"]);
        let listed = spaces.inner.relay_cache.lock().unwrap().clone();
        spaces.end_unlisted_relay_instances(&listed);
        assert_eq!(spaces.space_of_instance(&first), None);
        assert!(spaces.space_of_instance(&other).is_some());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while ended.0.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            *ended.0.lock().unwrap(),
            [(
                "relay:machine-one".into(),
                first.clone(),
                SpaceEnd::Unreachable
            )]
        );

        list(&spaces, &["machine-one", "machine-two"]);
        assert_ne!(spaces.instance_id(&id).unwrap(), first);
    }

    #[tokio::test]
    async fn a_recorded_relay_space_ends_too_when_it_is_unlisted() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = Spaces::builder().home(dir.path()).build();
        let id = SpaceId::parse("relay:machine-one").unwrap();
        let record = cua_proto::daemon::v1::Space {
            id: id.to_string(),
            ..Default::default()
        };
        let registry = &spaces.inner.registry;
        registry.upsert(record, Default::default()).unwrap();
        let first = spaces.instance_id(&id).unwrap();
        list(&spaces, &["machine-one"]);
        let listed = spaces.inner.relay_cache.lock().unwrap().clone();
        spaces.end_unlisted_relay_instances(&listed);
        assert_eq!(spaces.instance_id(&id).unwrap(), first, "listed: stays");

        list(&spaces, &[]);
        spaces.end_unlisted_relay_instances(&[]);
        spaces
            .inner
            .relay_confirmed
            .store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(spaces.space_of_instance(&first), None);
        // Nothing is there now, so no identity is made up for what comes.
        assert!(matches!(spaces.instance_id(&id), Err(Error::NotFound(_))));
        list(&spaces, &["machine-one"]);
        assert_ne!(spaces.instance_id(&id).unwrap(), first);
    }

    #[tokio::test]
    async fn a_cached_connection_ends_with_the_instance_it_was_made_for() {
        use cua_spacesd_client::testing::{MockAuth, MockServer};
        let at = MockServer::start(MockAuth::default()).await;
        let dir = tempfile::tempdir().unwrap();
        let spaces = Spaces::builder().home(dir.path()).build();
        let direct = spaces.add(&at.url(), None, None).await.unwrap().id;
        let space = spaces.space(&direct).await.unwrap();
        let state = spaces.inner.sandboxes.state().dir().join("dev.json");
        std::fs::create_dir_all(state.parent().unwrap()).unwrap();
        let sandbox = |instance: &str| {
            let mut s = serde_json::to_value(cua_sandbox_core::state::LocalState {
                name: "dev".into(),
                ..Default::default()
            })
            .unwrap();
            s["instance_id"] = instance.into();
            std::fs::write(&state, s.to_string()).unwrap();
        };
        for key in [direct.as_str(), "relay:machine-one", "local:dev"] {
            let id = SpaceId::parse(key).unwrap();
            sandbox("one");
            if !matches!(id, SpaceId::Local { .. }) {
                spaces.inner.registry.ensure_instance_id(key).unwrap();
            }
            spaces
                .cache_connection(key.into(), space.clone(), None)
                .await;
            assert!(spaces.cached_connection(key).await.is_some(), "{key}");
            // Another process puts another Space there.
            sandbox("two");
            spaces.inner.registry.end_instance(key).unwrap();
            assert!(spaces.cached_connection(key).await.is_none(), "{key}");
            // It is gone for good, not only while the ids differ.
            sandbox("one");
            assert!(spaces.cached_connection(key).await.is_none(), "{key}");
        }
    }

    #[test]
    fn a_local_space_cua_did_not_make_has_no_identity() {
        let dir = tempfile::tempdir().unwrap();
        let spaces = Spaces::builder().home(dir.path()).build();
        let id = SpaceId::parse("local:other").unwrap();
        assert!(matches!(spaces.instance_id(&id), Err(Error::NotFound(_))));
        let record = cua_proto::daemon::v1::Space {
            id: "local:other".into(),
            ..Default::default()
        };
        spaces
            .inner
            .registry
            .upsert(record, Default::default())
            .unwrap();
        let e = spaces.instance_id(&id).unwrap_err().to_string();
        assert!(e.contains("not made by Cua"), "{e}");
    }
}
