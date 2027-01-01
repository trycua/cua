"""Exercise production foreground pointer-constraint admission and dispatch.

The helper and method bodies come from input_experiment.cpp, so changing a
production predicate or call site changes the behavior under test. Compositor,
seat, surface, and constraint objects are fakes: this is policy coverage, not
evidence of Wayland delivery.
"""
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]

FIXTURE = r'''
#include "foreground_route.hpp"

#include <algorithm>
#include <array>
#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <iostream>
#include <memory>
#include <optional>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

using namespace cua::hyprland;
using Clock = std::chrono::steady_clock;

template <class T> using SP = std::shared_ptr<T>;
template <class T> struct WP {
    std::weak_ptr<T> value;
    WP() = default;
    WP(const SP<T>& target) : value(target) {}
    WP& operator=(const SP<T>& target) { value = target; return *this; }
    SP<T> lock() const { return value.lock(); }
    void reset() { value.reset(); }
    explicit operator bool() const { return !value.expired(); }
    bool operator==(const SP<T>& target) const { return value.lock() == target; }
    bool operator!=(const SP<T>& target) const { return value.lock() != target; }
};

void check(bool ok, const char* why) {
    if (!ok) {
        std::cerr << "FAIL: " << why << '\n';
        std::exit(1);
    }
}

struct Vector2D { double x = 0, y = 0; };
constexpr std::uint32_t KEY_MAX = 255;
constexpr int WL_KEYBOARD_KEY_STATE_RELEASED = 0, WL_KEYBOARD_KEY_STATE_PRESSED = 1;
constexpr int WL_POINTER_BUTTON_STATE_RELEASED = 0;
enum xkb_key_direction { XKB_KEY_UP, XKB_KEY_DOWN };
enum xkb_state_component {
    XKB_STATE_MODS_DEPRESSED = 1,
    XKB_STATE_MODS_LATCHED = 2,
    XKB_STATE_MODS_LOCKED = 4,
    XKB_STATE_LAYOUT_EFFECTIVE = 128,
};
struct xkb_state {
    std::uint32_t depressed = 0, latched = 0, locked = 0, group = 0;
};
void xkb_state_update_mask(xkb_state* s, std::uint32_t d, std::uint32_t l, std::uint32_t k,
                           std::uint32_t, std::uint32_t, std::uint32_t g) {
    s->depressed = d; s->latched = l; s->locked = k; s->group = g;
}
int xkb_state_update_key(xkb_state*, std::uint32_t, xkb_key_direction) { return 0; }
std::uint32_t xkb_state_serialize_mods(xkb_state*, xkb_state_component) { return 0; }
std::uint32_t xkb_state_serialize_layout(xkb_state*, xkb_state_component) { return 0; }

enum eSurfaceRole : std::uint8_t {
    SURFACE_ROLE_UNASSIGNED = 0,
    SURFACE_ROLE_XDG_SHELL,
    SURFACE_ROLE_LAYER_SHELL,
    SURFACE_ROLE_EASTER_EGG,
    SURFACE_ROLE_SUBSURFACE,
    SURFACE_ROLE_CURSOR,
};
struct ISurfaceRole {
    virtual eSurfaceRole role() = 0;
    virtual ~ISurfaceRole() = default;
};
struct SimpleRole : ISurfaceRole {
    eSurfaceRole kind;
    explicit SimpleRole(eSurfaceRole k) : kind(k) {}
    eSurfaceRole role() override { return kind; }
};

struct CWLSurfaceResource;
struct CWLSubsurfaceResource {
    WP<CWLSurfaceResource> m_parent;
};
struct CSubsurfaceRole : ISurfaceRole {
    WP<CWLSubsurfaceResource> m_subsurface;
    explicit CSubsurfaceRole(SP<CWLSubsurfaceResource> sub) : m_subsurface(sub) {}
    eSurfaceRole role() override { return SURFACE_ROLE_SUBSURFACE; }
};

struct CPointerConstraint;
namespace Desktop::View {
struct CWLSurface;
}

struct CWLSurfaceResource : std::enable_shared_from_this<CWLSurfaceResource> {
    int owner_client = 1;
    SP<ISurfaceRole> m_role;
    WP<Desktop::View::CWLSurface> m_hlSurface;
    bool good() const { return true; }
    int client() const { return owner_client; }
    auto at(Vector2D, bool) { return std::pair{shared_from_this(), Vector2D{}}; }
};

namespace Desktop::View {
struct CWLSurface {
    WP<CPointerConstraint> m_constraint;
    SP<CPointerConstraint> constraint() const { return m_constraint.lock(); }
    static SP<CWLSurface> fromResource(const SP<CWLSurfaceResource>& surface) {
        return surface ? surface->m_hlSurface.lock() : nullptr;
    }
};
} // namespace Desktop::View

struct CPointerConstraint {
    bool active = false;
    WP<Desktop::View::CWLSurface> hl_owner;
    bool isActive() { return active; }
    SP<Desktop::View::CWLSurface> owner() { return hl_owner.lock(); }
};

struct Window {};

struct Resource {
    std::vector<std::pair<std::uint32_t, int>> keys;
    unsigned mod_sends = 0;
    unsigned button_sends = 0;
    bool good() const { return true; }
    void sendKey(std::uint32_t, std::uint32_t code, int state) { keys.emplace_back(code, state); }
    void sendMods(std::uint32_t, std::uint32_t, std::uint32_t, std::uint32_t) { ++mod_sends; }
    void sendButton(std::uint32_t, std::uint32_t, int) { ++button_sends; }
    void sendFrame() {}
};

struct Keyboard {
    bool m_enabled = true;
    bool virt = false;
    bool isVirtual() const { return virt; }
    bool getPressed(std::uint32_t) const { return false; }
};

struct Seat {
    std::vector<SP<Resource>> m_keyboards;
    std::vector<SP<Resource>> m_pointers;
    bool good() const { return true; }
};

struct SeatManager {
    WP<Keyboard> m_keyboard;
    bool m_mouse = true;
    bool m_seatGrab = false;
    struct {
        WP<CWLSurfaceResource> keyboardFocus;
        WP<CWLSurfaceResource> pointerFocus;
    } m_state;
    SP<Seat> seat;
    unsigned pointer_focus_sets = 0;
    SP<Seat> seatResourceForClient(int) { return seat; }
    void setPointerFocus(const SP<CWLSurfaceResource>& surface, Vector2D) {
        ++pointer_focus_sets;
        m_state.pointerFocus = surface;
    }
} g_seat;
SeatManager* seat_manager() { return &g_seat; }

struct InputManager {
    std::vector<SP<Keyboard>> m_keyboards;
    std::vector<std::uint32_t> pressed;
    bool held_buttons = false;
    bool constrained = false;
    const std::vector<std::uint32_t>& getKeysFromAllKBs() const { return pressed; }
    bool hasHeldButtons() const { return held_buttons; }
    bool isConstrained() { return constrained; }
} g_input;
InputManager* input_manager() { return &g_input; }

struct DragController {
    void* current = nullptr;
    void* target() const { return current; }
};
struct LayoutManager {
    DragController controller;
    DragController* dragController() { return &controller; }
} g_layout;
LayoutManager* layout_manager() { return &g_layout; }

std::vector<int> g_exclusive_layers;
const std::vector<int>& exclusive_layer_surfaces() { return g_exclusive_layers; }

namespace PROTO {
struct DataDevice {
    bool active = false;
    bool dndActive() const { return active; }
} g_data;
DataDevice* data = &g_data;
} // namespace PROTO

namespace Desktop {
constexpr int FOCUS_REASON_OTHER = 0;
struct Focus {
    SP<Window> win;
    SP<CWLSurfaceResource> surf;
    unsigned full_focus_calls = 0;
    SP<Window> window() const { return win; }
    SP<CWLSurfaceResource> surface() const { return surf; }
    void fullWindowFocus(SP<Window> w, int, SP<CWLSurfaceResource> s) {
        ++full_focus_calls;
        win = w;
        surf = s;
        g_seat.m_state.keyboardFocus = s;
    }
} g_focus;
Focus* focusState() { return &g_focus; }
} // namespace Desktop

unsigned g_warp_calls = 0;
void warp_pointer(const Vector2D&) { ++g_warp_calls; }

std::string refusal(std::string_view code, ForegroundFailure failure) {
    return std::string(code) + ":" + std::string(failure.detail());
}

// PRODUCTION_HELPERS

struct Client {
    InputRoute route = InputRoute::primary_foreground;
    bool dead = false;
    bool foreground_attempted = false;
    WP<Window> window;
    WP<CWLSurfaceResource> surface;
    std::array<double, 6> geometry{10, 20, 400, 300, 10, 20};
};

struct Lane {
    xkb_state* physical_keyboard_state = nullptr;
    std::array<std::uint32_t, 4> foreground_modifiers{};
    std::vector<WP<Resource>> foreground_keyboards, foreground_pointers;
    WP<CWLSurfaceResource> foreground_surface;
    WP<Seat> foreground_seat;
    std::vector<std::uint32_t> held_keys;
    std::uint32_t held_button = 0;
    bool foreground_started = false, foreground_activating = false;
    bool foreground_keyboard_used = false;
    bool foreground_needs_keyboard = false, foreground_needs_pointer = false;
    bool primary_binding_ok = true;
    bool peer_busy = false;
    bool exact_geometry = true;
    Client* lease = nullptr;
    Clock::time_point expires = Clock::now() + std::chrono::hours(1);
    unsigned motions = 0;
    unsigned invalidations = 0;
    std::string last_reply;

    bool available() const { return true; }
    bool layout_qualified() const { return true; }
    bool point(Client&, double, double) const { return true; }
    bool unique_primary_seat(int) const { return primary_binding_ok; }
    bool agent_conflict(const Client&) const { return peer_busy; }
    bool primary_conflict(const SP<CWLSurfaceResource>&) const { return false; }
    std::uint32_t event_ms() const { return 1; }
    void foreground_motion(Client&, double, double) { ++motions; }
    void invalidate(Client&) { ++invalidations; }
    void send(Client&, const std::string& packet) { last_reply = packet; }
    std::array<std::uint32_t, 4> capture_foreground_modifiers(bool) const { return foreground_modifiers; }
    std::optional<std::array<double, 6>> target_geometry(
        const SP<Window>& w, const SP<CWLSurfaceResource>& s) const {
        if (!exact_geometry || !w || !s) return std::nullopt;
        return std::array<double, 6>{10, 20, 400, 300, 10, 20};
    }

    // PRODUCTION_METHODS

    std::string admit_target(Client& c, std::uint64_t requested_cap) {
        last_reply = "ok";
        const auto route = c.route;
        // PRODUCTION_ADMIT
        return last_reply;
    }

    ForegroundFailureReason dispatch_start(Client& c, const std::string& command) {
        c.foreground_attempted = false;
        const double x = 50, y = 50;
        const std::array<std::uint32_t, 4> modifiers{};
        try {
            // PRODUCTION_START_CALL
        } catch (const ForegroundFailure& failure) {
            finish_foreground();
            return failure.reason;
        }
        return ForegroundFailureReason::none;
    }
};

struct SurfaceBundle {
    SP<CWLSurfaceResource> resource = std::make_shared<CWLSurfaceResource>();
    SP<Desktop::View::CWLSurface> hl = std::make_shared<Desktop::View::CWLSurface>();
    SP<CWLSubsurfaceResource> sub;
    SP<CPointerConstraint> constraint = std::make_shared<CPointerConstraint>();
    SurfaceBundle(int client_id = 1, bool attach_hl = true) {
        resource->owner_client = client_id;
        if (attach_hl) resource->m_hlSurface = hl;
        constraint->hl_owner = hl;
    }
    void set_parent(const SP<CWLSurfaceResource>& parent) {
        sub = std::make_shared<CWLSubsurfaceResource>();
        sub->m_parent = parent;
        resource->m_role = std::make_shared<CSubsurfaceRole>(sub);
    }
    void set_constraint(bool active) {
        constraint->active = active;
        hl->m_constraint = constraint;
    }
    void clear_constraint() {
        constraint->active = false;
        hl->m_constraint.reset();
    }
};

int main() {
    auto keyboard = std::make_shared<Keyboard>();
    g_seat.m_keyboard = keyboard;
    g_input.m_keyboards = {keyboard};
    g_seat.seat = std::make_shared<Seat>();
    auto kb_res = std::make_shared<Resource>();
    auto ptr_res = std::make_shared<Resource>();
    g_seat.seat->m_keyboards = {kb_res};
    g_seat.seat->m_pointers = {ptr_res};
    xkb_state state{};

    auto target_win = std::make_shared<Window>();
    auto other_win = std::make_shared<Window>();
    SurfaceBundle root(1), child(1), grandchild(1), popup(1), other_root(2), other_child(2);
    child.set_parent(root.resource);
    grandchild.set_parent(child.resource);
    popup.resource->m_role = std::make_shared<SimpleRole>(SURFACE_ROLE_XDG_SHELL);
    other_child.set_parent(other_root.resource);

    Client client;
    client.window = target_win;
    client.surface = root.resource;

    Lane lane;
    lane.physical_keyboard_state = &state;
    lane.lease = &client;

    auto reset_focus = [&](SP<Window> w, SP<CWLSurfaceResource> kb, SP<CWLSurfaceResource> ptr) {
        Desktop::g_focus.win = w;
        Desktop::g_focus.surf = kb;
        g_seat.m_state.keyboardFocus = kb;
        g_seat.m_state.pointerFocus = ptr;
    };

    using R = ForegroundFailureReason;

    // 1. Target owns active pointer constraint on root + exact keyboard focus.
    g_input.constrained = true;
    root.set_constraint(true);
    reset_focus(target_win, root.resource, root.resource);

    // KEY (cap 2) is admitted and delivers Escape/Return without focusing or warping.
    check(lane.admit_target(client, 2) == "ok", "own-constraint KEY admission refused");
    const auto focus_before = Desktop::g_focus.full_focus_calls;
    const auto warps_before = g_warp_calls;
    check(lane.dispatch_start(client, "KEY") == R::none, "own-constraint KEY start refused");
    check(!lane.primary_conflict(client), "own-constraint KEY flagged as primary_conflict");
    check(Desktop::g_focus.full_focus_calls == focus_before, "own-constraint KEY called fullWindowFocus");
    check(g_warp_calls == warps_before, "own-constraint KEY warped pointer");
    lane.foreground_key(client, 1, true);
    lane.foreground_key(client, 1, false);
    lane.finish_foreground();
    check(kb_res->keys.size() == 2 && kb_res->keys[0] == std::pair<std::uint32_t, int>{1, 1} &&
              kb_res->keys[1] == std::pair<std::uint32_t, int>{1, 0},
          "own-constraint KEY did not deliver press and release");

    // Multi-key type_text and hotkey sequences send repeated KEY grants; all pass.
    for (std::uint32_t code : {2u, 11u, 28u}) {
        check(lane.admit_target(client, 2) == "ok", "own-constraint repeated KEY admission refused");
        check(lane.dispatch_start(client, "KEY") == R::none, "own-constraint repeated KEY start refused");
        lane.foreground_key(client, code, true);
        lane.foreground_key(client, code, false);
        lane.finish_foreground();
    }

    // CLICK (1), SCROLL (4), DRAG (8), and ACTIVATE/bring_to_front (16) stay refused.
    for (const auto& [cap, cmd] : std::array<std::pair<std::uint64_t, const char*>, 4>{
             {{1, "CLICK"}, {4, "SCROLL"}, {8, "DRAG"}, {16, "ACTIVATE"}}}) {
        check(lane.admit_target(client, cap) == "primary_target_busy:foreground_constraint",
              "non-KEY action admitted under own pointer constraint");
        check(lane.dispatch_start(client, cmd) == R::constraint,
              "non-KEY start admitted under own pointer constraint");
        check(!client.foreground_attempted, "refused non-KEY marked foreground_attempted");
    }
    check(g_warp_calls == warps_before, "refused non-KEY warped pointer");

    // An already-started foreground DRAG (needs_pointer=true) sees primary_conflict
    // when a constraint activates.
    lane.foreground_started = true;
    lane.foreground_activating = false;
    lane.foreground_needs_pointer = true;
    lane.foreground_needs_keyboard = false;
    check(lane.primary_conflict(client), "pointer drag under constraint not flagged as conflict");
    lane.foreground_started = false;
    lane.foreground_needs_pointer = false;

    // 2. Target owns active pointer constraint on a child or grandchild subsurface
    //    (Hyprland 0.57+ style; exact_pointer_focus is false while keyboard focus is root).
    root.clear_constraint();
    child.set_constraint(true);
    reset_focus(target_win, root.resource, child.resource);
    check(lane.admit_target(client, 2) == "ok", "subsurface own-constraint KEY refused");
    check(lane.dispatch_start(client, "KEY") == R::none, "subsurface own-constraint KEY start refused");
    lane.finish_foreground();
    check(lane.admit_target(client, 1) == "primary_target_busy:foreground_constraint",
          "subsurface own-constraint CLICK admitted");
    check(lane.admit_target(client, 16) == "primary_target_busy:foreground_constraint",
          "subsurface own-constraint ACTIVATE admitted");

    child.clear_constraint();
    grandchild.set_constraint(true);
    reset_focus(target_win, root.resource, grandchild.resource);
    check(lane.admit_target(client, 2) == "ok", "grandchild subsurface own-constraint KEY refused");
    grandchild.clear_constraint();

    // 3. Hyprland 0.56.2-style cases: constraint anchored on root while pointerFocus
    //    is null or on an unconstrained child subsurface.
    root.set_constraint(true);
    reset_focus(target_win, root.resource, nullptr);
    check(lane.admit_target(client, 2) == "ok", "0.56.2 root-constraint KEY with null pointerFocus refused");
    reset_focus(target_win, root.resource, child.resource);
    check(lane.admit_target(client, 2) == "ok", "0.56.2 root-constraint KEY with child pointerFocus refused");

    // If neither child nor root holds an active constraint while isConstrained() is true,
    // fail closed.
    root.clear_constraint();
    reset_focus(target_win, root.resource, nullptr);
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "unverifiable constraint owner with null pointerFocus admitted");
    reset_focus(target_win, root.resource, child.resource);
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "unverifiable constraint owner with child pointerFocus admitted");

    // 4. Another window (or its subsurface) holds the constraint -> refused even if
    //    root somehow retains keyboard focus.
    other_root.set_constraint(true);
    reset_focus(other_win, other_root.resource, other_root.resource);
    const auto focus_other = Desktop::g_focus.full_focus_calls;
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "other-window constraint KEY admitted");
    check(lane.dispatch_start(client, "KEY") == R::constraint, "other-window constraint KEY start admitted");
    check(Desktop::g_focus.full_focus_calls == focus_other, "other-window constraint stole focus");

    reset_focus(target_win, root.resource, other_root.resource);
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "other-window pointer constraint admitted while target had keyboard focus");
    other_root.clear_constraint();

    other_child.set_constraint(true);
    reset_focus(target_win, root.resource, other_child.resource);
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "other-window subsurface constraint admitted");
    other_child.clear_constraint();

    // 5. Same-client popup, unknown role, or cyclic subsurface chain -> fail closed.
    popup.set_constraint(true);
    reset_focus(target_win, root.resource, popup.resource);
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "popup constraint admitted for root KEY");
    popup.clear_constraint();

    SurfaceBundle cyclic_a(1), cyclic_b(1);
    cyclic_a.set_parent(cyclic_b.resource);
    cyclic_b.set_parent(cyclic_a.resource);
    cyclic_a.set_constraint(true);
    reset_focus(target_win, root.resource, cyclic_a.resource);
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "cyclic subsurface chain admitted");

    // 6. Target holds the constraint, but lacks exact keyboard focus -> refused.
    root.set_constraint(true);
    reset_focus(target_win, root.resource, root.resource);
    g_seat.m_state.keyboardFocus = other_root.resource;
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "missing seat keyboard focus admitted");
    check(lane.dispatch_start(client, "KEY") == R::constraint,
          "missing seat keyboard focus start admitted");
    check(Desktop::g_focus.full_focus_calls == focus_other, "missing seat keyboard focus called fullWindowFocus");

    reset_focus(target_win, root.resource, root.resource);
    Desktop::g_focus.win = other_win;
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "mismatched focusState window admitted");

    reset_focus(target_win, root.resource, root.resource);
    Desktop::g_focus.surf = other_root.resource;
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "mismatched focusState surface admitted");

    // 7. Inactive, mismatched-owner, or missing CWLSurface wrapper -> fail closed.
    reset_focus(target_win, root.resource, root.resource);
    root.set_constraint(false);
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "inactive constraint admitted");

    root.set_constraint(true);
    root.constraint->hl_owner = other_root.hl;
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "mismatched constraint owner admitted");
    root.constraint->hl_owner = root.hl;

    root.resource->m_hlSurface.reset();
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_constraint",
          "missing CWLSurface wrapper admitted");
    root.resource->m_hlSurface = root.hl;

    // 8. Earlier blocking guards still take precedence over own constraint.
    g_seat.m_seatGrab = true;
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_grab",
          "grab did not block own-constraint KEY");
    g_seat.m_seatGrab = false;

    PROTO::g_data.active = true;
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_dnd",
          "dnd did not block own-constraint KEY");
    PROTO::g_data.active = false;

    g_input.held_buttons = true;
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_physical_buttons",
          "held physical buttons did not block own-constraint KEY");
    g_input.held_buttons = false;

    g_input.pressed = {30};
    check(lane.admit_target(client, 2) == "primary_target_busy:foreground_physical_keys",
          "held physical keys did not block own-constraint KEY");
    g_input.pressed.clear();

    // 9. Mid-chord constraint ownership shift aborts remaining keys.
    check(lane.dispatch_start(client, "KEY") == R::none, "mid-chord KEY start failed");
    lane.foreground_key(client, 42, true);
    root.clear_constraint();
    other_root.set_constraint(true);
    g_seat.m_state.pointerFocus = other_root.resource;
    bool threw_constraint = false;
    try {
        lane.foreground_key(client, 30, true);
    } catch (const ForegroundFailure& failure) {
        threw_constraint = (failure.reason == R::constraint);
    }
    check(threw_constraint, "mid-chord constraint handoff did not abort with constraint");
    lane.finish_foreground();
    other_root.clear_constraint();

    // 10. Unconstrained unfocused target still activates normally for KEY, CLICK, ACTIVATE.
    g_input.constrained = false;
    reset_focus(other_win, other_root.resource, other_root.resource);
    const auto before_activate = Desktop::g_focus.full_focus_calls;
    check(lane.admit_target(client, 2) == "ok", "unconstrained KEY admission refused");
    check(lane.dispatch_start(client, "KEY") == R::none, "unconstrained KEY start refused");
    check(Desktop::g_focus.full_focus_calls == before_activate + 1, "unconstrained KEY did not activate");
    lane.finish_foreground();
    check(!lane.foreground_needs_pointer && !lane.foreground_needs_keyboard,
          "finish_foreground did not reset foreground need flags");
    check(lane.admit_target(client, 1) == "ok", "unconstrained CLICK admission refused");
    check(lane.admit_target(client, 16) == "ok", "unconstrained ACTIVATE admission refused");

    std::cout << "foreground constraint tests passed\n";
    return 0;
}
'''


