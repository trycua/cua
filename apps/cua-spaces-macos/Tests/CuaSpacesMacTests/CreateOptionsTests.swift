// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

@testable import CuaSpacesMacKit
import CuaSDK
import CuaSpacesFFI
import CuaSpacesStreaming
import Foundation
import Testing

/// New UI's `spaces.createOptions` on the Mac: the exact shape the web
/// bridge reads (`NewSpaceOptions`), at once while the launch is still
/// starting, and in full once the live services are in.
@Suite("New Space options on the Mac")
@MainActor
struct CreateOptionsTests {
    static let gb: UInt64 = 1 << 30

    func bridge(_ backend: SpacesBackend) -> (WebUIBridge, AppModel) {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cua-options-\(UUID().uuidString)")
        let model = AppModel(backend: backend, keyvault: KeyvaultModel(client: nil),
                             onboarding: OnboardingModel(statePath: dir.appendingPathComponent("onboarding.json").path),
                             settingsPath: dir.appendingPathComponent("settings.json").path,
                             telemetry: FixtureTelemetry())
            .withTestDeadline()
        return (WebUIBridge(model: model, allowedOrigins: []), model)
    }

    /// A Mac like the one QA ran on: Docker Desktop and Lume ready, room on
    /// Macintosh HD, Linux pulled, two macOS VMs of its own running.
    func liveMac() -> FixtureSpacesBackend {
        let backend = FixtureSpacesBackend(rows: [])
        backend.fixtureBackends = ["container", "lume", "qemu"]
        let hd = StorageVolume(availableBytes: 82 * Self.gb, totalBytes: 1_800 * Self.gb, name: "Macintosh HD")
        backend.fixtureStorage = LocalStorage(hostArch: "arm64", reserveBytes: 5 * Self.gb, lume: hd, qemu: hd,
                                              container: hd, pulled: ["ghcr.io/trycua/linux:24.04"], linuxRuntimeDownloadBytes: 0)
        backend.fixtureMacosVms = 2
        return backend
    }

    /// What WebKit hands the page: JSON, read back as the page reads it.
    func json(_ value: Any) throws -> [String: Any] {
        let data = try JSONSerialization.data(withJSONObject: value)
        return try #require(try JSONSerialization.jsonObject(with: data) as? [String: Any])
    }

    func decodedEnv(_ options: [String: Any]) throws -> AppWizardEnv {
        let env = try #require(options["env"] as? [String: Any])
        return try appWizardEnvFromJson(json: String(decoding: try JSONSerialization.data(withJSONObject: env), as: UTF8.self))
    }

    @Test func theAnswerHasTheShapeThePageReads() async throws {
        let (bridge, model) = bridge(liveMac())
        let options = try json(try await bridge.handle("spaces.createOptions", [:]))
        #expect(Set(options.keys) == ["local", "gpus", "experiments", "maxCpus", "env", "macosVmsRunning"])
        #expect(options["pending"] == nil)
        #expect(options["macosVmsRunning"] as? Int == 2)
        // The env the core takes, unchanged.
        #expect(try decodedEnv(options) == (await model.newSpaceEnv()))
        let env = try #require(options["env"] as? [String: Any])
        let storage = try #require(env["storage"] as? [String: Any])
        #expect(Set(storage.keys) == ["reserveBytes", "lume", "qemu", "container", "pulled", "linuxRuntimeDownloadBytes"])
        let container = try #require(storage["container"] as? [String: Any])
        #expect(Set(container.keys) == ["availableBytes", "totalBytes", "name"])
        #expect(container["name"] as? String == "Macintosh HD")
        #expect((container["availableBytes"] as? NSNumber)?.uint64Value == 82 * Self.gb)
        #expect(storage["pulled"] as? [String] == ["ghcr.io/trycua/linux:24.04"])
        #expect(env["localBackends"] as? [String] == ["container", "lume", "qemu"])
        #expect(env["hostArch"] as? String == "arm64")
        // `local` says the same, for a page that reads it.
        let local = try #require(options["local"] as? [String: Any])
        #expect(local["available"] as? Bool == true)
        #expect(local["backends"] as? [String] == ["container", "lume", "qemu"])
        #expect(local["hostArch"] as? String == "arm64")
        #expect(NSDictionary(dictionary: try #require(local["storage"] as? [String: Any])).isEqual(to: storage))
    }

