// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A client can replace its own policy. The user floor uses the same
//! publication mechanism but has only one writer, the local file reader.
//! Lock order for publication and snapshot construction is floor, client,
//! then session. No lock crosses a prompt, an OS call or a disk read.

use super::{Life, Phase, Refusal, Session, SessionState};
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

/// At most one task per session, even with several prompt grants. The
/// timer only holds a weak reference. Admission checks the clocks as well.
pub(super) struct Alarm {
    wake: Instant,
    task: tokio::task::AbortHandle,
}

impl Drop for Alarm {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Life {
    fn session_deadline(&self, state: &SessionState) -> Option<Instant> {
        self.expires
            .into_iter()
            .chain(self.idle.and_then(|ttl| state.last.checked_add(ttl)))
            .min()
    }

    pub(super) fn authorization_expired(&self, state: &SessionState) -> bool {
        state.expired
            || self
                .session_deadline(state)
                .is_some_and(|end| end <= Instant::now())
            || state
                .access
                .as_ref()
                .is_some_and(|a| a.effective.is_expired())
    }

    pub(super) fn arm(self: &Arc<Self>, state: &mut SessionState) {
        if state.phase != Phase::Open || state.expired {
            return;
        }
        let manifest = state
            .access
            .as_ref()
            .and_then(|a| a.effective.manifest_remaining())
            .and_then(|remaining| Instant::now().checked_add(remaining));
        let Some(wake) = self
            .session_deadline(state)
            .into_iter()
            .chain(manifest)
            .chain(state.grants.approvals.values().copied())
            .min()
        else {
            state.alarm = None;
            return;
        };
        if state.alarm.as_ref().is_some_and(|a| a.wake <= wake) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let owner = Arc::downgrade(self);
        let task = runtime.spawn(async move {
            tokio::time::sleep_until(wake.into()).await;
            let Some(life) = owner.upgrade() else { return };
            let mut state = life.state.lock().unwrap();
            if state.alarm.as_ref().is_none_or(|a| a.wake != wake) {
                return;
            }
            state.alarm = None;
            if life.authorization_expired(&state) {
                state.expire();
            } else {
                state
                    .grants
                    .approvals
                    .retain(|_, end| *end > Instant::now());
                life.arm(&mut state);
            }
        });
        state.alarm = Some(Alarm {
            wake,
            task: task.abort_handle(),
        });
    }
}

#[derive(Default)]
struct State {
    rules: Restrictions,
    subscribers: Vec<Weak<Life>>,
    expiry: Option<Expiry>,
    timer: Option<Alarm>,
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
        self.timer = None;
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

impl LivePolicy {
    pub(crate) fn new(
        rules: Restrictions,
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
    ) -> Arc<Self> {
        let client = Arc::new(Self {
            provider,
            ..Self::default()
        });
        client.install(rules);
        client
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
        self.install(policy.into());
    }

    fn install(self: &Arc<Self>, rules: Restrictions) {
        let now = Instant::now();
        let (ttl, idle) = (rules.ttl(), rules.idle_timeout());
        let expiry = (ttl.is_some() || idle.is_some()).then(|| Expiry {
            deadline: ttl.map(|ttl| now.checked_add(ttl).unwrap_or(now)),
            idle,
            last: now,
        });
        let when = expiry.as_ref().and_then(Expiry::next);
        let mut state = self.state.lock().unwrap();
        state.publish(rules, expiry);
        // Admission also checks the clock, including outside a Tokio runtime.
        if let (Some(when), Ok(runtime)) = (when, tokio::runtime::Handle::try_current()) {
            let owner = Arc::downgrade(self);
            state.timer = Some(Alarm {
                wake: when,
                task: runtime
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
            });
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
        let access = state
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
            .clone();
        self.life.arm(&mut state);
        access
    }

    pub(crate) async fn refresh_access(&self) -> Arc<Access> {
        self.driver.user_floor.refresh().await;
        self.client.check_time(false);
        self.access()
    }
}

#[cfg(test)]
mod tests;
