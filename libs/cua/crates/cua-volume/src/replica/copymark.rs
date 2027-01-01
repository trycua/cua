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
    /// machines may know records it does not. The first write or the first
    /// machine it meets makes it start a new era.
    #[serde(default)]
    pub lost_log: bool,
    /// The era that makes up for a log cut short, from before it begins until
    /// the log starts over in it. Nothing is written meanwhile: a record in
    /// the old log would not reach the machines that copy from the new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<u64>,
    /// The log still holds the records of the volume this machine left to
    /// join `lineage`. They are dropped before the log is used again.
    #[serde(default)]
    pub stale_log: bool,
}

impl CopyMark {
    pub fn incomplete(lineage: &str) -> CopyMark {
        CopyMark {
            lineage: lineage.to_string(),
            complete: None,
            lost_log: false,
            restart: None,
            stale_log: false,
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

/// What a machine's word on how far it got is worth: a copy that is not whole
/// is at no position of the volume, whatever its log says.
pub(super) fn position_word(applied: Pos, whole: Option<bool>) -> Pos {
    if whole == Some(false) {
        Pos::ZERO
    } else {
        applied
    }
}

impl Inner {
    /// Makes `mark` the word on this machine's copy, on the disk first (state
    /// lock held).
    fn put_mark(&self, st: &mut State, mark: CopyMark) -> Result<()> {
        if mark != st.copy {
            mark.save(&self.dir)?;
            st.copy = mark;
        }
        self.refresh_holds(st);
        Ok(())
    }

    /// Records whether this machine's copy is whole (state lock held). A
    /// machine that no longer owns the volume has the owner's log to go by,
    /// so one it lost earlier is of no concern once it copies again.
    pub(super) fn set_copy(&self, st: &mut State, complete: Option<Pos>) -> Result<()> {
        let owner = st.eras.owner() == self.me;
        let mark = CopyMark {
            lineage: st.eras.lineage.clone(),
            complete,
            lost_log: st.copy.lost_log && owner,
            restart: st.copy.restart.filter(|_| owner),
            stale_log: st.copy.stale_log,
        };
        self.put_mark(st, mark)
    }

    /// Whether this machine holds a whole copy of its volume. A former owner
    /// whose log was cut short does not: it cannot tell what it lacks.
    pub(super) fn copy_complete(&self, st: &State) -> bool {
        st.copy.complete.is_some()
            && st.copy.lineage == st.eras.lineage
            && (st.eras.owner() == self.me || !st.copy.lost_log)
    }

    /// Whether this machine may take the volume: its copy is whole, and its
    /// log agrees with every era it knows.
    pub(super) fn can_own(&self, st: &State) -> bool {
        self.copy_complete(st) && !st.copy.lost_log && st.eras.divergence(st.log.tail()).is_none()
    }

    /// How far this machine's log got in its volume.
    pub(super) fn applied(&self, st: &State) -> Pos {
        if st.copy.stale_log {
            Pos::ZERO
        } else {
            st.log.tail()
        }
    }

    /// Drops the records of the volume this machine left, if a join could not
    /// (state lock held).
    pub(super) fn drop_stale_log(&self, st: &mut State) -> Result<()> {
        if !st.copy.stale_log {
            return Ok(());
        }
        st.log.reset_to(Pos::ZERO)?;
        self.applied_tx.send_replace(Pos::ZERO);
        let mark = CopyMark {
            stale_log: false,
            ..st.copy.clone()
        };
        self.put_mark(st, mark)
    }

    /// Whether this machine began an era to make up for a lost log and has
    /// not started its log over in it yet.
    pub(super) fn restart_pending(&self, st: &State) -> bool {
        st.eras.owner() == self.me && st.copy.lost_log && st.copy.restart == Some(st.eras.epoch())
    }

    /// Starts the log over in a new era (or finishes one already begun) when
    /// this owner lost records from it (state lock held).
    pub(super) fn finish_restart(&self, st: &mut State) -> Result<()> {
        if st.eras.owner() == self.me && st.copy.lost_log {
            self.start_over(st, Pos::ZERO)?;
            self.wake.notify_one();
        }
        Ok(())
    }

    /// Whether `applied`, just answered by `peer`, is past this owner's log
    /// while the peer's copy is not whole: it says nothing about this volume.
    pub(super) fn beyond_partial_copy(&self, st: &State, peer: &str, applied: Pos) -> bool {
        applied > st.log.tail()
            && st
                .peers
                .get(peer)
                .is_some_and(|p| p.copy_complete == Some(false))
    }

    /// Whether `p`, which says it applied through `applied`, holds everything
    /// up to `pos`: its copy is whole, none of its own changes still waits
    /// for the owner, and `applied` is a position of this history. An owner
    /// whose log was cut short cannot tell.
    pub(super) fn peer_holds(&self, st: &State, p: &PeerState, applied: Pos, pos: Pos) -> bool {
        p.settled()
            && applied >= pos
            && st.eras.divergence(applied).is_none()
            && (st.eras.owner() != self.me
                || (!st.copy.lost_log && applied >= st.log.floor() && applied <= st.log.tail()))
    }

    /// A machine of this volume says it applied through `applied`. When this
    /// machine owns the volume and that is past its own log, or the log was
    /// found cut short, records that others hold are gone here and their
    /// positions may be used twice. Neither side's log can say what differs,
    /// so a new era begins, whose log reaches no earlier position: every
    /// other machine compares and copies all files before it counts again.
    /// Returns whether an era began (state lock held).
    pub(super) fn check_history(self: &Arc<Self>, st: &mut State, applied: Pos) -> bool {
        if let Err(e) = self.drop_stale_log(st) {
            tracing::warn!(error = %e, "replica: the log of the volume left behind stays");
            return false;
        }
        let tail = st.log.tail();
        if st.eras.owner() != self.me {
            if st.copy.lost_log {
                // Another machine took the volume. What this one wrote past
                // the cut may have positions the other one gave away too.
                let mark = CopyMark::incomplete(&st.eras.lineage);
                if let Err(e) = self.put_mark(st, mark) {
                    tracing::warn!(error = %e, "replica: could not record that the copy is not whole");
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
        let tail = st.log.tail();
        let now = st.eras.current();
        let begun = Pos {
            epoch: now.epoch,
            seq: 0,
        };
        // An era an earlier try began for this will do, as nothing was
        // written in it: a disk that is full must not make one with every
        // heartbeat. Any other era will not: other machines may hold records
        // of it that are gone here.
        let reuse = self.restart_pending(st)
            && now.epoch > applied.epoch
            && (tail == begun || (tail == now.base && tail < begun));
        if !reuse {
            let epoch = now.epoch.max(applied.epoch) + 1;
            // Remembered until all of it is done.
            let mark = CopyMark {
                lost_log: true,
                restart: Some(epoch),
                ..st.copy.clone()
            };
            self.put_mark(st, mark)?;
            let mut eras = st.eras.clone();
            eras.adopt(EraRec {
                epoch,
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
            restart: None,
            stale_log: false,
        };
        self.put_mark(st, mark)
    }
}
