// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#[test]
fn registry_constructs_portable_menu_stub() {
    // On macOS the public constructors install native desktop services.
    // Exercise just the portable constructor there.
    #[cfg(target_os = "macos")]
    let registries = [cua_driver_core::wire::Wire::menu_stub(
        cua_driver_contract::Platform::Macos,
    )];
    #[cfg(not(target_os = "macos"))]
    let registries = [
        platform_macos::register_tools(),
        platform_macos::register_tools_with_cursor_and_provider(
            None,
            Default::default(),
            false,
            None,
        ),
    ];

    let contract = cua_driver_contract::tool_contract("invoke_menu").unwrap();
    for registry in registries {
        let menu = registry.get_def("invoke_menu").expect("menu stub exists");
        assert_eq!(menu.description, contract.description);
        assert_eq!(menu.input_schema, contract.input_schema);
        assert_eq!(menu.read_only, contract.annotations.read_only);
        assert_eq!(menu.destructive, contract.annotations.destructive);
        assert_eq!(menu.idempotent, contract.annotations.idempotent);
        assert_eq!(menu.open_world, contract.annotations.open_world);
        assert_eq!(
            registry.tools_list()["tools"],
            serde_json::json!([menu.to_list_entry()])
        );
    }
}
