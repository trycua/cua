#pragma once

#ifndef CUA_HYPRLAND_MANAGER_NAMESPACE_API
#error CUA_HYPRLAND_MANAGER_NAMESPACE_API must name the detected Hyprland manager API
#endif

#include <src/Compositor.hpp>
#include <src/layout/LayoutManager.hpp>
#if CUA_HYPRLAND_MANAGER_NAMESPACE_API
#include <src/input/InputManager.hpp>
#include <src/seat/SeatManager.hpp>
#include <src/sessionLock/SessionLockManager.hpp>
#else
#include <src/managers/SeatManager.hpp>
#include <src/managers/SessionLockManager.hpp>
#include <src/managers/input/InputManager.hpp>
#endif

namespace cua::hyprland {

// Hyprland after 0.57.2 replaced its manager globals with namespaced getters
// (hyprwm/Hyprland 36ac5198 and its siblings).
#if CUA_HYPRLAND_MANAGER_NAMESPACE_API
inline auto& compositor() { return ::Core::compositor(); }
inline auto& input_manager() { return ::Input::mgr(); }
inline auto& seat_manager() { return ::Seat::mgr(); }
inline auto& session_lock_manager() { return ::SessionLock::mgr(); }
inline auto& layout_manager() { return ::Layout::mgr(); }
#else
inline auto& compositor() { return g_pCompositor; }
inline auto& input_manager() { return g_pInputManager; }
inline auto& seat_manager() { return g_pSeatManager; }
inline auto& session_lock_manager() { return g_pSessionLockManager; }
inline auto& layout_manager() { return g_layoutManager; }
#endif

} // namespace cua::hyprland
