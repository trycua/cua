// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A window observation carries both its pixels and the basis used for
//! coordinates. There is no implicit conversion from a desktop capture.

use crate::inventory::{self, Provider, WindowKey, WindowRecord};
use crate::layout::LayoutSnapshot;
use crate::routes::{first_route, DisplayRoute, WindowRoute};
use anyhow::{ensure, Result};
use cua_driver_contract::{AgentOverlayCapture, CaptureEvidence};
use cua_driver_core::capture_runtime::NativeActionDimensions;
use cua_driver_core::image_utils::CapturedImage;

use super::DisplayCoverage;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureRefusal {
    Identity,
    Occluded,
    Spanning,
    Scale,
    Changed,
}

impl CaptureRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::Identity => "surface_identity_unproven",
            Self::Occluded => "window_occluded",
            Self::Spanning => "window_spans_outputs",
            Self::Scale => "capture_scale_mismatch",
            Self::Changed => "layout_changed",
        }
    }
}
impl std::fmt::Display for CaptureRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self {
            Self::Identity => "the requested surface or its visibility could not be proven",
            Self::Occluded => "a possibly higher window overlaps the target",
            Self::Spanning => "the entire window must lie on one identifiable output",
            Self::Scale => "output pixels cannot be mapped exactly to the window",
            Self::Changed => "the window or display layout changed during capture",
        };
        write!(f, "{}: {reason}", self.code())
    }
}
impl std::error::Error for CaptureRefusal {}

pub(crate) fn refusal_code(error: &anyhow::Error) -> &'static str {
    if let Some(reason) = error.downcast_ref::<CaptureRefusal>() {
        return reason.code();
    }
    if error.is::<crate::wayland::kwin_capture::WindowMinimized>() {
        return "window_minimized";
    }
    if crate::wayland::is_surface_identity_unproven(error) {
        return CaptureRefusal::Identity.code();
    }
    "capture_unavailable"
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum WindowProof {
    ExactWindow,
    VerifiedCrop { output: String, layout: [u8; 32] },
}

/// A route can only submit a compositor window copy or an explicitly
/// verified crop. The final frame needs one more live ownership check.
#[derive(Debug)]
pub(crate) struct WindowPixels {
    pub image: CapturedImage,
    pub proof: WindowProof,
    provider: &'static str,
}

impl WindowPixels {
    pub(crate) fn exact(image: CapturedImage, provider: &'static str) -> Self {
        Self {
            image,
            provider,
            proof: WindowProof::ExactWindow,
        }
    }
    pub(crate) fn crop(
        png: Vec<u8>,
        provider: &'static str,
        output: String,
        layout: [u8; 32],
    ) -> Self {
        Self {
            image: CapturedImage::Png(png),
            provider,
            proof: WindowProof::VerifiedCrop { output, layout },
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CaptureMap {
    pub key: WindowKey,
    pub basis: Option<inventory::WindowBasis>,
    pub native: Option<NativeActionDimensions>,
    pub origin: Option<(i32, i32)>,
    pub local_size: (u32, u32),
}

pub(crate) struct WindowFrame {
    pub image: CapturedImage,
    pub map: CaptureMap,
    pub proof: WindowProof,
    provider: &'static str,
    revision: [u8; 32],
}

fn revision(value: [u8; 32]) -> String {
    use std::fmt::Write;
    value.iter().fold(String::with_capacity(64), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

impl WindowFrame {
    pub(crate) fn evidence(&self) -> CaptureEvidence {
        let scope = match self.proof {
            WindowProof::ExactWindow => "exact_window",
            WindowProof::VerifiedCrop { .. } => "verified_crop",
        };
        CaptureEvidence {
            scope: scope.into(),
            provider: self.provider.into(),
            layout_revision: Some(revision(self.revision)),
            agent_overlay: Some(
                if self.provider == "x11_drawable" {
                    "unknown"
                } else {
                    "excluded"
                }
                .into(),
            ),
        }
    }

    pub(crate) fn read(
        routes: &[WindowRoute],
        target: &WindowRecord,
        preview: Option<u32>,
    ) -> Result<Self> {
        // An ext identifier names an exact toplevel even when the association
        // with a toolkit PID is heuristic. It grants observation only.
        let ext = target.provider == Provider::Ext;
        if !ext {
            target
                .require_exact()
                .map_err(|_| CaptureRefusal::Identity)?;
        }
        let layout = LayoutSnapshot::current()?;
        let native = if !ext && target.size.is_some() {
            Some(layout.window_dimensions(target)?)
        } else {
            None
        };
        let pixels = first_route("window capture", routes, |route| {
            route.run(target, &layout, preview)
        })?;
        let current = if ext {
            inventory::resolve(target.key, target.info.pid)
        } else {
            target.refresh()
        }
        .map_err(|_| CaptureRefusal::Identity)?;
        if target.provider != current.provider
            || current.size != target.size
            || current.placement != target.placement
            || target.content_offset != current.content_offset
        {
            return Err(CaptureRefusal::Changed.into());
        }
        if let WindowProof::VerifiedCrop {
            output,
            layout: proof,
        } = &pixels.proof
        {
            ensure!(
                !output.is_empty()
                    && *proof == layout.revision
                    && current.placement == target.placement,
                CaptureRefusal::Changed
            );
        }
        let latest = LayoutSnapshot::current().map_err(|_| CaptureRefusal::Changed)?;
        ensure!(latest.revision == layout.revision, CaptureRefusal::Changed);
        if let Some(expected) = native {
            ensure!(
                latest.window_dimensions(&current)? == expected,
                CaptureRefusal::Changed
            );
        }
        let local_size = if let Some(dim) = native {
            (dim.width(), dim.height())
        } else {
            pixels.image.dimensions()?
        };
        Ok(Self {
            image: pixels.image,
            proof: pixels.proof,
            provider: pixels.provider,
            revision: layout.revision,
            map: CaptureMap {
                key: target.key,
                basis: target.basis(),
                native,
                origin: target.placement.map(|r| (r.x, r.y)),
                local_size,
            },
        })
    }
}

pub(crate) struct DisplayFrame {
    pub png: Vec<u8>,
    pub coverage: DisplayCoverage,
    pub provider: &'static str,
    revision: Option<[u8; 32]>,
}

impl DisplayFrame {
    pub(crate) fn new(png: Vec<u8>, coverage: DisplayCoverage, provider: &'static str) -> Self {
        Self {
            png,
            coverage,
            provider,
            revision: None,
        }
    }

    pub(crate) fn read(routes: &[DisplayRoute], layout: Option<&LayoutSnapshot>) -> Result<Self> {
        let mut sample = match layout.filter(|l| l.composite) {
            Some(layout) => super::composite(layout)?,
            None => first_route("display capture", routes, DisplayRoute::run)?,
        };
        if let Some(layout) = layout {
            layout.verify().map_err(|_| CaptureRefusal::Changed)?;
            sample.revision = Some(layout.revision);
        }
        Ok(sample)
    }

    pub(crate) fn evidence(&self, overlay: &AgentOverlayCapture) -> CaptureEvidence {
        CaptureEvidence::display(self.provider, self.revision.map(revision), overlay)
    }
}
