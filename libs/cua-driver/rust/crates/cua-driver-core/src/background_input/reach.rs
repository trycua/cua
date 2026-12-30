// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether input can reach a window that does not have the focus.

/// How this session aims one kind of event at such a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aimed {
    /// A pointer or keyboard of the agent's own, which toolkits can't tell
    /// from the user's: a private seat, an extra X11 master device, or a
    /// compositor that injects per client.
    OwnDevice,
    /// A message posted to the window. The toolkit may ignore it.
    Posted,
    /// It goes to whichever window has the focus.
    Focused,
}

impl Aimed {
    /// `ignored` says whether the toolkit drops this event when it is posted.
    pub fn reaches(self, ignored: impl FnOnce() -> bool) -> bool {
        match self {
            Self::OwnDevice => true,
            Self::Posted => !ignored(),
            Self::Focused => false,
        }
    }
}

#[test]
fn only_a_posted_message_depends_on_the_toolkit() {
    for ignored in [false, true] {
        assert!(Aimed::OwnDevice.reaches(|| ignored));
        assert_eq!(Aimed::Posted.reaches(|| ignored), !ignored);
        assert!(!Aimed::Focused.reaches(|| ignored));
    }
    // Reading the toolkit can be slow, so it is asked only when it matters.
    assert!(Aimed::OwnDevice.reaches(|| unreachable!()));
}
