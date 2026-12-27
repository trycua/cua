// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which nodes are listed and indexed, and how a row reads.

use super::*;

/// Roles whose Description / LABELLED_BY are worth a round-trip even when
/// the node exposes no Action / Value / EditableText interface.
pub(super) fn is_control_role(role_lower: &str) -> bool {
    matches!(
        role_lower,
        "button"
            | "push button"
            | "toggle button"
            | "combo box"
            | "spin button"
            | "slider"
            | "check box"
            | "radio button"
            | "entry"
            | "text"
            | "password text"
    )
}

/// Value controls the model tells apart by their label; when nothing names
/// one, the tree says so instead of repeating the value as its name.
pub(super) fn is_value_control_role(role_lower: &str) -> bool {
    matches!(
        role_lower,
        "spin button" | "slider" | "scroll bar" | "progress bar" | "combo box" | "entry" | "text"
    )
}

/// The name of the first `LABELLED_BY` target of `acc`, when it has one.
pub(super) async fn labelled_by_name(
    conn: &AccessibilityConnection,
    acc: &AccessibleProxy<'_>,
) -> Option<String> {
    let relations = call(acc.get_relation_set()).await?.ok()?;
    for (kind, targets) in relations {
        if kind != atspi::RelationType::LabelledBy {
            continue;
        }
        for target in targets {
            let Some(raw) = RawObjectRef::from_atspi(&target) else {
                continue;
            };
            let Some(Ok(label)) = call(accessible_for(conn, &raw)).await else {
                continue;
            };
            if let Some(Ok(text)) = call(label.name()).await {
                let text = text.trim();
                if !text.is_empty() {
                    return Some(text.to_owned());
                }
            }
        }
    }
    None
}

/// Prefix of the description note an unnamed value control carries; the
/// element builder turns it into `unlabelled: true`.
pub(crate) const UNLABELLED_NOTE_PREFIX: &str = "unlabelled";

