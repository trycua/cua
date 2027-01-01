// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#![cfg(target_os = "windows")]

use std::thread;

use windows::Win32::Foundation::CO_E_NOTINITIALIZED;
use windows::Win32::System::Com::{
    CoGetApartmentType, CoInitializeEx, APTTYPE, APTTYPEQUALIFIER, APTTYPEQUALIFIER_IMPLICIT_MTA,
    APTTYPE_MTA, COINIT_MULTITHREADED,
};

fn fresh_thread_apartment() -> windows::core::Result<(APTTYPE, APTTYPEQUALIFIER)> {
    thread::spawn(|| {
        let mut kind = APTTYPE(0);
        let mut qualifier = APTTYPEQUALIFIER(0);
        unsafe { CoGetApartmentType(&mut kind, &mut qualifier)? };
        Ok((kind, qualifier))
    })
    .join()
    .expect("apartment probe thread panicked")
}

#[test]
fn registry_keeps_process_mta_alive_across_worker_thread_exits() {
    thread::spawn(|| unsafe {
        assert!(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok());
    })
    .join()
    .expect("unpinned MTA worker panicked");

    assert_eq!(
        fresh_thread_apartment().unwrap_err().code(),
        CO_E_NOTINITIALIZED
    );

    let _registry = platform_windows::register_tools();

    thread::spawn(|| unsafe {
        assert!(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok());
    })
    .join()
    .expect("pinned MTA worker panicked");

    let (kind, qualifier) =
        fresh_thread_apartment().expect("implicit MTA after the registry is built");
    assert_eq!(kind, APTTYPE_MTA);
    assert_eq!(qualifier, APTTYPEQUALIFIER_IMPLICIT_MTA);
}
