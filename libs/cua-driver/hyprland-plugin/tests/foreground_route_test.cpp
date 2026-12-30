#include "foreground_route.hpp"
#include <cstdlib>
#include <initializer_list>
#include <memory>
#include <vector>

using namespace cua::hyprland;
void check(bool value) { if (!value) std::abort(); }
int main() {
    constexpr std::array labels{
        "foreground_none", "foreground_exact_root", "foreground_primary_binding", "foreground_peer_conflict",
        "foreground_physical_keys", "foreground_physical_buttons", "foreground_grab", "foreground_dnd",
        "foreground_constraint", "foreground_keyboard_focus", "foreground_pointer_focus", "foreground_lease",
        "foreground_client_dead", "foreground_session_unavailable", "foreground_unsupported_layout",
        "foreground_lease_expired", "foreground_physical_keyboard", "foreground_keyboard_state",
        "foreground_physical_pointer", "foreground_pointer_target", "foreground_seat_resource",
        "foreground_pointer_resources", "foreground_keyboard_resources", "foreground_keyboard_depressed",
        "foreground_keyboard_latched", "foreground_keyboard_locked", "foreground_keyboard_group",
        "foreground_keyboard_caps_lock", "foreground_keyboard_numlock_keypad",
    };
    static_assert(labels.size() == static_cast<unsigned>(ForegroundFailureReason::keyboard_numlock_keypad) + 1);
    for (unsigned i = 0; i < labels.size(); ++i)
        check(ForegroundFailure{static_cast<ForegroundFailureReason>(i)}.detail() == labels[i]);
    check(ForegroundFailure::code(false) == "primary_target_busy");
    check(ForegroundFailure::code(true) == "foreground_partial_unknown");
    // Locks stay on. Only a Num Lock mask resolved through the live keymap is
    // admitted to the chord check; Caps Lock and any other lock refuse with
    // their own reasons. Omarchy turns Num Lock on by default.
    constexpr std::uint32_t num = 0x10, caps = 0x2;
    const std::array<std::uint32_t, 4> num_lock{0, 0, num, 0};
    check(foreground_key_modifier_failure(num_lock) == ForegroundFailureReason::keyboard_locked);
    check(foreground_key_modifier_failure(num_lock, num, caps) == ForegroundFailureReason::none);
    check(foreground_key_modifier_failure({0, 0, caps, 0}, num, caps) == ForegroundFailureReason::keyboard_caps_lock);
    check(foreground_key_modifier_failure({0, 0, caps | num, 0}, num, caps) ==
        ForegroundFailureReason::keyboard_caps_lock);
    check(foreground_key_modifier_failure({0, 0, 0x80 | num, 0}, num, caps) == ForegroundFailureReason::keyboard_locked);
    check(foreground_key_modifier_failure({0, 0, 0x80, 0}, 0, caps) == ForegroundFailureReason::keyboard_locked);
    check(foreground_key_modifier_failure({1, 0, num, 0}, num, caps) == ForegroundFailureReason::keyboard_depressed);
    check(foreground_key_modifier_failure({0, 1, num, 0}, num, caps) == ForegroundFailureReason::keyboard_latched);
    check(foreground_key_modifier_failure({0, 0, num, 1}, num, caps) == ForegroundFailureReason::keyboard_group);
    check(foreground_key_modifier_failure({0, 0, 0, 0}, num, caps) == ForegroundFailureReason::none);

    // Exhaust every guard combination across activation and dispatch flags.
    for (unsigned bits = 0; bits < 2048; ++bits) {
        const ForegroundGuard candidate{
            .exact_root = bool(bits & 1), .primary_binding = bool(bits & 2),
            .peer_conflict = bool(bits & 4), .physical_keys = bool(bits & 8),
            .physical_buttons = bool(bits & 16), .grab = bool(bits & 32),
            .dnd = bool(bits & 64), .constraint = bool(bits & 128),
            .own_constraint = bool(bits & 256),
            .exact_keyboard_focus = bool(bits & 512), .exact_pointer_focus = bool(bits & 1024),
        };
        const auto expected_for = [&](bool allow_own_constraint) {
            return !candidate.exact_root ? ForegroundFailureReason::exact_root :
                !candidate.primary_binding ? ForegroundFailureReason::primary_binding :
                candidate.peer_conflict ? ForegroundFailureReason::peer_conflict :
                candidate.physical_keys ? ForegroundFailureReason::physical_keys :
                candidate.physical_buttons ? ForegroundFailureReason::physical_buttons :
                candidate.grab ? ForegroundFailureReason::grab : candidate.dnd ? ForegroundFailureReason::dnd :
                candidate.constraint && !(allow_own_constraint && candidate.own_constraint && candidate.exact_keyboard_focus) ?
                    ForegroundFailureReason::constraint : ForegroundFailureReason::none;
        };
        for (const bool allow_own : {false, true}) {
            const auto expected = expected_for(allow_own);
            check(candidate.activation_failure(allow_own) == expected);
            check(candidate.can_activate(allow_own) == (expected == ForegroundFailureReason::none));
            for (const bool needs_pointer : {false, true}) {
                const auto activation = expected_for(!needs_pointer && allow_own);
                const auto dispatch = activation != ForegroundFailureReason::none ? activation :
                    !candidate.exact_keyboard_focus ? ForegroundFailureReason::keyboard_focus :
                    needs_pointer && !candidate.exact_pointer_focus ? ForegroundFailureReason::pointer_focus : ForegroundFailureReason::none;
                check(candidate.dispatch_failure(needs_pointer, allow_own) == dispatch);
                check(candidate.can_dispatch(needs_pointer, allow_own) == (dispatch == ForegroundFailureReason::none));
            }
        }
        // Default arguments keep the fail-closed pointer-and-constraint contract.
        check(candidate.activation_failure() == candidate.activation_failure(false));
        check(candidate.can_activate() == candidate.can_activate(false));
        check(candidate.dispatch_failure() == candidate.dispatch_failure(true, false));
        check(candidate.can_dispatch() == candidate.can_dispatch(true, false));
        check(candidate.dispatch_failure(false) == candidate.dispatch_failure(false, false));
        check(candidate.can_dispatch(false) == candidate.can_dispatch(false, false));
    }
    struct Resource {
        bool valid = true;
        bool good() const { return valid; }
    };
    auto first = std::make_shared<Resource>();
    auto second = std::make_shared<Resource>();
    std::vector<std::weak_ptr<Resource>> current{first}, captured{first};
    check(foreground_resources_match(current, captured));
    current.push_back(second);
    check(!foreground_resources_match(current, captured));
    current = {second};
    check(!foreground_resources_match(current, captured));
    current = {first};
    first->valid = false;
    check(!foreground_resources_match(current, captured));
    first.reset();
    check(!foreground_resources_match(current, captured));
    current = {second};
    captured = current;
    check(foreground_resources_match(current, captured));
    current.clear();
    check(!foreground_resources_match(current, captured));

    ForegroundSeatBindings bindings;
    bindings.observe("wl_surface", false);
    bindings.observe("wl_keyboard", false);
    bindings.observe("wl_seat", true); // Cua-Agent
    bindings.observe("wl_seat", true); // Cua-Agent-2
    check(!bindings.unique());
    bindings.observe("wl_seat", false); // Primary binding
    check(bindings.unique());
    // A second binding, including one created during a drag, must refuse.
    bindings.observe("wl_seat", false);
    check(!bindings.unique());
    bindings.observe("wl_seat", true);
    check(!bindings.unique());
    // Saturation cannot make an arbitrarily large resource count unique.
    for (unsigned i = 0; i < 1000; ++i) bindings.observe("wl_seat", false);
    check(!bindings.unique());

    std::array<std::uint32_t, 4> modifiers{};
    constexpr std::array modifier_reasons{ForegroundFailureReason::keyboard_depressed,
        ForegroundFailureReason::keyboard_latched, ForegroundFailureReason::keyboard_locked, ForegroundFailureReason::keyboard_group};
    check(foreground_key_modifiers_supported(modifiers));
    check(foreground_key_modifier_failure(modifiers) == ForegroundFailureReason::none);
    for (unsigned i = 0; i < modifiers.size(); ++i) {
        // Depressed, latched, locked, and nonzero layout group each refuse.
        modifiers[i] = 1;
        check(!foreground_key_modifiers_supported(modifiers));
        check(foreground_key_modifier_failure(modifiers) == modifier_reasons[i]);
        modifiers[i] = 0x80000000u;
        check(!foreground_key_modifiers_supported(modifiers));
        check(foreground_key_modifier_failure(modifiers) == modifier_reasons[i]);
        modifiers[i] = 0;
    }
    check(foreground_key_modifiers_supported(modifiers));

    InputRoute route = InputRoute::unbound;
    check(bind_input_route(route, InputRoute::primary_foreground));
    check(bind_input_route(route, InputRoute::primary_foreground));
    check(!bind_input_route(route, InputRoute::independent));
    check(route == InputRoute::primary_foreground);
    route = InputRoute::independent;
    check(!bind_input_route(route, InputRoute::primary_foreground));

    // Background input uses the agent seat's private keymap. The primary
    // layout matters only for foreground keyboard delivery.
    for (const bool primary_layout : {false, true}) {
        check(input_layout_qualified(InputRoute::independent, false, primary_layout));
        check(input_layout_qualified(InputRoute::independent, true, primary_layout));
        check(input_layout_qualified(InputRoute::primary_foreground, false, primary_layout));
    }
    check(!input_layout_qualified(InputRoute::primary_foreground, true, false));
    check(input_layout_qualified(InputRoute::primary_foreground, true, true));
    check(kAgentKeymap.rules == "evdev");
    check(kAgentKeymap.model == "pc105");
    check(kAgentKeymap.layout == "us");
    check(kAgentKeymap.variant.empty());
    check(kAgentKeymap.options.empty());

    ForegroundGuard guard{.exact_root = true};
    check(guard.can_activate());
    check(!guard.can_dispatch());
    guard.exact_keyboard_focus = true;
    check(!guard.can_dispatch());
    check(guard.can_dispatch(false));
    guard.exact_pointer_focus = true;
    check(guard.can_dispatch());
    for (auto member : {&ForegroundGuard::peer_conflict, &ForegroundGuard::physical_keys,
                       &ForegroundGuard::physical_buttons, &ForegroundGuard::grab,
                       &ForegroundGuard::dnd, &ForegroundGuard::constraint}) {
        guard.*member = true;
        check(!guard.can_activate());
        check(!guard.can_dispatch());
        guard.*member = false;
    }
    guard.exact_root = false;
    check(!guard.can_activate());
    check(!guard.can_dispatch());
    guard.exact_root = true;
    guard.exact_pointer_focus = false;
    check(!guard.can_dispatch());
    guard.exact_pointer_focus = true;
    guard.exact_keyboard_focus = false;
    check(!guard.can_dispatch());
    check(!guard.can_dispatch(false));

    // Omitting own_constraint (legacy aggregate initialization) fails closed.
    ForegroundGuard own{.exact_root = true, .constraint = true, .exact_keyboard_focus = true,
                        .exact_pointer_focus = true};
    check(!own.own_constraint);
    check(own.activation_failure(true) == ForegroundFailureReason::constraint);
    check(own.dispatch_failure(false, true) == ForegroundFailureReason::constraint);
    // Owning the constraint with exact keyboard focus permits keyboard-only
    // calls (even without exact root pointer focus, e.g. subsurface locks),
    // while pointer calls and allow_own_constraint=false (ACTIVATE) stay refused.
    own.own_constraint = true;
    own.exact_pointer_focus = false;
    check(own.activation_failure(false) == ForegroundFailureReason::constraint);
    check(own.activation_failure(true) == ForegroundFailureReason::none);
    check(own.dispatch_failure(false, false) == ForegroundFailureReason::constraint);
    check(own.dispatch_failure(false, true) == ForegroundFailureReason::none);
    check(own.dispatch_failure(true, true) == ForegroundFailureReason::constraint);
    own.exact_pointer_focus = true;
    check(own.dispatch_failure(true, true) == ForegroundFailureReason::constraint);
    // Losing keyboard focus refuses with constraint, never allowing activation.
    own.exact_keyboard_focus = false;
    check(own.activation_failure(true) == ForegroundFailureReason::constraint);
    check(own.dispatch_failure(false, true) == ForegroundFailureReason::constraint);
}
