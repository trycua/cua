// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform desktop-loop contracts.
//!
//! These schemas intentionally expose only the intersection accepted by the
//! macOS, Linux, and Windows backends. They generate safe client methods but
//! do not replace the richer platform-owned runtime schemas.

use crate::{
    outputs::DesktopObservation, ActionResult, AppDiscoveryInput, AppDiscoveryOutput, ClickInput,
    ClipboardReadInput, ClipboardReadOutput, ClipboardWriteInput, ClipboardWriteOutput,
    CursorAction, CursorSemantics, DragInput, GetDesktopStateInput, GetWindowStateInput,
    HoverInput, InvokeMenuInput, ListWindowsInput, ListWindowsOutput, Platform, PressKeyInput,
    SchemaMode, ScrollInput, SetWindowFrameInput, ToolAnnotations, ToolContract, ToolInput,
    ToolOutput, TypeTextInput, WindowStateOutput,
};

const ALL_PLATFORMS: [Platform; 3] = [Platform::Macos, Platform::Windows, Platform::Linux];

pub fn contracts() -> Vec<ToolContract> {
    vec![
        ambient::<crate::ActiveContextInput, crate::ActiveContext>(
            "Read the frontmost app and window without a tree walk. Protected titles and documents are redacted.",
            "window.active_context",
        ),
        ambient::<crate::ScreenLockInput, crate::ScreenLockStatus>(
            "Read the session lock state, or wait for a change with after and timeout_ms.",
            "screen.lock",
        ),
        ambient::<crate::BrowserWindowTabsInput, crate::BrowserWindowTabs>(
            "Inspect one native browser window through accessibility only. Private or unverified windows expose no tabs or page. URLs are HTTP(S) origins. No browser debugging session is needed.",
            "accessibility.browser.tabs",
        ),
        select_browser_tab(),
        list_apps(),
        list_windows(),
        get_window_state(),
        get_desktop_state(),
        set_window_frame(),
        invoke_menu(),
        click(),
        hover(),
        drag(),
        scroll(),
        clipboard_read(),
        clipboard_write(),
        type_text(),
        press_key(),
    ]
}

