// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Picking one option of a combo box or list.

use super::*;

/// Error prefix: a selection container (combo box, list) has no option
/// with the requested text.
pub(crate) const NO_SUCH_OPTION: &str = "no_such_option";

pub(crate) fn is_no_such_option(error: &anyhow::Error) -> bool {
    error.to_string().starts_with(NO_SUCH_OPTION)
}

/// Options scanned under one combo box or list.
pub(super) const OPTION_SCAN_CAP: usize = 200;

pub(super) fn is_option_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "menu item" | "check menu item" | "radio menu item" | "list item" | "option"
    )
}

/// A combo box's options live in a child menu (GTK) or list (Qt).
pub(super) fn is_option_container_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "menu" | "popup menu" | "list" | "list box" | "window"
    )
}

/// Index of the option `value` names: an exact match first, then one that
/// differs only in case or surrounding space.
pub(crate) fn match_option(names: &[String], value: &str) -> Option<usize> {
    names.iter().position(|name| name == value).or_else(|| {
        let wanted = value.trim().to_lowercase();
        names
            .iter()
            .position(|name| name.trim().to_lowercase() == wanted)
    })
}

/// Outcome of picking an option of a selection container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptionPick {
    /// The option was selected or activated.
    Picked { name: String },
    /// No option has that text; nothing was changed.
    NoMatch { options: Vec<String> },
    /// Every read of the element answered, and it lists no options.
    NoOptions,
    /// No options could be read (or selected): a read failed or timed out,
    /// or the element has no selection route.
    Unavailable,
}

/// A pick was sent to the toolkit, which then failed or did not answer in
/// time: the option may be set. Not a failure to route around
/// or report as "nothing changed".
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct OptionPickSent(pub String);

/// Send a pick and read the toolkit's answer: `true` picked, `false` refused
/// (nothing changed). A reply saying the option is gone means it never ran.
/// Any other error reply, or no answer, is [`OptionPickSent`].
pub(super) async fn send_pick(
    request: &str,
    name: &str,
    pick: impl Future<Output = atspi::zbus::Result<bool>>,
) -> Result<OptionPick> {
    // `call` gives up without sending once the deadline has passed.
    if deadline_passed() {
        return Err(anyhow!(
            "{request} for option {name:?} was not sent in time"
        ));
    }
    let error = match call(pick).await {
        Some(Ok(true)) => {
            return Ok(OptionPick::Picked {
                name: name.to_owned(),
            })
        }
        Some(Ok(false)) => return Err(anyhow!("{request} was refused for option {name:?}")),
        Some(Err(error)) => error,
        None => {
            return Err(OptionPickSent(format!(
                "{request} for option {name:?} did not answer in time"
            ))
            .into())
        }
    };
    let failed = format!("{request} for option {name:?} failed: {error}");
    match &error {
        atspi::zbus::Error::MethodError(reply, ..)
            if matches!(
                reply.as_str(),
                "org.freedesktop.DBus.Error.UnknownObject"
                    | "org.freedesktop.DBus.Error.UnknownMethod"
                    | "org.freedesktop.DBus.Error.UnknownInterface"
                    | "org.freedesktop.DBus.Error.ServiceUnknown"
            ) =>
        {
            Err(anyhow!(failed))
        }
        _ => Err(OptionPickSent(failed).into()),
    }
}

pub(super) struct OptionNode {
    pub(super) oref: RawObjectRef,
    pub(super) name: String,
    /// Position among its container's children: the model row of a GTK
    /// combo box, which its `Selection.SelectChild` takes.
    pub(super) index: i32,
}

/// The options [`list_options`] found, and whether every read it made
/// answered: an incomplete scan with no options proves nothing about the
/// element.
pub(super) struct OptionScan {
    pub(super) options: Vec<OptionNode>,
    pub(super) complete: bool,
}

