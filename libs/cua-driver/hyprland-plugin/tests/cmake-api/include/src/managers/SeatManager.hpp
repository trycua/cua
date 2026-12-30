#pragma once

#include <memory>

struct CSeatManager {};
#if defined(CUA_PROBE_manager_legacy)
extern std::unique_ptr<CSeatManager> g_pSeatManager;
#endif