fn ambient<I: ToolInput, O: ToolOutput>(description: &str, capability: &str) -> ToolContract {
    let mut definition = contract::<I, O>(
        I::TOOL_NAME,
        description,
        &[capability],
        ToolAnnotations {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        CursorAction::Observe,
    );
    definition.schema_mode = SchemaMode::CanonicalRuntime;
    definition
}

fn select_browser_tab() -> ToolContract {
    let mut definition = contract::<crate::SelectBrowserTabInput, crate::BrowserTabSelection>(
        crate::SelectBrowserTabInput::TOOL_NAME,
        "Select a tab in one exact window by the opaque tab_ref from browser_window_tabs. Uses native accessibility and verifies selection. May activate the window.",
        &["accessibility.browser.select_tab"],
        ToolAnnotations {
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: true,
        },
        CursorAction::App,
    );
    definition.schema_mode = SchemaMode::CanonicalRuntime;
    definition
}

fn list_apps() -> ToolContract {
    contract::<AppDiscoveryInput, AppDiscoveryOutput>(
        "list_apps",
        "Discover installed and running applications and the user's default or preferred apps.",
        &["app.list"],
        ToolAnnotations {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        CursorAction::Observe,
    )
}

fn list_windows() -> ToolContract {
    contract::<ListWindowsInput, ListWindowsOutput>(
        "list_windows",
        "Discover exact native windows and observable bounds and stacking order.",
        &["window.list"],
        ToolAnnotations {
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        CursorAction::Observe,
    )
}

fn get_window_state() -> ToolContract {
    contract::<GetWindowStateInput, WindowStateOutput>(
        "get_window_state",
        "Observe an exact native window with snapshot-bound elements and optional screenshots.",
        &[
            "accessibility.window_state",
            "accessibility.tree",
            "accessibility.tree.structured",
            "accessibility.tree.bounded",
            "accessibility.element_tokens",
            "screen.capture",
            "screen.capture.window",
        ],
        ToolAnnotations {
            read_only: true,
            destructive: false,
            idempotent: false,
            open_world: false,
        },
        CursorAction::Observe,
    )
}

fn clipboard_read() -> ToolContract {
    let mut contract = contract::<ClipboardReadInput, ClipboardReadOutput>(
        "clipboard_read",
        "List available system clipboard types and optionally return privacy-sensitive plain text. Clipboard content is never retained in telemetry.",
        &["clipboard.read", "clipboard.types"],
        ToolAnnotations {
            read_only: true,
            destructive: false,
            idempotent: false,
            open_world: false,
        },
        CursorAction::Observe,
    );
    contract.schema_mode = SchemaMode::CanonicalRuntime;
    contract
}

fn clipboard_write() -> ToolContract {
    let mut contract = contract::<ClipboardWriteInput, ClipboardWriteOutput>(
        "clipboard_write",
        "Replace the system clipboard with exactly one value: plain text, an image from an absolute local path, or a file URL from an absolute local path. Returns the available types for read-back before paste.",
        &["clipboard.write", "clipboard.write.text", "clipboard.write.image", "clipboard.write.file_url", "clipboard.types"],
        ToolAnnotations {
            read_only: false,
            destructive: true,
            idempotent: true,
            open_world: false,
        },
        CursorAction::Text,
    );
    contract.schema_mode = SchemaMode::CanonicalRuntime;
    contract
}

/// Shared by the portable contract and the platform-specific MCP schemas.
/// The original input records retain their source-compatible field lists.
pub fn capture_filter_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object", "additionalProperties": false,
        "description": "Narrow this capture. Exclusions always win. An unsupported or unverifiable filter refuses capture.",
        "properties": {
            "exclude_bundle_ids": {"type":"array","items":{"type":"string","minLength":1},"description":"Bundle IDs, process names, or WM_CLASS identifiers, including dotted helpers."},
            "exclude_pids": {"type":"array","items":{"type":"integer","minimum":1}},
            "include_window_ids": {"type":"array","minItems":1,"items":{"type":"integer","minimum":1},"description":"Only these exact native window IDs may appear."},
            "include_menu_bar": {"type":"boolean","default":false,"description":"Let a filtered macOS display capture show the menu bar, which it otherwise leaves out. The driver still leaves it out unless it can verify that no excluded app owns the menu bar or a status item. Cannot be combined with include_window_ids. No effect on window captures or on other platforms."}
        }
    })
}

fn contract<I: ToolInput, O: ToolOutput>(
    name: &str,
    description: &str,
    capabilities: &[&str],
    annotations: ToolAnnotations,
    cursor_action: CursorAction,
) -> ToolContract {
    assert_eq!(name, I::TOOL_NAME, "typed input is bound to the wrong tool");
    let mut input_schema = I::input_schema();
    if matches!(name, "get_desktop_state" | "get_window_state") {
        input_schema["properties"]["capture_filter"] = capture_filter_schema();
    }
    ToolContract {
        name: name.into(),
        description: description.into(),
        platforms: ALL_PLATFORMS.to_vec(),
        aliases: Vec::new(),
        capabilities: capabilities.iter().map(|value| (*value).into()).collect(),
        annotations,
        schema_mode: SchemaMode::PortableSubset,
        cursor_semantics: Some(CursorSemantics::new(cursor_action)),
        input_schema,
        success_output_schema: Some(O::output_schema()),
        error_output_schema: None,
        output_validator: crate::validate_typed_output::<O>,
    }
}

