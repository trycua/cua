// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The part of the PipeWire 0.3 and SPA C ABI that ScreenCast capture uses,
//! declared by hand.
//!
//! [`super::libpipewire`] loads the library at run time, so only these
//! declarations tie a build to PipeWire. Generating them needs headers newer
//! than the release container's, which would keep portal capture out of the
//! release binaries.
//!
//! Names, order and values are those of the C headers, compared with 0.3.19,
//! 0.3.32, 0.3.65, 1.0.5, 1.4.9 and 1.6.12. All of them share the soname `0.3`,
//! and the newer ones only append to these structs:
//!
//! - A table of events is filled in here and read by the library, which stops
//!   at the methods `version` admits. Those are declared whole.
//! - A struct the library fills in is only ever reached through its pointer,
//!   so its declaration ends at the last field read here.
//!
//! The layouts hold on every 64-bit Linux target; the assertions below each
//! group check them whenever the crate is compiled.

#![allow(non_camel_case_types)]

use std::ffi::{c_char, c_int, c_void, CStr};
use std::mem::{offset_of, size_of};
use std::ptr;

#[cfg(not(target_pointer_width = "64"))]
compile_error!("the PipeWire ABI below is declared for 64-bit targets only");

pub(crate) use libc::timespec;

/// Objects the library hands out by pointer and keeps the contents of.
macro_rules! opaque {
    ($($name:ident),*) => {
        $(#[repr(C)]
        pub(crate) struct $name {
            _private: [u8; 0],
        })*
    };
}

opaque! {
    pw_context, pw_core, pw_main_loop, pw_properties, pw_proxy, pw_registry, pw_stream, spa_source
}

/// A table slot this driver neither fills nor calls. Only its place counts.
type Unused = Option<unsafe extern "C" fn()>;

// ── spa/utils: dict.h, list.h, hook.h ───────────────────────────────────────

#[repr(C)]
pub(crate) struct spa_dict_item {
    pub key: *const c_char,
    pub value: *const c_char,
}

#[repr(C)]
pub(crate) struct spa_dict {
    pub flags: u32,
    pub n_items: u32,
    pub items: *const spa_dict_item,
}

#[repr(C)]
pub(crate) struct spa_list {
    pub next: *mut spa_list,
    pub prev: *mut spa_list,
}

/// A method table and the object its methods take first.
#[repr(C)]
pub(crate) struct spa_callbacks {
    pub funcs: *const c_void,
    pub data: *mut c_void,
}

/// The start of every object with a method table of its own.
#[repr(C)]
pub(crate) struct spa_interface {
    pub type_: *const c_char,
    pub version: u32,
    pub cb: spa_callbacks,
}

/// One registered listener, linked into a list the library owns.
#[repr(C)]
pub(crate) struct spa_hook {
    pub link: spa_list,
    pub cb: spa_callbacks,
    pub removed: Option<unsafe extern "C" fn(*mut spa_hook)>,
    pub priv_: *mut c_void,
}

impl spa_hook {
    /// A hook in no list, for the library to fill in.
    pub(crate) const fn unlinked() -> Self {
        Self {
            link: spa_list {
                next: ptr::null_mut(),
                prev: ptr::null_mut(),
            },
            cb: spa_callbacks {
                funcs: ptr::null(),
                data: ptr::null_mut(),
            },
            removed: None,
            priv_: ptr::null_mut(),
        }
    }
}

/// `spa_hook_remove`, which the C headers define inline: unlink the hook, then
/// tell the library, which drops its own copies of the callbacks (`pw_stream`
/// keeps one of `process`).
///
/// # Safety
/// `hook` is unlinked, or linked into a list that is still alive.
pub(crate) unsafe fn spa_hook_remove(hook: *mut spa_hook) {
    let spa_list { next, prev } = ptr::read(&raw const (*hook).link);
    if !prev.is_null() {
        (*prev).next = next;
        (*next).prev = prev;
    }
    if let Some(removed) = (*hook).removed {
        removed(hook);
    }
}

