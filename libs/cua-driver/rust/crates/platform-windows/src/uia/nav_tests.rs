// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A window whose UIA provider is synthetic: chrome with nested parts, and a
//! container with 100,000 children, as many as a hung target needs.
#![allow(non_upper_case_globals)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use super::super::{walk_tree_budgeted, WalkNodes, DEFAULT_MAX_DEPTH};
use super::*;
use cua_driver_core::walk_budget::WalkBudget;
use windows::core::{implement, w, Error, IUnknown, BOOL, BSTR, PCWSTR};
use windows::Win32::Foundation::{E_NOTIMPL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayPutElement};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::WindowsAndMessaging::*;

const ENDLESS: u32 = 100_000;

/// (parent, control type, name)
type Row = (u32, UIA_CONTROLTYPE_ID, &'static str);

/// The endless container is the last row, and its children are the ids after it.
const TREE: &[Row] = &[
    (0, UIA_WindowControlTypeId, "window"),
    (0, UIA_ToolBarControlTypeId, "tools"),
    (1, UIA_ButtonControlTypeId, "Cut"),
    (1, UIA_ButtonControlTypeId, "Copy"),
    (3, UIA_ImageControlTypeId, "copy icon"),
    (3, UIA_TextControlTypeId, "Copy caption"),
    (1, UIA_SeparatorControlTypeId, "gap"),
    (1, UIA_PaneControlTypeId, "nested pane"),
    (7, UIA_ButtonControlTypeId, "Deep"),
    // A caption can hold a link.
    (0, UIA_TextControlTypeId, "See the"),
    (9, UIA_HyperlinkControlTypeId, "manual"),
    (0, UIA_StatusBarControlTypeId, "status"),
    (11, UIA_TextControlTypeId, "Ready"),
    (0, UIA_ListControlTypeId, "endless"),
];

fn boxes_under(role: UIA_CONTROLTYPE_ID) -> Vec<Row> {
    vec![
        (0, UIA_WindowControlTypeId, "window"),
        (0, role, "host"),
        (1, UIA_PaneControlTypeId, "scroll control"),
        (2, UIA_PaneControlTypeId, "scrolls down"),
        (3, UIA_ButtonControlTypeId, "in scrolls down"),
        (2, UIA_PaneControlTypeId, "scrolls sideways"),
        (5, UIA_ButtonControlTypeId, "in scrolls sideways"),
        (2, UIA_PaneControlTypeId, "cannot move"),
        (7, UIA_ButtonControlTypeId, "in cannot move"),
        (2, UIA_PaneControlTypeId, "no pattern"),
        (9, UIA_ButtonControlTypeId, "in no pattern"),
    ]
}

/// The panes that say they are no control, as Chromium does for a plain
/// scrolling `<div>`, each with its scroll pattern.
const OUTSIDE_CONTROL_VIEW: &[(&str, Option<ScrollBox>)] = &[
    (
        "scrolls down",
        Some(ScrollBox {
            sideways: false,
            down: true,
        }),
    ),
    (
        "scrolls sideways",
        Some(ScrollBox {
            sideways: true,
            down: false,
        }),
    ),
    (
        "cannot move",
        Some(ScrollBox {
            sideways: false,
            down: false,
        }),
    ),
    ("no pattern", None),
];

#[implement(IScrollProvider)]
#[derive(Clone, Copy)]
struct ScrollBox {
    sideways: bool,
    down: bool,
}

impl IScrollProvider_Impl for ScrollBox_Impl {
    fn Scroll(&self, _: ScrollAmount, _: ScrollAmount) -> Result<()> {
        Ok(())
    }

    fn SetScrollPercent(&self, _: f64, _: f64) -> Result<()> {
        Ok(())
    }

    fn HorizontalScrollPercent(&self) -> Result<f64> {
        Ok(if self.sideways {
            0.0
        } else {
            UIA_ScrollPatternNoScroll
        })
    }

    fn VerticalScrollPercent(&self) -> Result<f64> {
        Ok(if self.down {
            0.0
        } else {
            UIA_ScrollPatternNoScroll
        })
    }

    fn HorizontalViewSize(&self) -> Result<f64> {
        Ok(if self.sideways { 50.0 } else { 100.0 })
    }

    fn VerticalViewSize(&self) -> Result<f64> {
        Ok(if self.down { 50.0 } else { 100.0 })
    }

    fn HorizontallyScrollable(&self) -> Result<BOOL> {
        Ok(self.sideways.into())
    }

    fn VerticallyScrollable(&self) -> Result<BOOL> {
        Ok(self.down.into())
    }
}

struct Shared {
    hwnd: isize,
    tree: Vec<Row>,
    /// The framework id every element reports.
    framework: &'static str,
    /// How many children the container has.
    children: u32,
    /// Container children the provider was asked to make.
    made: AtomicU32,
}

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot
)]
struct Provider {
    id: u32,
    shared: Arc<Shared>,
}

