include(CheckCXXSourceCompiles)

function(cua_detect_hyprland_api output includes flags)
    # Probes must use the module's language mode; function scope preserves the
    # caller's try-compile settings, including settings that were unset.
    set(CMAKE_CXX_STANDARD 26)
    set(CMAKE_CXX_STANDARD_REQUIRED ON)
    set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)
    set(CMAKE_REQUIRED_INCLUDES ${includes})
    string(JOIN " " CMAKE_REQUIRED_FLAGS ${flags})
    # Reconfigure after a header upgrade must not reuse a previous ABI tier.
    unset(CUA_HYPRLAND_HAS_SOCKET1_STATUS_API CACHE)
    unset(CUA_HYPRLAND_HAS_LEGACY_STATUS_API CACHE)
    check_cxx_source_compiles(
        "#include <src/plugins/PluginAPI.hpp>\nint main() { IPC::Socket1::SCommand command{}; (void)command; }"
        CUA_HYPRLAND_HAS_SOCKET1_STATUS_API)
    if(CUA_HYPRLAND_HAS_SOCKET1_STATUS_API)
        set(${output} 1 PARENT_SCOPE)
        return()
    endif()
    check_cxx_source_compiles(
        "#include <src/plugins/PluginAPI.hpp>\nint main() { SHyprCtlCommand command{}; (void)command; }"
        CUA_HYPRLAND_HAS_LEGACY_STATUS_API)
    if(CUA_HYPRLAND_HAS_LEGACY_STATUS_API)
        set(${output} 0 PARENT_SCOPE)
    else()
        set(${output} unsupported PARENT_SCOPE)
    endif()
endfunction()

# Input reaches five compositor managers. Hyprland after 0.57.2 moved them out
# of src/managers/ and replaced their globals with namespaced getters
# (hyprwm/Hyprland 36ac5198 and its siblings).
function(cua_detect_hyprland_manager_api output includes flags)
    set(CMAKE_CXX_STANDARD 26)
    set(CMAKE_CXX_STANDARD_REQUIRED ON)
    set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)
    set(CMAKE_REQUIRED_INCLUDES ${includes})
    string(JOIN " " CMAKE_REQUIRED_FLAGS ${flags})
    unset(CUA_HYPRLAND_HAS_MANAGER_NAMESPACE_API CACHE)
    unset(CUA_HYPRLAND_HAS_LEGACY_MANAGER_API CACHE)
    set(headers "#include <src/Compositor.hpp>\n#include <src/layout/LayoutManager.hpp>\n")
    check_cxx_source_compiles(
        "${headers}#include <src/input/InputManager.hpp>\n#include <src/seat/SeatManager.hpp>\n#include <src/sessionLock/SessionLockManager.hpp>\nvoid probe() { (void)Core::compositor(); (void)Input::mgr(); (void)Seat::mgr(); (void)SessionLock::mgr(); (void)Layout::mgr(); }"
        CUA_HYPRLAND_HAS_MANAGER_NAMESPACE_API)
    if(CUA_HYPRLAND_HAS_MANAGER_NAMESPACE_API)
        set(${output} 1 PARENT_SCOPE)
        return()
    endif()
    check_cxx_source_compiles(
        "${headers}#include <src/managers/input/InputManager.hpp>\n#include <src/managers/SeatManager.hpp>\n#include <src/managers/SessionLockManager.hpp>\nvoid probe() { (void)g_pCompositor; (void)g_pInputManager; (void)g_pSeatManager; (void)g_pSessionLockManager; (void)g_layoutManager; }"
        CUA_HYPRLAND_HAS_LEGACY_MANAGER_API)
    if(CUA_HYPRLAND_HAS_LEGACY_MANAGER_API)
        set(${output} 0 PARENT_SCOPE)
    else()
        set(${output} unsupported PARENT_SCOPE)
    endif()
endfunction()

