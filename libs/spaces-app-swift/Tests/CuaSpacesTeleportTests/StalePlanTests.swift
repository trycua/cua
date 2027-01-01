// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import Cua
import CuaSpacesFFI
import Foundation
import Testing
@testable import CuaSpacesTeleport

/// Answers each plan only when the test says so.
@MainActor private final class SlowPlanHost: TeleportAppHost {
    private var waiting: [String: CheckedContinuation<TeleportPlan, Error>] = [:]
    private var running: CheckedContinuation<TeleportRunReport, Error>?
    private var report: (@Sendable (TeleportRunEvent) -> Void)?
    var isRunning: Bool { running != nil }
    func progress() {
        report?(TeleportRunEvent(step: 0, steps: 1, kind: "install", phase: "started", detail: "late",
                                 doneBytes: 0, totalBytes: 0))
    }
    func finish(_ result: Result<TeleportRunReport, Error>) {
        running?.resume(with: result)
        running = nil
    }
    func isPlanning(_ id: String) -> Bool { waiting[id] != nil }
    func answer(_ e: TeleportCatalogEntry, _ error: Error? = nil) {
        guard let c = waiting.removeValue(forKey: e.id) else { return }
        if let error { c.resume(throwing: error) } else { c.resume(returning: fixturePlan(e, sensitive: false)) }
    }
    func plan(_ entry: TeleportCatalogEntry, _ options: TeleportPlanOptions) async throws -> TeleportPlan {
        try await withCheckedThrowingContinuation { waiting[entry.id] = $0 }
    }
    func catalog() async throws -> [TeleportCatalogEntry] { [vscode, firefox] }
    func run(_ plan: TeleportPlan, consent: TeleportConsent,
             onEvent: @escaping @Sendable (TeleportRunEvent) -> Void) async throws -> TeleportRunReport {
        report = onEvent
        return try await withCheckedThrowingContinuation { running = $0 }
    }
    nonisolated func icon(_ entry: TeleportCatalogEntry) -> Data? { nil }
    nonisolated func entry(forDroppedPath path: String) throws -> TeleportCatalogEntry { throw CocoaError(.fileNoSuchFile) }
    nonisolated func parseDrop(_ items: [String]) -> TeleportDrop {
        TeleportDrop(kind: "empty", apps: [], files: [], urls: [], ignored: [])
    }
}

@Suite @MainActor struct StalePlanTests {
    private func planning(_ e: TeleportCatalogEntry, _ m: TeleportPickerModel, _ host: SlowPlanHost) async -> Task<Void, Never> {
        m.preselect(e)
        let task = Task { await m.makePlan() }
        for _ in 0..<500 where !host.isPlanning(e.id) { try? await Task.sleep(for: .milliseconds(10)) }
        #expect(host.isPlanning(e.id))
        return task
    }

    /// The first app's late plan never becomes what the user approves for
    /// the second.
    @Test func anotherAppsLatePlanIsNotReviewed() async {
        let host = SlowPlanHost()
        let m = TeleportPickerModel(host: host, spaceName: "Dev")
        let first = await planning(vscode, m, host)
        let second = await planning(firefox, m, host)
        host.answer(vscode)
        await first.value
        #expect(m.step == .planning && m.plan == nil)
        host.answer(firefox)
        await second.value
        #expect(m.step == .consent && m.plan?.app.id == "firefox")
    }

    @Test func anotherAppsLateFailureIsNotShown() async {
        let host = SlowPlanHost()
        let m = TeleportPickerModel(host: host, spaceName: "Dev")
        let first = await planning(vscode, m, host)
        let second = await planning(firefox, m, host)
        host.answer(vscode, CocoaError(.fileReadNoPermission))
        await first.value
        #expect(m.step == .planning && m.error == nil)
        host.answer(firefox)
        await second.value
        #expect(m.step == .consent)
    }

    private func running(_ e: TeleportCatalogEntry, _ m: TeleportPickerModel, _ host: SlowPlanHost) async -> Task<Void, Never> {
        let plan = await planning(e, m, host)
        host.answer(e)
        await plan.value
        let task = Task { await m.confirm() }
        for _ in 0..<500 where !host.isRunning { try? await Task.sleep(for: .milliseconds(10)) }
        #expect(host.isRunning && m.step == .running)
        return task
    }

    /// An app dropped while another teleports: how the first one ended is
    /// never shown as the second's result.
    @Test(arguments: [true, false]) func anotherAppsLateRunIsNotShown(_ succeeds: Bool) async {
        let host = SlowPlanHost()
        let m = TeleportPickerModel(host: host, spaceName: "Dev")
        let first = await running(vscode, m, host)
        m.preselect(firefox)
        #expect(m.step == .options)
        host.progress()
        host.finish(succeeds
            ? .success(TeleportRunReport(appId: "vscode", installed: [], sent: [], imported: [], skipped: [], launched: true))
            : .failure(CocoaError(.fileReadNoPermission)))
        await first.value
        #expect(m.step == .options && m.entry?.id == "firefox")
        #expect(m.report == nil && m.error == nil && m.events.isEmpty)
    }
}