const _: () = {
    assert!(size_of::<timespec>() == 16);
    assert!(offset_of!(timespec, tv_sec) == 0);
    assert!(offset_of!(timespec, tv_nsec) == 8);

    assert!(size_of::<spa_dict_item>() == 16);
    assert!(offset_of!(spa_dict_item, key) == 0);
    assert!(offset_of!(spa_dict_item, value) == 8);

    assert!(size_of::<spa_dict>() == 16);
    assert!(offset_of!(spa_dict, flags) == 0);
    assert!(offset_of!(spa_dict, n_items) == 4);
    assert!(offset_of!(spa_dict, items) == 8);

    assert!(size_of::<spa_list>() == 16);
    assert!(offset_of!(spa_list, next) == 0);
    assert!(offset_of!(spa_list, prev) == 8);

    assert!(size_of::<spa_callbacks>() == 16);
    assert!(offset_of!(spa_callbacks, funcs) == 0);
    assert!(offset_of!(spa_callbacks, data) == 8);

    assert!(size_of::<spa_interface>() == 32);
    assert!(offset_of!(spa_interface, type_) == 0);
    assert!(offset_of!(spa_interface, version) == 8);
    assert!(offset_of!(spa_interface, cb) == 16);

    // The library writes the whole hook.
    assert!(size_of::<spa_hook>() == 48);
    assert!(offset_of!(spa_hook, link) == 0);
    assert!(offset_of!(spa_hook, cb) == 16);
    assert!(offset_of!(spa_hook, removed) == 32);
    assert!(offset_of!(spa_hook, priv_) == 40);
};

// ── spa/pod/pod.h, spa/buffer/buffer.h ──────────────────────────────────────

/// The header of a pod, whose `size` body bytes follow it. [`super::spa_pod`]
/// writes and reads the bodies.
#[repr(C)]
pub(crate) struct spa_pod {
    pub size: u32,
    pub type_: u32,
}

pub(crate) const SPA_CHUNK_FLAG_CORRUPTED: i32 = 1 << 0;

/// The part of a [`spa_data`] that holds the current frame.
#[repr(C)]
pub(crate) struct spa_chunk {
    pub offset: u32,
    pub size: u32,
    pub stride: i32,
    pub flags: i32,
}

#[repr(C)]
pub(crate) struct spa_data {
    /// `enum spa_data_type`: 1 is process memory, 2 a memfd, 3 a DMA-BUF.
    pub type_: u32,
    pub flags: u32,
    pub fd: i64,
    pub mapoffset: u32,
    pub maxsize: u32,
    /// `maxsize` bytes, or null when the buffer is not mapped.
    pub data: *mut c_void,
    pub chunk: *mut spa_chunk,
}

#[repr(C)]
pub(crate) struct spa_buffer {
    pub n_metas: u32,
    pub n_datas: u32,
    pub metas: *mut c_void,
    pub datas: *mut spa_data,
}

const _: () = {
    assert!(size_of::<spa_pod>() == 8);
    assert!(offset_of!(spa_pod, size) == 0);
    assert!(offset_of!(spa_pod, type_) == 4);

    assert!(size_of::<spa_chunk>() == 16);
    assert!(offset_of!(spa_chunk, offset) == 0);
    assert!(offset_of!(spa_chunk, size) == 4);
    assert!(offset_of!(spa_chunk, stride) == 8);
    assert!(offset_of!(spa_chunk, flags) == 12);

    assert!(size_of::<spa_data>() == 40);
    assert!(offset_of!(spa_data, type_) == 0);
    assert!(offset_of!(spa_data, flags) == 4);
    assert!(offset_of!(spa_data, fd) == 8);
    assert!(offset_of!(spa_data, mapoffset) == 16);
    assert!(offset_of!(spa_data, maxsize) == 20);
    assert!(offset_of!(spa_data, data) == 24);
    assert!(offset_of!(spa_data, chunk) == 32);

    assert!(size_of::<spa_buffer>() == 24);
    assert!(offset_of!(spa_buffer, n_metas) == 0);
    assert!(offset_of!(spa_buffer, n_datas) == 4);
    assert!(offset_of!(spa_buffer, metas) == 8);
    assert!(offset_of!(spa_buffer, datas) == 16);
};

// ── spa/support/loop.h, pipewire/loop.h ─────────────────────────────────────

