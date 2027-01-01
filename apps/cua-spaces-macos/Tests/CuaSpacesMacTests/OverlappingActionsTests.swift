// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import AppKit
import CuaSDK
import CuaSpacesFFI
@testable import CuaSpacesMacKit
import CuaSpacesStreaming
import Foundation
import Testing

/// A broker that answers each command when the test says.
private final class HeldKeyvault: KeyvaultClientProtocol, @unchecked Sendable {
    private let lock_ = NSLock()
    private var waiting: [CheckedContinuation<KvOutcome, Error>] = []
    private let current: KeyvaultOverview

    init(_ overview: KeyvaultOverview) { current = overview }

    var asked: Int { lock_.withLock { waiting.count } }
    /// Answers the `index`th command asked (from 0), once.
    func answer(_ index: Int, _ result: Result<KvOutcome, Error>) { lock_.withLock { waiting[index] }.resume(with: result) }

    func overview() async -> KeyvaultOverview { current }
    func execute(command: KvCommand) async throws -> KvOutcome {
        try await withCheckedThrowingContinuation { c in lock_.withLock { waiting.append(c) } }
    }
    func favicons() async -> [KvFavicon] { [] }
    func inventory(app: String, profile: String?) async throws -> KvInventory { KeyvaultFixtures.chromeInventory() }
    func lock() async throws {}
    func readiness(app: String, profile: String?) async throws -> KvReadiness { throw CuaError.Runtime(message: "not asked") }
    func setupWithPassphrase(passphrase: String) async throws -> String? { nil }
    func unlockWithPassphrase(passphrase: String) async throws {}
}

/// Makes each plan, and ends each run, when the test says.
private final class HeldTeleport: CuaSpacesFFI.Teleport, @unchecked Sendable {
    private let lock = NSLock()
    private var plans: [CheckedContinuation<TeleportPlan, Error>] = []
    private var running: [CheckedContinuation<Void, Never>] = []
    private var ran: [String] = []
    private var asked: [[String]] = []

    init() { super.init(noHandle: NoHandle()) }
    required init(unsafeFromHandle handle: UInt64) { fatalError("a fake has no handle") }

    var planning: Int { lock.withLock { plans.count } }
    var runs: [String] { lock.withLock { ran } }
    /// The files each plan was asked for with.
    var files: [[String]] { lock.withLock { asked } }
    /// Makes the `index`th plan asked for (from 0), once.
    func make(_ index: Int, _ json: String) {
        lock.withLock { plans[index] }.resume(returning: TeleportPlan(
            app: HeldTeleport.entry, spaceId: "space", moves: .appOnly, steps: [], consent: [], sensitive: false,
            totalBytes: 1, warnings: [], relayUnsealed: false, json: json))
    }
    func endRuns() {
        lock.withLock { defer { running = [] }; return running }.forEach { $0.resume() }
    }

    override func plan(app: TeleportCatalogEntry, space: CuaSDK.Space, options: TeleportPlanOptions) async throws -> TeleportPlan {
        try await withCheckedThrowingContinuation { c in lock.withLock { asked.append(options.files); plans.append(c) } }
    }
    override func run(plan: TeleportPlan, space: CuaSDK.Space, consent: TeleportConsent,
                      listener: TeleportRunListener?) async throws -> TeleportRunReport {
        await withCheckedContinuation { c in
            lock.withLock { ran.append(plan.json); running.append(c) }
        }
        return TeleportRunReport(appId: plan.app.id, installed: [], sent: [], imported: [], skipped: [], launched: true)
    }

    static let entry = TeleportCatalogEntry(id: "slack", name: "Slack", hostPath: "/fixture/Slack.app", hostAppId: nil, version: nil,
                                            capability: .installOnly, reason: nil, moves: [.appOnly], providerId: nil,
                                            sensitiveGroups: [], installSource: nil, installId: nil, installVersion: nil,
                                            launchBin: nil, lastUsedMs: nil, json: "{}")
}

