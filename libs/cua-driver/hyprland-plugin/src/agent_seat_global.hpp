#pragma once

#include <chrono>
#include <cstddef>
#include <functional>
#include <optional>
#include <utility>
#include <vector>

struct wl_global;

namespace cua::hyprland {

// An agent seat's wl_seat global exists only while its lane is in use. Apps
// outside an agent session then see only the user's seat; toolkits that take
// the most recently announced seat as their pointer or keyboard (GTK 3's legacy
// client pointer, single-seat clients) keep the user's seat (#4257, #7620).
//
// A lane is in use from CLAIM until its reservation, lease, and drag are gone
// for idle_grace, so a Driver that reconnects at once keeps the global its
// target already bound. A removed global stays bindable for destroy_delay:
// libwayland reports a fatal error to a client that binds a destroyed name it
// has not yet seen removed.
class AgentSeatGlobal {
  public:
    using Clock = std::chrono::steady_clock;
    static constexpr auto idle_grace = std::chrono::seconds(2);
    static constexpr auto destroy_delay = std::chrono::seconds(5);

    struct Operations {
        std::function<wl_global*()> create;
        // Called just before a live global is withdrawn.
        std::function<void()> withdrawing;
        std::function<void(wl_global*)> remove;
        std::function<void(wl_global*)> destroy;
    };

    explicit AgentSeatGlobal(Operations operations) : operations_(std::move(operations)) {}
    AgentSeatGlobal(const AgentSeatGlobal&) = delete;
    AgentSeatGlobal& operator=(const AgentSeatGlobal&) = delete;
    ~AgentSeatGlobal() { destroy_all(); }

    // Advertise the lane's seat now. False when the compositor refused it or
    // the lane is retired; the caller must then refuse the claim.
    bool advertise(Clock::time_point now) {
        if (retired_) return false;
        idle_since_.reset();
        if (!current_) current_ = operations_.create();
        collect(now);
        return current_ != nullptr;
    }

    // Periodic reconciliation with the lane's activity.
    void update(bool in_use, Clock::time_point now) {
        if (in_use && current_) idle_since_.reset();
        else if (current_ && !retired_) {
            if (!idle_since_) idle_since_ = now;
            else if (now - *idle_since_ >= idle_grace) withdraw(now);
        }
        collect(now);
    }

    // Plugin unload: remove the global permanently. Never destroyed while
    // the module lives, matching the inert resources it leaves behind.
    void retire() {
        retired_ = true;
        idle_since_.reset();
        if (current_) operations_.remove(current_);
        retired_global_ = std::exchange(current_, nullptr);
    }

    bool advertised() const { return current_ != nullptr; }
    std::size_t removed_pending() const { return removed_.size(); }

  private:
    void withdraw(Clock::time_point now) {
        if (operations_.withdrawing) operations_.withdrawing();
        operations_.remove(current_);
        removed_.emplace_back(current_, now);
        current_ = nullptr;
        idle_since_.reset();
    }
    void collect(Clock::time_point now) {
        std::erase_if(removed_, [&](const auto& entry) {
            if (now - entry.second < destroy_delay) return false;
            operations_.destroy(entry.first);
            return true;
        });
    }
    void destroy_all() {
        for (const auto& entry : removed_) operations_.destroy(entry.first);
        removed_.clear();
        if (current_) operations_.destroy(current_);
        if (retired_global_) operations_.destroy(retired_global_);
        current_ = retired_global_ = nullptr;
    }

    Operations operations_;
    wl_global* current_ = nullptr;
    wl_global* retired_global_ = nullptr;
    std::optional<Clock::time_point> idle_since_;
    std::vector<std::pair<wl_global*, Clock::time_point>> removed_;
    bool retired_ = false;
};

} // namespace cua::hyprland