/// The options under `oref`: item children, or the items of its popup menu
/// or list child (one level down), in order.
pub(super) async fn list_options(
    conn: &AccessibilityConnection,
    oref: &RawObjectRef,
) -> OptionScan {
    let zconn = conn.connection();
    let mut scan = OptionScan {
        options: Vec::new(),
        complete: true,
    };
    let Some(Ok(children)) = call(raw_children(zconn, oref)).await else {
        scan.complete = false;
        return scan;
    };
    for (position, child) in children.into_iter().enumerate() {
        if scan.options.len() >= OPTION_SCAN_CAP {
            break;
        }
        let Some(Ok(acc)) = call(accessible_for(conn, &child)).await else {
            scan.complete = false;
            continue;
        };
        let Some(Ok(role)) = accessible_role_name(&acc).await else {
            scan.complete = false;
            continue;
        };
        if is_option_role(&role) {
            let name = call(acc.name())
                .await
                .and_then(|r| r.ok())
                .unwrap_or_default();
            scan.options.push(OptionNode {
                oref: child,
                name,
                index: position as i32,
            });
            continue;
        }
        if !is_option_container_role(&role) {
            continue;
        }
        let Some(Ok(items)) = call(raw_children(zconn, &child)).await else {
            scan.complete = false;
            continue;
        };
        for (index, item) in items.into_iter().enumerate() {
            if scan.options.len() >= OPTION_SCAN_CAP {
                break;
            }
            let Some(Ok(item_acc)) = call(accessible_for(conn, &item)).await else {
                scan.complete = false;
                continue;
            };
            let Some(Ok(item_role)) = accessible_role_name(&item_acc).await else {
                scan.complete = false;
                continue;
            };
            if !is_option_role(&item_role) {
                continue;
            }
            let name = call(item_acc.name())
                .await
                .and_then(|r| r.ok())
                .unwrap_or_default();
            scan.options.push(OptionNode {
                oref: item,
                name,
                index: index as i32,
            });
        }
    }
    scan
}

/// Pick the option `value` names on a snapshot-cached selection container
/// (a GTK combo box) through its own `Selection.SelectChild`: the toolkit
/// sets the active row and emits its `changed` signal, focus-free and
/// without opening the popup.
pub fn select_option_ref(object_ref: &ObjectRef, value: &str) -> Result<OptionPick> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, object_ref).await?;
            let ifaces = match call(acc.get_interfaces()).await {
                Some(Ok(ifaces)) => ifaces,
                _ => return Ok(OptionPick::Unavailable),
            };
            if !ifaces.contains(Interface::Selection) {
                // Chromium exposes HTML options through the collapsed
                // combo's child menu. Their exact "select" action works
                // without opening a popup or moving keyboard focus.
                return if chromium_combo(&acc, &role).await {
                    activate_option(conn, object_ref, value, true).await
                } else {
                    Ok(OptionPick::Unavailable)
                };
            }
            let options = list_options(conn, &raw_ref(object_ref)).await.options;
            if options.is_empty() {
                return Ok(OptionPick::Unavailable);
            }
            let names: Vec<String> = options.iter().map(|o| o.name.clone()).collect();
            let Some(found) = match_option(&names, value) else {
                return Ok(OptionPick::NoMatch { options: names });
            };
            let option = &options[found];
            let proxies = acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
            let selection = proxies
                .selection()
                .await
                .map_err(|e| anyhow!("Selection unavailable: {e}"))?;
            send_pick(
                &format!("Selection.SelectChild({})", option.index),
                &option.name,
                selection.select_child(option.index),
            )
            .await
        },
        || Err(anyhow!("select option (cached element) timed out")),
    )
}

pub(super) async fn chromium_combo(acc: &AccessibleProxy<'_>, role: &str) -> bool {
    role.eq_ignore_ascii_case("combo box")
        && toolkit_of(acc)
            .await
            .is_some_and(|s| s.eq_ignore_ascii_case("Chromium"))
}

/// Chromium advertises a literal "select" on the menu items in an
/// HTML select. Only accept it for a matched menu option. It
/// must not become a general-purpose click verb (e.g. text.select).
pub(super) fn option_activation_index(role: &str, actions: &[String]) -> Option<usize> {
    activation_index(role, actions).or_else(|| {
        if role.trim().eq_ignore_ascii_case("menu item") {
            actions
                .iter()
                .position(|a| a.trim().eq_ignore_ascii_case("select"))
        } else {
            None
        }
    })
}