/// The fixture Spaces with a teleport handle.
private final class TeleportBackend: SpacesBackend, @unchecked Sendable {
    private let inner = FixtureSpacesBackend()
    private let teleport: HeldTeleport
    init(_ teleport: HeldTeleport) { self.teleport = teleport }
    func rows() async throws -> [AppSpaceRow] { try await inner.rows() }
    func create(_ args: AppCreateSpaceArgs, createId: String,
                progress: @escaping @Sendable (SpaceCreateProgress) -> Void) async throws -> String {
        try await inner.create(args, createId: createId, progress: progress)
    }
    func cancelCreate(createId: String) async throws {}
    func add(url: String, token: String?, name: String?) async throws {}
    func remove(id: String, removeOnly: Bool) async throws {}
    func setPower(id: String, on: Bool) async throws {}
    func streamProvider(id: String) async throws -> SpaceStreamSourceProviding { try await inner.streamProvider(id: id) }
    func localBackends() async -> [String]? { nil }
    func localStorage() async -> LocalStorage? { nil }
    func teleportContext(id: String) async throws -> (CuaSpacesFFI.Teleport, CuaSDK.Space)? {
        (teleport, CuaSDK.Space(noHandle: .init()))
    }
    func teleportHandle() -> CuaSpacesFFI.Teleport? { teleport }
    func sendFiles(id: String, paths: [String]) async throws -> [AppSentFileInfo] { [] }
    func agentRuns(id: String) async throws -> [AppSpaceAgentRun] { [] }
}

/// The page's requests that run beside each other: each gets its own answer,
/// and a Space runs the plan the page shows, once.
@Suite("Overlapping actions", .timeLimit(.minutes(2))) @MainActor
struct OverlappingActionsTests {
    init() { _ = NSApplication.shared }

    private func bridge(_ backend: SpacesBackend = FixtureSpacesBackend(), keyvault: KeyvaultClientProtocol? = nil) -> (WebUIBridge, AppModel) {
        let model = ViewModelTests().makeModel(backend, kv: keyvault)
        let bridge = WebUIBridge(model: model, allowedOrigins: [])
        bridge.actions = WebUIActions(openSpace: { _ in })
        return (bridge, model)
    }

    /// Starts a request; its answer, or the failure's message.
    private func start(_ bridge: WebUIBridge, _ method: String, _ args: [String: Any]) -> Task<Result<[String: Any], Failed>, Never> {
        Task { @MainActor in
            do {
                return .success(try await bridge.handle(method, args) as? [String: Any] ?? [:])
            } catch {
                return .failure(Failed(message: (error as? WebUIBridge.Failure)?.message ?? "\(error)"))
            }
        }
    }
    private struct Failed: Error, Equatable { let message: String }

    private func eventually(_ condition: () -> Bool) async -> Bool {
        for _ in 0..<2000 where !condition() { try? await Task.sleep(for: .milliseconds(5)) }
        return condition()
    }

    private func message(_ r: Result<[String: Any], Failed>) -> String? {
        if case .failure(let f) = r { return f.message }
        return nil
    }

    // MARK: - Keyvault

    /// A lock that worked is not failed with the error of another action.
    @Test func anActionThatWorkedIsNotFailedWithAnothersError() async throws {
        let broker = HeldKeyvault(KeyvaultFixtures.overview())
        let (bridge, model) = bridge(keyvault: broker)
        let lock = start(bridge, "keyvault.lock", ["ids": ["c-gh-1"]])
        try #require(await eventually { broker.asked == 1 })
        let revoke = start(bridge, "keyvault.revokeGrant", ["id": "g1"])
        try #require(await eventually { broker.asked == 2 })
        broker.answer(1, .failure(CuaError.Runtime(message: "no such grant")))
        #expect(message(await revoke.value) == "no such grant")
        #expect(model.keyvault.busy, "the lock still waits")
        broker.answer(0, .success(.done))
        #expect(message(await lock.value) == nil)
        #expect(!model.keyvault.busy)
    }

    /// A setup beside an action that fails still answers the recovery key,
    /// which is shown only this once.
    @Test func setupAnswersItsRecoveryKeyBesideAFailure() async throws {
        let broker = HeldKeyvault(try keyvaultUnlockCase("setup-touch-id"))
        let (bridge, model) = bridge(keyvault: broker)
        await model.keyvault.refresh()
        let setup = start(bridge, "keyvault.setup", [:])
        try #require(await eventually { broker.asked == 1 })
        let lock = start(bridge, "keyvault.lock", ["ids": ["c-gh-1"]])
        try #require(await eventually { broker.asked == 2 })
        broker.answer(1, .failure(CuaError.Runtime(message: "the vault is locked")))
        #expect(message(await lock.value) == "the vault is locked")
        broker.answer(0, .success(.recoveryKey(key: "ABCDE-FGHJK")))
        #expect(try await setup.value.get()["recoveryKey"] as? String == "ABCDE-FGHJK")
    }

