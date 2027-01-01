// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native resources a session owns: each is removed when its session ends,
//! even one whose creation was still running at the time.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

struct State<K> {
    owned: HashMap<String, Vec<K>>,
    creating: HashMap<String, Creating>,
}

/// Creates still running for one session, and how many times that session has
/// ended since the first of them started. An end bumps `ends` even when the
/// same id is revived before a create finishes, so the create can tell its
/// session episode is gone.
#[derive(Default)]
struct Creating {
    in_flight: usize,
    ends: u64,
}

/// The resources of one kind, by the session that owns them.
pub struct SessionResources<K> {
    state: Arc<Mutex<State<K>>>,
    remove: Arc<dyn Fn(K) + Send + Sync>,
}

fn lock<K>(state: &Mutex<State<K>>) -> MutexGuard<'_, State<K>> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl<K: Copy + PartialEq + Send + 'static> SessionResources<K> {
    /// `remove` destroys one resource. It runs when the owning session ends.
    pub fn new(remove: impl Fn(K) + Send + Sync + 'static) -> Self {
        let remove: Arc<dyn Fn(K) + Send + Sync> = Arc::new(remove);
        let state = Arc::new(Mutex::new(State {
            owned: HashMap::new(),
            creating: HashMap::new(),
        }));
        let (ending, end) = (Arc::downgrade(&state), remove.clone());
        crate::session::register_session_end_hook(move |session| {
            if let Some(state) = ending.upgrade() {
                release(&state, session).for_each(&*end);
            }
        });
        Self { state, remove }
    }

    /// Run `create` on the blocking pool and record what it made for
    /// `session` in the same task, so a caller cancelled mid-create still
    /// leaves the resource owned and released when the session ends. If the
    /// session ended while the resource was being created, its cleanup has
    /// already run, so the resource is removed here and `ended` words the
    /// refusal.
    pub fn create<T: Send + 'static>(
        &self,
        session: String,
        create: impl FnOnce() -> Result<T, String> + Send + 'static,
        key: fn(&T) -> K,
        ended: fn(&str, &T) -> String,
    ) -> tokio::task::JoinHandle<Result<T, String>> {
        let (state, remove) = (self.state.clone(), self.remove.clone());
        let episode = {
            let mut state = lock(&state);
            let creating = state.creating.entry(session.clone()).or_default();
            creating.in_flight += 1;
            creating.ends
        };
        tokio::task::spawn_blocking(move || {
            let created = create();
            let gone = {
                let mut state = lock(&state);
                let gone = match state.creating.get_mut(&session) {
                    Some(creating) => {
                        let gone = creating.ends != episode;
                        creating.in_flight -= 1;
                        if creating.in_flight == 0 {
                            state.creating.remove(&session);
                        }
                        gone
                    }
                    None => false,
                };
                if let (Ok(made), false) = (&created, gone) {
                    let owned = state.owned.entry(session.clone()).or_default();
                    if !owned.contains(&key(made)) {
                        owned.push(key(made));
                    }
                }
                gone
            };
            let made = created?;
            if gone {
                remove(key(&made));
                return Err(ended(&session, &made));
            }
            Ok(made)
        })
    }

    /// The resource is gone already: no session removes it again.
    pub fn forget(&self, key: K) {
        for owned in lock(&self.state).owned.values_mut() {
            owned.retain(|held| *held != key);
        }
    }
}

/// What `session` owned, now owned by nobody.
fn release<K>(state: &Mutex<State<K>>, session: &str) -> impl Iterator<Item = K> {
    let mut state = lock(state);
    if let Some(creating) = state.creating.get_mut(session) {
        creating.ends += 1;
    }
    state.owned.remove(session).into_iter().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{fire_session_end, revive_session};

    type Removed = Arc<Mutex<Vec<u32>>>;

    fn displays() -> (Removed, SessionResources<u32>) {
        let removed = Removed::default();
        let log = removed.clone();
        let all = SessionResources::new(move |key| log.lock().unwrap().push(key));
        (removed, all)
    }

    fn owned_by(all: &SessionResources<u32>, session: &str) -> Vec<u32> {
        lock(&all.state)
            .owned
            .get(session)
            .cloned()
            .unwrap_or_default()
    }

    /// Start a create for `session` that finishes with `key` once the
    /// returned sender fires.
    fn blocked_create(
        all: &SessionResources<u32>,
        session: &str,
        key: u32,
    ) -> (
        std::sync::mpsc::Sender<()>,
        tokio::task::JoinHandle<Result<u32, String>>,
    ) {
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let task = all.create(
            session.to_owned(),
            move || {
                finished.recv().unwrap();
                Ok(key)
            },
            |key| *key,
            |session, key| format!("{session} ended while {key} was being created"),
        );
        (finish, task)
    }

    #[tokio::test]
    async fn a_session_end_removes_what_the_session_owns_but_nothing_forgotten() {
        let (removed, all) = displays();
        for (session, key) in [("owns-a", 9001), ("owns-b", 9001), ("owns-a", 9005)] {
            let (finish, task) = blocked_create(&all, session, key);
            finish.send(()).unwrap();
            assert_eq!(task.await.unwrap(), Ok(key));
        }
        all.forget(9001);
        assert_eq!(owned_by(&all, "owns-a"), [9005]);
        assert!(owned_by(&all, "owns-b").is_empty());
        assert!(fire_session_end("owns-a"));
        assert_eq!(*removed.lock().unwrap(), [9005]);
        assert!(owned_by(&all, "owns-a").is_empty());
    }

    #[tokio::test]
    async fn a_resource_created_after_its_caller_is_cancelled_is_still_owned() {
        let (removed, all) = displays();
        let (finish, task) = blocked_create(&all, "owner-cancelled", 9002);
        drop(task);
        finish.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while owned_by(&all, "owner-cancelled").is_empty() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(owned_by(&all, "owner-cancelled"), [9002]);
        assert!(removed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_resource_created_across_a_session_end_is_removed_even_after_a_revive() {
        let (removed, all) = displays();
        for (session, key, revive) in [("ended-mid", 9003, false), ("revived-mid", 9004, true)] {
            let (finish, task) = blocked_create(&all, session, key);
            assert!(fire_session_end(session));
            assert!(!revive || revive_session(session));
            finish.send(()).unwrap();
            assert_eq!(
                task.await.unwrap(),
                Err(format!("{session} ended while {key} was being created"))
            );
            assert!(removed.lock().unwrap().contains(&key));
            assert!(owned_by(&all, session).is_empty());
        }
    }
}