#[repr(C)]
pub(crate) struct spa_loop_utils {
    pub iface: spa_interface,
}

pub(crate) type spa_source_timer_func_t = unsafe extern "C" fn(data: *mut c_void, expirations: u64);

#[repr(C)]
struct spa_loop_utils_methods {
    version: u32,
    add_io: Unused,
    update_io: Unused,
    add_idle: Unused,
    enable_idle: Unused,
    add_event: Unused,
    signal_event: Unused,
    add_timer: Option<
        unsafe extern "C" fn(
            object: *mut c_void,
            func: Option<spa_source_timer_func_t>,
            data: *mut c_void,
        ) -> *mut spa_source,
    >,
    update_timer: Option<
        unsafe extern "C" fn(
            object: *mut c_void,
            source: *mut spa_source,
            value: *mut timespec,
            interval: *mut timespec,
            absolute: bool,
        ) -> c_int,
    >,
    add_signal: Unused,
    destroy_source: Option<unsafe extern "C" fn(object: *mut c_void, source: *mut spa_source)>,
}

#[repr(C)]
pub(crate) struct pw_loop {
    pub system: *mut c_void,
    pub loop_: *mut c_void,
    pub control: *mut c_void,
    pub utils: *mut spa_loop_utils,
}

const _: () = {
    assert!(offset_of!(spa_loop_utils, iface) == 0);

    assert!(offset_of!(spa_loop_utils_methods, version) == 0);
    assert!(offset_of!(spa_loop_utils_methods, add_timer) == 56);
    assert!(offset_of!(spa_loop_utils_methods, update_timer) == 64);
    assert!(offset_of!(spa_loop_utils_methods, destroy_source) == 80);

    assert!(offset_of!(pw_loop, utils) == 24);
};

// ── pipewire/core.h ─────────────────────────────────────────────────────────

pub(crate) const PW_ID_CORE: u32 = 0;
pub(crate) const PW_VERSION_CORE_EVENTS: u32 = 1;
pub(crate) const PW_VERSION_REGISTRY: u32 = 3;
pub(crate) const PW_VERSION_REGISTRY_EVENTS: u32 = 0;

#[repr(C)]
#[derive(Default)]
pub(crate) struct pw_core_events {
    pub version: u32,
    pub info: Unused,
    pub done: Unused,
    pub ping: Unused,
    pub error: Option<
        unsafe extern "C" fn(
            data: *mut c_void,
            id: u32,
            seq: c_int,
            res: c_int,
            message: *const c_char,
        ),
    >,
    pub remove_id: Unused,
    pub bound_id: Unused,
    pub add_mem: Unused,
    pub remove_mem: Unused,
    /// Since version 1.
    pub bound_props: Unused,
}

