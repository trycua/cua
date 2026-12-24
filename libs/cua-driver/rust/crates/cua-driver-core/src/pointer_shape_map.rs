// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Translate native hit-test data to portable cursor shapes. Adapters own
//! the platform calls and pass only the attributes needed here.

use crate::cursor_shape::{ResizeAxis, SystemCursorShape};

/// A label inside a button may inherit the shape of up to three ancestors.
pub const DECIDING_ANCESTORS: usize = 3;

fn resolve_chain<'a, T: 'a>(
    nodes: impl Iterator<Item = (usize, &'a T)>,
    shape_for: impl Fn(&T) -> Option<SystemCursorShape>,
    generic: impl Fn(&T) -> bool,
    selectable_text: bool,
) -> (SystemCursorShape, Option<usize>) {
    for (index, node) in nodes.take(DECIDING_ANCESTORS + 1) {
        if let Some(shape) = shape_for(node) {
            return (shape, Some(index));
        }
        if !generic(node) {
            break;
        }
    }
    if selectable_text {
        return (SystemCursorShape::Text, Some(0));
    }
    (SystemCursorShape::Default, None)
}

/// The attributes of one AX element the mapping looks at.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AxNode {
    /// `AXRole`, for example "AXButton".
    pub role: String,
    /// `AXSubrole`, for example "AXSearchField".
    pub subrole: String,
    /// `AXEnabled`; `None` when the element does not report it.
    pub enabled: Option<bool>,
    /// Whether `AXValue` is settable (an editable combo box or text area).
    pub editable: bool,
    /// `AXOrientation`, for example "AXVerticalOrientation".
    pub orientation: String,
    /// A busy or progress indicator that is running (indeterminate, or
    /// reporting a value below its maximum).
    pub busy: bool,
}

impl AxNode {
    /// A node with just a role.
    pub fn role(role: &str) -> Self {
        Self {
            role: role.into(),
            ..Self::default()
        }
    }
}

/// Roles that carry no cursor of their own, so the hit-test looks at their
/// parents (a label inside a button, an image inside a link).
pub fn is_generic_role(role: &str) -> bool {
    matches!(
        role,
        "AXGroup" | "AXStaticText" | "AXImage" | "AXUnknown" | "AXLayoutItem" | ""
    )
}

/// The shape one element implies on its own, `None` when it implies nothing
/// (the caller keeps looking up, or settles on the arrow).
pub fn shape_for_ax(node: &AxNode) -> Option<SystemCursorShape> {
    if node.enabled == Some(false) {
        // A disabled control shows the arrow.
        return Some(SystemCursorShape::Default);
    }
    let shape = match node.role.as_str() {
        "AXTextField" | "AXTextArea" | "AXSecureTextField" => SystemCursorShape::Text,
        "AXComboBox" if node.editable => SystemCursorShape::Text,
        _ if node.subrole == "AXSearchField" || node.subrole == "AXSecureTextField" => {
            SystemCursorShape::Text
        }
        "AXLink"
        | "AXButton"
        | "AXPopUpButton"
        | "AXCheckBox"
        | "AXRadioButton"
        | "AXMenuButton"
        | "AXDisclosureTriangle"
        | "AXTab"
        | "AXComboBox" => SystemCursorShape::Pointer,
        "AXBusyIndicator" | "AXProgressIndicator" if node.busy => SystemCursorShape::Progress,
        "AXSplitter" => SystemCursorShape::Resize(
            // A vertical splitter bar separates left from right: resize
            // east-west. A horizontal one separates top from bottom.
            if node.orientation == "AXHorizontalOrientation" {
                ResizeAxis::NorthSouth
            } else {
                ResizeAxis::EastWest
            },
        ),
        _ => return None,
    };
    Some(shape)
}

/// Resolve the shape at a hit: `chain[0]` is the element under the point,
/// followed by up to three of its ancestors (nearest first). `in_web_area`
/// says whether the hit element sits inside an `AXWebArea`.
///
/// Returns the shape and the index into `chain` of the element that decided
/// it (`None` when nothing did and the answer is the arrow).
pub fn resolve_ax_chain(chain: &[AxNode], in_web_area: bool) -> (SystemCursorShape, Option<usize>) {
    resolve_chain(
        chain.iter().enumerate(),
        shape_for_ax,
        |node| is_generic_role(&node.role),
        in_web_area && chain.first().is_some_and(|n| n.role == "AXStaticText"),
    )
}