/// Activate the option `value` names in the open popup of a snapshot-cached
/// combo box (its items exist and act only while it is open): the option's
/// own click/activate action selects it and closes the popup.
pub fn activate_option_ref(object_ref: &ObjectRef, value: &str) -> Result<OptionPick> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            live_accessible(conn, object_ref).await?;
            activate_option(conn, object_ref, value, false).await
        },
        || Err(anyhow!("activate option (cached element) timed out")),
    )
}

pub(super) async fn activate_option(
    conn: &AccessibilityConnection,
    object_ref: &ObjectRef,
    value: &str,
    closed: bool,
) -> Result<OptionPick> {
    let scan = list_options(conn, &raw_ref(object_ref)).await;
    if closed && (!scan.complete || scan.options.len() >= OPTION_SCAN_CAP) {
        return Err(anyhow!("incomplete list of options"));
    }
    let options = scan.options;
    if options.is_empty() {
        return Ok(if scan.complete {
            OptionPick::NoOptions
        } else {
            OptionPick::Unavailable
        });
    }
    let names: Vec<String> = options.iter().map(|o| o.name.clone()).collect();
    let Some(found) = match_option(&names, value) else {
        return Ok(OptionPick::NoMatch { options: names });
    };
    let option = &options[found];
    if closed
        && names
            .iter()
            .filter(|name| name.trim().eq_ignore_ascii_case(option.name.trim()))
            .count()
            > 1
    {
        return Err(anyhow!("ambiguous option {value:?}"));
    }
    let acc = match call(accessible_for(conn, &option.oref)).await {
        Some(Ok(acc)) => acc,
        _ => return Err(anyhow!("option {:?} is gone", option.name)),
    };
    let role = accessible_role_name(&acc)
        .await
        .and_then(|r| r.ok())
        .unwrap_or_default();
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
    let ap = proxies
        .action()
        .await
        .map_err(|e| anyhow!("option {:?} has no Action: {e}", option.name))?;
    let actions = action_names(&ap).await;
    let chosen = if closed {
        // Never use a generic click on a hidden control. Confirm the
        // matched object still names this enabled menu item before input.
        if !role.eq_ignore_ascii_case("menu item")
            || !matches!(call(acc.name()).await, Some(Ok(name)) if name == option.name)
            || !matches!(call(acc.get_state()).await, Some(Ok(state)) if is_enabled_state(&state))
        {
            return Err(anyhow!("option {value:?} changed or is disabled"));
        }
        actions
            .iter()
            .position(|a| a.eq_ignore_ascii_case("select"))
    } else {
        option_activation_index(&role, &actions)
    }
    .ok_or_else(|| anyhow!("option {:?} advertises no activation action", option.name))?;
    send_pick(
        "the option's action",
        &option.name,
        ap.do_action(chosen as i32),
    )
    .await
}

/// Whether a snapshot-cached combo box's popup is open: any of its options
/// is SHOWING.
pub(crate) fn options_showing_ref(object_ref: &ObjectRef) -> bool {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            for option in list_options(conn, &raw_ref(object_ref)).await.options {
                if let Some(Ok(acc)) = call(accessible_for(conn, &option.oref)).await {
                    if let Some(Ok(state)) = call(acc.get_state()).await {
                        if is_showing_state(&state) {
                            return Ok(true);
                        }
                    }
                }
            }
            Ok(false)
        },
        || Ok(false),
    )
    .unwrap_or(false)
}

/// Name of the selected child of a `Selection` element (a combo box's
/// active option), for observations and the `set_value` read-back.
pub(super) async fn selected_child_name(
    conn: &AccessibilityConnection,
    selection: &SelectionProxy<'_>,
) -> Option<String> {
    if call(selection.n_selected_children()).await?.ok()? < 1 {
        return None;
    }
    let child = call(selection.get_selected_child(0)).await?.ok()?;
    let raw = RawObjectRef::from_atspi(&child)?;
    let acc = call(accessible_for(conn, &raw)).await?.ok()?;
    call(acc.name()).await?.ok()
}
