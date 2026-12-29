// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import CuaSDK
import CuaSpacesFFI
import CuaSpacesStreaming
@testable import CuaSpacesMacKit
import Foundation
import Testing

/// A deadline that never fires on wall-clock time, so in-memory fixture reads
/// do not expire when a sibling suite holds the main actor.
let neverDeadline: DeadlineScheduler = { _, _ in }

@MainActor
extension AppModel {
    /// Replaces every wall-clock operation deadline on this model and its
    /// child models for deterministic in-memory tests.
    @discardableResult
    func withTestDeadline(_ deadline: @escaping DeadlineScheduler = neverDeadline) -> Self {
        listDeadline = deadline
        createDeadline = deadline
        healthDeadline = deadline
        cloud.refreshDeadline = deadline
        elastic.refreshDeadline = deadline
        return self
    }
}

@MainActor
extension CloudModel {
    /// Replaces the `cloud_status` refresh deadline for deterministic tests.
    @discardableResult
    func withTestDeadline(_ deadline: @escaping DeadlineScheduler = neverDeadline) -> Self {
        refreshDeadline = deadline
        return self
    }
}

@MainActor
extension ElasticModel {
    /// Replaces the elastic pool refresh deadline for deterministic tests.
    @discardableResult
    func withTestDeadline(_ deadline: @escaping DeadlineScheduler = neverDeadline) -> Self {
        refreshDeadline = deadline
        return self
    }
}

/// Deterministic coverage of injected `DeadlineScheduler` timeout hooks on
/// `AppModel`, `CloudModel`, and `ElasticModel`, fired manually without
/// wall-clock sleeps.
@MainActor
@Suite("Model deadlines")
struct ModelDeadlineTests {
    /// Records scheduled deadlines and fires the first pending entry for a
    /// requested duration on demand, notifying a main-actor gate on each add.
    final class DeadlineSpy: @unchecked Sendable {
        private let lock = NSLock()
        private var entries: [(seconds: Double, fire: @Sendable () -> Void)] = []
        private var history: [Double] = []
        private let onSchedule: @Sendable (Double) -> Void

        init(onSchedule: @escaping @Sendable (Double) -> Void = { _ in }) {
            self.onSchedule = onSchedule
        }

        var schedule: DeadlineScheduler {
            { [self] seconds, fire in
                lock.withLock {
                    history.append(seconds)
                    entries.append((seconds, fire))
                }
                onSchedule(seconds)
            }
        }

        var recorded: [Double] { lock.withLock { history } }

        func fireFirst(seconds: Double) -> Bool {
            let fire: (@Sendable () -> Void)? = lock.withLock {
                guard let index = entries.firstIndex(where: { $0.seconds == seconds }) else { return nil }
                return entries.remove(at: index).fire
            }
            guard let fire else { return false }
            fire()
            return true
        }
    }

    /// Minimal backend whose `create()` suspends without reporting progress so
    /// tests can fire `createDeadline` deterministically before acceptance.
    final class HungCreateBackend: SpacesBackend, @unchecked Sendable {
        private let lock = NSLock()
        private var attempts = 0
        private var released = false
        private var waiting: [CheckedContinuation<String, Error>] = []
        private let onAttempt: @Sendable (Int) -> Void

        init(onAttempt: @escaping @Sendable (Int) -> Void) {
            self.onAttempt = onAttempt
        }

        var attemptCount: Int { lock.withLock { attempts } }

        func releaseAll() {
            let pending = lock.withLock {
                released = true
                let copy = waiting
                waiting = []
                return copy
            }
            for continuation in pending { continuation.resume(throwing: CancellationError()) }
        }

        func rows() async throws -> [AppSpaceRow] { [] }
        func create(_ args: AppCreateSpaceArgs, createId: String,
                    progress: @escaping @Sendable (SpaceCreateProgress) -> Void) async throws -> String {
            try await withCheckedThrowingContinuation { continuation in
                let (count, closed): (Int, Bool) = lock.withLock {
                    attempts += 1
                    if released { return (attempts, true) }
                    waiting.append(continuation)
                    return (attempts, false)
                }
                if closed {
                    continuation.resume(throwing: CancellationError())
                }
                onAttempt(count)
            }
        }
        func cancelCreate(createId: String) async throws {}
        func add(url: String, token: String?, name: String?) async throws {}
        func remove(id: String, removeOnly: Bool) async throws {}
        func setPower(id: String, on: Bool) async throws {}
        func streamProvider(id: String) async throws -> SpaceStreamSourceProviding {
            try await FixtureSpacesBackend().streamProvider(id: id)
        }
        func localBackends() async -> [String]? { nil }
        func localStorage() async -> LocalStorage? { nil }
        func teleportContext(id: String) async throws -> (CuaSpacesFFI.Teleport, CuaSDK.Space)? { nil }
        func teleportHandle() -> CuaSpacesFFI.Teleport? { nil }
        func sendFiles(id: String, paths: [String]) async throws -> [AppSentFileInfo] { [] }
        func agentRuns(id: String) async throws -> [AppSpaceAgentRun] { [] }
    }

