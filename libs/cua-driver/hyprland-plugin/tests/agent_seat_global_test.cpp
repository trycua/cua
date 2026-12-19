#include "agent_seat_global.hpp"

#include <array>
#include <cstdlib>
#include <iostream>
#include <string>
#include <vector>

namespace {
using cua::hyprland::AgentSeatGlobal;
using Clock = AgentSeatGlobal::Clock;

void check(bool condition, const char* message) {
    if (!condition) {
        std::cerr << "FAIL: " << message << '\n';
        std::exit(1);
    }
}

// Stand-in wl_global names; the policy never dereferences them.
std::array<char, 8> names{};
struct Log {
    unsigned next = 0;
    bool refuse = false;
    std::vector<std::string> events;
    std::vector<wl_global*> live;
    AgentSeatGlobal::Operations operations() {
        return {
            .create = [this]() -> wl_global* {
                if (refuse) return nullptr;
                auto* global = reinterpret_cast<wl_global*>(&names[next++]);
                events.push_back("create");
                live.push_back(global);
                return global;
            },
            .withdrawing = [this] { events.push_back("withdrawing"); },
            .remove = [this](wl_global*) { events.push_back("remove"); },
            .destroy = [this](wl_global* global) {
                events.push_back("destroy");
                std::erase(live, global);
            },
        };
    }
};
}

int main() {
    const auto start = Clock::now();
    const auto at = [&](auto offset) { return start + offset; };
    using std::chrono::milliseconds;

    {
        // #7620: a lane nobody claimed advertises no seat to any client.
        Log log;
        AgentSeatGlobal seat(log.operations());
        seat.update(false, at(milliseconds(0)));
        seat.update(false, at(std::chrono::seconds(60)));
        check(!seat.advertised() && log.events.empty(), "idle lane never advertises a seat");

        // CLAIM advertises it; activity keeps it; repeated CLAIM reuses it.
        check(seat.advertise(at(milliseconds(0))) && seat.advertised(), "claim advertises the seat");
        check(seat.advertise(at(milliseconds(10))) && log.events == std::vector<std::string>{"create"},
              "a repeated claim keeps the same global");
        seat.update(true, at(std::chrono::seconds(30)));
        check(seat.advertised(), "a lane in use keeps its seat");

        // Once idle, the seat stays for the grace period, then is withdrawn,
        // retiring focus first.
        const auto idle = at(std::chrono::seconds(31));
        seat.update(false, idle);
        seat.update(false, idle + AgentSeatGlobal::idle_grace - milliseconds(1));
        check(seat.advertised(), "a reconnect within the grace keeps the bound seat");
        seat.update(false, idle + AgentSeatGlobal::idle_grace);
        check(!seat.advertised(), "an idle lane withdraws its seat");
        check((log.events == std::vector<std::string>{"create", "withdrawing", "remove"}),
              "withdrawal retires focus, then removes the global");
        check(seat.removed_pending() == 1 && log.live.size() == 1, "a removed global stays bindable");

        // libwayland: destroy only after clients have had time to see the removal.
        const auto removed = idle + AgentSeatGlobal::idle_grace;
        seat.update(false, removed + AgentSeatGlobal::destroy_delay - milliseconds(1));
        check(log.live.size() == 1, "removed global outlives the removal round trip");
        seat.update(false, removed + AgentSeatGlobal::destroy_delay);
        check(log.live.empty() && seat.removed_pending() == 0, "removed global is destroyed after the delay");

        // The next session advertises a fresh global.
        check(seat.advertise(removed + std::chrono::seconds(10)) && log.live.size() == 1 &&
                  log.events.back() == "create",
              "a later claim advertises a new seat");
    }
    {
        // Use within the grace cancels the pending withdrawal.
        Log log;
        AgentSeatGlobal seat(log.operations());
        check(seat.advertise(at(milliseconds(0))), "claim");
        seat.update(false, at(milliseconds(100)));
        seat.update(true, at(milliseconds(1000)));
        seat.update(false, at(milliseconds(1100)));
        seat.update(false, at(milliseconds(1100) + AgentSeatGlobal::idle_grace - milliseconds(1)));
        check(seat.advertised(), "renewed use restarts the idle grace");
    }
    {
        // A compositor refusal is reported so CLAIM can refuse.
        Log log;
        log.refuse = true;
        AgentSeatGlobal seat(log.operations());
        check(!seat.advertise(at(milliseconds(0))) && !seat.advertised(), "refused global is reported");
        log.refuse = false;
        check(seat.advertise(at(milliseconds(1))), "a later claim may advertise");
    }
    {
        // Unload removes the global for good and never advertises again;
        // destruction frees every global still owned.
        Log log;
        {
            AgentSeatGlobal seat(log.operations());
            check(seat.advertise(at(milliseconds(0))), "claim");
            seat.update(false, at(milliseconds(1)));
            seat.update(false, at(milliseconds(1) + AgentSeatGlobal::idle_grace));
            check(seat.advertise(at(std::chrono::seconds(3))), "second session");
            seat.retire();
            check(!seat.advertised() && log.events.back() == "remove", "retire removes the live global");
            check(!seat.advertise(at(std::chrono::seconds(4))), "retired lane refuses to advertise");
            seat.update(false, at(std::chrono::seconds(60)));
            check(log.live.size() == 1, "retired global is not destroyed while the module lives");
        }
        check(log.live.empty(), "destruction frees every owned global");
    }
    std::cout << "agent seat global tests passed\n";
}
