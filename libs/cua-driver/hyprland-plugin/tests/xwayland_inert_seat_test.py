"""Exercise XWayland inert agent-seat binding with production bodies.

The helper and method bodies come from input_experiment.cpp, so changing a
production call site changes the behavior under test. Wayland, Hyprland, and
XWayland objects are fakes: this is policy and API-guard coverage, not live
compositor or XWayland delivery evidence.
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
#include <algorithm>
#include <array>
#include <cstdint>
#include <cstdlib>
#include <functional>
#include <iostream>
#include <memory>
#include <string>
#include <string_view>
#include <type_traits>
#include <utility>
#include <vector>

template <class T> using SP = std::shared_ptr<T>;
template <class T> using UP = std::unique_ptr<T>;
template <class T> void record_resource(const SP<T>&) {}
template <class T> SP<T> makeShared(auto&&... args) {
    auto value = std::make_shared<T>(std::forward<decltype(args)>(args)...);
    record_resource(value);
    return value;
}
template <class T> struct WP {
    std::weak_ptr<T> value;
    WP() = default;
    WP(const SP<T>& target) : value(target) {}
    WP& operator=(const SP<T>& target) { value = target; return *this; }
    SP<T> lock() const { return value.lock(); }
    void reset() { value.reset(); }
    explicit operator bool() const { return !value.expired(); }
    bool operator==(const SP<T>& target) const { return !value.expired() && value.lock() == target; }
};

struct wl_client {};
struct wl_resource {};
struct wl_global {};
struct wl_array {};
struct xkb_state {};
struct IKeyboard { int m_repeatRate = 0, m_repeatDelay = 0; };
struct Vector2D { double x = 0, y = 0; };

enum wl_seat_capability : std::uint32_t {
    WL_SEAT_CAPABILITY_POINTER = 1,
    WL_SEAT_CAPABILITY_KEYBOARD = 2,
};
constexpr int WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1 = 1;
constexpr std::size_t kMaxResources = 512;
constexpr bool kProduction = CUA_TEST_PRODUCTION != 0;

void check(bool ok, const std::string& why) {
    if (!ok) { std::cerr << "FAIL: " << why << '\n'; std::exit(1); }
}

int g_client_no_memory = 0;
wl_client* g_last_no_memory_client = nullptr;
int g_global_removed = 0;
bool g_fail_next_seat_resource = false;
bool g_fail_next_pointer_resource = false;
bool g_fail_next_keyboard_resource = false;
bool g_fail_next_touch_resource = false;

void wl_client_post_no_memory(wl_client* client) {
    ++g_client_no_memory;
    g_last_no_memory_client = client;
}
void wl_global_remove(wl_global*) { ++g_global_removed; }
double wl_fixed_from_double(double v) { return v; }
std::uint32_t event_ms() { return 0; }

struct CWlPointer;
struct CWlKeyboard;
struct CWlTouch;
struct CWlSeat;

std::vector<std::weak_ptr<CWlPointer>> g_all_pointers;
std::vector<std::weak_ptr<CWlKeyboard>> g_all_keyboards;
std::vector<std::weak_ptr<CWlTouch>> g_all_touches;

struct Surface {
    wl_client* owner = nullptr;
    SP<wl_resource> res = std::make_shared<wl_resource>();
    bool good() const { return true; }
    wl_client* client() const { return owner; }
    SP<wl_resource> getResource() const { return res; }
    std::pair<SP<Surface>, int> at(Vector2D, bool) const { return {self_ref.lock(), 0}; }
    std::weak_ptr<Surface> self_ref;
};

struct Window {
    struct Signal {
        std::function<void()> cb;
        int listen(std::function<void()> f) { cb = std::move(f); return 1; }
    };
    struct { Signal unmap, destroy; } m_events;
};

struct Listener {
    bool active = false;
    void reset() { active = false; }
    Listener& operator=(int) { active = true; return *this; }
};

struct PointerTarget {
    bool matches(const SP<Window>&, const SP<Surface>&, const std::array<double, 6>&) const { return true; }
    void capture(const SP<Window>&, const SP<Surface>&, const std::array<double, 6>&) {}
};

struct CWlPointer {
    wl_client* owner;
    std::uint32_t ver, id;
    bool live = true;
    void* data_ptr = reinterpret_cast<void*>(0x1);
    bool data_set = false;
    bool cursor_handler_set = false;
    std::function<void(CWlPointer*)> release, destroy;
    std::vector<std::string> log;
    CWlPointer(wl_client* c, std::uint32_t v, std::uint32_t i) : owner(c), ver(v), id(i) {
        if (g_fail_next_pointer_resource) { live = false; g_fail_next_pointer_resource = false; }
    }
    bool resource() const { return live; }
    wl_client* client() const { return owner; }
    std::uint32_t version() const { return ver; }
    void setData(void* p) { data_ptr = p; data_set = true; }
    void setRelease(std::function<void(CWlPointer*)> f) { release = std::move(f); }
    void setOnDestroy(std::function<void(CWlPointer*)> f) { destroy = std::move(f); }
    void setSetCursor(std::function<void(CWlPointer*, std::uint32_t, wl_resource*, std::int32_t, std::int32_t)> f) {
        cursor_handler_set = static_cast<bool>(f);
    }
    void sendEnter(std::uint32_t, wl_resource*, double, double) { log.push_back("enter"); }
    void sendLeave(std::uint32_t, wl_resource*) { log.push_back("leave"); }
    void sendMotion(std::uint32_t, double, double) { log.push_back("motion"); }
    void sendFrame() { log.push_back("frame"); }
};

struct CWlKeyboard {
    wl_client* owner;
    std::uint32_t ver, id;
    bool live = true;
    void* data_ptr = reinterpret_cast<void*>(0x1);
    bool data_set = false;
    std::function<void(CWlKeyboard*)> release, destroy;
    std::vector<std::string> log;
    CWlKeyboard(wl_client* c, std::uint32_t v, std::uint32_t i) : owner(c), ver(v), id(i) {
        if (g_fail_next_keyboard_resource) { live = false; g_fail_next_keyboard_resource = false; }
    }
    bool resource() const { return live; }
    wl_client* client() const { return owner; }
    std::uint32_t version() const { return ver; }
    void setData(void* p) { data_ptr = p; data_set = true; }
    void setRelease(std::function<void(CWlKeyboard*)> f) { release = std::move(f); }
    void setOnDestroy(std::function<void(CWlKeyboard*)> f) { destroy = std::move(f); }
    void sendKeymap(int, int, std::size_t) { log.push_back("keymap"); }
    void sendRepeatInfo(std::int32_t r, std::int32_t d) {
        log.push_back("repeat_info " + std::to_string(r) + " " + std::to_string(d));
    }
    void sendEnter(std::uint32_t, wl_resource*, wl_array*) { log.push_back("enter"); }
    void sendLeave(std::uint32_t, wl_resource*) { log.push_back("leave"); }
    void sendModifiers(std::uint32_t, std::uint32_t, std::uint32_t, std::uint32_t, std::uint32_t) {
        log.push_back("modifiers");
    }
};

struct CWlTouch {
    wl_client* owner;
    std::uint32_t ver, id;
    bool live = true;
    void* data_ptr = reinterpret_cast<void*>(0x1);
    bool data_set = false;
    std::function<void(CWlTouch*)> release, destroy;
    std::vector<std::string> log;
    CWlTouch(wl_client* c, std::uint32_t v, std::uint32_t i) : owner(c), ver(v), id(i) {
        if (g_fail_next_touch_resource) { live = false; g_fail_next_touch_resource = false; }
    }
    bool resource() const { return live; }
    wl_client* client() const { return owner; }
    std::uint32_t version() const { return ver; }
    void setData(void* p) { data_ptr = p; data_set = true; }
    void setRelease(std::function<void(CWlTouch*)> f) { release = std::move(f); }
    void setOnDestroy(std::function<void(CWlTouch*)> f) { destroy = std::move(f); }
};

struct CWlSeat {
    wl_client* owner;
    std::uint32_t ver, id;
    bool live = true;
    void* data_ptr = reinterpret_cast<void*>(0x1);
    bool data_set = false;
    int no_memory_count = 0;
    std::function<void(CWlSeat*)> release, destroy;
    std::function<void(CWlSeat*, std::uint32_t)> get_pointer, get_keyboard, get_touch;
    std::vector<std::string> names;
    std::vector<std::uint32_t> caps;
    std::vector<std::string> log;
    CWlSeat(wl_client* c, std::uint32_t v, std::uint32_t i) : owner(c), ver(v), id(i) {
        if (g_fail_next_seat_resource) { live = false; g_fail_next_seat_resource = false; }
    }
    bool resource() const { return live; }
    wl_client* client() const { return owner; }
    std::uint32_t version() const { return ver; }
    void noMemory() { ++no_memory_count; }
    void setData(void* p) { data_ptr = p; data_set = true; }
    void setRelease(std::function<void(CWlSeat*)> f) { release = std::move(f); }
    void setOnDestroy(std::function<void(CWlSeat*)> f) { destroy = std::move(f); }
    void setGetPointer(std::function<void(CWlSeat*, std::uint32_t)> f) { get_pointer = std::move(f); }
    void setGetKeyboard(std::function<void(CWlSeat*, std::uint32_t)> f) { get_keyboard = std::move(f); }
    void setGetTouch(std::function<void(CWlSeat*, std::uint32_t)> f) { get_touch = std::move(f); }
    void sendName(const char* n) { names.emplace_back(n); log.push_back(std::string("name:") + n); }
    void sendCapabilities(wl_seat_capability c) {
        caps.push_back(static_cast<std::uint32_t>(c));
        log.push_back("caps:" + std::to_string(static_cast<std::uint32_t>(c)));
    }
};

// Track every created child resource so inert ones can still be inspected.
template <> void record_resource<CWlPointer>(const SP<CWlPointer>& p) { g_all_pointers.push_back(p); }
template <> void record_resource<CWlKeyboard>(const SP<CWlKeyboard>& k) { g_all_keyboards.push_back(k); }
template <> void record_resource<CWlTouch>(const SP<CWlTouch>& t) { g_all_touches.push_back(t); }

#ifndef NO_XWAYLAND
#if CUA_HYPRLAND_XWAYLAND_NAMESPACE_API
namespace XWayland {
struct CXWaylandServer { wl_client* m_xwaylandClient = nullptr; };
struct CXWayland { UP<CXWaylandServer> m_server; };
UP<CXWayland>& xwayland() {
    static UP<CXWayland> instance;
    return instance;
}
}
void set_xwayland_client(bool has_xw, bool has_server, wl_client* client) {
    if (!has_xw) { XWayland::xwayland().reset(); return; }
    if (!XWayland::xwayland()) XWayland::xwayland() = std::make_unique<XWayland::CXWayland>();
    if (!has_server) { XWayland::xwayland()->m_server.reset(); return; }
    if (!XWayland::xwayland()->m_server) XWayland::xwayland()->m_server = std::make_unique<XWayland::CXWaylandServer>();
    XWayland::xwayland()->m_server->m_xwaylandClient = client;
}
#else
struct CXWaylandServer { wl_client* m_xwaylandClient = nullptr; };
struct CXWayland { UP<CXWaylandServer> m_server; };
UP<CXWayland> g_pXWayland;
void set_xwayland_client(bool has_xw, bool has_server, wl_client* client) {
    if (!has_xw) { g_pXWayland.reset(); return; }
    if (!g_pXWayland) g_pXWayland = std::make_unique<CXWayland>();
    if (!has_server) { g_pXWayland->m_server.reset(); return; }
    if (!g_pXWayland->m_server) g_pXWayland->m_server = std::make_unique<CXWaylandServer>();
    g_pXWayland->m_server->m_xwaylandClient = client;
}
#endif
#else
void set_xwayland_client(bool, bool, wl_client*) {}
#endif

namespace cua::hyprland {
namespace {
// PRODUCTION_XWAYLAND_GUARD
// PRODUCTION_IS_XWAYLAND
} // namespace

struct Client {
    WP<Window> window;
    WP<Surface> surface;
    std::array<double, 6> geometry{0, 0, 100, 100, 0, 0};
};

struct Impl {
    // PRODUCTION_SEAT_STRUCT
    struct Pointer { SP<CWlPointer> wl; bool dead = false; WP<Surface> focus; };
    struct Keyboard { SP<CWlKeyboard> wl; bool dead = false; WP<Surface> focus; };
    struct Touch { SP<CWlTouch> wl; bool dead = false; };
    // PRODUCTION_INERT_STRUCTS
    wl_global* global = nullptr;
    std::vector<std::unique_ptr<Seat>> seats;
    std::vector<std::unique_ptr<Pointer>> pointers;
    std::vector<std::unique_ptr<Keyboard>> keyboards;
    std::vector<std::unique_ptr<Touch>> touches;
    std::vector<std::unique_ptr<InertResource>> inert_resources;
    xkb_state* keyboard_state = nullptr;
    int keymap_fd = 3;
    std::string keymap_text = "xkb";
    int repeat_rate = 25, repeat_delay = 600;
    bool retired = false;
    unsigned lane = 0;
    Listener keymap_listener, pointer_unmap, pointer_destroy;
    PointerTarget pointer_target;
    int suspend_calls = 0;
    std::uint32_t next_serial = 1;

    std::uint32_t serial() { return next_serial++; }
    void suspend(std::string_view) { ++suspend_calls; }
    void revoke(std::string_view) {}

    // PRODUCTION_METHODS

    void prune() {
        // PRODUCTION_PRUNE
    }
};
} // namespace cua::hyprland

int main() {
    using namespace cua::hyprland;
    wl_client normal_a, xw_1;
    xkb_state fake_xkb;

    // Null and partial XWayland state must never dereference or match nullptr.
    set_xwayland_client(false, false, nullptr);
    check(!is_xwayland_client(nullptr), "null xwayland matched nullptr");
    check(!is_xwayland_client(&normal_a), "null xwayland matched client");
    set_xwayland_client(true, false, nullptr);
    check(!is_xwayland_client(nullptr), "null server matched nullptr");
    check(!is_xwayland_client(&normal_a), "null server matched client");
    set_xwayland_client(true, true, nullptr);
    check(!is_xwayland_client(nullptr), "null xwaylandClient matched nullptr");
    check(!is_xwayland_client(&normal_a), "null xwaylandClient matched client");

    set_xwayland_client(true, true, &xw_1);
#ifdef NO_XWAYLAND
    check(!is_xwayland_client(&xw_1), "NO_XWAYLAND must return false");
    check(!is_xwayland_client(&normal_a), "NO_XWAYLAND normal client");
    for (unsigned lane = 0; lane < 2; ++lane) {
        Impl impl;
        impl.lane = lane;
        impl.keyboard_state = &fake_xkb;
        Impl::bind_seat(&xw_1, &impl, 9, 10 + lane);
        check(impl.seats.size() == 1 && !impl.seats[0]->inert, "NO_XWAYLAND seat stayed active");
        const std::string expected = kProduction ?
            (lane == 0 ? "Cua-Agent" : "Cua-Agent-2") :
            (lane == 0 ? "Cua-Test-Agent" : "Cua-Test-Agent-2");
        check(impl.seats[0]->wl->names == std::vector<std::string>{expected}, "NO_XWAYLAND sent seat name");
        check(impl.seats[0]->wl->caps == std::vector<std::uint32_t>{3}, "NO_XWAYLAND sent capabilities");
    }
    std::cout << "xwayland inert seat tests passed (NO_XWAYLAND)\n";
    return 0;
#else
    wl_client normal_b, xw_2;
    wl_global fake_global;
    check(is_xwayland_client(&xw_1), "xwayland client not matched");
    check(!is_xwayland_client(&normal_a), "normal client matched xwayland");
    check(!is_xwayland_client(nullptr), "nullptr matched non-null xwayland");

    // Both lanes, in production and test builds: XWayland stays inert while
    // normal clients receive their expected name and capabilities.
    for (unsigned lane = 0; lane < 2; ++lane) {
        Impl impl;
        impl.lane = lane;
        impl.keyboard_state = &fake_xkb;
        impl.global = &fake_global;
        const std::string expected_name = kProduction ?
            (lane == 0 ? "Cua-Agent" : "Cua-Agent-2") :
            (lane == 0 ? "Cua-Test-Agent" : "Cua-Test-Agent-2");

        Impl::bind_seat(&normal_a, &impl, 12, 100);
        Impl::bind_seat(&xw_1, &impl, 9, 101);
        Impl::bind_seat(&xw_1, &impl, 2, 102);
        Impl::bind_seat(&xw_1, &impl, 1, 103);
        Impl::bind_seat(&normal_b, &impl, 1, 104);
        check(impl.seats.size() == 5, "all five bindings tracked");

        auto& norm_v9 = *impl.seats[0];
        check(!norm_v9.inert && norm_v9.wl->data_set && norm_v9.wl->data_ptr == nullptr, "normal seat metadata");
        check(norm_v9.wl->version() == 9, "seat version clamped to 9");
        check(norm_v9.wl->names == std::vector<std::string>{expected_name}, "normal seat name");
        check(norm_v9.wl->caps == std::vector<std::uint32_t>{3}, "normal seat pointer+keyboard caps");

        auto& norm_v1 = *impl.seats[4];
        check(!norm_v1.inert && norm_v1.wl->names.empty(), "v1 normal seat gets no name");
        check(norm_v1.wl->caps == std::vector<std::uint32_t>{3}, "v1 normal seat caps");

        for (std::size_t idx : {1u, 2u, 3u}) {
            auto& xseat = *impl.seats[idx];
            check(xseat.inert, "xwayland seat must be marked inert");
            check(xseat.wl->data_set && xseat.wl->data_ptr == nullptr, "xwayland seat data null");
            check(xseat.wl->names.empty(), "xwayland seat must never receive wl_seat.name");
            check(xseat.wl->caps == std::vector<std::uint32_t>{0},
                  "xwayland seat must receive exactly one capabilities(0) on bind");
        }

        // Calling get_pointer/get_keyboard/get_touch on an inert seat creates
        // valid inert resources instead of leaving dangling ids or emitting events.
        g_all_pointers.clear(); g_all_keyboards.clear(); g_all_touches.clear();
        auto& xseat = *impl.seats[1]->wl;
        xseat.get_pointer(&xseat, 200);
        xseat.get_keyboard(&xseat, 201);
        xseat.get_touch(&xseat, 202);
        check(impl.pointers.empty() && impl.keyboards.empty() && impl.touches.empty(),
              "inert child requests must not enter active resource lists");
        check(impl.inert_resources.size() == 3, "inert child requests must be tracked for lifetime cleanup");
        check(xseat.no_memory_count == 0, "inert child requests must not post no_memory");

        auto inert_ptr = g_all_pointers.back().lock();
        auto inert_kbd = g_all_keyboards.back().lock();
        auto inert_tch = g_all_touches.back().lock();
        check(inert_ptr && inert_ptr->data_set && inert_ptr->data_ptr == nullptr && inert_ptr->cursor_handler_set,
              "inert pointer initialized cleanly");
        check(inert_kbd && inert_kbd->data_set && inert_kbd->data_ptr == nullptr && inert_kbd->log.empty(),
              "inert keyboard initialized without keymap or repeat_info");
        check(inert_tch && inert_tch->data_set && inert_tch->data_ptr == nullptr && inert_tch->log.empty(),
              "inert touch initialized cleanly");

        // get_keyboard on an inert seat still succeeds when keyboard_state is null.
        impl.keyboard_state = nullptr;
        xseat.get_keyboard(&xseat, 203);
        check(impl.inert_resources.size() == 4 && xseat.no_memory_count == 0,
              "inert get_keyboard works without keyboard_state");
        impl.keyboard_state = &fake_xkb;

        // Normal client still gets live pointer, keyboard, and touch.
        norm_v9.wl->get_pointer(norm_v9.wl.get(), 300);
        norm_v9.wl->get_keyboard(norm_v9.wl.get(), 301);
        norm_v9.wl->get_touch(norm_v9.wl.get(), 302);
        check(impl.pointers.size() == 1 && impl.keyboards.size() == 1 && impl.touches.size() == 1,
              "normal client child requests enter active lists");
        check(impl.keyboards[0]->wl->log == std::vector<std::string>{"keymap", "repeat_info 25 600"},
              "normal keyboard receives keymap and repeat_info");

        // Repeat info changes reach active keyboards only, never inert ones.
        impl.sync_key_repeat(std::make_shared<IKeyboard>(IKeyboard{40, 250}));
        check(impl.keyboards[0]->wl->log.back() == "repeat_info 40 250", "active keyboard got updated repeat_info");
        check(inert_kbd->log.empty(), "inert keyboard must not receive repeat_info");

        // Even if keyboard_enter/pointer_enter were called for xwayland, inert
        // children are absent from active lists and receive zero events.
        auto xw_surf = std::make_shared<Surface>();
        xw_surf->owner = &xw_1; xw_surf->self_ref = xw_surf;
        auto xw_win = std::make_shared<Window>();
        Client xw_client{xw_win, xw_surf};
        check(!impl.keyboard_enter(xw_client), "keyboard_enter must not target inert keyboard");
        check(!impl.pointer_enter(xw_client, 10, 10), "pointer_enter must not target inert pointer");
        check(inert_kbd->log.empty() && inert_ptr->log.empty(), "inert children stayed silent");

        // retire() clears capabilities on live non-inert seats only.
        Impl::bind_seat(&normal_b, &impl, 9, 106);
        impl.seats.back()->wl->live = false;
        norm_v1.dead = true;
        impl.retire();
        check(norm_v9.wl->caps == std::vector<std::uint32_t>({3, 0}), "live normal seat gets capabilities(0) on retire");
        check(norm_v1.wl->caps == std::vector<std::uint32_t>({3}), "dead seat skipped on retire");
        check(impl.seats[5]->wl->caps == std::vector<std::uint32_t>({3}), "null-resource seat skipped on retire");
        for (std::size_t idx : {1u, 2u, 3u}) {
            check(impl.seats[idx]->wl->caps == std::vector<std::uint32_t>({0}),
                  "inert seat must not receive redundant capabilities on retire");
        }

        // Binding after retire still keeps xwayland inert (no name, caps 0).
        Impl::bind_seat(&xw_1, &impl, 9, 105);
        check(impl.seats.back()->inert && impl.seats.back()->wl->names.empty() &&
              impl.seats.back()->wl->caps == std::vector<std::uint32_t>({0}),
              "post-retire xwayland seat stays inert");

        // Release/destroy callbacks mark inert resources and seats dead for pruning.
        inert_ptr->release(inert_ptr.get());
        inert_kbd->destroy(inert_kbd.get());
        inert_tch->release(inert_tch.get());
        xseat.destroy(&xseat);
        impl.prune();
        check(impl.inert_resources.size() == 1, "dead inert child resources pruned, live one kept");
        check(inert_ptr.use_count() == 1 && inert_kbd.use_count() == 1 && inert_tch.use_count() == 1,
              "pruned inert child resources released");
        check(impl.seats.size() == 5, "dead inert and dead normal seats pruned");
    }

    // Normal client without keyboard_state still gets POINTER capability only.
    {
        Impl impl;
        impl.keyboard_state = nullptr;
        Impl::bind_seat(&normal_a, &impl, 9, 1);
        check(impl.seats[0]->wl->caps == std::vector<std::uint32_t>({1}), "normal seat without keymap gets POINTER");
    }

    // XWayland restart: new client is inert; old pointer (reused for a new normal
    // client) binds normally because detection reads live m_xwaylandClient.
    {
        Impl impl;
        impl.keyboard_state = &fake_xkb;
        set_xwayland_client(true, true, nullptr);
        Impl::bind_seat(&xw_1, &impl, 9, 1);
        check(!impl.seats.back()->inert, "stopped xwayland pointer no longer inert");
        set_xwayland_client(true, true, &xw_2);
        Impl::bind_seat(&xw_1, &impl, 9, 2);
        Impl::bind_seat(&xw_2, &impl, 9, 3);
        check(!impl.seats[1]->inert, "reused old xwayland address binds normally after restart");
        check(impl.seats[2]->inert && impl.seats[2]->wl->names.empty(), "restarted xwayland client binds inert");
    }

    // Capacity and allocation failure paths.
    {
        Impl impl;
        impl.keyboard_state = &fake_xkb;
        set_xwayland_client(true, true, &xw_1);
        g_client_no_memory = 0;
        g_fail_next_seat_resource = true;
        Impl::bind_seat(&xw_1, &impl, 9, 1);
        check(impl.seats.empty() && g_client_no_memory == 1 && g_last_no_memory_client == &xw_1,
              "failed seat resource posts no_memory");

        Impl::bind_seat(&xw_1, &impl, 9, 2);
        auto& xseat = *impl.seats.back()->wl;
        g_fail_next_pointer_resource = true;
        xseat.get_pointer(&xseat, 10);
        check(impl.inert_resources.empty() && xseat.no_memory_count == 1,
              "failed inert pointer resource posts no_memory");

        for (std::size_t i = 0; i < kMaxResources; ++i) xseat.get_touch(&xseat, 100 + static_cast<std::uint32_t>(i));
        check(impl.inert_resources.size() == kMaxResources && xseat.no_memory_count == 1,
              "inert resources fill up to kMaxResources");
        xseat.get_pointer(&xseat, 999);
        check(impl.inert_resources.size() == kMaxResources && xseat.no_memory_count == 2,
              "inert resources capped at kMaxResources");

        // Normal clients can still allocate child resources despite inert cap.
        Impl::bind_seat(&normal_a, &impl, 9, 3);
        auto& nseat = *impl.seats.back()->wl;
        nseat.get_pointer(&nseat, 1000);
        nseat.get_keyboard(&nseat, 1001);
        nseat.get_touch(&nseat, 1002);
        check(impl.pointers.size() == 1 && impl.keyboards.size() == 1 && impl.touches.size() == 1,
              "inert cap does not starve active child resource budgets");

        while (impl.seats.size() < kMaxResources) Impl::bind_seat(&normal_a, &impl, 9, 2000 + static_cast<std::uint32_t>(impl.seats.size()));
        Impl::bind_seat(&xw_1, &impl, 9, 9999);
        check(impl.seats.size() == kMaxResources && g_client_no_memory == 2,
              "seat list capped at kMaxResources");
    }

    std::cout << "xwayland inert seat tests passed (prod=" << kProduction
              << ", ns=" << CUA_HYPRLAND_XWAYLAND_NAMESPACE_API << ")\n";
    return 0;
#endif
}
'''


def extract_regex(source, pattern, label):
    match = re.search(pattern, source, re.M | re.S)
    if not match:
        raise AssertionError(f'production snippet not found: {label}')
    return match.group()


def method(source, name):
    return extract_regex(source, r'^    \S[^\n]*\b' + name + r'\(.*?^    }', f'method {name}')


def production_fixture(source):
    guard = extract_regex(
        source,
        r'^#ifndef NO_XWAYLAND\n#ifndef CUA_HYPRLAND_XWAYLAND_NAMESPACE_API\n#error [^\n]+\n#endif\n#endif$',
        'CUA_HYPRLAND_XWAYLAND_NAMESPACE_API guard',
    )
    is_xw = extract_regex(source, r'^bool is_xwayland_client\(.*?^}', 'is_xwayland_client')
    seat_struct = extract_regex(source, r'^    struct Seat \{[^\n]+};$', 'struct Seat')
    inert_structs = extract_regex(
        source,
        r'^    struct InertResource \{[^\n]+};\n    template <class T> struct InertHolder : InertResource \{[^\n]+};$',
        'InertResource/InertHolder',
    )
    methods = '\n'.join(method(source, name) for name in (
        'sync_key_repeat', 'retire', 'bind_seat', 'add_inert_resource',
        'add_pointer', 'add_keyboard', 'add_touch', 'pointer_enter', 'keyboard_enter',
    ))
    step_body = method(source, 'step')
    prune_lines = [line.strip() for line in step_body.splitlines()
                   if 'std::erase_if(' in line and 'clients' not in line]
    if len(prune_lines) != 5:
        raise AssertionError(f'expected 5 resource prune lines in step(), found {len(prune_lines)}')
    return (
        FIXTURE
        .replace('// PRODUCTION_XWAYLAND_GUARD', guard)
        .replace('// PRODUCTION_IS_XWAYLAND', is_xw)
        .replace('// PRODUCTION_SEAT_STRUCT', seat_struct.strip())
        .replace('// PRODUCTION_INERT_STRUCTS', inert_structs.strip())
        .replace('// PRODUCTION_METHODS', methods)
        .replace('// PRODUCTION_PRUNE', '\n        '.join(prune_lines))
    )


class XWaylandInertSeatTest(unittest.TestCase):
    def test_production_wiring_and_behavior(self):
        source = (ROOT / 'src/input_experiment.cpp').read_text()
        self.assertIn(
            '#ifndef NO_XWAYLAND\n#include <src/xwayland/XWayland.hpp>\n#endif',
            source,
        )
        self.assertIn(
            'wl_global_create(compositor()->m_wlDisplay, &wl_seat_interface, 9, this, bind_seat)',
            method(source, 'start'),
        )
        dtor = extract_regex(source, r'^    ~Impl\(\) \{.*?^    }', '~Impl')
        self.assertIn('inert_resources.clear(); seats.clear();', dtor)
        step_body = method(source, 'step')
        self.assertLess(step_body.index('inert_resources'), step_body.index('seats'))
        self.assertIn('peer->seats', method(source, 'unique_primary_seat'))

        compiler = shlex.split(os.environ.get('CXX', '')) or [
            shutil.which('clang++-18') or shutil.which('clang++') or 'c++'
        ]
        fixture_code = production_fixture(source)
        configs = [
            ('prod_legacy', ['-DCUA_TEST_PRODUCTION=1', '-DCUA_HYPRLAND_XWAYLAND_NAMESPACE_API=0']),
            ('test_namespace', ['-DCUA_TEST_PRODUCTION=0', '-DCUA_HYPRLAND_XWAYLAND_NAMESPACE_API=1']),
            ('prod_no_xwayland', ['-DCUA_TEST_PRODUCTION=1', '-DNO_XWAYLAND']),
            ('test_no_xwayland', ['-DCUA_TEST_PRODUCTION=0', '-DNO_XWAYLAND', '-DCUA_HYPRLAND_XWAYLAND_NAMESPACE_API=0']),
        ]
        with tempfile.TemporaryDirectory(prefix='cua-xwayland-inert-seat-') as directory:
            cpp = Path(directory) / 'fixture.cpp'
            cpp.write_text(fixture_code)
            for label, defines in configs:
                with self.subTest(config=label):
                    binary = Path(directory) / f'fixture_{label}'
                    build = subprocess.run(
                        [*compiler, '-std=c++20', '-Wall', '-Wextra', '-Wpedantic', '-Werror',
                         *defines, str(cpp), '-o', str(binary)],
                        capture_output=True, text=True, timeout=120,
                    )
                    self.assertEqual(build.returncode, 0, build.stdout + build.stderr)
                    result = subprocess.run([str(binary)], capture_output=True, text=True, timeout=30)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

            # Missing API macro without NO_XWAYLAND must fail compilation.
            missing = subprocess.run(
                [*compiler, '-std=c++20', '-fsyntax-only', '-DCUA_TEST_PRODUCTION=1', str(cpp)],
                capture_output=True, text=True, timeout=120,
            )
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn('CUA_HYPRLAND_XWAYLAND_NAMESPACE_API', missing.stderr)


if __name__ == '__main__':
    unittest.main()
