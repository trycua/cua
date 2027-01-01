// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import CuaSDK
import CuaSpacesFFI
@testable import CuaSpacesMacKit
import Foundation
import Testing

/// Answers each plan only when the test says so, and records what ran.
private final class SlowTeleport: CuaSpacesFFI.Teleport, @unchecked Sendable {
    private let lock = NSLock()
    private var waiting: [String: CheckedContinuation<TeleportPlan, Error>] = [:]
    private var ran: [String] = []

    init() { super.init(noHandle: NoHandle()) }
    required init(unsafeFromHandle handle: UInt64) { fatalError("a fake has no handle") }

    var runs: [String] { lock.withLock { ran } }
    func isPlanning(_ id: String) -> Bool { lock.withLock { waiting[id] != nil } }
    func answer(_ e: TeleportCatalogEntry) {
        lock.withLock { waiting.removeValue(forKey: e.id) }?.resume(returning: TeleportPlan(
            app: e, spaceId: "space", moves: .appOnly, steps: [], consent: [], sensitive: false,
            totalBytes: 1, warnings: [], relayUnsealed: false, json: "{}"))
    }
    override func plan(app: TeleportCatalogEntry, space: CuaSDK.Space, options: TeleportPlanOptions) async throws -> TeleportPlan {
        try await withCheckedThrowingContinuation { c in lock.withLock { waiting[app.id] = c } }
    }
    override func run(plan: TeleportPlan, space: CuaSDK.Space, consent: TeleportConsent,
                      listener: TeleportRunListener?) async throws -> TeleportRunReport {
        lock.withLock { ran.append(plan.app.id) }
        return TeleportRunReport(appId: plan.app.id, installed: [], sent: [], imported: [], skipped: [], launched: true)
    }
}

@Suite("Teleport: the plan approved is the plan that runs") @MainActor
struct TeleportStalePlanTests {
    private func entry(_ id: String) -> TeleportCatalogEntry {
        TeleportCatalogEntry(id: id, name: id, hostPath: "/fixture/\(id).app", hostAppId: nil, version: nil,
                             capability: .installOnly, reason: nil, moves: [.appOnly], providerId: nil,
                             sensitiveGroups: [], installSource: nil, installId: nil, installVersion: nil,
                             launchBin: nil, lastUsedMs: nil, json: "{}")
    }

    private func planning(_ e: TeleportCatalogEntry, _ m: TeleportModel, _ t: SlowTeleport) async -> Task<Void, Never> {
        m.preselect(e)
        let task = Task { await m.plan() }
        for _ in 0..<500 where !t.isPlanning(e.id) { try? await Task.sleep(for: .milliseconds(10)) }
        #expect(t.isPlanning(e.id))
        return task
    }

    /// Two plans overlap: the review waits for the app on screen, and only
    /// that app is sent.
    @Test func anotherAppsPlanIsNeverSent() async {
        let t = SlowTeleport()
        let m = TeleportModel(spaceName: "aurora", teleport: t, space: CuaSDK.Space(noHandle: .init()),
                              sources: PickerFixture.sources())
        let (a, b) = (entry("first"), entry("second"))
        let first = await planning(a, m, t)
        let second = await planning(b, m, t)
        t.answer(a)
        await first.value
        #expect(m.state.step == .planning)
        #expect(m.state.plan == nil)
        t.answer(b)
        await second.value
        #expect(m.state.plan?.app.id == "second")
        await m.confirm()
        #expect(t.runs == ["second"])
    }
}
