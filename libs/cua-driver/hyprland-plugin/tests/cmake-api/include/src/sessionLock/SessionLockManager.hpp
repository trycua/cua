#pragma once

#include <memory>

namespace SessionLock {
struct CSessionLockManager {};
#if defined(CUA_PROBE_manager_namespace)
std::unique_ptr<CSessionLockManager>& mgr();
#endif
}
