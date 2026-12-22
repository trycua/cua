// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window-local bounds from the same accessibility traversal as the rows.
//! Desktop hit testing and snapshot caches only see the placed subset.

use crate::inventory::{Placement, WindowBasis};
use crate::layout::space::{Point, WindowLocal};
use std::collections::HashMap;

pub(crate) type Bounds = Vec<(usize, i32, i32, u32, u32)>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct LocalRect {
    pub origin: Point<WindowLocal>,
    pub size: (u32, u32),
}

#[derive(Debug)]
pub(crate) struct Grounding {
    pub basis: WindowBasis,
    pub elements: HashMap<usize, LocalRect>,
    pub observations: HashMap<usize, LocalRect>,
}

#[derive(Default)]
pub(crate) struct Measured {
    pub actions: Bounds,
    pub display: Bounds,
    pub local: Option<Grounding>,
    pub complete: bool,
    pub suppressed: Option<String>,
}

impl Measured {
    pub fn suppressed(reason: &str) -> Self {
        Self {
            complete: true,
            suppressed: Some(reason.into()),
            ..Self::default()
        }
    }

    pub fn ground(mut self, basis: WindowBasis, placement: Option<Placement>) -> Self {
        fn local(bounds: &mut Bounds, placement: Option<Placement>) -> HashMap<usize, LocalRect> {
            let mut result = HashMap::with_capacity(bounds.len());
            bounds.retain_mut(|(index, x, y, w, h)| {
                result.insert(
                    *index,
                    LocalRect {
                        origin: Point::new(*x, *y),
                        size: (*w, *h),
                    },
                );
                let Some(rect) = placement else { return false };
                let (Some(sx), Some(sy)) = (rect.x.checked_add(*x), rect.y.checked_add(*y)) else {
                    return false;
                };
                *x = sx;
                *y = sy;
                true
            });
            result
        }
        self.local = Some(Grounding {
            basis,
            elements: local(&mut self.actions, placement),
            observations: local(&mut self.display, placement),
        });
        self
    }
}
