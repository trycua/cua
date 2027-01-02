# Cua Driver native ABI

`cua_driver_abi.h` is the stable native interoperability boundary below the
public Cua Driver SDK. Release archives place it beside the platform shared
library.

The ABI uses versioned symbols, opaque handles, explicit buffer ownership, and
callbacks for asynchronous work. Call `cua_driver_abi_version_v1` and
`cua_driver_abi_is_compatible_v1` before creating a driver. Every returned
`CuaDriverBuffer` must be released with `cua_driver_buffer_free_v1`; driver and
operation release functions accept pointer-to-pointer values and are
idempotent after clearing them.

ABI 1.2 adds `cua_driver_default_apps_v1` for the current driver's permitted
default and preferred apps. It uses the same completion callback, operation
handle and buffer ownership rules as `cua_driver_invoke_v1`. Read
`default_apps` from the structured `list_apps` result. The inventory arrays
are empty for this call. To use a particular session's policy, call
`cua_driver_session_invoke_v1` with `list_apps` and `{"defaults_only":true}`.

ABI 1.3 adds `cua_driver_browser_window_tabs_v1` and
`cua_driver_select_browser_tab_v1`. Each takes a driver handle, a UTF-8
JSON buffer and byte length, and the same callback, context, operation
and error parameters as `cua_driver_screen_lock_v1`. Use
`{"pid":42,"window_id":123}` to read the strip. To select, add the opaque
`tab_ref` from a tab in that result. Inspect the tool result for a refusal
even when the callback status is OK. Both calls must use the same session.
For a named session, invoke `browser_window_tabs` and `select_browser_tab`
with `cua_driver_session_invoke_v1`. All earlier v1 symbols and handle
layouts remain in place.

ABI 2.0 replaces permission modes with a host policy. `cua_driver_create_v1`
takes `policy`, an object with the optional keys `desktop`, `foreground`,
`existing_browser_profiles`, `security_prompts`, `automation_prompts`, `require_hook`,
`disabled_tools` and `excluded_apps`. The `authorization` option is gone, and so
are `mode` and `capability_manifest_path` for a trusted session. Passing one
returns `INVALID_ARGUMENT`, so an application that relied on a limit never runs
without it. Symbols and layouts are unchanged, but a payload that was valid in
ABI 1 no longer is, so `cua_driver_abi_is_compatible_v1` returns false for every
1.x version. Remove those options and compile against the new header.

Applications should normally use the safe Rust, Python, or TypeScript SDK.
The C ABI exists for native embedding and to keep those SDKs independent of the
private language used to implement the core.