impl Provider {
    fn container(&self) -> u32 {
        self.shared.tree.len() as u32 - 1
    }

    fn row(&self) -> Option<&Row> {
        self.shared.tree.get(self.id as usize)
    }

    fn node(&self, id: u32) -> Result<IRawElementProviderFragment> {
        if id > self.container() {
            self.shared.made.fetch_add(1, Ordering::Relaxed);
        }
        let shared = self.shared.clone();
        Ok(Provider { id, shared }.into())
    }

    fn parent(&self) -> u32 {
        self.row().map_or(self.container(), |row| row.0)
    }

    /// This element's row of [`OUTSIDE_CONTROL_VIEW`].
    fn outside(&self) -> Option<&'static (&'static str, Option<ScrollBox>)> {
        let name = self.row()?.2;
        OUTSIDE_CONTROL_VIEW.iter().find(|row| row.0 == name)
    }
}

impl IRawElementProviderSimple_Impl for Provider_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }

    fn GetPatternProvider(&self, pattern: UIA_PATTERN_ID) -> Result<IUnknown> {
        if pattern != UIA_ScrollPatternId {
            return Err(Error::empty());
        }
        match self.outside() {
            Some((_, Some(scroll))) => Ok((*scroll).into()),
            // An ordinary control keeps its scroll action even when both axes fit.
            None if self.row().is_some_and(|row| row.2 == "scroll control") => Ok(ScrollBox {
                sideways: false,
                down: false,
            }
            .into()),
            _ => Err(Error::empty()),
        }
    }

    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let row = self.row();
        Ok(match property {
            UIA_ControlTypePropertyId => {
                row.map_or(UIA_ListItemControlTypeId, |row| row.1).0.into()
            }
            UIA_NamePropertyId => match row {
                Some(row) => BSTR::from(row.2).into(),
                None => BSTR::from(format!("item {}", self.id)).into(),
            },
            UIA_FrameworkIdPropertyId => BSTR::from(self.shared.framework).into(),
            UIA_IsControlElementPropertyId if self.outside().is_some() => false.into(),
            _ => VARIANT::default(),
        })
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        if self.id == 0 {
            unsafe { UiaHostProviderFromHwnd(HWND(self.shared.hwnd as *mut _)) }
        } else {
            Err(Error::empty())
        }
    }
}

impl IRawElementProviderFragment_Impl for Provider_Impl {
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        let tree = &self.shared.tree;
        let rows = 0..tree.len() as u32;
        let container = self.container();
        let child_of = |parent: u32| move |id: &u32| *id != 0 && tree[*id as usize].0 == parent;
        let next = match direction {
            NavigateDirection_Parent if self.id != 0 => Some(self.parent()),
            NavigateDirection_FirstChild if self.id == container => {
                (self.shared.children > 0).then_some(container + 1)
            }
            NavigateDirection_LastChild if self.id == container => {
                (self.shared.children > 0).then_some(container + self.shared.children)
            }
            NavigateDirection_FirstChild if self.id < container => {
                rows.clone().find(child_of(self.id))
            }
            NavigateDirection_LastChild if self.id < container => {
                rows.rev().find(child_of(self.id))
            }
            NavigateDirection_NextSibling if self.id > container => {
                (self.id < container + self.shared.children).then_some(self.id + 1)
            }
            NavigateDirection_NextSibling if self.id != 0 => {
                (self.id + 1..rows.end).find(child_of(self.parent()))
            }
            _ => None,
        };
        next.map_or_else(|| Err(Error::empty()), |id| self.node(id))
    }

    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        let id = [UiaAppendRuntimeId as i32, self.id as i32 + 1];
        unsafe {
            let array = SafeArrayCreateVector(VT_I4, 0, 2);
            for (at, part) in id.iter().enumerate() {
                SafeArrayPutElement(array, &(at as i32), std::ptr::from_ref(part).cast())?;
            }
            Ok(array)
        }
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        Ok(UiaRect::default())
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        let shared = self.shared.clone();
        Ok(Provider { id: 0, shared }.into())
    }
}