    @Test func whileStartingItAnswersAtOnceAndSaysSo() async throws {
        let gate = LiveGate<LiveServices>()
        let (bridge, model) = bridge(PendingSpacesBackend(gate: gate))
        #expect(!model.servicesIn)
        let options = try json(try await bridge.handle("spaces.createOptions", [:]))
        // Every probe would wait for the services (and keep waiting after
        // its timeout): none ran.
        #expect(gate.waiting == 0)
        #expect(options["pending"] as? Bool == true)
        #expect(options["macosVmsRunning"] is NSNull)
        let env = try decodedEnv(options)
        #expect(env.storage == nil && env.localBackends == nil && env.localAvailable)

        // The services arrive: the page asks again and gets the Mac's.
        gate.resolve(LiveServices(backend: liveMac()))
        #expect(model.servicesIn)
        let live = try json(try await bridge.handle("spaces.createOptions", [:]))
        #expect(live["pending"] == nil)
        #expect(live["macosVmsRunning"] as? Int == 2)
        let liveEnv = try decodedEnv(live)
        #expect(liveEnv.storage?.container?.name == "Macintosh HD")
        #expect(liveEnv.storage?.pulled == ["ghcr.io/trycua/linux:24.04"])
    }

    /// A deadline the test fires by hand, noting where it was set.
    final class ManualDeadline: @unchecked Sendable {
        private let lock = NSLock()
        private var fires: [@Sendable () -> Void] = []
        private var setAt: [(seconds: Double, onMain: Bool)] = []
        var schedule: DeadlineScheduler {
            { [self] seconds, fire in
                lock.withLock {
                    setAt.append((seconds, Thread.isMainThread))
                    fires.append(fire)
                }
            }
        }
        /// Each deadline set: its seconds, and whether on the main thread.
        var set: [(seconds: Double, onMain: Bool)] { lock.withLock { setAt } }
        var count: Int { lock.withLock { setAt.count } }
        func fire() { lock.withLock { fires.removeFirst() }() }
    }