    /// Scripted cloud tool runner whose calls wait on explicit continuations.
    final class ScriptedCloudTools: CloudToolRunning, @unchecked Sendable {
        private let lock = NSLock()
        private var queued: [(tool: String, continuation: CheckedContinuation<Any, Error>)] = []
        private var callCount = 0
        private var released = false
        private let onCall: @Sendable (Int) -> Void

        init(onCall: @escaping @Sendable (Int) -> Void = { _ in }) {
            self.onCall = onCall
        }

        func cloudTool(_ tool: String, _ args: [String: Any]) async throws -> Any {
            try await withCheckedThrowingContinuation { continuation in
                let (count, closed): (Int, Bool) = lock.withLock {
                    callCount += 1
                    if released { return (callCount, true) }
                    queued.append((tool, continuation))
                    return (callCount, false)
                }
                if closed {
                    continuation.resume(throwing: CancellationError())
                }
                onCall(count)
            }
        }

        func resolve(at index: Int = 0, with result: Result<Any, Error>) -> Bool {
            let entry: (tool: String, continuation: CheckedContinuation<Any, Error>)? = lock.withLock {
                guard index < queued.count else { return nil }
                return queued.remove(at: index)
            }
            guard let entry else { return false }
            entry.continuation.resume(with: result)
            return true
        }

        func resolve(tool: String, with result: Result<Any, Error>) -> Bool {
            let entry: (tool: String, continuation: CheckedContinuation<Any, Error>)? = lock.withLock {
                guard let index = queued.firstIndex(where: { $0.tool == tool }) else { return nil }
                return queued.remove(at: index)
            }
            guard let entry else { return false }
            entry.continuation.resume(with: result)
            return true
        }

        func resolveAll(with result: Result<Any, Error>) {
            let pending = lock.withLock {
                released = true
                let copy = queued
                queued = []
                return copy
            }
            for entry in pending { entry.continuation.resume(with: result) }
        }
    }

    @Test(.timeLimit(.minutes(2)))
    func listRefreshTimeoutLeavesStateUnchangedAndSharesInFlightRead() async throws {
        let backend = FixtureSpacesBackend(rows: FixtureSpacesBackend.sample)
        let readEntered = ListPushTests.CountGate()
        let readReleased = ListPushTests.CountGate()
        let scheduled = ListPushTests.CountGate()
        let spy = DeadlineSpy { _ in Task { @MainActor in scheduled.increment() } }
        backend.onListRead = { _ in
            readEntered.increment()
            try? await readReleased.wait(for: 1)
        }
        defer {
            readEntered.open()
            readReleased.open()
            scheduled.open()
        }
        let model = ViewModelTests().makeModel(backend)
        model.listDeadline = spy.schedule

        let first = Task { @MainActor in await model.refresh() }
        try await readEntered.wait(for: 1)
        try await scheduled.wait(for: 2)
        #expect(Set(spy.recorded) == [model.listTimeout, model.hostTimeout])
        #expect(spy.fireFirst(seconds: model.listTimeout))
        await first.value

        // A timed-out refresh leaves roster state unchanged and keeps the read in flight.
        #expect(!model.loaded)
        #expect(model.rosterError == nil)
        #expect(model.spaces.isEmpty)
        #expect(backend.fixtureListReads == 1)

        // The next refresh joins the same in-flight read and applies it when released.
        let second = Task { @MainActor in await model.refresh() }
        readReleased.increment()
        await second.value
        #expect(model.loaded)
        #expect(model.rosterError == nil)
        #expect(backend.fixtureListReads == 1)
        #expect(model.spaces.contains { $0.id == "local:aurora" })
    }

    @Test(.timeLimit(.minutes(2)))
    func createTimeoutThrowsCreateNotAcceptedBeforeProgress() async throws {
        let attempts = ListPushTests.CountGate()
        let acceptScheduled = ListPushTests.CountGate()
        let acceptTimeout: Double = 12
        let spy = DeadlineSpy { seconds in
            if seconds == acceptTimeout {
                Task { @MainActor in acceptScheduled.increment() }
            }
        }
        let backend = HungCreateBackend { _ in Task { @MainActor in attempts.increment() } }
        defer {
            backend.releaseAll()
            attempts.open()
            acceptScheduled.open()
        }
        let model = ViewModelTests().makeModel(backend)
        model.createAcceptTimeout = acceptTimeout
        model.createDeadline = spy.schedule
        let args = AppCreateSpaceArgs(image: "ghcr.io/trycua/linux:24.04", on: "local", kind: .container,
                                      runtime: .auto, name: "hung", cpus: nil, memoryMb: nil, diskGb: nil,
                                      spacesd: true, gpu: nil)

        let create = Task { @MainActor in
            do {
                _ = try await model.runCreate(args, os: .linux, pendingId: "pending:hung")
                return false
            } catch is AppModel.CreateNotAccepted {
                return true
            } catch {
                return false
            }
        }

        // First attempt times out before acceptance and retries once.
        try await attempts.wait(for: 1)
        try await acceptScheduled.wait(for: 1)
        #expect(spy.fireFirst(seconds: acceptTimeout))

        // Second attempt times out before acceptance and surfaces CreateNotAccepted.
        try await attempts.wait(for: 2)
        try await acceptScheduled.wait(for: 2)
        #expect(spy.fireFirst(seconds: acceptTimeout))

        #expect(await create.value)
        #expect(backend.attemptCount == 2)
        #expect(spy.recorded.filter { $0 == acceptTimeout }.count == 2)
    }

