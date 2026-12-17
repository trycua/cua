#pragma once

#include <memory>

namespace Seat {
struct CSeatManager {};
#if defined(CUA_PROBE_manager_namespace)
std::unique_ptr<CSeatManager>& mgr();
#endif
}
