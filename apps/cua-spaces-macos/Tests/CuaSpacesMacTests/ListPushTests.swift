// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

@testable import CuaSpacesMacKit
import CuaSDK
import CuaSpacesFFI
import Foundation
import Testing

/// The daemon says when the Space list changed (a Space started or stopped
/// on another computer), and the app reads it again then, instead of at the
/// next poll, once per burst of pushes. (The time budget from a change to
/// the push is the core's, asserted in `cua_spaces::list_watch`; these tests
/// drive the settle window and read gates directly so they stay deterministic
/// when sibling suites hold the main actor.)
@Suite("The list read again when the daemon pushes a change")
@MainActor
struct ListPushTests {
    /// Level-triggered counter awaited on the main actor without wall-clock sleeps.
    @MainActor
    final class CountGate {
        private(set) var count = 0
        private var opened = false
        private var nextId = 0
        private var waiters: [(id: Int, target: Int, continuation: CheckedContinuation<Void, Error>)] = []

        func increment() {
            count += 1
            resumeSatisfied()
        }

        func open() {
            opened = true
            let pending = waiters
            waiters = []
            for waiter in pending { waiter.continuation.resume() }
        }

        func wait(for target: Int) async throws {
            guard !opened, count < target else { return }
            try Task.checkCancellation()
            let id = nextId
            nextId += 1
            try await withTaskCancellationHandler {
                try await withCheckedThrowingContinuation(isolation: #isolation) { continuation in
                    if opened || count >= target {
                        continuation.resume()
                    } else if Task.isCancelled {
                        continuation.resume(throwing: CancellationError())
                    } else {
                        waiters.append((id, target, continuation))
                    }
                }
            } onCancel: {
                Task { @MainActor in self.cancel(id) }
            }
        }

        private func resumeSatisfied() {
            var remaining: [(id: Int, target: Int, continuation: CheckedContinuation<Void, Error>)] = []
            for waiter in waiters {
                if count >= waiter.target {
                    waiter.continuation.resume()
                } else {
                    remaining.append(waiter)
                }
            }
            waiters = remaining
        }

        private func cancel(_ id: Int) {
            guard let index = waiters.firstIndex(where: { $0.id == id }) else { return }
            waiters.remove(at: index).continuation.resume(throwing: CancellationError())
        }
    }

    /// Captures push deliveries and holds `AppModel`'s settle window until released.
    @MainActor
    final class PushHarness {
        let delivered = CountGate()
        let settleEntered = CountGate()
        let settleReleased = CountGate()
        private(set) var settleWindows: [Duration] = []

        func settle(_ duration: Duration) async {
            settleWindows.append(duration)
            let turn = settleEntered.count + 1
            settleEntered.increment()
            try? await settleReleased.wait(for: turn)
        }

        func finish() {
            delivered.open()
            settleEntered.open()
            settleReleased.open()
        }
    }

    func makeModel(_ backend: SpacesBackend) -> (AppModel, PushHarness, URL) {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cua-push-\(UUID().uuidString)")
        let m = AppModel(backend: backend, keyvault: KeyvaultModel(client: nil),
                         onboarding: OnboardingModel(statePath: dir.appendingPathComponent("onboarding.json").path),
                         settingsPath: dir.appendingPathComponent("settings.json").path,
                         telemetry: FixtureTelemetry())
        let harness = PushHarness()
        // In-memory fixture reads never hang; avoid firing a wall-clock timeout
        // if another suite blocks the main actor across a read.
        m.listDeadline = { _, _ in }
        m.onListPush = { harness.delivered.increment() }
        m.listPushSettle = { await harness.settle($0) }
        return (m, harness, dir)
    }

    func remoteRow() -> AppSpaceRow {
        var row = FixtureSpacesBackend.sample[0]
        row.id = "relay:0000000000000abc"
        row.name = "on another computer"
        return row
    }

    @Test(.timeLimit(.minutes(2))) func aPushedChangeShowsWithoutAPoll() async throws {
        let backend = FixtureSpacesBackend(rows: FixtureSpacesBackend.sample)
        let (m, harness, dir) = makeModel(backend)
        defer {
            harness.finish()
            try? FileManager.default.removeItem(at: dir)
        }
        await m.refresh()
        await m.startListWatch()
        let before = m.spaces.count
        // A Space starts on another computer: it is in the next read.
        backend.fixtureRows.append(remoteRow())
        // No poll runs here: only the push can bring it in.
        backend.pushListChanged()
        try await harness.settleEntered.wait(for: 1)
        let read = try #require(m.listPushRead)
        #expect(harness.settleWindows == [.milliseconds(AppModel.listPushSettleMs)])
        harness.settleReleased.increment()
        await read.value
        #expect(m.listPushRead == nil)
        #expect(m.spaces.count == before + 1)
    }

    @Test(.timeLimit(.minutes(2))) func aBurstOfPushesReadsTheListOnceOrTwice() async throws {
        let backend = FixtureSpacesBackend(rows: FixtureSpacesBackend.sample)
        let (m, harness, dir) = makeModel(backend)
        defer {
            harness.finish()
            try? FileManager.default.removeItem(at: dir)
        }
        await m.refresh()
        await m.startListWatch()
        let reads = backend.fixtureListReads
        for _ in 0..<50 { backend.pushListChanged() }
        // Hold the settle window until every push in the burst is delivered on
        // the main actor, then release it and wait for the read task to finish.
        try await harness.delivered.wait(for: 50)
        try await harness.settleEntered.wait(for: 1)
        #expect(backend.fixtureListReads == reads, "no read before the settle window closes")
        let read = try #require(m.listPushRead)
        harness.settleReleased.increment()
        await read.value
        #expect(m.listPushRead == nil)
        #expect(harness.settleWindows == [.milliseconds(AppModel.listPushSettleMs)])
        let extra = backend.fixtureListReads - reads
        #expect(extra == 1, "\(extra) reads for one burst")
    }

    @Test(.timeLimit(.minutes(2))) func aBurstDuringAReadReadsOnceMore() async throws {
        let backend = FixtureSpacesBackend(rows: FixtureSpacesBackend.sample)
        let (m, harness, dir) = makeModel(backend)
        let readEntered = CountGate()
        let readReleased = CountGate()
        defer {
            readEntered.open()
            readReleased.open()
            harness.finish()
            try? FileManager.default.removeItem(at: dir)
        }
        await m.refresh()
        await m.startListWatch()
        let reads = backend.fixtureListReads
        let before = m.spaces.count
        backend.onListRead = { count in
            guard count == reads + 1 else { return }
            readEntered.increment()
            try? await readReleased.wait(for: 1)
        }
        backend.pushListChanged()
        try await harness.settleEntered.wait(for: 1)
        let read = try #require(m.listPushRead)
        harness.settleReleased.increment()
        try await readEntered.wait(for: 1)
        // Pushes arriving while the first read is in flight collapse into one
        // immediate follow-up read that picks up the new row.
        backend.fixtureRows.append(remoteRow())
        for _ in 0..<10 { backend.pushListChanged() }
        try await harness.delivered.wait(for: 11)
        #expect(backend.fixtureListReads == reads + 1)
        readReleased.increment()
        await read.value
        #expect(m.listPushRead == nil)
        #expect(harness.settleWindows == [.milliseconds(AppModel.listPushSettleMs)])
        #expect(backend.fixtureListReads - reads == 2)
        #expect(m.spaces.count == before + 1)
    }
}
