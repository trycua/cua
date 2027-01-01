// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A window whose UIA provider is synthetic: chrome with nested parts, and a
//! container with 100,000 children, as many as a hung target needs.
#![allow(non_upper_case_globals)]

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Barrier};
use std::time::{Duration, Instant};

use super::*;
use cua_driver_core::walk_budget::WalkBudget;
use windows::core::{implement, w, IUnknown, BSTR, PCWSTR};
use windows::Win32::Foundation::{E_NOTIMPL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{COINIT, COINIT_APARTMENTTHREADED, SAFEARRAY};
use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayPutElement};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::WindowsAndMessaging::*;

const ENDLESS: u32 = 100_000;

/// `(parent, control type, name)`. The endless container is the last row, and
/// its children are the ids after it.
const TREE: &[(u32, UIA_CONTROLTYPE_ID, &str)] = &[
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
const CONTAINER: u32 = TREE.len() as u32 - 1;

struct Shared {
    hwnd: isize,
    container: UIA_CONTROLTYPE_ID,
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
    fn node(&self, id: u32) -> Result<IRawElementProviderFragment> {
        if id > CONTAINER {
            self.shared.made.fetch_add(1, Ordering::Relaxed);
        }
        let shared = self.shared.clone();
        Ok(Provider { id, shared }.into())
    }

    fn parent(&self) -> u32 {
        TREE.get(self.id as usize).map_or(CONTAINER, |row| row.0)
    }
}

impl IRawElementProviderSimple_Impl for Provider_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }

    fn GetPatternProvider(&self, _: UIA_PATTERN_ID) -> Result<IUnknown> {
        Err(Error::empty())
    }

    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let row = TREE.get(self.id as usize);
        Ok(match property {
            UIA_ControlTypePropertyId if self.id == CONTAINER => self.shared.container.0.into(),
            UIA_ControlTypePropertyId => {
                row.map_or(UIA_ListItemControlTypeId, |row| row.1).0.into()
            }
            UIA_NamePropertyId => match row {
                Some(row) => BSTR::from(row.2).into(),
                None => BSTR::from(format!("item {}", self.id)).into(),
            },
            UIA_FrameworkIdPropertyId => BSTR::from(self.shared.framework).into(),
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
        let rows = 0..TREE.len() as u32;
        let child_of = |parent: u32| move |id: &u32| *id != 0 && TREE[*id as usize].0 == parent;
        let next = match direction {
            NavigateDirection_Parent if self.id != 0 => Some(self.parent()),
            NavigateDirection_FirstChild if self.id == CONTAINER => {
                (self.shared.children > 0).then_some(CONTAINER + 1)
            }
            NavigateDirection_LastChild if self.id == CONTAINER => {
                (self.shared.children > 0).then_some(CONTAINER + self.shared.children)
            }
            NavigateDirection_FirstChild if self.id < CONTAINER => {
                rows.clone().find(child_of(self.id))
            }
            NavigateDirection_LastChild if self.id < CONTAINER => {
                rows.rev().find(child_of(self.id))
            }
            NavigateDirection_NextSibling if self.id > CONTAINER => {
                (self.id < CONTAINER + self.shared.children).then_some(self.id + 1)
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
            container,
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

/// `(depth, control type, name)` of each row.
fn rows(shared: &Shared, budget: &mut WalkBudget) -> Vec<(usize, String, String)> {
    let hwnd = shared.hwnd as u64;
    let mut tree = super::super::walk_tree_budgeted(hwnd, None, 25, budget);
    let rows = std::mem::take(&mut tree.nodes);
    let described = rows
        .iter()
        .map(|n| {
            (
                n.depth,
                n.control_type.clone(),
                n.name.clone().unwrap_or_default(),
            )
        })
        .collect();
    drop(super::super::WalkNodes(rows));
    described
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
    use windows::Win32::System::Com::CoUninitialize;
    std::thread::spawn(|| unsafe {
        assert!(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
        assert_eq!(ensure_com(), Ok(false));
        assert!(with_client(|client| client.complete).unwrap());
        CoUninitialize();
    })
    .join()
    .unwrap();
}

/// Call `read` from one thread per apartment, all released together.
fn at_once(
    apartments: &[COINIT],
    read: impl Fn() -> std::result::Result<bool, String> + Sync,
) -> Vec<std::result::Result<bool, String>> {
    let gate = Barrier::new(apartments.len());
    std::thread::scope(|scope| {
        let readers: Vec<_> = apartments
            .iter()
            .map(|&apartment| {
                let (gate, read) = (&gate, &read);
                scope.spawn(move || {
                    let joined = unsafe { CoInitializeEx(None, apartment) };
                    gate.wait();
                    joined.unwrap();
                    read()
                })
            })
            .collect();
        readers
            .into_iter()
            .map(|reader| reader.join().unwrap())
            .collect()
    })
}

fn first_use(case: &str) {
    let (mta, sta) = (COINIT_MULTITHREADED, COINIT_APARTMENTTHREADED);
    let apartments = match case {
        "mta" | "health probe" => [mta; 6],
        "sta" => [sta; 6],
        "mixed" => [mta, sta, mta, sta, mta, sta],
        _ => panic!("unknown case {case}"),
    };
    let probes = AtomicU32::new((case == "health probe") as u32);
    let all_read = vec![Ok(true); apartments.len()];
    let first = at_once(&apartments, || {
        if probes.swap(0, Ordering::Relaxed) == 1 {
            return super::super::windows_enum::probe_desktop_availability().map(|()| true);
        }
        with_client(|_| with_client(|client| client.complete)).flatten()
    });
    assert_eq!(first, all_read);

    // Every read has to be inside `with_client` before any may leave it.
    let reading = Barrier::new(apartments.len());
    let warm = at_once(&apartments, || {
        with_client(|client| {
            reading.wait();
            client.complete
        })
    });
    assert_eq!(warm, all_read);
}

/// #11715: UIA sets itself up once per process, so each case needs its own.
#[test]
fn overlapping_first_uses_of_uia_all_succeed() {
    use std::os::windows::io::AsRawHandle;
    use std::process::{Command, Stdio};
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::WaitForSingleObject;
    const CASE: &str = "CUA_TEST_UIA_FIRST_USE";
    if let Ok(case) = std::env::var(CASE) {
        return first_use(&case);
    }
    for case in ["mta", "sta", "mixed", "health probe"] {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "uia::nav::tests::overlapping_first_uses_of_uia_all_succeed",
                "--nocapture",
            ])
            .env(CASE, case)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let ended = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 30_000) };
        if ended != WAIT_OBJECT_0 {
            child.kill().unwrap();
        }
        let output = child.wait_with_output().unwrap();
        let report = String::from_utf8_lossy(&output.stdout);
        // A filter that matches no test succeeds too.
        assert!(
            output.status.success() && report.contains("1 passed"),
            "{case}: {ended:?} {report}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