#[repr(C)]
struct pw_core_methods {
    version: u32,
    add_listener: Option<
        unsafe extern "C" fn(
            object: *mut c_void,
            listener: *mut spa_hook,
            events: *const pw_core_events,
            data: *mut c_void,
        ) -> c_int,
    >,
    hello: Unused,
    sync: Unused,
    pong: Unused,
    error: Unused,
    get_registry: Option<
        unsafe extern "C" fn(
            object: *mut c_void,
            version: u32,
            user_data_size: usize,
        ) -> *mut pw_registry,
    >,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct pw_registry_events {
    pub version: u32,
    pub global: Unused,
    pub global_remove: Option<unsafe extern "C" fn(data: *mut c_void, id: u32)>,
}

#[repr(C)]
struct pw_registry_methods {
    version: u32,
    add_listener: Option<
        unsafe extern "C" fn(
            object: *mut c_void,
            listener: *mut spa_hook,
            events: *const pw_registry_events,
            data: *mut c_void,
        ) -> c_int,
    >,
}

const _: () = {
    assert!(size_of::<pw_core_events>() == 80);
    assert!(offset_of!(pw_core_events, version) == 0);
    assert!(offset_of!(pw_core_events, error) == 32);
    assert!(offset_of!(pw_core_events, bound_props) == 72);

    assert!(offset_of!(pw_core_methods, version) == 0);
    assert!(offset_of!(pw_core_methods, add_listener) == 8);
    assert!(offset_of!(pw_core_methods, get_registry) == 48);

    assert!(size_of::<pw_registry_events>() == 24);
    assert!(offset_of!(pw_registry_events, version) == 0);
    assert!(offset_of!(pw_registry_events, global_remove) == 16);

    assert!(offset_of!(pw_registry_methods, version) == 0);
    assert!(offset_of!(pw_registry_methods, add_listener) == 8);
};

// ── pipewire/stream.h, pipewire/keys.h ──────────────────────────────────────

/// `enum spa_direction`, an unsigned int.
pub(crate) type spa_direction = u32;
pub(crate) const SPA_DIRECTION_INPUT: spa_direction = 0;

/// `enum pw_stream_state`, an int because `PW_STREAM_STATE_ERROR` is -1.
pub(crate) type pw_stream_state = c_int;
pub(crate) const PW_STREAM_STATE_UNCONNECTED: pw_stream_state = 0;
pub(crate) const PW_STREAM_STATE_CONNECTING: pw_stream_state = 1;
pub(crate) const PW_STREAM_STATE_PAUSED: pw_stream_state = 2;
pub(crate) const PW_STREAM_STATE_STREAMING: pw_stream_state = 3;

/// `enum pw_stream_flags`, an unsigned int.
pub(crate) type pw_stream_flags = u32;
pub(crate) const PW_STREAM_FLAG_AUTOCONNECT: pw_stream_flags = 1 << 0;
pub(crate) const PW_STREAM_FLAG_MAP_BUFFERS: pw_stream_flags = 1 << 2;
pub(crate) const PW_STREAM_FLAG_DONT_RECONNECT: pw_stream_flags = 1 << 7;

pub(crate) const PW_KEY_MEDIA_TYPE: &CStr = c"media.type";
pub(crate) const PW_KEY_MEDIA_CATEGORY: &CStr = c"media.category";
pub(crate) const PW_KEY_MEDIA_ROLE: &CStr = c"media.role";

pub(crate) const PW_VERSION_STREAM_EVENTS: u32 = 2;

#[repr(C)]
pub(crate) struct pw_buffer {
    pub buffer: *mut spa_buffer,
}

#[repr(C)]
#[derive(Default)]
pub(crate) struct pw_stream_events {
    pub version: u32,
    pub destroy: Unused,
    pub state_changed: Option<
        unsafe extern "C" fn(
            data: *mut c_void,
            old: pw_stream_state,
            state: pw_stream_state,
            error: *const c_char,
        ),
    >,
    pub control_info: Unused,
    pub io_changed: Unused,
    pub param_changed:
        Option<unsafe extern "C" fn(data: *mut c_void, id: u32, param: *const spa_pod)>,
    pub add_buffer: Unused,
    pub remove_buffer: Unused,
    pub process: Option<unsafe extern "C" fn(data: *mut c_void)>,
    pub drained: Unused,
    /// Since version 1.
    pub command: Unused,
    /// Since version 2.
    pub trigger_done: Unused,
}

const _: () = {
    assert!(offset_of!(pw_buffer, buffer) == 0);

    assert!(size_of::<pw_stream_events>() == 96);
    assert!(offset_of!(pw_stream_events, version) == 0);
    assert!(offset_of!(pw_stream_events, state_changed) == 16);
    assert!(offset_of!(pw_stream_events, param_changed) == 40);
    assert!(offset_of!(pw_stream_events, process) == 64);
    assert!(offset_of!(pw_stream_events, trigger_done) == 88);
};

// ── Method calls the C headers define inline ────────────────────────────────

/// The method table of an interface and the object its methods take, as
/// `spa_interface_call` reads them.
///
/// # Safety
/// `object` starts with a live [`spa_interface`] whose method table is a `M`.
unsafe fn interface<'a, M>(object: *mut c_void) -> (&'a M, *mut c_void) {
    let cb = &raw const (*object.cast::<spa_interface>()).cb;
    (&*(*cb).funcs.cast(), (*cb).data)
}