/// One node on the path from a top-level frame down to the deepest
/// accessible under the point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleSample {
    /// AT-SPI role name as `GetRoleName` returns it ("push button").
    pub role: String,
    /// `STATE_EDITABLE` is set.
    pub editable: bool,
    /// `STATE_BUSY` is set.
    pub busy: bool,
}

impl RoleSample {
    pub fn new(role: &str, editable: bool, busy: bool) -> Self {
        Self {
            role: role.to_owned(),
            editable,
            busy,
        }
    }
}

/// The shape a single AT-SPI role implies, or `None` when the role implies
/// nothing (the caller keeps looking up the chain, then uses the arrow).
pub fn shape_for_atspi_role(role: &str, editable: bool) -> Option<SystemCursorShape> {
    let role = role.trim().to_ascii_lowercase();
    match role.as_str() {
        "text" | "entry" | "password text" | "terminal" | "document text" | "paragraph"
        | "spin button" | "editbar" | "date editor" => Some(SystemCursorShape::Text),
        "link" | "push button" | "button" | "toggle button" | "check box" | "radio button"
        | "menu item" | "check menu item" | "radio menu item" | "page tab" | "combo box"
        | "push button menu" | "menu" => Some(SystemCursorShape::Pointer),
        _ if editable => Some(SystemCursorShape::Text),
        _ => None,
    }
}

/// Decide the shape for a hit chain ordered frame first, deepest last.
/// Returns the shape and the index of the node that decided it (`None` when
/// nothing did and the arrow applies).
///
/// Busy anywhere on the chain wins (an app busy loading shows progress
/// everywhere in its window); otherwise the deepest node, then up to
/// [`DECIDING_ANCESTORS`] ancestors, may decide.
pub fn shape_for_atspi_chain(chain: &[RoleSample]) -> (SystemCursorShape, Option<usize>) {
    if let Some(i) = chain.iter().rposition(|n| n.busy) {
        return (SystemCursorShape::Progress, Some(i));
    }
    resolve_chain(
        chain.iter().enumerate().rev(),
        |node| shape_for_atspi_role(&node.role, node.editable),
        |_| true,
        false,
    )
}

/// Map an X cursor name (XFixes `GetCursorImageAndName`) onto the portable
/// vocabulary. Covers the core X font names, the freedesktop/CSS names, and
/// the Xcursor hash aliases that common themes ship. An empty name is
/// [`SystemCursorShape::Unknown`] (a bitmap cursor with no name); any other
/// unrecognized name is the arrow.
pub fn shape_for_xcursor_name(name: &str) -> SystemCursorShape {
    use ResizeAxis::*;
    use SystemCursorShape::*;
    let name = name.trim();
    if name.is_empty() {
        return Unknown;
    }
    match name.to_ascii_lowercase().as_str() {
        "left_ptr" | "default" | "arrow" | "top_left_arrow" | "right_ptr" | "context-menu"
        | "help" | "question_arrow" | "whats_this" | "copy" | "alias" | "link" | "dnd-copy"
        | "dnd-link" | "dnd-none" | "center_ptr" => Default,
        "xterm" | "text" | "ibeam" | "cell" => Text,
        "vertical-text" => VerticalText,
        "hand1"
        | "hand2"
        | "pointer"
        | "pointing_hand"
        | "hand"
        | "e29285e634086352946a0e7090d73106"
        | "9d800788f1b08800ae810202380a0822" => Pointer,
        "watch" | "wait" => Wait,
        "left_ptr_watch"
        | "progress"
        | "half-busy"
        | "00000000000000020006000e7e9ffc3f"
        | "08e8e1c95fe2fc01f976f1e063a24ccd"
        | "3ecb610c1bf2410f44200f48c40d3599" => Progress,
        "crossed_circle"
        | "not-allowed"
        | "forbidden"
        | "no-drop"
        | "circle"
        | "03b6e0fcb3499374a867c041f52298f0" => NotAllowed,
        "crosshair" | "cross" | "tcross" | "cross_reverse" | "diamond_cross" => Crosshair,
        "fleur"
        | "move"
        | "all-scroll"
        | "size_all"
        | "dnd-move"
        | "4498f0e0c1937ffe01fd06f973665830"
        | "9081237383d90e509aa00f00170e968f" => Resize(All),
        "grab" | "openhand" | "hand_open" | "5aca4d189052212118709018842178c0" => Grab,
        "grabbing" | "closedhand" | "fist" | "208530c400c041818281048008011002" => Grabbing,
        "sb_h_double_arrow"
        | "h_double_arrow"
        | "ew-resize"
        | "left_side"
        | "right_side"
        | "e-resize"
        | "w-resize"
        | "size_hor"
        | "028006030e0e7ebffc7f7070c0600140"
        | "14fef782d02440884392942c11205230" => Resize(EastWest),
        "col-resize" | "split_h" => Resize(Column),
        "sb_v_double_arrow"
        | "v_double_arrow"
        | "ns-resize"
        | "top_side"
        | "bottom_side"
        | "n-resize"
        | "s-resize"
        | "size_ver"
        | "00008160000006810000408080010102"
        | "2870a09082c103050810ffdffffe0204" => Resize(NorthSouth),
        "row-resize" | "split_v" => Resize(Row),
        "top_left_corner"
        | "bottom_right_corner"
        | "nwse-resize"
        | "size_fdiag"
        | "nw-resize"
        | "se-resize"
        | "c7088f0f3e6c8088236ef8e1e3e70000"
        | "38c5dff7c7b8962045400281044508d2" => Resize(NorthWestSouthEast),
        "top_right_corner"
        | "bottom_left_corner"
        | "nesw-resize"
        | "size_bdiag"
        | "ne-resize"
        | "sw-resize"
        | "fcf1c3c7cd4491d801f1e1c78f100000"
        | "50585d75b494802d0151028115016902" => Resize(NorthEastSouthWest),
        _ => Default,
    }
}

