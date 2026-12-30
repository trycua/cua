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

Applications should normally use the safe Rust, Python, or TypeScript SDK.
The C ABI exists for native embedding and to keep those SDKs independent of the
private language used to implement the core.
