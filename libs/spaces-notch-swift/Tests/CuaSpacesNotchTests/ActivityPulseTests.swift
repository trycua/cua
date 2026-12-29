// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

@testable import CuaSpacesNotchUI
import Testing

@Suite("Notch activity pulse")
struct ActivityPulseTests {
    @Test func pulseIsFiniteAndDisabledUnderReduceMotion() {
        #expect(NotchActivityPulse.cycles(reduceMotion: false) == NotchActivityPulse.cycleCount)
        #expect(NotchActivityPulse.cycleCount > 0)
        #expect(NotchActivityPulse.halfCycleSeconds > 0)
        #expect(NotchActivityPulse.cycles(reduceMotion: true) == 0)
    }

    @Test func restingOpacityIsFullAndDimmedOpacityMatchesPulse() {
        #expect(NotchActivityPulse.opacity(dimmed: false) == 1)
        #expect(NotchActivityPulse.opacity(dimmed: true) == NotchActivityPulse.dimmedOpacity)
        #expect(NotchActivityPulse.dimmedOpacity > 0 && NotchActivityPulse.dimmedOpacity < 1)
    }
}