/// UIA control type ids (`UIA_*ControlTypeId`).
pub mod control_type {
    pub const BUTTON: i32 = 50000;
    pub const CHECK_BOX: i32 = 50002;
    pub const COMBO_BOX: i32 = 50003;
    pub const EDIT: i32 = 50004;
    pub const HYPERLINK: i32 = 50005;
    pub const IMAGE: i32 = 50006;
    pub const LIST_ITEM: i32 = 50007;
    pub const MENU_ITEM: i32 = 50011;
    pub const PROGRESS_BAR: i32 = 50012;
    pub const RADIO_BUTTON: i32 = 50013;
    pub const TAB_ITEM: i32 = 50019;
    pub const TEXT: i32 = 50020;
    pub const CUSTOM: i32 = 50025;
    pub const GROUP: i32 = 50026;
    pub const DOCUMENT: i32 = 50030;
    pub const SPLIT_BUTTON: i32 = 50031;
    pub const WINDOW: i32 = 50032;
    pub const PANE: i32 = 50033;
}

/// The attributes of one UIA element the mapping looks at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UiaHitNode {
    /// `CurrentControlType`.
    pub control_type: i32,
    /// `CurrentIsEnabled`; `None` when it could not be read.
    pub enabled: Option<bool>,
    /// `ValuePattern.CurrentIsReadOnly`; `None` when there is no value
    /// pattern.
    pub value_read_only: Option<bool>,
    /// Whether the element supports `TextPattern`.
    pub text_pattern: bool,
}

impl UiaHitNode {
    /// A node with just a control type.
    pub fn of(control_type: i32) -> Self {
        Self {
            control_type,
            ..Self::default()
        }
    }
}

/// Control types that carry no cursor of their own, so the hit-test looks at
/// their parents (a text label inside a button, an image inside a link).
pub fn is_generic_control(control_type: i32) -> bool {
    use control_type::*;
    matches!(control_type, TEXT | IMAGE | GROUP | CUSTOM)
}

/// The shape one element implies on its own, `None` when it implies nothing.
pub fn shape_for_uia(node: &UiaHitNode) -> Option<SystemCursorShape> {
    use control_type::*;
    if node.enabled == Some(false) {
        return Some(SystemCursorShape::Default);
    }
    let editable_value = node.value_read_only == Some(false);
    let shape = match node.control_type {
        EDIT => SystemCursorShape::Text,
        DOCUMENT if node.text_pattern && node.value_read_only != Some(true) => {
            SystemCursorShape::Text
        }
        COMBO_BOX if editable_value => SystemCursorShape::Text,
        HYPERLINK | BUTTON | SPLIT_BUTTON | CHECK_BOX | RADIO_BUTTON | MENU_ITEM | TAB_ITEM
        | COMBO_BOX => SystemCursorShape::Pointer,
        _ => return None,
    };
    Some(shape)
}