impl IRawElementProviderFragmentRoot_Impl for Provider_Impl {
    fn ElementProviderFromPoint(&self, _: f64, _: f64) -> Result<IRawElementProviderFragment> {
        Err(E_NOTIMPL.into())
    }

    fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
        Err(Error::empty())
    }
}

unsafe extern "system" fn serve(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let shared = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
    if msg == WM_GETOBJECT && lparam.0 as i32 == UiaRootObjectId && !shared.is_null() {
        // The window owns one reference for as long as it can get messages.
        Arc::increment_strong_count(shared);
        let shared = Arc::from_raw(shared);
        let root: IRawElementProviderSimple = Provider { id: 0, shared }.into();
        return UiaReturnRawElementProvider(hwnd, wparam, lparam, &root);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Run `read` against a window of class `class` that serves [`TREE`] with a
/// `container` of `children`, then check that its thread still answers.
fn with_window(
    class: PCWSTR,
    framework: &'static str,
    container: UIA_CONTROLTYPE_ID,
    children: u32,
    read: impl FnOnce(&Shared),
) {
    let mut tree = TREE.to_vec();
    tree.last_mut().unwrap().1 = container;
    with_tree(class, framework, tree, children, read);
}

fn with_tree(
    class: PCWSTR,
    framework: &'static str,
    tree: Vec<Row>,
    children: u32,
    read: impl FnOnce(&Shared),
) {
    let class = class.0 as usize;
    let (ready, window) = mpsc::channel();
    let app = std::thread::spawn(move || unsafe {
        let class = PCWSTR(class as *const u16);
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(serve),
            lpszClassName: class,
            ..Default::default()
        });
        let style = WINDOW_EX_STYLE::default();
        let hwnd = CreateWindowExW(
            style,
            class,
            w!("synthetic"),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            200,
            200,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let shared = Arc::new(Shared {
            hwnd: hwnd.0 as isize,
            tree,
            framework,
            children,
            made: AtomicU32::new(0),
        });
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(&shared) as isize);
        ready.send(shared.clone()).unwrap();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            DispatchMessageW(&msg);
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        DestroyWindow(hwnd).unwrap();
    });
    let shared = window.recv().unwrap();
    read(&shared);
    let hwnd = HWND(shared.hwnd as *mut _);
    unsafe {
        let answered = SendMessageTimeoutW(
            hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            2_000,
            None,
        );
        assert_ne!(answered.0, 0, "the target still answers");
        PostMessageW(Some(hwnd), WM_QUIT, WPARAM(0), LPARAM(0)).unwrap();
    }
    app.join().unwrap();
}

const PLAIN: PCWSTR = w!("CuaSyntheticUiaProvider");

fn nodes(shared: &Shared, budget: &mut WalkBudget) -> WalkNodes {
    WalkNodes(walk_tree_budgeted(shared.hwnd as u64, None, DEFAULT_MAX_DEPTH, budget).nodes)
}

/// `(depth, control type, name)` of each row.
fn rows(shared: &Shared, budget: &mut WalkBudget) -> Vec<(usize, String, String)> {
    nodes(shared, budget)
        .iter()
        .map(|n| {
            (
                n.depth,
                n.control_type.clone(),
                n.name.clone().unwrap_or_default(),
            )
        })
        .collect()
}

