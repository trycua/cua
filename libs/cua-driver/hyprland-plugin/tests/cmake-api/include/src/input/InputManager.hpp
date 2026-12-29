#pragma once

#include <memory>
#include <vector>

namespace Input {
struct CInputManager {
#if defined(CUA_PROBE_window_backend)
    std::vector<int> m_exclusiveKeyboardLSes;
#endif
};
std::unique_ptr<CInputManager>& mgr();
}