/// # Safety
/// `core` is connected. `hook` and `events` stay in place until the hook is
/// removed, and `data` is what the events expect.
pub(crate) unsafe fn pw_core_add_listener(
    core: *mut pw_core,
    hook: *mut spa_hook,
    events: *const pw_core_events,
    data: *mut c_void,
) -> c_int {
    let (methods, object) = interface::<pw_core_methods>(core.cast());
    match methods.add_listener {
        Some(add_listener) => add_listener(object, hook, events, data),
        None => -libc::ENOTSUP,
    }
}

/// Null when the registry could not be created.
///
/// # Safety
/// `core` is connected.
pub(crate) unsafe fn pw_core_get_registry(
    core: *mut pw_core,
    version: u32,
    user_data_size: usize,
) -> *mut pw_registry {
    let (methods, object) = interface::<pw_core_methods>(core.cast());
    match methods.get_registry {
        Some(get_registry) => get_registry(object, version, user_data_size),
        None => ptr::null_mut(),
    }
}

/// # Safety
/// As for [`pw_core_add_listener`], with a live `registry`.
pub(crate) unsafe fn pw_registry_add_listener(
    registry: *mut pw_registry,
    hook: *mut spa_hook,
    events: *const pw_registry_events,
    data: *mut c_void,
) -> c_int {
    let (methods, object) = interface::<pw_registry_methods>(registry.cast());
    match methods.add_listener {
        Some(add_listener) => add_listener(object, hook, events, data),
        None => -libc::ENOTSUP,
    }
}

/// Null when the timer could not be created.
///
/// # Safety
/// `utils` belongs to a live loop, and `data` is what `func` expects until the
/// source is destroyed.
pub(crate) unsafe fn spa_loop_utils_add_timer(
    utils: *mut spa_loop_utils,
    func: spa_source_timer_func_t,
    data: *mut c_void,
) -> *mut spa_source {
    let (methods, object) = interface::<spa_loop_utils_methods>(utils.cast());
    match methods.add_timer {
        Some(add_timer) => add_timer(object, Some(func), data),
        None => ptr::null_mut(),
    }
}

/// # Safety
/// `source` is a live timer of the loop `utils` belongs to.
pub(crate) unsafe fn spa_loop_utils_update_timer(
    utils: *mut spa_loop_utils,
    source: *mut spa_source,
    value: &mut timespec,
    interval: &mut timespec,
    absolute: bool,
) -> c_int {
    let (methods, object) = interface::<spa_loop_utils_methods>(utils.cast());
    match methods.update_timer {
        Some(update_timer) => update_timer(object, source, value, interval, absolute),
        None => -libc::ENOTSUP,
    }
}