/// A ribbon arrives in one call and has to read the same as other chrome.
#[test]
fn chrome_reads_whole_and_in_order_with_links_under_captions() {
    for (class, children) in [(PLAIN, ENDLESS), (w!("UIRibbonCommandBarDock"), 0)] {
        with_window(class, "", UIA_ListControlTypeId, children, |shared| {
            // Room for the host window's own title bar, which comes first.
            let mut budget = WalkBudget::nodes_only(TREE.len() + 20);
            let names: Vec<_> = rows(shared, &mut budget)
                .into_iter()
                .map(|row| (row.0, row.2))
                .collect();
            let ours: Vec<_> = names
                .iter()
                .filter(|(_, name)| TREE.iter().any(|row| row.2 == name))
                .map(|(depth, name)| (*depth, name.as_str()))
                .collect();
            assert_eq!(
                ours,
                [
                    (0, "window"),
                    (1, "tools"),
                    (2, "Cut"),
                    (2, "Copy"),
                    (3, "copy icon"),
                    (3, "Copy caption"),
                    (2, "gap"),
                    (2, "nested pane"),
                    (3, "Deep"),
                    (1, "See the"),
                    (2, "manual"),
                    (1, "status"),
                    (2, "Ready"),
                    (1, "endless"),
                ]
            );
        });
    }
}

/// A scroll by element needs the box's own row, also for a box that Chromium
/// keeps out of the control view.
#[test]
fn a_chromium_box_that_can_scroll_has_a_row_outside_the_control_view() {
    let tree = boxes_under(UIA_DocumentControlTypeId);
    with_tree(PLAIN, CHROMIUM, tree, 0, |shared| {
        let nodes = nodes(shared, &mut WalkBudget::nodes_only(100));
        let named = |name: &str| nodes.iter().find(|n| n.name.as_deref() == Some(name));
        let control = named("scroll control").unwrap();
        assert_eq!(control.actions, ["scroll"]);
        assert!(control.element_index.is_some());
        for name in ["scrolls down", "scrolls sideways"] {
            let pane = named(name).unwrap_or_else(|| panic!("{name} has no row"));
            assert_eq!(pane.actions, ["scroll"], "{name}");
            assert!(pane.element_index.is_some(), "{name}");
            assert_eq!(pane.parent_element_index, control.element_index);
            let inner = named(&format!("in {name}")).expect("its button has a row");
            assert_eq!(inner.parent_element_index, pane.element_index, "{name}");
            assert_eq!(inner.depth, pane.depth + 1);
        }
        for name in ["cannot move", "no pattern"] {
            assert!(named(name).is_none(), "{name} has a row");
            let inner = named(&format!("in {name}")).expect("its button has a row");
            assert_eq!(inner.parent_element_index, control.element_index);
            assert_eq!(inner.depth, control.depth + 1);
        }
    });
}

fn assert_control_view_only(shared: &Shared) {
    let nodes = nodes(shared, &mut WalkBudget::nodes_only(100));
    let has = |name: &str| nodes.iter().any(|n| n.name.as_deref() == Some(name));
    for (name, _) in OUTSIDE_CONTROL_VIEW {
        assert!(has(&format!("in {name}")), "the button in {name} is lost");
        assert!(!has(name), "{name} has a row");
    }
}

/// A WPF text box scrolls by its own row. The viewer inside it is outside the
/// control view, and a row for it would offer the same scroll twice.
#[test]
fn another_toolkit_gets_no_row_outside_the_control_view() {
    let tree = boxes_under(UIA_DocumentControlTypeId);
    with_tree(PLAIN, "WPF", tree, 0, assert_control_view_only);
}

#[test]
fn chromium_chrome_stays_in_the_control_view() {
    let tree = boxes_under(UIA_ToolBarControlTypeId);
    with_tree(PLAIN, CHROMIUM, tree, 0, assert_control_view_only);
}

