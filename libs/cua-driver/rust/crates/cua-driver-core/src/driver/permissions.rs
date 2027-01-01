// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A client can replace its own policy. The user floor uses the same
//! publication mechanism but has only one writer, the local file reader.
//! Lock order for publication and snapshot construction is floor, client,
//! then session. No lock crosses a prompt, an OS call or a disk read.

use super::{Life, Phase, Refusal, Session};
use crate::{
    browser::ProcessFingerprint,
    os::{Os, Pid},
    restrictions::{Exclusions, Policy, Restrictions},
    wire::ProtectedConsentProvider,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};

/// The session lock owns every grant issued to a caller. Dropping the
/// sender revokes pending prompts and any approved browser attachments,
/// including attachments still being established on another task.
#[derive(Default)]
pub(super) struct GrantSet {
    pub(super) approvals: HashMap<String, Instant>,
    pub(super) launched_apps: HashMap<Pid, ProcessFingerprint>,
    validity: OnceLock<tokio::sync::watch::Sender<()>>,
}

impl GrantSet {
    pub(super) fn revocation(&self) -> tokio::sync::watch::Receiver<()> {
        self.validity
            .get_or_init(|| tokio::sync::watch::channel(()).0)
            .subscribe()
    }
}

#[derive(Default)]
struct State {
    rules: Restrictions,
    subscribers: Vec<Weak<Life>>,
    expiry: Option<Expiry>,
    timer: Option<tokio::task::AbortHandle>,
}

struct Expiry {
    deadline: Option<Instant>,
    idle: Option<Duration>,
    last: Instant,
}

impl Expiry {
    fn next(&self) -> Option<Instant> {
        self.deadline
            .into_iter()
            .chain(self.idle.and_then(|ttl| self.last.checked_add(ttl)))
            .min()
    }
}

impl State {
    fn publish(&mut self, rules: Restrictions, expiry: Option<Expiry>) {
        if let Some(timer) = self.timer.take() {
            timer.abort();
        }
        self.rules = rules;
        self.expiry = expiry;
        self.subscribers.retain(|weak| {
            let Some(life) = weak.upgrade() else {
                return false;
            };
            let mut state = life.state.lock().unwrap();
            state.invalidate();
            state.phase == Phase::Open
        });
    }

    fn expire(&mut self) -> bool {
        if self
            .expiry
            .as_ref()
            .and_then(Expiry::next)
            .is_some_and(|t| Instant::now() >= t)
        {
            self.publish(Policy::default().into(), None);
            true
        } else {
            false
        }
    }
}

#[derive(Default)]
pub(crate) struct LivePolicy {
    state: Mutex<State>,
    pub(crate) provider: Option<Arc<dyn ProtectedConsentProvider>>,
}

impl Drop for LivePolicy {
    fn drop(&mut self) {
        if let Ok(state) = self.state.get_mut() {
            if let Some(timer) = state.timer.take() {
                timer.abort();
            }
        }
    }
}

impl LivePolicy {
    pub(crate) fn new(
        rules: Restrictions,
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
    ) -> Self {
        Self {
            state: Mutex::new(State {
                rules,
                ..State::default()
            }),
            provider,
        }
    }

    pub(crate) fn subscribe(&self, life: &Arc<Life>) {
        let mut state = self.state.lock().unwrap();
        state.subscribers.retain(|s| s.strong_count() > 0);
        state.subscribers.push(Arc::downgrade(life));
    }

    pub(crate) fn current(&self) -> Restrictions {
        let mut state = self.state.lock().unwrap();
        state.expire();
        state.rules.clone()
    }

    pub(crate) fn publish_floor(&self, rules: Restrictions) {
        self.state.lock().unwrap().publish(rules, None);
    }

    pub(crate) fn replace(self: &Arc<Self>, policy: Policy) {
        let now = Instant::now();
        let expiry = (policy.ttl.is_some() || policy.idle_timeout.is_some()).then(|| Expiry {
            deadline: policy.ttl.map(|ttl| now.checked_add(ttl).unwrap_or(now)),
            idle: policy.idle_timeout,
            last: now,
        });
        let when = expiry.as_ref().and_then(Expiry::next);
        let mut state = self.state.lock().unwrap();
        state.publish(policy.into(), expiry);
        // Admission also checks the clock, including outside a Tokio runtime.
        if let (Some(when), Ok(runtime)) = (when, tokio::runtime::Handle::try_current()) {
            let owner = Arc::downgrade(self);
            state.timer = Some(
                runtime
                    .spawn(async move {
                        let mut wake = when;
                        loop {
                            tokio::time::sleep_until(wake.into()).await;
                            let Some(owner) = owner.upgrade() else { return };
                            let mut state = owner.state.lock().unwrap();
                            state.expire();
                            let Some(next) = state.expiry.as_ref().and_then(Expiry::next) else {
                                return;
                            };
                            wake = next;
                        }
                    })
                    .abort_handle(),
            );
        }
    }

    pub(crate) fn check_time(&self, touch: bool) {
        let mut state = self.state.lock().unwrap();
        state.expire();
        if touch {
            if let Some(expiry) = &mut state.expiry {
                expiry.last = Instant::now();
            }
        }
    }
}

/// Pinned from target resolution through the final admission point. A new
/// document invalidates the whole snapshot even if its verdict is unchanged.
pub(crate) struct Access {
    pub(crate) generation: u64,
    pub(crate) base: Restrictions,
    pub(crate) floor: Restrictions,
    pub(crate) client: Restrictions,
    pub(crate) effective: Restrictions,
    pub(crate) exclusions: Option<Arc<Exclusions>>,
}

impl<O: Os> Session<O> {
    pub fn set_policy(&self, policy: Policy) -> Result<(), Refusal> {
        if self.life.closed() {
            return Err(Refusal::SessionEnded);
        }
        self.client.replace(policy);
        Ok(())
    }

    pub(crate) fn access(&self) -> Arc<Access> {
        if let Some(access) = &self.life.state.lock().unwrap().access {
            return access.clone();
        }
        let user = self.driver.user_floor.policy.state.lock().unwrap();
        let client = self.client.state.lock().unwrap();
        let mut state = self.life.state.lock().unwrap();
        let generation = state.generation;
        state
            .access
            .get_or_insert_with(|| {
                let base = self.driver.managed_floor.intersect(&user.rules);
                let floor = base.intersect(&self.bound);
                let effective = floor.intersect(&client.rules);
                let exclusions = effective.exclusions();
                Arc::new(Access {
                    generation,
                    base,
                    floor,
                    client: client.rules.clone(),
                    effective,
                    exclusions,
                })
            })
            .clone()
    }

    pub(crate) async fn refresh_access(&self) -> Arc<Access> {
        self.driver.user_floor.refresh().await;
        self.client.check_time(false);
        self.access()
    }
}

#[cfg(test)]
mod tests;
