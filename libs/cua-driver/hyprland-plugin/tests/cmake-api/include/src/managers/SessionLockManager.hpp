#pragma once

#include <memory>

struct CSessionLockManager {};
#if defined(CUA_PROBE_manager_legacy)
extern std::unique_ptr<CSessionLockManager> g_pSessionLockManager;
#endif
