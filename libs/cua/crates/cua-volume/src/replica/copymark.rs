// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether this machine holds a whole copy of the volume.
//!
//! A machine that joins, or that fell too far behind, copies every file of
//! the owner. Until that ends well it holds a mix, and its log position says
//! nothing about the files it lacks. `replica/copy.json` records it on the
//! disk: cleared before a copy begins, set when it is done. Only a machine
//! whose copy is whole can own the volume, or counts as holding it.

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::era::{EraRec, Pos};
use super::node::{Inner, PeerState, State, save_eras, write_synced};
use crate::Result;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyMark {
    /// The volume it is about. It says nothing about another one.
    pub lineage: String,
    /// The copy held everything up to this position when it was completed
    /// (the log has the rest); `None` while it is not whole.
    pub complete: Option<Pos>,
    /// This machine owned the volume and found its log cut short: other
    /// machines may know records it does not. The first one it meets makes
    /// it start a new era.
    #[serde(default)]
    pub lost_log: bool,
}

impl CopyMark {
    pub fn incomplete(lineage: &str) -> CopyMark {
        CopyMark {
            lineage: lineage.to_string(),
            complete: None,
            lost_log: false,
        }
    }

    /// `None` when there is none, or nothing that can be understood: either
    /// way nothing vouches for the copy.
    pub fn load(dir: &Path) -> Result<Option<CopyMark>> {
        match std::fs::read(dir.join("copy.json")) {
            Ok(b) => Ok(serde_json::from_slice(&b).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        write_synced(&dir.join("copy.json"), &serde_json::to_vec(self)?)
    }
}

impl Inner {
    /// Records, on the disk first, whether this machine's copy is whole
    /// (state lock held).
    pub(super) fn set_copy(&self, st: &mut State, complete: Option<Pos>) -> Result<()> {
        let mark = CopyMark {
            lineage: st.eras.lineage.clone(),
            complete,
            lost_log: st.copy.lost_log,
        };
        if mark != st.copy {
            mark.save(&self.dir)?;
            st.copy = mark;
        }
        Ok(())
    }

    /// Whether this machine holds a whole copy of its volume.
    pub(super) fn copy_complete(&self, st: &State) -> bool {
        st.copy.complete.is_some() && st.copy.lineage == st.eras.lineage
    }

    /// Whether `p`, which says it applied through `applied`, holds everything
    /// up to `pos`: its copy is whole, none of its own changes still waits
    /// for the owner, and `applied` is a position of this history.
    pub(super) fn peer_holds(&self, st: &State, p: &PeerState, applied: Pos, pos: Pos) -> bool {
        p.settled()
            && applied >= pos
            && st.eras.divergence(applied).is_none()
            && (st.eras.owner() != self.me
                || (applied >= st.log.floor() && applied <= st.log.tail()))
    }

    /// A machine of this volume says it applied through `applied`. When this
    /// machine owns the volume and that is past its own log, or the log was
    /// found cut short, records that others hold are gone here and their
    /// positions may be used twice. Neither side's log can say what differs,
    /// so a new era begins, whose log reaches no earlier position: every
    /// other machine compares and copies all files before it counts again.
    /// Returns whether an era began (state lock held).
    pub(super) fn check_history(self: &Arc<Self>, st: &mut State, applied: Pos) -> bool {
        let tail = st.log.tail();
        if st.eras.owner() != self.me {
            if st.copy.lost_log {
                // Another machine took the volume. What this one wrote past
                // the cut may have positions the other one gave away too.
                let mark = CopyMark::incomplete(&st.eras.lineage);
                match mark.save(&self.dir) {
                    Ok(()) => st.copy = mark,
                    Err(e) => {
                        tracing::warn!(error = %e, "replica: could not record that the copy is not whole");
                    }
                }
            }
            return false;
        }
        let ahead = applied > tail && st.eras.divergence(applied).is_none();
        if !ahead && !st.copy.lost_log {
            return false;
        }
        tracing::warn!(%applied, %tail, "replica: this machine's log lost records; starting a new era and copying in full");
        if let Err(e) = self.start_over(st, applied) {
            tracing::warn!(error = %e, "replica: could not start a new era yet");
            return false;
        }
        let recs: Vec<EraRec> = st.eras.recs.iter().rev().take(4).rev().cloned().collect();
        let me = self.clone();
        tokio::spawn(async move {
            me.announce(recs).await;
            me.save_snapshot().await;
            me.wake.notify_one();
        });
        true
    }

    fn start_over(&self, st: &mut State, applied: Pos) -> Result<()> {
        // Remembered until all of it is done.
        if !st.copy.lost_log {
            let mark = CopyMark {
                lost_log: true,
                ..st.copy.clone()
            };
            mark.save(&self.dir)?;
            st.copy = mark;
        }
        let tail = st.log.tail();
        let now = st.eras.current();
        // An era with nothing in it yet will do (an earlier try got this
        // far): a disk that is full must not make one with every heartbeat.
        if now.base != tail || now.epoch <= tail.epoch.max(applied.epoch) {
            let mut eras = st.eras.clone();
            eras.adopt(EraRec {
                epoch: now.epoch.max(applied.epoch) + 1,
                owner: self.me.clone(),
                base: tail,
                at_ms: self.wall_ms(),
            });
            save_eras(&self.dir, &eras)?;
            st.eras = eras;
        }
        let epoch = st.eras.epoch();
        let at = Pos { epoch, seq: 0 };
        st.log.reset_to(at)?;
        self.applied_tx.send_replace(at);
        let mark = CopyMark {
            lineage: st.eras.lineage.clone(),
            complete: Some(at),
            lost_log: false,
        };
        mark.save(&self.dir)?;
        st.copy = mark;
        Ok(())
    }
}