fn get_desktop_state() -> ToolContract {
    contract::<GetDesktopStateInput, DesktopObservation>(
        "get_desktop_state",
        "Read display geometry or pointer position with metadata_only, or capture the default desktop or a named monitor for a desktop-scope GUI loop (omitting max_image_dimension defaults to 1366 px on macOS; pass 0 for full-size native capture; Linux and Windows return full-size capture by default).",
        &["screen.capture", "screen.dimensions", "screen.cursor.position"],
        ToolAnnotations {
            read_only: true,
            destructive: false,
            idempotent: false,
            open_world: false,
        },
        CursorAction::Observe,
    )
}

fn set_window_frame() -> ToolContract {
    contract::<SetWindowFrameInput, ActionResult>(
        "set_window_frame",
        "Set one exact top-level window's frame in the desktop-coordinate space reported by list_windows and verify the resulting geometry through an independent readback.",
        &["window.frame.set"],
        ToolAnnotations {
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        CursorAction::App,
    )
}

fn invoke_menu() -> ToolContract {
    contract::<InvokeMenuInput, ActionResult>(
        "invoke_menu",
        "Resolve an exact application-menu path one live native level at a time and normally invoke its final item through accessibility APIs. Missing, ambiguous, structurally mismatched, and other disabled segments fail closed; this tool never falls back to pixels. On macOS, a disabled Save (⌘S) in a background document window with a known document path is saved through the app’s scripting interface using Apple Events instead, without activating the app. This requires per-app Automation consent and may show macOS’s first-use consent prompt; denied permission refuses the save.",
        &[
            "menu.path.invoke",
            "accessibility.menu.native",
            "input.delivery_mode",
        ],
        ToolAnnotations {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        CursorAction::App,
    )
}

fn click() -> ToolContract {
    contract::<ClickInput, ActionResult>(
        "click",
        "Click coordinates or a snapshot-bound element with an explicit target and delivery mode. Use count 2 for a double-click or button right for a context menu.",
        &[
            "input.pointer.click",
            "input.pointer.click.left",
            "input.pointer.click.double",
            "input.pointer.click.right",
            "accessibility.element_tokens",
            "input.delivery_mode",
        ],
        ToolAnnotations {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        CursorAction::Click,
    )
}

fn hover() -> ToolContract {
    contract::<HoverInput, ActionResult>(
        "hover",
        "Move the pointer to x/y without pressing a button. A window target takes window screenshot pixels. A desktop target takes desktop screenshot pixels and moves the real pointer.",
        &[
            "input.pointer.move",
            "agent_cursor.move",
            "input.delivery_mode",
        ],
        ToolAnnotations {
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        CursorAction::Navigate,
    )
}

fn drag() -> ToolContract {
    contract::<DragInput, ActionResult>(
        "drag",
        "Drag between two absolute points in get_desktop_state coordinates.",
        &["input.pointer.drag"],
        ToolAnnotations {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        CursorAction::Drag,
    )
}

fn scroll() -> ToolContract {
    contract::<ScrollInput, ActionResult>(
        "scroll",
        "Scroll at an absolute point in get_desktop_state coordinates.",
        &[
            "input.pointer.scroll",
            "accessibility.element_tokens",
            "input.delivery_mode",
        ],
        ToolAnnotations {
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        },
        CursorAction::Scroll,
    )
}

fn type_text() -> ToolContract {
    contract::<TypeTextInput, ActionResult>(
        "type_text",
        "Type text into the current foreground desktop application.",
        &[
            "input.keyboard.type",
            "input.keyboard.type.terminal_safe",
            "accessibility.element_tokens",
        ],
        ToolAnnotations {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        CursorAction::Text,
    )
}

fn press_key() -> ToolContract {
    contract::<PressKeyInput, ActionResult>(
        "press_key",
        "Press one key, with optional modifiers, in the foreground desktop application.",
        &[
            "input.keyboard.press",
            "input.keyboard.hotkey",
            "accessibility.element_tokens",
        ],
        ToolAnnotations {
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        },
        CursorAction::Key,
    )
}