pub(super) fn ordinal_word(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) | (2, 12) | (3, 13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// The real AT-SPI parent of every visited node (its position in `visited`),
/// from the pre-order depth sequence: a node at depth `d` ends every open
/// subtree at depth >= `d`. Ancestry never spans two top-levels.
pub(super) fn true_parents(visited: &[Visited<'_>]) -> Vec<Option<usize>> {
    let mut chain = ParentChain::default();
    visited
        .iter()
        .enumerate()
        .map(|(pos, v)| chain.next(pos, v.depth, v.frame_ordinal))
        .collect()
}

/// For an unnamed value control at `pos`: the nearest preceding sibling
/// label in the same container (a GTK grid row "Hue:" [spin]) — scanning
/// stops at another control of the same role, so the second row never
/// borrows the first row's label.
pub(super) fn preceding_sibling_label(
    visited: &[Visited<'_>],
    parents: &[Option<usize>],
    pos: usize,
) -> Option<String> {
    let parent = parents[pos]?;
    let role = visited[pos].role.to_ascii_lowercase();
    for q in (0..pos).rev() {
        if visited[q].depth < visited[pos].depth {
            break;
        }
        if parents[q] != Some(parent) {
            continue;
        }
        let q_role = visited[q].role.to_ascii_lowercase();
        if q_role == role {
            return None;
        }
        if q_role == "label" && !visited[q].name.trim().is_empty() {
            return Some(visited[q].name.trim().to_owned());
        }
    }
    None
}

/// "3rd of 4 spin buttons in this window": the control's place among the
/// showing same-role controls of its top-level, in walk (= visual) order —
/// what a screenshot shows, so the model can map the rows it sees.
///
/// `with_total: false` gives the ordinal alone ("3rd"), for a walk that has
/// not yet seen the later siblings.
pub(super) fn sibling_ordinal(
    visited: &[Visited<'_>],
    _parents: &[Option<usize>],
    pos: usize,
    with_total: bool,
) -> String {
    let role = visited[pos].role.to_ascii_lowercase();
    let same_role = |q: usize| {
        visited[q].frame_ordinal == visited[pos].frame_ordinal
            && visited[q].showing
            && visited[q].role.eq_ignore_ascii_case(&role)
    };
    let total = (0..visited.len()).filter(|q| same_role(*q)).count();
    let nth = (0..=pos).filter(|q| same_role(*q)).count();
    if !with_total {
        return ordinal_word(nth);
    }
    let plural = if total == 1 {
        role.clone()
    } else {
        format!("{role}s")
    };
    format!("{} of {total} {plural} in this window", ordinal_word(nth))
}

/// Preserve application-wide indices when scoping the emitted DFS rows.
/// `only_frame` restricts what is *emitted* to one application top-level while
/// leaving the index space application-wide. Element indices are the contract
/// between a snapshot and every actuator that later takes one
/// (`perform_action`, `focus_element`, `set_value`, …), and those resolve an
/// index against the whole application. Renumbering per window would make a
/// window-scoped snapshot's indices name different elements at actuation time.
/// One walk rendered three ways: the Markdown tree, the indexed nodes, and
/// the display-only rows the tree shows without an index.
pub(super) struct Rendered {
    /// Render only after the caller has selected the walk and applied its query.
    pub(super) rows: Vec<(usize, String)>,
    pub(super) nodes: Vec<AtspiNode>,
    pub(super) observations: Vec<cua_driver_contract::WindowObservation>,
}

pub(super) fn render(visited: &[Visited<'_>], only_frame: Option<usize>) -> Rendered {
    let mut rows: Vec<(usize, String)> = Vec::new();
    let mut nodes = Vec::new();
    let mut observations = Vec::new();
    let mut idx = 0usize;
    // The real AT-SPI parent of every node, so `parent_element_index` is the
    // nearest *indexed ancestor* — never a preceding cousin at a lower depth
    // (which parented GIMP's spin buttons to a push button).
    let parents = true_parents(visited);
    let mut index_of: Vec<Option<usize>> = vec![None; visited.len()];

    for (pos, v) in visited.iter().enumerate() {
        let emit = only_frame.is_none_or(|frame| frame == v.frame_ordinal);
        // Carry the nearest indexed ancestor through unindexed containers.
        let parent_element_index = parents[pos].and_then(|parent| index_of[parent]);
        let indexed = is_indexable(v);
        index_of[pos] = if indexed {
            Some(idx)
        } else {
            parent_element_index
        };
        if indexed {
            if !emit {
                // Consume the index without emitting: indices stay aligned with
                // the application-wide walk the actuators perform.
                idx += 1;
                continue;
            }
            let IndexedRow {
                line,
                name,
                unlabelled_note,
            } = indexed_row(visited, &parents, pos, idx, true);
            rows.push((v.depth, line));
            let mut description_parts: Vec<String> = Vec::new();
            if !v.description.is_empty() {
                description_parts.push(v.description.clone());
            }
            if let Some(n) = v.collapsed_children {
                description_parts.push(format!(
                    "closed menu with {n} items; not expanded: click it to open"
                ));
            }
            if let Some(note) = unlabelled_note {
                description_parts.push(note);
            }
            if v.offscreen {
                description_parts.push(OFFSCREEN_NOTE.to_owned());
            }
            nodes.push(AtspiNode {
                element_index: Some(idx),
                role: v.role.clone(),
                name: if name.trim().is_empty() {
                    None
                } else {
                    Some(name)
                },
                value: v.value.clone().filter(|s| !s.is_empty()),
                checked: v.checked,
                expanded: v.expanded,
                enabled: v.enabled,
                selected: v.selected,
                description: (!description_parts.is_empty()).then(|| description_parts.join("; ")),
                actions: v.actions.clone(),
                element_key: idx as u64,
                identity: v.identity.clone(),
                depth: v.depth,
                parent_element_index,
                in_web_content: v.in_web_doc,
                object_ref: Some(v.object_ref.clone()),
            });
            idx += 1;
        } else if emit && !v.name.is_empty() && v.showing {
            let line = display_row(&v.role, &v.name);
            rows.push((v.depth, line));
            observations.extend(
                Node {
                    role: &v.role,
                    depth: v.depth,
                    label: Some(&v.name),
                    value: v.value.as_deref(),
                    parent: parent_element_index,
                    in_web_content: v.in_web_doc,
                    ..Default::default()
                }
                .observation(),
            );
        }
    }

    Rendered {
        rows,
        nodes,
        observations,
    }
}

pub(super) fn display_row(role: &str, name: &str) -> String {
    Node {
        role,
        ..Default::default()
    }
    .markdown(cua_driver_contract::Platform::Linux, Some(name), None)
}

/// An indexed row as [`render`] prints it, without its indent.
pub(super) struct IndexedRow {
    pub(super) line: String,
    /// The name the row shows (borrowed from a label when it has none).
    pub(super) name: String,
    pub(super) unlabelled_note: Option<String>,
}

/// The row of the indexed node at `pos`, numbered `idx`. `parents` covers
/// `visited` (see [`true_parents`]). [`render`] prints it with `complete`,
/// and a query walk counts it without: the walk has not yet seen the later
/// siblings, so an unlabelled control's row stops after its ordinal ("3rd")
/// rather than guess the "of M" total. The walk then never charges a row the response
/// does not match; a row it misses is cut by the capped query filter
/// ([`super::AtspiTreeResult`]).
pub(super) fn indexed_row(
    visited: &[Visited<'_>],
    parents: &[Option<usize>],
    pos: usize,
    idx: usize,
    complete: bool,
) -> IndexedRow {
    let v = &visited[pos];
    let role_lower = v.role.to_ascii_lowercase();
    // An unnamed value control: name it from the sibling label of its row
    // when there is one; otherwise say it is unlabelled and where it sits
    // among its same-role siblings, and never repeat its value as its name.
    let mut name = v.name.clone();
    let mut unlabelled_note = None;
    if name.trim().is_empty() && is_value_control_role(&role_lower) {
        if !v.description.trim().is_empty() {
            // GIMP's spin scales draw their label inside the widget and
            // publish it as the description.
            name = v.description.trim().to_owned();
        } else if let Some(label) = preceding_sibling_label(visited, parents, pos) {
            name = label;
        } else {
            unlabelled_note = Some(format!(
                "{UNLABELLED_NOTE_PREFIX} {}; {}",
                role_lower,
                sibling_ordinal(visited, parents, pos, complete)
            ));
        }
    }
    let mut line = indexed_row_line(
        Node {
            index: Some(idx),
            role: &v.role,
            description: Some(&v.description),
            value: v.value.as_deref(),
            checked: v.checked,
            expanded: v.expanded,
            enabled: v.enabled,
            actions: &v.actions,
            ..Default::default()
        },
        &name,
        v.collapsed_children,
        unlabelled_note.as_deref(),
    );
    if !complete && unlabelled_note.is_some() {
        // End at the ordinal: the walk's row is then a prefix of the one
        // `render` prints, so any text it matches the response matches too.
        line.pop();
    }
    IndexedRow {
        line,
        name,
        unlabelled_note,
    }
}

pub(super) fn indexed_row_line(
    node: Node<'_>,
    name: &str,
    collapsed_children: Option<usize>,
    unlabelled_note: Option<&str>,
) -> String {
    use std::fmt::Write;
    let mut line = node.markdown(cua_driver_contract::Platform::Linux, Some(name), None);
    if let Some(n) = collapsed_children {
        write!(line, " (closed menu, {n} items; click it to open)").unwrap();
    }
    if let Some(note) = unlabelled_note {
        write!(line, " ({note})").unwrap();
    }
    line
}

/// A generic container AT-SPI reports with nothing of its own: no name,
/// description, value, text entry or action, and no index. Chromium and
/// Electron expose every nested `<div>` as a `section`, and GTK nests
/// `panel`/`filler` boxes, so counting each one against `max_depth` spent the
/// depth budget before the walk reached the panes and toolbars inside
/// (#6270). Such a node spends no `max_depth`; its row and indent are
/// unchanged. The macOS walker collapses unnamed `AXGroup`/`AXScrollArea` the
/// same way.
pub(super) fn is_anonymous_wrapper(
    role_lower: &str,
    name: &str,
    description: &str,
    value: Option<&str>,
    actionable: bool,
    indexable: bool,
) -> bool {
    anonymous_wrapper(
        matches!(
            role_lower,
            "panel" | "section" | "filler" | "grouping" | "scroll pane"
        ),
        [Some(name), Some(description), value],
        || actionable || indexable,
    )
}

/// Whether the walk descends into a node's children under `max_depth`, and
/// the logical depth they get: an anonymous wrapper passes its own on.
pub(super) fn descend_into_children(
    max_depth: Option<usize>,
    logical_depth: usize,
    anonymous_wrapper: bool,
) -> (bool, usize) {
    let child = child_depths(0, logical_depth, anonymous_wrapper).1;
    (max_depth.is_none_or(|max| child <= max), child)
}

/// GTK, Qt, VCL and the browser bridges publish `Showing` for a widget that
/// is mapped on screen; a hidden widget keeps `Visible` at most. A state set
/// that carries neither is a hidden widget, not an old bridge.
pub(super) fn is_showing_state(state: &StateSet) -> bool {
    state.contains(State::Showing)
}

/// Menu entries are the exception to the `Showing` gate: gail (GTK2, e.g.
/// GIMP 2.10) never publishes `Showing` on a menu item, open menu or not,
/// and an item in a closed menu is still reachable through its AT-SPI
/// `click` action (that is how a background click opens a GIMP dialog). A
/// `Visible` menu entry therefore stays indexed; a foreground click on one
/// that is not actually on screen takes the action route instead of the
/// pointer (see the click tool), so listing it is safe.
pub(super) fn is_menu_entry_role(role_lower: &str) -> bool {
    matches!(
        role_lower,
        "menu" | "menu item" | "check menu item" | "radio menu item" | "tear off menu item"
    )
}

pub(super) fn counts_as_showing(role_lower: &str, state: &StateSet) -> bool {
    is_showing_state(state) || (is_menu_entry_role(role_lower) && state.contains(State::Visible))
}

/// `(listed, offscreen)` for a node with a known state set. A hidden widget
/// (neither showing nor `Visible`) is left out of the tree and the index. A
/// `Visible` widget that is not showing stays listed — an element action can
/// still reach a control scrolled out of view, as on every other platform —
/// and is marked off-screen.
pub(super) fn listing_state(role_lower: &str, state: &StateSet) -> (bool, bool) {
    if counts_as_showing(role_lower, state) {
        (true, false)
    } else if state.contains(State::Visible) {
        (true, true)
    } else {
        (false, false)
    }
}

/// Description note for an indexed element that is not on screen.
pub(super) const OFFSCREEN_NOTE: &str =
    "off-screen: scroll it into view before a pixel action; element actions still reach it";

/// How many leading children of a menubar menu the closed-menu peek reads
/// (gail puts a state-less tearoff item first).
pub(super) const MENU_PEEK_CHILDREN: usize = 3;

/// Format an AT-SPI numeric value like the historical `str(currentValue)`
/// (e.g. `1.0`), so `value="..."` fields stay byte-compatible.
pub(super) fn format_value(v: f64) -> String {
    format!("{v:?}")
}

/// Project a native AT-SPI [`StateSet`] into the pure flags consumed by
/// [`crate::atspi_state::resolve_control_states`].
pub(super) fn atspi_state_flags(state: &StateSet) -> crate::atspi_state::AtspiStateFlags {
    crate::atspi_state::AtspiStateFlags {
        checkable: state.contains(State::Checkable),
        checked: state.contains(State::Checked),
        indeterminate: state.contains(State::Indeterminate),
        expandable: state.contains(State::Expandable),
        expanded: state.contains(State::Expanded),
        selectable: state.contains(State::Selectable),
        selected: state.contains(State::Selected),
    }
}

/// Interpret the positive AT-SPI states that establish user operability.
///
/// GTK3 commonly publishes both `Enabled` and `Sensitive`. GTK4's native
/// exporter derives widget operability from its `disabled` accessibility state
/// and publishes `Sensitive` alone for an enabled widget. Either positive state
/// therefore establishes operability; an empty set still means disabled.
pub(super) fn is_enabled_state(state: &StateSet) -> bool {
    state.contains(State::Enabled) || state.contains(State::Sensitive)
}

/// Whether a walked node is exposed as an indexed, usable element.
///
/// Historically this was "the node advertises AT-SPI Actions" (buttons, menu
/// items, links). That silently dropped Value-only widgets, editable text, and
/// selectable list rows. GTK list rows expose Component + Selectable state but
/// no Action even though a coordinate click on their bounds is operable. Keep
/// every such control in the shared index space so physical-input fallbacks can
/// address it without inventing pixels in the caller. Some GTK4 buttons expose
/// only Component plus their control role; include those too. AccessKit text
/// inputs (`entry` and `password text`) likewise expose Component plus
/// `State::Editable` without `Interface::EditableText` or `Interface::Action`;
/// include those while keeping read-only text roles, `State::Editable`
/// rich-text descendants (such as `paragraph` and `section`), passive
/// component-backed labels and containers, and nodes whose state set could not
/// be read outside the index.
///
/// A disabled control is indexed and published with `enabled: false`, as on
/// macOS: enablement is state the caller needs to read (a form's Save button),
/// not a reason to hide the row. The token writers refuse it
/// (`tools::impl_::refuse_if_disabled`).
///
/// This predicate is the single source of truth for the element-index space and
/// MUST be applied identically in `render` and in every `action_nodes` filter
/// (`perform_action`, `set_value`, `get_element_bounds`, snapshot bounds);
/// any divergence would desync indices between the snapshot and the operations.
pub(super) fn is_indexable(v: &Visited) -> bool {
    v.showing
        && is_indexable_capabilities(
            &v.role,
            !v.actions.is_empty(),
            v.has_editable,
            v.has_value,
            v.selectable,
            v.editable_state,
            v.has_component,
            v.enabled,
        )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn is_indexable_capabilities(
    role: &str,
    has_action: bool,
    has_editable: bool,
    has_value: bool,
    has_selectable_state: bool,
    has_editable_state: bool,
    has_component: bool,
    enabled: Option<bool>,
) -> bool {
    let normalized_role = role.trim().to_ascii_lowercase();
    let pixel_addressable_control = has_component
        && (matches!(normalized_role.as_str(), "button" | "push button")
            || (has_editable_state
                && matches!(normalized_role.as_str(), "entry" | "password text")));
    !is_passive_role(&normalized_role)
        && (has_action
            || has_editable
            || has_value
            || has_selectable_state
            || pixel_addressable_control)
        && enabled.is_some()
}

/// Container roles whose `activate` / `open` / `menu` action acts on the
/// container's *current selection* (Nautilus' `layered pane "Icon View"`
/// opens the selected file; a GTK `list` activates its selected row). A
/// bubbling at-point walk must never fire these: the user clicked an item,
/// not "open whatever is selected".
pub(crate) fn is_container_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "layered pane"
            | "list"
            | "list box"
            | "table"
            | "tree"
            | "tree table"
            | "icon view"
            | "panel"
            | "scroll pane"
            | "viewport"
    )
}

/// Item roles a click selects rather than activates when they expose no
/// Action of their own (Nautilus file `canvas` items, GTK list rows / cells).
/// A spreadsheet / grid cell. Selecting one through its table's `Selection`
/// interface marks it (LibreOffice Calc highlights the cell) but does not
/// move the cell cursor, so text typed afterwards still lands in the
/// previously active cell (A1 on a fresh sheet). With a real pointer
/// available, a click on a cell must be a real press.
pub(super) fn is_cell_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "table cell" | "cell"
    )
}

pub(super) fn is_selectable_item_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "canvas" | "list item" | "table cell" | "cell" | "icon" | "tree item" | "table row" | "row"
    )
}

/// A web document's `doDefault` dispatches no DOM click (Chromium on X11
/// answers true and the page sees nothing), so it is never an at-point target.
pub(crate) fn is_web_document_role(role: &str) -> bool {
    role.trim().eq_ignore_ascii_case("document web")
}

/// Roles that draw text/graphics but don't *do* anything when actuated. GTK4
/// nests a `label` inside every `button` with a near-identical (slightly
/// smaller) frame, so an area-only hit-test lands on the inert label —
/// `do_action` is a silent no-op (the "false success"). Treat these as
/// last-resort click targets.
/// AT-SPI roles whose `activate`/`press` action does not move the widget
/// focus into them (Chromium and GTK entries, spin buttons, sliders, table
/// cells), so a following keystroke would land elsewhere; a real pointer
/// click at the point is what a user does.
pub(crate) fn is_focus_taking_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "table cell"
            | "spin button"
            | "text"
            | "entry"
            | "password text"
            | "slider"
            | "combo box"
            | "editbar"
            | "search box"
            | "textbox"
    )
}

/// AT-SPI role names a toolkit gives a tooltip popup (`tool tip` is the
/// canonical spelling; `tooltip` appears in some bridges).
pub(crate) fn is_tooltip_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "tool tip" | "tooltip"
    )
}

pub(crate) fn is_passive_role(role: &str) -> bool {
    matches!(
        role,
        "label" | "static" | "static text" | "separator" | "filler" | "image" | "icon"
    )
}