/// # Safety
/// `source` is a live source of the loop `utils` belongs to, which is not
/// running or is running on this thread.
pub(crate) unsafe fn spa_loop_utils_destroy_source(
    utils: *mut spa_loop_utils,
    source: *mut spa_source,
) {
    let (methods, object) = interface::<spa_loop_utils_methods>(utils.cast());
    if let Some(destroy_source) = methods.destroy_source {
        destroy_source(object, source);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A method table as the library lays it out: a version, then function
    /// pointers at 8-byte slots. Only the slots a test names are filled.
    fn table<const SLOTS: usize>(filled: &[(usize, *const ())]) -> [usize; SLOTS] {
        let mut table = [0; SLOTS];
        for (slot, method) in filled {
            table[*slot] = method.addr();
        }
        table
    }

    /// An object of the library: a method table and the object it passes on.
    fn object<const SLOTS: usize>(table: &[usize; SLOTS], data: *mut c_void) -> [usize; 4] {
        [
            c"PipeWire:Interface:Test".as_ptr().addr(),
            3,
            table.as_ptr().expose_provenance(),
            data.expose_provenance(),
        ]
    }

    thread_local! {
        static CALLS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }

    fn called(call: String) {
        CALLS.with_borrow_mut(|calls| calls.push(call));
    }

    fn calls() -> Vec<String> {
        CALLS.take()
    }

    const DATA: *mut c_void = ptr::without_provenance_mut(0x10);
    const HOOK: *mut spa_hook = ptr::without_provenance_mut(0x20);
    const SOURCE: *mut spa_source = ptr::without_provenance_mut(0x30);
    const USER: *mut c_void = ptr::without_provenance_mut(0x40);

    unsafe extern "C" fn add_listener(
        object: *mut c_void,
        hook: *mut spa_hook,
        events: *const c_void,
        data: *mut c_void,
    ) -> c_int {
        called(format!(
            "add_listener {object:?} {hook:?} {events:?} {data:?}"
        ));
        7
    }

    unsafe extern "C" fn get_registry(object: *mut c_void, version: u32, size: usize) -> *mut u8 {
        called(format!("get_registry {object:?} {version} {size}"));
        ptr::without_provenance_mut(0x50)
    }

    unsafe extern "C" fn on_timer(_: *mut c_void, _: u64) {}

    unsafe extern "C" fn add_timer(
        object: *mut c_void,
        func: spa_source_timer_func_t,
        data: *mut c_void,
    ) -> *mut spa_source {
        assert!(ptr::fn_addr_eq(func, on_timer as spa_source_timer_func_t));
        called(format!("add_timer {object:?} {data:?}"));
        SOURCE
    }

    unsafe extern "C" fn update_timer(
        object: *mut c_void,
        source: *mut spa_source,
        value: *const [i64; 2],
        interval: *const [i64; 2],
        absolute: bool,
    ) -> c_int {
        let (value, interval) = (*value, *interval);
        called(format!(
            "update_timer {object:?} {source:?} {value:?} {interval:?} {absolute}"
        ));
        -5
    }

    unsafe extern "C" fn destroy_source(object: *mut c_void, source: *mut spa_source) {
        called(format!("destroy_source {object:?} {source:?}"));
    }

    #[test]
    fn methods_are_called_at_their_slot_with_the_object_of_the_interface() {
        // Slot 0 is the version, so slot n is the nth method of the C struct.
        let core = table::<9>(&[
            (1, add_listener as *const ()),
            (6, get_registry as *const ()),
        ]);
        let mut core = object(&core, DATA);
        let core = core.as_mut_ptr().cast();
        let registry = table::<4>(&[(1, add_listener as *const ())]);
        let mut registry = object(&registry, DATA);
        let utils = table::<11>(&[
            (7, add_timer as *const ()),
            (8, update_timer as *const ()),
            (10, destroy_source as *const ()),
        ]);
        let mut utils = object(&utils, DATA);
        let utils = utils.as_mut_ptr().cast();
        let after = |tv_sec, tv_nsec| timespec { tv_sec, tv_nsec };

        // SAFETY: each object above has the methods called on it.
        unsafe {
            let events = ptr::without_provenance(0x60);
            assert_eq!(pw_core_add_listener(core, HOOK, events, USER), 7);
            assert_eq!(
                pw_core_get_registry(core, PW_VERSION_REGISTRY, 0).addr(),
                0x50
            );
            let events = ptr::without_provenance(0x70);
            let registry = registry.as_mut_ptr().cast();
            assert_eq!(pw_registry_add_listener(registry, HOOK, events, USER), 7);
            assert_eq!(spa_loop_utils_add_timer(utils, on_timer, USER), SOURCE);
            let (mut value, mut interval) = (after(1, 2), after(3, 4));
            assert_eq!(
                spa_loop_utils_update_timer(utils, SOURCE, &mut value, &mut interval, true),
                -5
            );
            spa_loop_utils_destroy_source(utils, SOURCE);
        }
        assert_eq!(
            calls(),
            [
                "add_listener 0x10 0x20 0x60 0x40",
                "get_registry 0x10 3 0",
                "add_listener 0x10 0x20 0x70 0x40",
                "add_timer 0x10 0x40",
                "update_timer 0x10 0x30 [1, 2] [3, 4] true",
                "destroy_source 0x10 0x30",
            ]
        );
    }

    #[test]
    fn a_missing_method_reports_failure_instead_of_being_called() {
        let empty = table::<11>(&[]);
        let mut empty = object(&empty, DATA);
        let empty = empty.as_mut_ptr();
        // SAFETY: a table without methods has none that could be called.
        unsafe {
            assert_eq!(
                pw_core_add_listener(empty.cast(), HOOK, ptr::null(), USER),
                -libc::ENOTSUP
            );
            assert!(pw_core_get_registry(empty.cast(), PW_VERSION_REGISTRY, 0).is_null());
            assert_eq!(
                pw_registry_add_listener(empty.cast(), HOOK, ptr::null(), USER),
                -libc::ENOTSUP
            );
            assert!(spa_loop_utils_add_timer(empty.cast(), on_timer, USER).is_null());
            spa_loop_utils_destroy_source(empty.cast(), SOURCE);
        }
    }

    #[test]
    fn event_tables_put_each_callback_where_the_library_looks_for_it() {
        unsafe extern "C" fn error(_: *mut c_void, _: u32, _: c_int, _: c_int, _: *const c_char) {}
        unsafe extern "C" fn global_remove(_: *mut c_void, _: u32) {}
        unsafe extern "C" fn state_changed(
            _: *mut c_void,
            _: pw_stream_state,
            _: pw_stream_state,
            _: *const c_char,
        ) {
        }
        unsafe extern "C" fn param_changed(_: *mut c_void, _: u32, _: *const spa_pod) {}
        unsafe extern "C" fn process(_: *mut c_void) {}

        /// The filled slots of an events table, by index.
        fn filled<E>(events: &E) -> Vec<(usize, usize)> {
            let slots = size_of::<E>() / size_of::<usize>();
            let words = ptr::from_ref(events).cast::<usize>();
            (1..slots)
                // SAFETY: an events table is a version and its padding, then
                // pointer-sized slots that `None` and the version word zero.
                .map(|slot| (slot, unsafe { *words.add(slot) }))
                .filter(|&(_, method)| method != 0)
                .collect()
        }

        let core = pw_core_events {
            version: PW_VERSION_CORE_EVENTS,
            error: Some(error),
            ..Default::default()
        };
        assert_eq!(filled(&core), [(4, (error as *const ()).addr())]);
        let registry = pw_registry_events {
            version: PW_VERSION_REGISTRY_EVENTS,
            global_remove: Some(global_remove),
            ..Default::default()
        };
        assert_eq!(
            filled(&registry),
            [(2, (global_remove as *const ()).addr())]
        );
        let stream = pw_stream_events {
            version: PW_VERSION_STREAM_EVENTS,
            state_changed: Some(state_changed),
            param_changed: Some(param_changed),
            process: Some(process),
            ..Default::default()
        };
        assert_eq!(
            filled(&stream),
            [
                (2, (state_changed as *const ()).addr()),
                (5, (param_changed as *const ()).addr()),
                (8, (process as *const ()).addr()),
            ]
        );
    }

    #[test]
    fn removing_a_hook_unlinks_it_and_tells_the_library_once() {
        unsafe extern "C" fn removed(hook: *mut spa_hook) {
            called(format!("removed {:?}", (*hook).priv_));
            // What `pw_stream` does, so a second removal is silent.
            (*hook).removed = None;
        }

        let mut hooks = [const { spa_hook::unlinked() }; 2];
        let mut head = spa_list {
            next: ptr::null_mut(),
            prev: ptr::null_mut(),
        };
        let head = &raw mut head;
        let [first, second] = &mut hooks;
        let (first, second) = (ptr::from_mut(first), ptr::from_mut(second));
        // SAFETY: the list and its two hooks outlive every use here.
        unsafe {
            // head -> first -> second -> head, linked as `spa_hook_list_append`.
            let (a, b) = (&raw mut (*first).link, &raw mut (*second).link);
            (*head).next = a;
            (*head).prev = b;
            (*a).next = b;
            (*a).prev = head;
            (*b).next = head;
            (*b).prev = a;
            (*first).removed = Some(removed);
            (*first).priv_ = USER;

            spa_hook_remove(first);
            assert_eq!(((*head).next, (*head).prev), (b, b));
            assert_eq!(((*b).next, (*b).prev), (head, head));
            assert_eq!(calls(), ["removed 0x40"]);

            spa_hook_remove(second);
            assert_eq!(((*head).next, (*head).prev), (head, head));
            assert!(calls().is_empty(), "no callback was registered");
        }
    }

    #[test]
    fn removing_a_hook_that_was_never_linked_does_nothing() {
        let mut hook = spa_hook::unlinked();
        // SAFETY: an unlinked hook touches no list.
        unsafe { spa_hook_remove(&mut hook) };
        assert!(calls().is_empty());
    }
}
