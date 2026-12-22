// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Replace the attestation and the route tables together. Calls keep the
//! runtime alive through action recording, even across blocking workers.

use crate::{routes::LinuxRoutes, session::LinuxSession};
use std::sync::{Arc, PoisonError, RwLock};

pub(crate) struct LinuxRuntime {
    pub session: Arc<LinuxSession>,
    pub routes: Arc<LinuxRoutes>,
}

static RUNTIME: RwLock<Option<Arc<LinuxRuntime>>> = RwLock::new(None);

pub(crate) fn current() -> Arc<LinuxRuntime> {
    let known = RUNTIME
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    known.unwrap_or_else(|| replace(None))
}

fn replace(previous: Option<u64>) -> Arc<LinuxRuntime> {
    let mut slot = RUNTIME.write().unwrap_or_else(PoisonError::into_inner);
    if let Some(old) = slot.as_ref() {
        if Some(old.session.generation) != previous {
            return Arc::clone(old);
        }
        use cua_driver_core::desktop_state::{desktop, Event};
        desktop().publish(Event::Disconnected);
    }
    let session = Arc::new(LinuxSession::detect(previous.unwrap_or_default() + 1));
    let routes = Arc::new(LinuxRoutes::new(&session));
    let runtime = Arc::new(LinuxRuntime { session, routes });
    *slot = Some(runtime.clone());
    runtime
}

#[cfg(target_os = "linux")]
pub(crate) fn reclassify() {
    let previous = RUNTIME
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map(|r| r.session.generation);
    replace(previous);
}

#[cfg(target_os = "linux")]
impl LinuxRuntime {
    fn live(&self) -> bool {
        use crate::session::Attestation;
        self.session.display_peer.is_none_or(|p| p.alive())
            && match self.session.attestation {
                Attestation::Proven { peer, .. } if Some(peer) != self.session.display_peer => {
                    peer.alive()
                }
                _ => true,
            }
    }

    pub(crate) fn admit_input(&self) -> anyhow::Result<()> {
        if self.session.native().is_some() {
            if let Some(reason) = self.session.unproven() {
                anyhow::bail!("foreground_unavailable: {reason}");
            }
            anyhow::ensure!(self.live(), "window_identity_stale: compositor has exited");
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn admit() -> anyhow::Result<Arc<dyn Send + Sync>> {
    let rt = current();
    if !rt.live() {
        replace(Some(rt.session.generation));
        anyhow::bail!("desktop_unavailable: compositor exited, refresh window identities");
    }
    Ok(rt)
}