    @Test(.timeLimit(.minutes(2)))
    func cloudRefreshTimeoutPreservesStatusAndRejectsStaleReads() async throws {
        let calls = ListPushTests.CountGate()
        let scheduled = ListPushTests.CountGate()
        let tools = ScriptedCloudTools { _ in Task { @MainActor in calls.increment() } }
        let spy = DeadlineSpy { _ in Task { @MainActor in scheduled.increment() } }
        defer {
            tools.resolveAll(with: .failure(CancellationError()))
            calls.open()
            scheduled.open()
        }
        let cloud = CloudModel(tools: tools).withTestDeadline(spy.schedule)

        // Seed an initial connected status.
        let initial = Task { @MainActor in await cloud.refresh() }
        try await calls.wait(for: 1)
        try await scheduled.wait(for: 1)
        #expect(tools.resolve(with: .success(["default_on": "aws", "providers": []])))
        await initial.value
        #expect(cloud.defaultOn == "aws")
        #expect(spy.fireFirst(seconds: CloudModel.refreshSeconds))

        // A timed-out refresh keeps the previously read status.
        let timedOut = Task { @MainActor in await cloud.refresh() }
        try await calls.wait(for: 2)
        try await scheduled.wait(for: 2)
        #expect(spy.recorded == [CloudModel.refreshSeconds, CloudModel.refreshSeconds])
        #expect(spy.fireFirst(seconds: CloudModel.refreshSeconds))
        await timedOut.value
        #expect(cloud.defaultOn == "aws")
        #expect(tools.resolve(with: .failure(CancellationError())))

        // A stale earlier read finishing after a newer read does not overwrite it.
        let older = Task { @MainActor in await cloud.refresh() }
        try await calls.wait(for: 3)
        let newer = Task { @MainActor in await cloud.refresh() }
        try await calls.wait(for: 4)
        #expect(tools.resolve(at: 1, with: .success(["default_on": "gcp", "providers": []])))
        await newer.value
        #expect(cloud.defaultOn == "gcp")

        #expect(tools.resolve(at: 0, with: .success(["default_on": "local", "providers": []])))
        await older.value
        #expect(cloud.defaultOn == "gcp")

        // A non-timeout error clears status.
        let failed = Task { @MainActor in await cloud.refresh() }
        try await calls.wait(for: 5)
        #expect(tools.resolve(with: .failure(FixtureError(message: "no such tool"))))
        await failed.value
        #expect(cloud.status == nil)
    }

    @Test(.timeLimit(.minutes(2)))
    func elasticRefreshTimeoutPreservesHosts() async throws {
        let calls = ListPushTests.CountGate()
        let scheduled = ListPushTests.CountGate()
        let tools = ScriptedCloudTools { _ in Task { @MainActor in calls.increment() } }
        let spy = DeadlineSpy { _ in Task { @MainActor in scheduled.increment() } }
        defer {
            tools.resolveAll(with: .failure(CancellationError()))
            calls.open()
            scheduled.open()
        }
        let elastic = ElasticModel(tools: tools, ledger: { nil }).withTestDeadline(spy.schedule)

        let hostsData = try #require(ElasticTests.hostsJson.data(using: .utf8))
        let budgetData = try #require(ElasticTests.budgetJson.data(using: .utf8))
        let hosts = try JSONSerialization.jsonObject(with: hostsData)
        let budget = try JSONSerialization.jsonObject(with: budgetData)

        let initial = Task { @MainActor in await elastic.refresh(force: true) }
        try await calls.wait(for: 2)
        try await scheduled.wait(for: 2)
        #expect(tools.resolve(tool: "cloud_hosts", with: .success(hosts)))
        #expect(tools.resolve(tool: "cloud_budget", with: .success(budget)))
        await initial.value
        #expect(elastic.hosts.count == 2)
        #expect(elastic.spend?.hosts == 2)
        // Drain initial scheduled entries so only the next refresh's entries remain.
        #expect(spy.fireFirst(seconds: ElasticModel.readSeconds))
        #expect(spy.fireFirst(seconds: ElasticModel.readSeconds))

        let timedOut = Task { @MainActor in await elastic.refresh(force: true) }
        try await calls.wait(for: 4)
        try await scheduled.wait(for: 4)
        #expect(spy.recorded == Array(repeating: ElasticModel.readSeconds, count: 4))
        #expect(spy.fireFirst(seconds: ElasticModel.readSeconds))
        #expect(spy.fireFirst(seconds: ElasticModel.readSeconds))
        await timedOut.value
        #expect(elastic.hosts.count == 2)
        #expect(elastic.spend?.hosts == 2)
    }
}