/// Without any layers, Submit sits at depth three under an indexed control.
fn with_chain(
    max_depth: usize,
    layers: impl IntoIterator<Item = &'static str>,
    check: impl FnOnce(&WalkNodes, bool),
) {
    let mut tree = vec![
        (0, UIA_WindowControlTypeId, "window"),
        (0, UIA_DocumentControlTypeId, "page"),
        (1, UIA_PaneControlTypeId, "scroll control"),
    ];
    for name in layers {
        tree.push((tree.len() as u32 - 1, UIA_PaneControlTypeId, name));
    }
    tree.push((tree.len() as u32 - 1, UIA_ButtonControlTypeId, "Submit"));
    with_tree(PLAIN, CHROMIUM, tree, 0, |shared| {
        let mut budget = WalkBudget::nodes_only(200);
        let result = walk_tree_budgeted(shared.hwnd as u64, None, max_depth, &mut budget);
        check(&WalkNodes(result.nodes), result.elements_complete);
    });
}

#[test]
fn chromium_boxes_preserve_a_button_at_the_control_view_depth_limit() {
    for (name, extra_depth) in [("scrolls down", 2), ("cannot move", 0)] {
        let layers = std::iter::repeat_n("layer", DEFAULT_MAX_DEPTH - 3).chain([name; 2]);
        with_chain(DEFAULT_MAX_DEPTH, layers, |nodes, complete| {
            let button = nodes
                .iter()
                .find(|n| n.name.as_deref() == Some("Submit"))
                .unwrap();
            assert!(complete, "{name}");
            assert_eq!(button.depth, DEFAULT_MAX_DEPTH + extra_depth);
            let boxes: Vec<_> = nodes
                .iter()
                .filter(|n| n.name.as_deref() == Some(name))
                .collect();
            assert_eq!(boxes.len(), extra_depth);
            let control = nodes
                .iter()
                .find(|n| n.name.as_deref() == Some("scroll control"))
                .unwrap();
            let mut parent = control.element_index;
            for pane in boxes {
                assert_eq!(pane.parent_element_index, parent);
                assert_ne!(pane.element_index, parent);
                parent = pane.element_index;
            }
            assert_eq!(button.parent_element_index, parent);
        });
    }
}

#[test]
fn chromium_box_exemptions_are_bounded_even_for_skipped_boxes() {
    for name in ["scrolls down", "cannot move"] {
        // At a small caller limit, the first box over the allowance must
        // spend logical depth even though raw depth still has room.
        for (count, fits) in [(DEFAULT_MAX_DEPTH, true), (DEFAULT_MAX_DEPTH + 1, false)] {
            with_chain(3, std::iter::repeat_n(name, count), |nodes, complete| {
                assert_eq!(complete, fits, "{count} boxes, {name}");
                assert_eq!(
                    nodes.iter().any(|n| n.name.as_deref() == Some("Submit")),
                    fits
                );
            });
        }
        let layers = std::iter::repeat_n(name, 2 * DEFAULT_MAX_DEPTH);
        with_chain(DEFAULT_MAX_DEPTH, layers, |nodes, complete| {
            assert!(!complete, "{name}");
            assert!(!nodes.iter().any(|n| n.name.as_deref() == Some("Submit")));
            if name == "scrolls down" {
                assert_eq!(
                    nodes.iter().map(|n| n.depth).max(),
                    Some(2 * DEFAULT_MAX_DEPTH)
                );
            }
        });
    }
}

#[test]
fn anonymous_wrappers_still_stop_at_the_raw_depth_limit() {
    for (layers, fits) in [
        (DEFAULT_MAX_DEPTH - 3, true),
        (DEFAULT_MAX_DEPTH - 2, false),
    ] {
        with_chain(3, std::iter::repeat_n("", layers), |nodes, complete| {
            assert_eq!(complete, fits);
            let button = nodes.iter().find(|n| n.name.as_deref() == Some("Submit"));
            assert_eq!(button.map(|n| n.depth), fits.then_some(DEFAULT_MAX_DEPTH));
        });
    }
}

/// A DirectUI row reads the same as any other toolkit's, but arrives whole: a
/// walk that stops inside it was already given every cell.
#[test]
fn a_directui_row_arrives_in_one_call_and_reads_the_same() {
    let read = |framework, cells, limit| {
        let mut seen = (Vec::new(), 0);
        with_window(
            PLAIN,
            framework,
            UIA_ListItemControlTypeId,
            cells,
            |shared| {
                seen.0 = rows(shared, &mut WalkBudget::nodes_only(limit));
                seen.1 = shared.made.load(Ordering::Relaxed);
            },
        );
        seen
    };
    let cells = |rows: &[(usize, String, String)]| {
        rows.iter().filter(|row| row.2.starts_with("item ")).count()
    };
    let (expected, _) = read("", 6, 100);
    assert_eq!(cells(&expected), 6);
    assert_eq!(read(DIRECT_UI, 6, 100).0, expected);

    let (one_by_one, made) = read("", 500, 60);
    assert!(made < 500, "{made} cells made");
    let (whole, made) = read(DIRECT_UI, 500, 60);
    assert!(made >= 500, "{made} cells made");
    assert_eq!(whole, one_by_one);
}

