#pragma once

#include <memory>

namespace Layout {
struct CLayoutManager {};
#if defined(CUA_PROBE_manager_namespace)
std::unique_ptr<CLayoutManager>& mgr();
#endif
}
#if defined(CUA_PROBE_manager_legacy)
extern std::unique_ptr<Layout::CLayoutManager> g_layoutManager;
#endif