/// Resolve the shape at a hit: `chain[0]` is the element under the point,
/// followed by up to three ancestors (nearest first). `in_document` says
/// whether the hit sits inside a `Document` (a browser page), where plain
/// text shows the I-beam. Returns the shape and the index of the deciding
/// element.
pub fn resolve_uia_chain(
    chain: &[UiaHitNode],
    in_document: bool,
) -> (SystemCursorShape, Option<usize>) {
    resolve_chain(
        chain.iter().enumerate(),
        shape_for_uia,
        |node| is_generic_control(node.control_type),
        in_document
            && chain
                .first()
                .is_some_and(|n| n.control_type == control_type::TEXT),
    )
}

/// `WM_NCHITTEST` result codes.
pub mod hit {
    pub const HTLEFT: isize = 10;
    pub const HTRIGHT: isize = 11;
    pub const HTTOP: isize = 12;
    pub const HTTOPLEFT: isize = 13;
    pub const HTTOPRIGHT: isize = 14;
    pub const HTBOTTOM: isize = 15;
    pub const HTBOTTOMLEFT: isize = 16;
    pub const HTBOTTOMRIGHT: isize = 17;
}

/// The resize shape of a `WM_NCHITTEST` code, `None` for anything that is
/// not a sizing border (client area, caption, a non-sizing `HTBORDER`).
pub fn shape_for_nchittest(code: isize) -> Option<SystemCursorShape> {
    use hit::*;
    let axis = match code {
        HTLEFT | HTRIGHT => ResizeAxis::EastWest,
        HTTOP | HTBOTTOM => ResizeAxis::NorthSouth,
        HTTOPLEFT | HTBOTTOMRIGHT => ResizeAxis::NorthWestSouthEast,
        HTTOPRIGHT | HTBOTTOMLEFT => ResizeAxis::NorthEastSouthWest,
        _ => return None,
    };
    Some(SystemCursorShape::Resize(axis))
}

/// Every standard system cursor id (`IDC_*`), in the order the readout
/// loads and compares them.
pub const IDC_IDS: [u16; 16] = [
    32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649, 32650,
    32651, 32671, 32672,
];

/// The shape of a standard system cursor id, `None` for an unknown id.
pub fn shape_for_idc(id: u16) -> Option<SystemCursorShape> {
    Some(match id {
        32512 => SystemCursorShape::Default,   // IDC_ARROW
        32513 => SystemCursorShape::Text,      // IDC_IBEAM
        32514 => SystemCursorShape::Wait,      // IDC_WAIT
        32515 => SystemCursorShape::Crosshair, // IDC_CROSS
        32516 => SystemCursorShape::Default,   // IDC_UPARROW
        32642 => SystemCursorShape::Resize(ResizeAxis::NorthWestSouthEast), // IDC_SIZENWSE
        32643 => SystemCursorShape::Resize(ResizeAxis::NorthEastSouthWest), // IDC_SIZENESW
        32644 => SystemCursorShape::Resize(ResizeAxis::EastWest), // IDC_SIZEWE
        32645 => SystemCursorShape::Resize(ResizeAxis::NorthSouth), // IDC_SIZENS
        32646 => SystemCursorShape::Resize(ResizeAxis::All), // IDC_SIZEALL
        32648 => SystemCursorShape::NotAllowed, // IDC_NO
        32649 => SystemCursorShape::Pointer,   // IDC_HAND
        32650 => SystemCursorShape::Progress,  // IDC_APPSTARTING
        32651 => SystemCursorShape::Default,   // IDC_HELP
        32671 | 32672 => SystemCursorShape::Pointer, // IDC_PIN, IDC_PERSON
        _ => return None,
    })
}

#[cfg(test)]
mod macos_tests {
    use super::*;

    fn with(role: &str, f: impl FnOnce(&mut AxNode)) -> AxNode {
        let mut n = AxNode::role(role);
        f(&mut n);
        n
    }

    #[test]
    fn text_roles_are_ibeams() {
        for role in ["AXTextField", "AXTextArea", "AXSecureTextField"] {
            assert_eq!(
                shape_for_ax(&AxNode::role(role)),
                Some(SystemCursorShape::Text),
                "{role}"
            );
        }
        let search = with("AXTextField", |n| n.subrole = "AXSearchField".into());
        assert_eq!(shape_for_ax(&search), Some(SystemCursorShape::Text));
        let combo = with("AXComboBox", |n| n.editable = true);
        assert_eq!(shape_for_ax(&combo), Some(SystemCursorShape::Text));
        assert_eq!(
            shape_for_ax(&AxNode::role("AXComboBox")),
            Some(SystemCursorShape::Pointer),
            "a non-editable combo box is a button"
        );
    }

