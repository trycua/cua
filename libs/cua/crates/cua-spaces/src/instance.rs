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
    /// read) no longer has: a machine registered later under the same id is
    /// another Space. One recorded in the registry on its own stands.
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
        let Ok(recorded) = registry.list() else {
            return;
        };
        let ended = registry.update_all_meta(|all| {
            all.iter_mut()
                .filter(|(id, m)| {
                    !m.instance_id.is_empty()
                        && unlisted(id)
                        && !recorded.iter().any(|s| &s.id == *id)
                })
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