    /// A call that runs until the test lets it go (an SDK call does not
    /// stop when cancelled; a file read waits behind a privacy prompt).
    final class StuckCall: @unchecked Sendable {
        private let lock = NSLock()
        private var waiting: CheckedContinuation<Void, Never>?
        private var released = false
        private var started = false
        private var finished = false
        private var cancelled = false
        func run() async -> Int {
            lock.withLock { started = true }
            await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in
                let now = lock.withLock { () -> Bool in
                    if released { return true }
                    waiting = c
                    return false
                }
                if now { c.resume() }
            }
            lock.withLock { finished = true; cancelled = Task.isCancelled }
            return 1
        }
        func release() {
            let c = lock.withLock { () -> CheckedContinuation<Void, Never>? in
                released = true
                defer { waiting = nil }
                return waiting
            }
            c?.resume()
        }
        var isStarted: Bool { lock.withLock { started } }
        var isFinished: Bool { lock.withLock { finished } }
        var sawCancel: Bool { lock.withLock { cancelled } }
    }

    /// Waits for `condition` (at most a minute; the run may be loaded).
    func eventually(_ condition: () -> Bool) async -> Bool {
        var tries = 0
        while !condition(), tries < 6000 {
            tries += 1
            try? await Task.sleep(for: .milliseconds(10))
        }
        return condition()
    }

    /// A probe that never stops still gives up: its deadline decides,
    /// without waiting for the call. The deadline is fired by hand, so a
    /// loaded run (other tests holding the main actor) cannot make it look
    /// late; what is checked is what decides the answer.
    @Test(.timeLimit(.minutes(2))) func aTimeoutReturnsAtItsDeadline() async throws {
        let deadline = ManualDeadline()
        let stuck = StuckCall()
        final class Answer: @unchecked Sendable { var result: Result<Int, Error>? }
        let answer = Answer()
        let call = Task { @MainActor in
            let r = await withTimeout(seconds: 0.2, deadline: deadline.schedule) { await stuck.run() }
            answer.result = r
            return r
        }
        #expect(await eventually { deadline.count == 1 && stuck.isStarted })
        // Set at once on the caller's actor (the main actor here), not on a
        // shared thread a blocked SDK call may be holding.
        #expect(deadline.set.map(\.seconds) == [0.2])
        #expect(deadline.set.map(\.onMain) == [true])
        // Nothing decided yet: the call is still running.
        #expect(answer.result == nil)

        deadline.fire()
        let result = await call.value
        guard case .failure(let error) = result else { Issue.record("expected the timeout, got \(result)"); return }
        #expect(error is TimeoutError)
        // The answer did not wait for the call, which is told to stop.
        #expect(!stuck.isFinished)
        stuck.release()
        #expect(await eventually { stuck.isFinished })
        #expect(stuck.sawCancel)

        // A call that answers first wins; its deadline firing later changes nothing.
        let late = ManualDeadline()
        let quick = await withTimeout(seconds: 5, deadline: late.schedule) { 7 }
        #expect((try? quick.get()) == 7)
        late.fire()
        // The dispatch timer is the default.
        #expect((try? await withTimeout(seconds: 5) { 7 }.get()) == 7)
    }

    @Test func runningMacosVmsCountsLumesRunningMacs() {
        let vms = """
        [{"name":"a","os":"macOS","status":"running"},{"name":"b","os":"macOS","status":"stopped"},
         {"name":"c","os":"linux","status":"running"},{"name":"d","os":"macOS","status":"running"}]
        """
        #expect(LiveSpacesBackend.runningMacosVms(lumeVms: Data(vms.utf8)) == 2)
        #expect(LiveSpacesBackend.runningMacosVms(lumeVms: Data("nope".utf8)) == nil)
    }

    @Test func lumeTokenGoesToThisMacsLumeOnly() throws {
        let home = FileManager.default.temporaryDirectory.appending(path: "lume-token-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: home) }
        let lume = home.appending(path: ".lume")
        try FileManager.default.createDirectory(at: lume, withIntermediateDirectories: true)
        try "file-token\n".write(to: lume.appending(path: "server.token"), atomically: true, encoding: .utf8)
        func token(_ url: String, _ environment: [String: String] = [:]) -> String? {
            LiveSpacesBackend.lumeAPIToken(for: URL(string: url)!, environment: environment, home: home)
        }
        #expect(token("http://127.0.0.1:7777/lume/vms") == "file-token")
        #expect(token("http://[::1]:7777/lume/vms") == "file-token")
        #expect(token("http://mac.example:7777/lume/vms") == nil)
        #expect(token("http://mac.example:7777/lume/vms", ["LUME_API_TOKEN": "given"]) == "given")
        #expect(token("http://127.0.0.1:7777/lume/vms", ["LUME_HOME": "/nonexistent"]) == "file-token")
    }

    @Test func newSpaceEnvIncludesDirectHostsAndSurfacesLookupFailures() async throws {
        let backend = liveMac()
        let directHost = AppSpaceHost(id: "example-linux-host", name: "example-linux-host", via: "direct",
                                      online: true, os: "linux", limits: [], load: nil)
        backend.fixtureHosts = [directHost]
        let (bridge, model) = bridge(backend)

        // Direct host is returned in newSpaceEnv and createOptions without any Cua sign-in.
        #expect(model.identity == nil)
        let okOptions = try json(try await bridge.handle("spaces.createOptions", [:]))
        #expect(okOptions["hostsError"] == nil)
        #expect(model.hostsError == nil)
        let okEnv = try decodedEnv(okOptions)
        #expect(okEnv.hosts == [directHost])

        // A host lookup error is surfaced on both AppModel and createOptions instead of returning [] silently.
        backend.fixtureHostsError = FixtureError(message: "direct-host registry unreadable")
        let errOptions = try json(try await bridge.handle("spaces.createOptions", [:]))
        let errText = try #require(errOptions["hostsError"] as? String)
        #expect(errText.contains("direct-host registry unreadable"))
        #expect(model.hostsError == errText)
        // Previously loaded hosts are kept on transient failure instead of silently vanishing.
        #expect(try decodedEnv(errOptions).hosts == [directHost])

        // A timeout is also surfaced with a clear message.
        backend.fixtureHostsError = TimeoutError.timedOut
        _ = await model.newSpaceEnv()
        #expect(model.hostsError?.contains("\(Int(LiveSpacesBackend.probeSeconds)) s") == true)

        // A subsequent successful read clears hostsError.
        backend.fixtureHostsError = nil
        let recovered = try json(try await bridge.handle("spaces.createOptions", [:]))
        #expect(recovered["hostsError"] == nil)
        #expect(model.hostsError == nil)
    }

    @Test(.timeLimit(.minutes(2))) func boundedHostsPropagatesTimeoutAndErrors() async throws {
        let deadline = ManualDeadline()
        let stuck = StuckCall()
        let timed = Task {
            try await LiveSpacesBackend.boundedHosts(seconds: 0.5, deadline: deadline.schedule) {
                _ = await stuck.run()
                return []
            }
        }
        #expect(await eventually { deadline.count == 1 && stuck.isStarted })
        deadline.fire()
        await #expect(throws: TimeoutError.self) {
            _ = try await timed.value
        }
        stuck.release()
        #expect(await eventually { stuck.isFinished })

        await #expect(throws: FixtureError.self) {
            _ = try await LiveSpacesBackend.boundedHosts(seconds: 5) {
                throw FixtureError(message: "daemon unreachable")
            }
        }
    }

    @Test func directHostSpaceRowAppearsAsComputerAndNotOrdinarySpace() async throws {
        let hostRow = AppSpaceRow(
            id: "direct:10.0.0.10:3211", name: "example-linux-host", displayName: nil, provider: "direct",
            spacesdVersion: "0.17.2", features: ["host_spaces"], addedAt: nil,
            os: .linux, osName: "Ubuntu", osPrettyName: "Ubuntu 24.04 LTS",
            image: nil, imageDigest: nil, kind: nil, arch: "amd64",
            hidden: false, reachable: true, error: nil, host: nil, hostName: nil,
            power: nil, powerState: nil, cloud: nil, cloudPlace: nil, cloudDelete: nil,
            stopReason: nil, sharing: nil, parent: nil)
        let plainDesktopRow = FixtureSpacesBackend.sample[1]
        let plainEmptyRow = FixtureSpacesBackend.sample[2]
        let backend = FixtureSpacesBackend(rows: [hostRow, plainDesktopRow, plainEmptyRow])
        let (_, model) = bridge(backend)
        await model.refresh()

        let machine = try #require(model.machinePageRows.first { $0.id == "example-linux-host" })
        #expect(machine.via == "direct")
        #expect(machine.online)
        #expect(machine.spaceId == "direct:10.0.0.10:3211")
        #expect(model.machinePageRows.contains { $0.spaceId == plainDesktopRow.id } == false)
        #expect(model.machinePageRows.contains { $0.spaceId == plainEmptyRow.id } == false)
        #expect(Set(model.realSpaces.map(\.id)) == [plainDesktopRow.id, plainEmptyRow.id])

        // Pending direct-host create falls back to `spaces` (`isDirectHost`) when `hosts` is empty.
        #expect(model.hosts.isEmpty)
        backend.holdCreates = true
        let args = AppCreateSpaceArgs(image: "ghcr.io/trycua/linux:24.04", on: "host:example-linux-host", kind: .container,
                                      runtime: .auto, name: "dev-on-direct", cpus: nil, memoryMb: nil, diskGb: nil,
                                      spacesd: true, gpu: nil)
        let create = Task { try await model.runCreate(args, os: .linux, pendingId: "pending:direct-1") }
        #expect(await eventually { !model.creates.pending.isEmpty })
        let pending = try #require(model.creates.pending.first)
        #expect(pending.provider == .direct)
        #expect(pending.host == "example-linux-host")
        #expect(pending.hostName == "example-linux-host")
        backend.createError = "stop"
        backend.releaseCreate()
        _ = try? await create.value

        // hostLoadLine filters `via == "relay"` on the relay branch so a colliding direct host never leaks load.
        let load = AppHostLoad(millicpusTotal: 4000, millicpusFree: 2000, memoryTotalMb: 8192, memoryFreeMb: 4096,
                               spaces: 2, problem: "", kinds: ["container"])
        model.hosts = [
            AppSpaceHost(id: "example-linux-host", name: "example-linux-host", via: "direct", online: true,
                         os: "linux", limits: [], load: load),
        ]
        #expect(model.hostLoadLine("relay:example-linux-host") == nil)
        #expect(model.hostLoadLine("direct:10.0.0.10:3211") != nil)
    }

    @Test(.timeLimit(.minutes(2))) func staleRefreshHostsDoesNotOverwriteNewerNewSpaceEnv() async throws {
        final class GatedHostsBackend: SpacesBackend, @unchecked Sendable {
            private let lock = NSLock()
            private var callCount = 0
            private var firstStarted = false
            private var firstContinuation: CheckedContinuation<Result<[AppSpaceHost], Error>, Never>?
            private var firstPending: Result<[AppSpaceHost], Error>?
            var immediate: Result<[AppSpaceHost], Error> = .success([])

            var hasFirstStarted: Bool { lock.withLock { firstStarted } }

            func finishFirst(_ result: Result<[AppSpaceHost], Error>) {
                let c: CheckedContinuation<Result<[AppSpaceHost], Error>, Never>? = lock.withLock {
                    if let cont = firstContinuation {
                        firstContinuation = nil
                        return cont
                    }
                    firstPending = result
                    return nil
                }
                c?.resume(returning: result)
            }

            func hosts() async throws -> [AppSpaceHost] {
                let index = lock.withLock { () -> Int in
                    callCount += 1
                    return callCount
                }
                if index == 1 {
                    let result = await withCheckedContinuation { (c: CheckedContinuation<Result<[AppSpaceHost], Error>, Never>) in
                        let ready: Result<[AppSpaceHost], Error>? = lock.withLock {
                            firstStarted = true
                            if let pending = firstPending {
                                firstPending = nil
                                return pending
                            }
                            firstContinuation = c
                            return nil
                        }
                        if let ready { c.resume(returning: ready) }
                    }
                    return try result.get()
                }
                return try lock.withLock { immediate }.get()
            }

            func rows() async throws -> [AppSpaceRow] { [] }
            func create(_ args: AppCreateSpaceArgs, createId: String,
                        progress: @escaping @Sendable (SpaceCreateProgress) -> Void) async throws -> String { "" }
            func cancelCreate(createId: String) async throws {}
            func add(url: String, token: String?, name: String?) async throws {}
            func remove(id: String, removeOnly: Bool) async throws {}
            func setPower(id: String, on: Bool) async throws {}
            func streamProvider(id: String) async throws -> SpaceStreamSourceProviding {
                try await FixtureSpacesBackend().streamProvider(id: id)
            }
            func localBackends() async -> [String]? { ["docker"] }
            func localStorage() async -> LocalStorage? { nil }
            func teleportContext(id: String) async throws -> (CuaSpacesFFI.Teleport, CuaSDK.Space)? { nil }
            func teleportHandle() -> CuaSpacesFFI.Teleport? { nil }
            func sendFiles(id: String, paths: [String]) async throws -> [AppSentFileInfo] { [] }
            func agentRuns(id: String) async throws -> [AppSpaceAgentRun] { [] }
        }

        let backend = GatedHostsBackend()
        let freshHost = AppSpaceHost(id: "fresh-host", name: "fresh-host", via: "direct",
                                     online: true, os: "linux", limits: [], load: nil)
        backend.immediate = .success([freshHost])
        let (_, model) = bridge(backend)

        // Start a slow background refresh (generation 1).
        let staleRefresh = Task { await model.refreshHosts() }
        #expect(await eventually { backend.hasFirstStarted })

        // While it is in flight, run a newer foreground newSpaceEnv() (generation 2).
        let env = await model.newSpaceEnv()
        #expect(env.hosts == [freshHost])
        #expect(model.hosts == [freshHost])
        #expect(model.hostsError == nil)

        // Now let the stale refresh fail with a timeout: it must not overwrite the newer result.
        backend.finishFirst(.failure(TimeoutError.timedOut))
        await staleRefresh.value
        #expect(model.hosts == [freshHost])
        #expect(model.hostsError == nil)
    }
}