# Input reads compositor internals. Select the window and layer API the
# installed headers expose instead of pinning a Hyprland version; unknown
# internals fail configuration. manager_api is the cua_detect_hyprland_manager_api
# result, which locates the input manager.
function(cua_detect_hyprland_window_api output includes flags manager_api)
    set(CMAKE_CXX_STANDARD 26)
    set(CMAKE_CXX_STANDARD_REQUIRED ON)
    set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)
    set(CMAKE_REQUIRED_INCLUDES ${includes})
    string(JOIN " " CMAKE_REQUIRED_FLAGS ${flags})
    unset(CUA_HYPRLAND_HAS_WINDOW_BACKEND_API CACHE)
    unset(CUA_HYPRLAND_HAS_LEGACY_WINDOW_API CACHE)
    if(manager_api STREQUAL "1")
        set(headers "#include <src/Compositor.hpp>\n#include <src/input/InputManager.hpp>\n")
        set(input "Input::mgr()")
    else()
        set(headers "#include <src/Compositor.hpp>\n#include <src/managers/input/InputManager.hpp>\n")
        set(input "g_pInputManager")
    endif()
    # 0.57+: identity on the window backend; exclusive keyboard layers (#15899).
    check_cxx_source_compiles(
        "${headers}void probe(const PHLWINDOW& w) { (void)w->mapped(); (void)w->backend().isX11(); (void)w->backend().pid(); (void)${input}->m_exclusiveKeyboardLSes.empty(); }"
        CUA_HYPRLAND_HAS_WINDOW_BACKEND_API)
    if(CUA_HYPRLAND_HAS_WINDOW_BACKEND_API)
        set(${output} 1 PARENT_SCOPE)
        return()
    endif()
    check_cxx_source_compiles(
        "${headers}void probe(const PHLWINDOW& w) { (void)w->m_isMapped; (void)w->m_isX11; (void)w->getPID(); (void)${input}->m_exclusiveLSes.empty(); }"
        CUA_HYPRLAND_HAS_LEGACY_WINDOW_API)
    if(CUA_HYPRLAND_HAS_LEGACY_WINDOW_API)
        set(${output} 0 PARENT_SCOPE)
    else()
        set(${output} unsupported PARENT_SCOPE)
    endif()
endfunction()

# XWayland moved from global g_pXWayland to XWayland::xwayland() after 0.57.2
# (hyprwm/Hyprland 0594e171). Probe the client pointer path instead of pinning a
# Hyprland version; under NO_XWAYLAND the server pointer is absent.
function(cua_detect_hyprland_xwayland_api output includes flags)
    set(CMAKE_CXX_STANDARD 26)
    set(CMAKE_CXX_STANDARD_REQUIRED ON)
    set(CMAKE_TRY_COMPILE_TARGET_TYPE STATIC_LIBRARY)
    set(CMAKE_REQUIRED_INCLUDES ${includes})
    string(JOIN " " CMAKE_REQUIRED_FLAGS ${flags})
    unset(CUA_HYPRLAND_HAS_XWAYLAND_DISABLED CACHE)
    unset(CUA_HYPRLAND_HAS_XWAYLAND_NAMESPACE_API CACHE)
    unset(CUA_HYPRLAND_HAS_LEGACY_XWAYLAND_API CACHE)
    check_cxx_source_compiles(
        "#ifndef NO_XWAYLAND\n#error XWayland enabled\n#endif\nvoid probe() {}"
        CUA_HYPRLAND_HAS_XWAYLAND_DISABLED)
    if(CUA_HYPRLAND_HAS_XWAYLAND_DISABLED)
        set(${output} disabled PARENT_SCOPE)
        return()
    endif()
    check_cxx_source_compiles(
        "#include <src/xwayland/XWayland.hpp>\nbool probe(const wl_client* c) { const auto& xw = ::XWayland::xwayland(); return xw && xw->m_server && xw->m_server->m_xwaylandClient == c; }"
        CUA_HYPRLAND_HAS_XWAYLAND_NAMESPACE_API)
    if(CUA_HYPRLAND_HAS_XWAYLAND_NAMESPACE_API)
        set(${output} 1 PARENT_SCOPE)
        return()
    endif()
    check_cxx_source_compiles(
        "#include <src/xwayland/XWayland.hpp>\nbool probe(const wl_client* c) { return g_pXWayland && g_pXWayland->m_server && g_pXWayland->m_server->m_xwaylandClient == c; }"
        CUA_HYPRLAND_HAS_LEGACY_XWAYLAND_API)
    if(CUA_HYPRLAND_HAS_LEGACY_XWAYLAND_API)
        set(${output} 0 PARENT_SCOPE)
    else()
        set(${output} unsupported PARENT_SCOPE)
    endif()
endfunction()