    #[test]
    fn disabled_controls_show_the_arrow() {
        let b = with("AXButton", |n| n.enabled = Some(false));
        assert_eq!(shape_for_ax(&b), Some(SystemCursorShape::Default));
        let t = with("AXTextField", |n| n.enabled = Some(false));
        assert_eq!(shape_for_ax(&t), Some(SystemCursorShape::Default));
    }

    #[test]
    fn busy_and_splitters() {
        let busy = with("AXBusyIndicator", |n| n.busy = true);
        assert_eq!(shape_for_ax(&busy), Some(SystemCursorShape::Progress));
        assert_eq!(
            shape_for_ax(&AxNode::role("AXProgressIndicator")),
            None,
            "idle progress"
        );
        let v = with("AXSplitter", |n| {
            n.orientation = "AXVerticalOrientation".into()
        });
        assert_eq!(
            shape_for_ax(&v),
            Some(SystemCursorShape::Resize(ResizeAxis::EastWest))
        );
        let h = with("AXSplitter", |n| {
            n.orientation = "AXHorizontalOrientation".into()
        });
        assert_eq!(
            shape_for_ax(&h),
            Some(SystemCursorShape::Resize(ResizeAxis::NorthSouth))
        );
    }

    #[test]
    fn labels_inside_buttons_and_links_walk_up() {
        let chain = [
            AxNode::role("AXStaticText"),
            AxNode::role("AXGroup"),
            AxNode::role("AXLink"),
        ];
        assert_eq!(
            resolve_ax_chain(&chain, true),
            (SystemCursorShape::Pointer, Some(2))
        );
        let chain = [AxNode::role("AXImage"), AxNode::role("AXButton")];
        assert_eq!(
            resolve_ax_chain(&chain, false),
            (SystemCursorShape::Pointer, Some(1))
        );
    }

    #[test]
    fn the_walk_stops_at_a_non_generic_role_and_after_three_parents() {
        let chain = [
            AxNode::role("AXStaticText"),
            AxNode::role("AXCell"),
            AxNode::role("AXButton"),
        ];
        assert_eq!(
            resolve_ax_chain(&chain, false),
            (SystemCursorShape::Default, None)
        );
        let chain = [
            AxNode::role("AXGroup"),
            AxNode::role("AXGroup"),
            AxNode::role("AXGroup"),
            AxNode::role("AXGroup"),
            AxNode::role("AXButton"),
        ];
        assert_eq!(
            resolve_ax_chain(&chain, false).0,
            SystemCursorShape::Default
        );
    }

    #[test]
    fn web_text_is_an_ibeam_but_native_labels_are_not() {
        let chain = [AxNode::role("AXStaticText"), AxNode::role("AXGroup")];
        assert_eq!(
            resolve_ax_chain(&chain, true),
            (SystemCursorShape::Text, Some(0))
        );
        assert_eq!(
            resolve_ax_chain(&chain, false),
            (SystemCursorShape::Default, None)
        );
        assert_eq!(
            resolve_ax_chain(&[], false),
            (SystemCursorShape::Default, None)
        );
    }
}

#[cfg(test)]
mod linux_tests {
    use super::*;
    use SystemCursorShape::*;

    fn s(role: &str) -> RoleSample {
        RoleSample::new(role, false, false)
    }

    #[test]
    fn a_label_inside_a_button_is_the_hand() {
        let chain = [s("frame"), s("panel"), s("push button"), s("label")];
        assert_eq!(shape_for_atspi_chain(&chain), (Pointer, Some(2)));
    }

    #[test]
    fn the_deepest_decisive_node_wins() {
        // An entry inside a clickable list row: typing there shows the I-beam.
        let chain = [s("frame"), s("list item"), s("push button"), s("entry")];
        assert_eq!(shape_for_atspi_chain(&chain), (Text, Some(3)));
    }

    #[test]
    fn distant_ancestors_do_not_decide() {
        let chain = [
            s("frame"),
            s("push button"),
            s("panel"),
            s("panel"),
            s("panel"),
            s("panel"),
        ];
        assert_eq!(shape_for_atspi_chain(&chain), (Default, None));
    }

    #[test]
    fn busy_anywhere_is_progress() {
        let chain = [
            RoleSample::new("frame", false, true),
            s("panel"),
            s("entry"),
        ];
        assert_eq!(shape_for_atspi_chain(&chain), (Progress, Some(0)));
        assert_eq!(shape_for_atspi_chain(&[]), (Default, None));
    }

