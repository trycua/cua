// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The UIA `ScrollAmount` on each axis for one step of a `scroll` call.

use cua_driver_contract::{ScrollBy, ScrollDirection};

/// UIA's `ScrollAmount`. A large amount is a page, as PageDown or a click in
/// the scrollbar's track moves; a small one is a line, as an arrow key or the
/// scrollbar's arrow moves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Amount {
    LargeDecrement,
    SmallDecrement,
    None,
    LargeIncrement,
    SmallIncrement,
}

/// The horizontal and the vertical amount of one step.
pub(crate) fn step_amounts(direction: ScrollDirection, by: ScrollBy) -> (Amount, Amount) {
    let (back, forth) = match by {
        ScrollBy::Line => (Amount::SmallDecrement, Amount::SmallIncrement),
        ScrollBy::Page => (Amount::LargeDecrement, Amount::LargeIncrement),
    };
    match direction {
        ScrollDirection::Up => (Amount::None, back),
        ScrollDirection::Down => (Amount::None, forth),
        ScrollDirection::Left => (back, Amount::None),
        ScrollDirection::Right => (forth, Amount::None),
    }
}

#[cfg(test)]
mod tests {
    use super::{step_amounts, Amount::*};
    use cua_driver_contract::{
        ScrollBy::{Line, Page},
        ScrollDirection::{Down, Left, Right, Up},
    };

    /// `by: "line"`, the default, used to send the large amounts, so a default
    /// scroll of three lines skipped three pages.
    #[test]
    fn a_line_is_a_small_amount() {
        assert_eq!(step_amounts(Up, Line), (None, SmallDecrement));
        assert_eq!(step_amounts(Down, Line), (None, SmallIncrement));
        assert_eq!(step_amounts(Left, Line), (SmallDecrement, None));
        assert_eq!(step_amounts(Right, Line), (SmallIncrement, None));
    }

    #[test]
    fn a_page_is_a_large_amount() {
        assert_eq!(step_amounts(Up, Page), (None, LargeDecrement));
        assert_eq!(step_amounts(Down, Page), (None, LargeIncrement));
        assert_eq!(step_amounts(Left, Page), (LargeDecrement, None));
        assert_eq!(step_amounts(Right, Page), (LargeIncrement, None));
    }
}