def top_level_function(source, name):
    match = re.search(r'^bool ' + name + r'\(.*?^}', source, re.M | re.S)
    if not match:
        raise AssertionError(f'production helper not found: {name}')
    return match.group()


def member_method(source, name):
    match = re.search(r'^    \S[^\n]*\b' + name + r'\(.*?^    }', source, re.M | re.S)
    if not match:
        raise AssertionError(f'production method not found: {name}')
    return match.group()


def production_fixture(source):
    helpers = '\n'.join(top_level_function(source, name) for name in (
        'surface_within_root', 'surface_has_active_constraint', 'target_owns_constraint'))
    methods = '\n'.join(member_method(source, name) for name in (
        'primary_conflict', 'foreground_guard', 'require_foreground',
        'finish_foreground', 'start_foreground', 'foreground_key'))
    admit = re.search(
        r'                if \(route == InputRoute::primary_foreground\) \{\n'
        r'                    const auto failure = foreground_guard\(c\)\.activation_failure\([^\n]*\);\n'
        r'                    if \(failure != ForegroundFailureReason::none\) \{\n'
        r'                        invalidate\(c\); send\(c, refusal\("primary_target_busy", ForegroundFailure\{failure\}\)\); return;\n'
        r'                    \}\n'
        r'                \}',
        source,
    )
    if not admit:
        raise AssertionError('production FOREGROUND_TARGET constraint guard not found')
    admit_code = admit.group().replace('return;', 'return last_reply;')
    start_call = re.search(
        r'        start_foreground\(c, x, y, [^\n]*modifiers\);',
        source,
    )
    if not start_call:
        raise AssertionError('production foreground_request start_foreground call not found')
    return (FIXTURE
            .replace('// PRODUCTION_HELPERS', helpers)
            .replace('// PRODUCTION_METHODS', methods)
            .replace('// PRODUCTION_ADMIT', admit_code)
            .replace('// PRODUCTION_START_CALL', start_call.group()))


class ForegroundConstraintTest(unittest.TestCase):
    def test_production_foreground_constraints(self):
        source = (ROOT / 'src/input_experiment.cpp').read_text()
        fixture = production_fixture(source)
        compiler = shlex.split(os.environ.get('CXX', '')) or [
            shutil.which('clang++-18') or shutil.which('clang++') or 'c++']
        with tempfile.TemporaryDirectory(prefix='cua-foreground-constraint-') as directory:
            cpp = Path(directory) / 'fixture.cpp'
            binary = Path(directory) / 'fixture'
            cpp.write_text(fixture)
            build = subprocess.run(
                [*compiler, '-std=c++20', '-Wall', '-Wextra', '-Wpedantic', '-Werror',
                 '-I', str(ROOT / 'src'), str(cpp), '-o', str(binary)],
                capture_output=True, text=True, timeout=120,
            )
            self.assertEqual(build.returncode, 0, build.stdout + build.stderr)
            result = subprocess.run([str(binary)], capture_output=True, text=True, timeout=30)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == '__main__':
    unittest.main()
