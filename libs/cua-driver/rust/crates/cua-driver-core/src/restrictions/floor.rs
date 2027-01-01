// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The configured user file is owned by the machine. Only its bytes can
//! change the floor. Never accept a replacement path or document from IPC.
use super::{excluded_apps::read_document, Policy, Restrictions};
use crate::driver::LivePolicy;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub(crate) struct UserFloor {
    pub(crate) policy: LivePolicy,
    file: Option<PathBuf>,
    // Serialize reads as well as publication so a slow read cannot undo a
    // newer one. The async path acquires this only on a blocking worker.
    reader: Mutex<()>,
    source: Mutex<Source>,
}

#[derive(Default)]
struct Source {
    text: Option<Arc<str>>,
    error: Option<String>,
}

impl UserFloor {
    pub(crate) fn at(path: impl AsRef<Path>) -> Self {
        let floor = Self {
            file: Some(std::path::absolute(path.as_ref()).unwrap_or_else(|_| path.as_ref().into())),
            ..Self::default()
        };
        floor.reload();
        floor
    }

    pub(crate) fn configured(&self) -> Result<Option<Arc<Restrictions>>, String> {
        if self.file.is_none() {
            return Ok(None);
        }
        let source = self.source.lock().unwrap();
        if let Some(error) = &source.error {
            return Err(error.clone());
        }
        Ok(Some(Arc::new(self.policy.current())))
    }

    pub(super) fn is_current(&self, bytes: &Arc<str>) -> bool {
        self.source
            .lock()
            .unwrap()
            .text
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, bytes))
    }

    fn reload(&self) {
        let Some(path) = &self.file else { return };
        let _reader = self.reader.lock().unwrap();
        let read = read_document(path, None)
            .map_err(|error| super::excluded_apps::read_error(path, error));
        if read
            .as_deref()
            .ok()
            .is_some_and(|text| Some(text) == self.source.lock().unwrap().text.as_deref())
        {
            return;
        }
        let read = read.map(Arc::<str>::from);
        let text = read.as_ref().ok().cloned();
        let compiled = read.and_then(|raw| Restrictions::from_document(path, raw));
        let mut current = self.source.lock().unwrap();
        if text.is_none()
            && current.text.is_none()
            && current.error.as_ref() == compiled.as_ref().err()
        {
            return;
        }
        current.text = text;
        current.error = compiled.as_ref().err().cloned();
        self.policy
            .publish_floor(compiled.unwrap_or_else(|_| Policy::default().into()));
    }

    pub(crate) async fn refresh(self: &Arc<Self>) {
        if self.file.is_none() {
            return;
        }
        let floor = self.clone();
        if tokio::task::spawn_blocking(move || floor.reload())
            .await
            .is_err()
        {
            let mut current = self.source.lock().unwrap();
            current.text = None;
            current.error = Some("failed to refresh the user policy".into());
            self.policy.publish_floor(Policy::default().into());
        }
    }
}