/// The rule from #10239: a target asked for more than the budget keeps
/// building nodes after the driver stops waiting, and stays hung.
#[test]
fn a_container_of_100_000_children_stops_at_the_budget() {
    let containers = [
        UIA_ListControlTypeId,
        UIA_TreeControlTypeId,
        UIA_DataGridControlTypeId,
        UIA_TableControlTypeId,
        UIA_DocumentControlTypeId,
        UIA_CustomControlTypeId,
        UIA_PaneControlTypeId,
        UIA_GroupControlTypeId,
        UIA_TabItemControlTypeId,
        UIA_ComboBoxControlTypeId,
        UIA_TreeItemControlTypeId,
        UIA_ToolBarControlTypeId,
        UIA_MenuControlTypeId,
        UIA_TitleBarControlTypeId,
        UIA_MenuBarControlTypeId,
        UIA_StatusBarControlTypeId,
        UIA_TabControlTypeId,
        UIA_HeaderControlTypeId,
    ];
    // Only a DirectUI row is a fixed set: not another toolkit's row, and not
    // the DirectUI list around it.
    let cases = containers
        .into_iter()
        .map(|container| ("", container))
        .chain(["", "WPF", "XAML", "Chrome"].map(|id| (id, UIA_ListItemControlTypeId)))
        .chain([
            (DIRECT_UI, UIA_ListControlTypeId),
            (DIRECT_UI, UIA_GroupControlTypeId),
            (DIRECT_UI, UIA_PaneControlTypeId),
        ]);
    for (framework, container) in cases {
        with_window(PLAIN, framework, container, ENDLESS, |shared| {
            let started = Instant::now();
            let mut budget = WalkBudget::nodes_only(60);
            let read = rows(shared, &mut budget);
            assert_eq!(read.len(), 60, "{framework} {container:?}");
            assert_eq!(budget.outcome().reason(), Some("node_budget"));
            // Each child is made a few times: as a sibling, and as the parent
            // the client looks up. 100,000 children would be at least that.
            let made = shared.made.load(Ordering::Relaxed);
            assert!(
                made < 2_000,
                "{framework} {container:?} made {made} children"
            );
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{framework} {container:?}"
            );
        });
    }
}

#[test]
fn an_unlimited_container_stops_at_the_deadline() {
    with_window(PLAIN, "", UIA_GroupControlTypeId, ENDLESS, |shared| {
        let mut budget = WalkBudget::new(200, usize::MAX);
        rows(shared, &mut budget);
        assert_eq!(budget.outcome().reason(), Some("timeout"));
        assert!(shared.made.load(Ordering::Relaxed) < ENDLESS);
    });
}

#[test]
fn com_init_accepts_an_existing_apartment_of_either_mode() {
    use windows::Win32::Foundation::{E_OUTOFMEMORY, S_FALSE, S_OK};
    assert_eq!(joined_mta(S_OK), Ok(true));
    assert_eq!(joined_mta(S_FALSE), Ok(true));
    assert_eq!(joined_mta(RPC_E_CHANGED_MODE), Ok(false));
    assert!(joined_mta(E_OUTOFMEMORY).is_err());
}

#[test]
fn uia_is_usable_on_a_thread_already_in_an_sta() {
    use windows::Win32::System::Com::{CoUninitialize, COINIT_APARTMENTTHREADED};
    std::thread::spawn(|| unsafe {
        assert!(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        assert_eq!(ensure_com(), Ok(false));
        assert!(with_client(|client| client.complete).unwrap());
        CoUninitialize();
    })
    .join()
    .unwrap();
}