    #[test]
    fn empty_names_are_unknown_and_strange_names_the_arrow() {
        assert_eq!(shape_for_xcursor_name(""), Unknown);
        assert_eq!(shape_for_xcursor_name("  "), Unknown);
        assert_eq!(shape_for_xcursor_name("my-app-custom-cursor"), Default);
        assert_eq!(shape_for_xcursor_name("XTERM"), Text, "case-insensitive");
    }
}

#[cfg(test)]
mod windows_tests {
    use super::control_type::*;
    use super::*;

    #[test]
    fn edits_and_writable_documents_are_ibeams() {
        assert_eq!(
            shape_for_uia(&UiaHitNode::of(EDIT)),
            Some(SystemCursorShape::Text)
        );
        let doc = UiaHitNode {
            text_pattern: true,
            ..UiaHitNode::of(DOCUMENT)
        };
        assert_eq!(shape_for_uia(&doc), Some(SystemCursorShape::Text));
        let read_only = UiaHitNode {
            value_read_only: Some(true),
            ..doc.clone()
        };
        assert_eq!(
            shape_for_uia(&read_only),
            None,
            "a read-only page is not a text box"
        );
        assert_eq!(shape_for_uia(&UiaHitNode::of(DOCUMENT)), None);
    }

    #[test]
    fn clickables_are_hands_and_editable_combos_are_ibeams() {
        for ct in [
            HYPERLINK,
            BUTTON,
            SPLIT_BUTTON,
            CHECK_BOX,
            RADIO_BUTTON,
            MENU_ITEM,
            TAB_ITEM,
            COMBO_BOX,
        ] {
            assert_eq!(
                shape_for_uia(&UiaHitNode::of(ct)),
                Some(SystemCursorShape::Pointer),
                "{ct}"
            );
        }
        let combo = UiaHitNode {
            value_read_only: Some(false),
            ..UiaHitNode::of(COMBO_BOX)
        };
        assert_eq!(shape_for_uia(&combo), Some(SystemCursorShape::Text));
        for ct in [LIST_ITEM, PROGRESS_BAR, PANE, WINDOW] {
            assert_eq!(shape_for_uia(&UiaHitNode::of(ct)), None, "{ct}");
        }
    }

    #[test]
    fn disabled_controls_show_the_arrow() {
        let b = UiaHitNode {
            enabled: Some(false),
            ..UiaHitNode::of(BUTTON)
        };
        assert_eq!(shape_for_uia(&b), Some(SystemCursorShape::Default));
    }

    #[test]
    fn labels_walk_up_to_their_control() {
        let chain = [UiaHitNode::of(TEXT), UiaHitNode::of(BUTTON)];
        assert_eq!(
            resolve_uia_chain(&chain, false),
            (SystemCursorShape::Pointer, Some(1))
        );
        let chain = [
            UiaHitNode::of(IMAGE),
            UiaHitNode::of(GROUP),
            UiaHitNode::of(HYPERLINK),
        ];
        assert_eq!(
            resolve_uia_chain(&chain, true),
            (SystemCursorShape::Pointer, Some(2))
        );
        let chain = [
            UiaHitNode::of(TEXT),
            UiaHitNode::of(PANE),
            UiaHitNode::of(BUTTON),
        ];
        assert_eq!(
            resolve_uia_chain(&chain, false),
            (SystemCursorShape::Default, None)
        );
    }

    #[test]
    fn page_text_is_an_ibeam() {
        let chain = [UiaHitNode::of(TEXT), UiaHitNode::of(GROUP)];
        assert_eq!(
            resolve_uia_chain(&chain, true),
            (SystemCursorShape::Text, Some(0))
        );
        assert_eq!(
            resolve_uia_chain(&chain, false).0,
            SystemCursorShape::Default
        );
    }

    #[test]
    fn every_standard_cursor_id_has_a_shape() {
        for id in IDC_IDS {
            assert!(shape_for_idc(id).is_some(), "{id}");
        }
        assert_eq!(shape_for_idc(32513), Some(SystemCursorShape::Text));
        assert_eq!(shape_for_idc(32649), Some(SystemCursorShape::Pointer));
        assert_eq!(shape_for_idc(32650), Some(SystemCursorShape::Progress));
        assert_eq!(shape_for_idc(32648), Some(SystemCursorShape::NotAllowed));
        assert_eq!(shape_for_idc(1), None);
    }
}
