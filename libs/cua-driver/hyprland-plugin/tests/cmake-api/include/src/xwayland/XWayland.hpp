#pragma once

#if __cplusplus <= 202302L
#error The XWayland API probe must compile in C++26 mode
#endif
#ifndef CUA_PROBE_FLAG
#error The XWayland API probe must propagate pkg-config flags
#endif
#ifdef NO_XWAYLAND
#error The XWayland header must not be probed when NO_XWAYLAND is defined
#endif

#include <memory>

struct wl_client;

#if defined(CUA_PROBE_xwayland_namespace)
namespace XWayland {
struct CXWaylandServer {
    wl_client* m_xwaylandClient = nullptr;
};
struct CXWayland {
    std::unique_ptr<CXWaylandServer> m_server;
};
std::unique_ptr<CXWayland>& xwayland();
}
#elif defined(CUA_PROBE_xwayland_legacy)
struct CXWaylandServer {
    wl_client* m_xwaylandClient = nullptr;
};
struct CXWayland {
    std::unique_ptr<CXWaylandServer> m_server;
};
extern std::unique_ptr<CXWayland> g_pXWayland;
#elif defined(CUA_PROBE_xwayland_missing_member)
struct CXWayland {};
extern std::unique_ptr<CXWayland> g_pXWayland;
#endif