    /// A setup that did not run says so, never that the vault is set up
    /// without a key.
    @Test func setupBesideAnotherActionSaysItDidNotRun() async throws {
        let broker = HeldKeyvault(try keyvaultUnlockCase("setup-touch-id"))
        let (bridge, model) = bridge(keyvault: broker)
        await model.keyvault.refresh()
        let lock = start(bridge, "keyvault.lock", ["ids": ["c-gh-1"]])
        try #require(await eventually { broker.asked == 1 })
        let setup = start(bridge, "keyvault.setup", [:])
        #expect(message(await setup.value)?.hasPrefix("Another Keyvault change is still running") == true)
        #expect(broker.asked == 1)
        broker.answer(0, .success(.done))
        _ = await lock.value
    }

    // MARK: - Teleport

    private func teleport() -> (WebUIBridge, HeldTeleport) {
        let sdk = HeldTeleport()
        let (bridge, _) = bridge(TeleportBackend(sdk))
        bridge.teleportEntries[HeldTeleport.entry.id] = HeldTeleport.entry
        return (bridge, sdk)
    }
    private let planArgs: [String: Any] = ["spaceId": "local:aurora", "entry": ["id": "slack"], "move": "app_only"]
    private func runArgs(_ json: String) -> [String: Any] {
        ["spaceId": "local:aurora", "plan": ["json": json], "runId": "r", "consent": ["approved": true]]
    }

    /// The plan asked for last is the one that runs, though the SDK made an
    /// earlier one later.
    @Test func theLastPlanAskedForIsTheOneThatRuns() async throws {
        let (bridge, sdk) = teleport()
        let first = start(bridge, "teleport.plan", planArgs)
        try #require(await eventually { sdk.planning == 1 })
        let second = start(bridge, "teleport.plan", planArgs)
        try #require(await eventually { sdk.planning == 2 })
        sdk.make(1, "{\"n\":2}")
        #expect(message(await second.value) == nil)
        sdk.make(0, "{\"n\":1}")
        #expect(message(await first.value) == nil)
        let run = start(bridge, "teleport.run", runArgs("{\"n\":2}"))
        #expect(await eventually { sdk.runs == ["{\"n\":2}"] })
        sdk.endRuns()
        #expect(message(await run.value) == nil)
    }

    /// A teleport copies its files into the Space, so it plans only files the
    /// user picked or dropped here, as `spaces.sendFiles` does.
    @Test func aPlanTakesOnlyFilesPickedOrDropped() async throws {
        let (bridge, sdk) = teleport()
        bridge.pickFiles = { [URL(fileURLWithPath: "/tmp/notes.txt")] }
        #expect(try await bridge.handle("spaces.chooseFiles", [:]) as? [String] == ["/tmp/notes.txt"])
        let withFiles = { (paths: [String]) in
            self.planArgs.merging(["move": "app_with_files", "files": paths]) { _, new in new }
        }
        for paths in [["/etc/passwd"], ["/tmp/notes.txt", "/etc/passwd"], ["/tmp/../tmp/notes.txt"]] {
            let refused = start(bridge, "teleport.plan", withFiles(paths))
            // Refused before the SDK is asked; a bridge that plans it shows up here.
            for _ in 0..<40 where sdk.planning == 0 { try? await Task.sleep(for: .milliseconds(5)) }
            try #require(sdk.planning == 0, "\(paths)")
            #expect(message(await refused.value) == "only files picked or dropped here are sent")
        }
        let plan = start(bridge, "teleport.plan", withFiles(["/tmp/notes.txt"]))
        try #require(await eventually { sdk.planning == 1 })
        #expect(sdk.files == [["/tmp/notes.txt"]])
        sdk.make(0, "{\"n\":1}")
        #expect(message(await plan.value) == nil)
    }

    /// A plan sent again while it runs does not teleport twice.
    @Test func aPlanRunsOnce() async throws {
        let (bridge, sdk) = teleport()
        let plan = start(bridge, "teleport.plan", planArgs)
        try #require(await eventually { sdk.planning == 1 })
        sdk.make(0, "{\"n\":1}")
        #expect(message(await plan.value) == nil)
        let run = start(bridge, "teleport.run", runArgs("{\"n\":1}"))
        try #require(await eventually { sdk.runs.count == 1 })
        let again = start(bridge, "teleport.run", runArgs("{\"n\":1}"))
        // Refused at once; on a bridge that runs it again, the second run shows up here.
        for _ in 0..<40 where sdk.runs.count == 1 { try? await Task.sleep(for: .milliseconds(5)) }
        #expect(sdk.runs.count == 1)
        sdk.endRuns()
        #expect(message(await run.value) == nil)
        #expect(message(await again.value) == "Plan the teleport again")
    }
}
