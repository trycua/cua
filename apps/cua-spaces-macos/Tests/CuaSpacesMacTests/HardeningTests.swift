// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import AppKit
import CuaSDK
import CuaSpacesFFI
@testable import CuaSpacesMacKit
import CuaSpacesStreaming
import Foundation
import Testing
import WebKit

@MainActor
private func eventually(_ what: String, _ check: @MainActor () -> Bool) async {
    for _ in 0..<500 {
        if check() { return }
        try? await Task.sleep(for: .milliseconds(10))
    }
    Issue.record("never happened: \(what)")
}

private func tempDir() throws -> URL {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cua-hardening-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    return dir
}

/// Holds one caller at a time until the test answers it.
private final class Held<T: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var waiting: [CheckedContinuation<T, Error>] = []

    var count: Int { lock.withLock { waiting.count } }
    func value() async throws -> T {
        try await withCheckedThrowingContinuation { c in lock.withLock { waiting.append(c) } }
    }
    func answer(_ result: Result<T, Error>) {
        lock.withLock { waiting.isEmpty ? nil : waiting.removeFirst() }?.resume(with: result)
    }
}

// MARK: - Subprocesses

/// Every command the app runs ends, whatever the command does.
@Suite("Subprocess bounds", .serialized)
struct SubprocessBoundsTests {
    private func script(_ dir: URL, _ body: String) throws -> String {
        let file = dir.appendingPathComponent("cua")
        try "#!/bin/sh\n\(body)\n".write(to: file, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: file.path)
        return file.path
    }

    /// What `cua` left running keeps the pipe open; the answer is there anyway.
    @Test func aProcessLeftBehindDoesNotHoldTheAnswer() async throws {
        let dir = try tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let cua = try script(dir, "/bin/sleep 8 &\necho '{\"ok\":true}'")
        let began = ContinuousClock.now
        let ci = await CiRunners.run(cua: cua, operation: "overview", input: [:])
        #expect(ci.status == 0 && ci.stdout.contains("ok"))
        try await JoinWithCode.run(cua: cua, args: ["host"])
        let r = ProcessRunner().run(cua, [], timeout: 20)
        #expect(r.status == 0 && r.output.contains("ok"))
        #expect(ContinuousClock.now - began < .seconds(5))
    }

    @Test func aCommandThatIgnoresTheStopIsKilled() async throws {
        let dir = try tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let cua = try script(dir, "trap '' TERM\nn=0\nwhile [ $n -lt 100 ]; do /bin/sleep 0.1; n=$((n+1)); done")
        let began = ContinuousClock.now
        let ci = await CiRunners.run(cua: cua, operation: "overview", input: [:], timeout: 0.3)
        #expect(ci.status == -1 && ci.stderr.contains("timed out"))
        do {
            try await JoinWithCode.run(cua: cua, args: [], timeout: 0.3)
            Issue.record("a join that never ended succeeded")
        } catch let failed as JoinWithCode.FailedRun {
            #expect(failed.message.contains("timed out"))
        }
        #expect(ContinuousClock.now - began < .seconds(8))
    }

    /// The daemon's launcher prints more than a pipe holds, and the daemon it
    /// started keeps the pipe.
    @Test func startingTheDaemonNeverWaitsOnItsPipe() async throws {
        let dir = try tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let cua = try script(dir, "/bin/sleep 8 &\n/usr/bin/head -c 200000 /dev/zero | /usr/bin/tr '\\0' x\necho failed-here\nexit 3")
        let supervisor = try #require(DaemonSupervisor(bundledCua: cua))
        let began = ContinuousClock.now
        let why = await Task.detached { supervisor.start(timeout: 6) }.value
        #expect(why?.hasSuffix("failed-here") == true, "\(why?.suffix(80) ?? "nil")")
        #expect(ContinuousClock.now - began < .seconds(5))
    }

    @Test func aKeychainCheckAnswersWhenItsProcessEnds() async throws {
        let dir = try tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let cua = try script(dir, "/bin/sleep 8 &\necho '{\"state\":\"ready\"}'")
        let began = ContinuousClock.now
        #expect(await BundledCuaKeychain(cua: cua).check(prompt: false) == .ready)
        #expect(ContinuousClock.now - began < .seconds(5))
    }
}

// MARK: - The account

/// An account whose browser and sign-out the test answers by hand.
private final class HandAccount: AccountRunning, @unchecked Sendable {
    private let lock = NSLock()
    private var stored: String?
    private var outs = 0
    let browser = Held<String?>()
    var failSignOut = false

    init(_ stored: String? = nil) { self.stored = stored }
    var signOuts: Int { lock.withLock { outs } }
    func identity() -> String? { lock.withLock { stored } }
    func beginSignIn() async throws -> SignInAttempt {
        SignInAttempt(userCode: nil, url: URL(string: "https://cua.ai/device"), opened: true) { [browser] in
            try await browser.value()
        }
    }
    /// The browser finished: the session is stored, then the app hears.
    func confirm(_ who: String) {
        lock.withLock { stored = who }
        browser.answer(.success(who))
    }
    func signOut() async throws {
        if failSignOut { throw CuaError.Runtime(message: "the keychain is locked") }
        lock.withLock { stored = nil; outs += 1 }
    }
}

private final class HeldTeams: TeamsReading, @unchecked Sendable {
    let teamsHeld = Held<AppTeamsInput>()
    let removalsHeld = Held<[AppShareRemovalInput]>()
    func teams() async throws -> AppTeamsInput { try await teamsHeld.value() }
    func shareRemovals() async throws -> [AppShareRemovalInput] { try await removalsHeld.value() }
}

/// `FixtureDevices` whose snapshot waits for the test.
private final class HeldDevices: DevicesRunning, @unchecked Sendable {
    let inner = FixtureDevices()
    let held = Held<Void>()
    let approving = Held<Void>()
    var holdsSnapshot = true

    func snapshot() async throws -> DevicesSnapshot {
        if holdsSnapshot { try await held.value() }
        return try await inner.snapshot()
    }
    func approve(code: String?, deviceId: String?) async throws { try await approving.value() }
    func enroll() async throws -> DeviceEnrollment { try await inner.enroll() }
    func checkEnrolled() async -> Bool { await inner.checkEnrolled() }
    func rename(id: String, name: String) async throws {}
    func revoke(id: String) async throws {}
    func confirmMachine(id: String) async throws {}
    func renameMachine(id: String, name: String) async throws {}
    func createPairingCode(team: String?) async throws -> PairingCode { try await inner.createPairingCode(team: team) }
    func pairingCodes() async throws -> [PairingCode] { [] }
    func revokePairingCode(id: String) async throws {}
    func relayUsage() async throws -> AppRelayUsage? { nil }
    func spacesSettings() async throws -> SpacesSettings { try await inner.spacesSettings() }
    func setSpacesSettings(_ s: SpacesSettings) async throws -> SpacesSettings { s }
    func resolveDefaultSpace() async throws -> DefaultSpace { try await inner.resolveDefaultSpace() }
}

@MainActor
@Suite("Account switches", .serialized)
struct AccountSwitchTests {
    private func model(_ account: AccountRunning, devices: DevicesRunning? = nil, backend: SpacesBackend = FixtureSpacesBackend()) -> AppModel {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cua-hardening-\(UUID().uuidString)")
        let m = AppModel(backend: backend, keyvault: KeyvaultModel(client: nil),
                         onboarding: OnboardingModel(statePath: dir.appendingPathComponent("onboarding.json").path),
                         settingsPath: dir.appendingPathComponent("settings.json").path,
                         account: account, telemetry: FixtureTelemetry(), devices: devices)
        m.comeForward = {}
        return m
    }

    /// A browser tab confirmed after a sign-out must not sign back in, now
    /// or (through the session it stored) at the next launch.
    @Test func aSignInConfirmedAfterASignOutStaysOut() async {
        let account = HandAccount()
        let m = model(account)
        let signIn = Task { await m.beginSignIn() }
        await eventually("the browser") { account.browser.count == 1 }
        await m.signOut()
        account.confirm("old@example.com")
        await signIn.value
        #expect(m.identity == nil)
        #expect(m.signIn == .idle)
        #expect(account.identity() == nil, "the stored session went too")
    }

    @Test func aSignOutThatFailsIsNotShownAsSignedOut() async {
        let account = HandAccount("you@example.com")
        account.failSignOut = true
        let m = model(account)
        await m.signOut()
        #expect(m.identity == "you@example.com")
        #expect(m.bannerIsError && m.banner?.contains("Could not sign out") == true)
        account.failSignOut = false
        await m.signOut()
        #expect(m.identity == nil)
    }

    /// The account's relay Spaces go at the sign-out, whatever a read from
    /// before it answers; what runs here stays.
    @Test func spacesOfTheAccountGoAtTheSignOut() async throws {
        let local = FixtureSpacesBackend.sample[0]
        var relay = local
        relay.id = "relay:studio"
        relay.name = "studio"
        relay.provider = "relay"
        let backend = FixtureSpacesBackend(rows: [local, relay])
        let m = model(HandAccount("you@example.com"), backend: backend)
        await m.refresh()
        #expect(m.registrySpaces.map(\.id) == [local.id, relay.id])
        // Every later read waits: the poll's, asked before the sign-out, then the sign-out's own.
        let poll = Held<Void>(), own = Held<Void>()
        backend.onListRead = { count in try? await (count == 2 ? poll : own).value() }
        let polling = Task { await m.refresh() }
        await eventually("the poll's read") { poll.count == 1 }
        await m.signOut()
        #expect(m.registrySpaces.map(\.id) == [local.id])
        await eventually("a read of its own") { own.count == 1 }
        poll.answer(.success(()))
        await polling.value
        #expect(m.registrySpaces.map(\.id) == [local.id])
        own.answer(.success(()))
    }

    @Test func teamsAnsweredAfterASignOutAreDropped() async {
        let account = HandAccount("you@example.com")
        let m = model(account)
        let teams = HeldTeams()
        m.teamsReader = teams
        for result: Result<AppTeamsInput, Error> in [.failure(CuaError.Unauthenticated(message: "expired")),
                                                    .success(FixtureTeams().current)] {
            // A session stored without a sign-in, as at a launch.
            account.confirm("you@example.com")
            m.attachLive(nil)
            let read = Task { await m.reloadTeams() }
            await eventually("the read") { teams.teamsHeld.count == 1 }
            await m.signOut()
            teams.teamsHeld.answer(result)
            await read.value
            #expect(m.teamsState == .signedOut)
        }
    }

    @Test func aRemovalNoteAnsweredAfterASignOutIsDropped() async {
        let account = HandAccount("you@example.com")
        let m = model(account)
        let teams = HeldTeams()
        m.teamsReader = teams
        let read = Task { await m.reloadShareRemovals() }
        await eventually("the read") { teams.removalsHeld.count == 1 }
        await m.signOut()
        teams.removalsHeld.answer(.success([AppShareRemovalInput(who: "bob@example.com", machineName: "studio")]))
        await read.value
        #expect(m.shareRemovalNote == nil)
    }

    @Test func devicesAnsweredAfterASignOutAreDropped() async {
        let devices = HeldDevices()
        let m = DevicesModel(devices: devices, presence: FixturePresence())
        m.signedIn = true
        let read = Task { await m.refresh() }
        await eventually("the read") { devices.held.count == 1 }
        m.signedIn = false
        devices.held.answer(.success(()))
        await read.value
        #expect(m.snapshot == nil)
        #expect(m.approval == nil && m.refreshedAt == nil)
    }

    /// Signed in as someone else with no sign-out between.
    @Test func anotherAccountDoesNotInheritTheLastOnesDevices() async {
        let account = HandAccount("a@example.com")
        let devices = HeldDevices()
        devices.holdsSnapshot = false
        let m = model(account, devices: devices)
        await m.devices.refresh()
        #expect(m.devices.snapshot != nil)
        let signIn = Task { await m.beginSignIn() }
        await eventually("the browser") { account.browser.count == 1 }
        account.confirm("b@example.com")
        await signIn.value
        #expect(m.identity == "b@example.com")
        #expect(m.devices.snapshot == nil)
    }

    @Test func approvingOneDeviceLeavesAnothersPromptOpen() async throws {
        let devices = HeldDevices()
        devices.holdsSnapshot = false
        let m = DevicesModel(devices: devices, presence: FixturePresence())
        m.signedIn = true
        await m.refresh()
        m.closeEnroll()
        let prompts = m.view.approvals
        let first = try #require(prompts.first), second = try #require(prompts.last)
        try #require(first.deviceId != second.deviceId)
        m.openApproval(second, in: .main)
        m.setCode("K7QX-M2RP")
        let approve = Task { await m.approve() }
        await eventually("the approval") { devices.approving.count == 1 }
        m.openApproval(first, in: .main)
        devices.approving.answer(.success(()))
        await approve.value
        #expect(m.approval?.deviceId == first.deviceId)
    }

    /// Signed out while a check for the signed-in account runs: sharing
    /// pauses now, not at the next periodic check.
    @Test func aSignOutDuringAnAccountCheckStillPausesSharing() async {
        let host = FixtureHost()
        let account = FakeAccountTokens()
        account.token = "tok-ada"
        let ada = AppHostAccount(id: "user-1", email: "ada@example.com", display: "Ada")
        var who: AppHostAccount? = ada
        let m = HostModel(host: host)
        account.wire(m)
        m.currentAccount = { who }
        m.openForm()
        await m.submit()
        await m.reconcileAccount()
        let token = Held<String?>()
        m.accountToken = { _ in try await token.value() }
        let check = Task { await m.reconcileAccount() }
        await eventually("the check") { token.count == 1 }
        who = nil
        let out = Task { await m.reconcileAccount() }
        await out.value
        m.accountToken = { _ in nil }
        token.answer(.success("tok-ada"))
        await check.value
        #expect(host.calls.last == "pause")
    }
}

// MARK: - The window

private final class SettableWindow: NSWindow {
    var visibleNow = true
    override var occlusionState: NSWindow.OcclusionState { visibleNow ? [.visible] : [] }
}

@MainActor
@Suite("Web UI window hardening", .serialized)
struct WebUIWindowHardeningTests {
    private func entry(_ id: String) -> [String: Any] {
        let rect: [String: Any] = ["x": 0, "y": 0, "width": 100, "height": 80]
        return ["surfaceId": id, "spaceId": "a", "tier": "full", "interactive": true, "rect": rect, "clip": rect,
                "radius": 0, "occluded": false, "visible": true]
    }

    private func controller() -> WebUIWindowController {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cua-hardening-\(UUID().uuidString)")
        return WebUIWindowController(model: AppModel(
            backend: FixtureSpacesBackend(), keyvault: KeyvaultModel(client: nil),
            onboarding: OnboardingModel(statePath: dir.appendingPathComponent("onboarding.json").path),
            settingsPath: dir.appendingPathComponent("settings.json").path, telemetry: FixtureTelemetry()))
    }

    /// The video handler takes messages from the page only, as the bridge does.
    @Test func onlyThePageItselfPlacesVideo() async throws {
        let c = controller()
        defer { c.window?.close() }
        let video = try #require(c.videoSurfaces)
        // A real page and a frame inside it, both posting to the handler.
        let html = """
        <script>window.webkit.messageHandlers.cuaVideo.postMessage(\(try json(["type": "surfaces", "update": [entry("page")], "remove": []])))</script>
        <iframe srcdoc='<script>window.webkit.messageHandlers.cuaVideo.postMessage(\(try json(["type": "surfaces", "update": [entry("frame")], "remove": []])))</script>'></iframe>
        """
        c.webView.navigationDelegate = nil
        c.webView.loadHTMLString(html, baseURL: WebUISchemeHandler.startURL)
        await eventually("the page's slot") { video.surfaces["page"] != nil }
        try await Task.sleep(for: .milliseconds(500))
        #expect(Array(video.surfaces.keys) == ["page"])
        // The page's own handler at another origin.
        c.webView.loadHTMLString(html.replacingOccurrences(of: "\"page\"", with: "\"other\""),
                                 baseURL: URL(string: "https://example.com/"))
        try await Task.sleep(for: .seconds(1))
        #expect(video.surfaces["other"] == nil)
    }

    private func json(_ object: Any) throws -> String {
        String(decoding: try JSONSerialization.data(withJSONObject: object), as: UTF8.self)
    }

    /// Hidden, its last slot goes (nothing watches the window then), shown
    /// again: the next slot streams.
    @Test func videoResumesWhenTheWindowWasShownWithNoSlot() async {
        let window = SettableWindow(contentRect: NSRect(x: 0, y: 0, width: 400, height: 300), styleMask: [.titled],
                                    backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        let webView = WKWebView(frame: NSRect(x: 0, y: 0, width: 400, height: 300))
        window.contentView = webView
        let video = WebUIVideoSurfaces(webView: webView) { _, _ in OfflineStreamSourceProvider() }
        video.handle(["type": "surfaces", "update": [entry("a")], "remove": [String]()])
        window.visibleNow = false
        video.setPaused(true)
        video.handle(["type": "surfaces", "update": [[String: Any]](), "remove": ["a"]])
        window.visibleNow = true
        video.handle(["type": "surfaces", "update": [entry("b")], "remove": [String]()])
        #expect(!video.paused)
        video.removeAll()
    }

    /// A page whose process keeps crashing says so instead of reloading forever.
    @Test func aPageThatKeepsCrashingStopsReloading() async {
        let c = controller()
        defer { c.window?.close() }
        c.webView.stopLoading()
        for _ in 0..<4 { c.webViewWebContentProcessDidTerminate(c.webView) }
        await eventually("the error page") { c.webView.url?.absoluteString == "about:blank" }
    }
}

// MARK: - The control server

@Suite("Control file ownership")
struct ControlFileOwnershipTests {
    /// The copy of the app that quits last must not hide the one still running.
    @Test func stoppingLeavesAnotherCopysControlFile() async throws {
        let dir = try tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let file = dir.appendingPathComponent("spaces-control.json")
        let actions = SpacesControlServer.Actions(resolve: { $0 }, openViewer: { _ in })
        let old = SpacesControlServer(file: file, actions: actions, token: "old")
        old.start()
        for _ in 0..<200 where !FileManager.default.fileExists(atPath: file.path) {
            try await Task.sleep(for: .milliseconds(20))
        }
        try SpacesControlServer.writeControlFile(at: file, port: 4242, token: "new")
        old.stop()
        let left = try #require(try? String(contentsOf: file, encoding: .utf8))
        #expect(left.contains("new"))
    }

    /// The bearer token is never readable by others, whatever permissions
    /// the file it replaces had.
    @Test func aReadableOlderFileDoesNotMakeTheTokenReadable() throws {
        let dir = try tempDir()
        defer { try? FileManager.default.removeItem(at: dir) }
        let file = dir.appendingPathComponent("spaces-control.json")
        try Data("{}".utf8).write(to: file)
        try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: file.path)
        try SpacesControlServer.writeControlFile(at: file, port: 4242, token: "secret")
        #expect(SpacesControlServer.controlFileToken(at: file) == "secret")
        #expect(try FileManager.default.attributesOfItem(atPath: file.path)[.posixPermissions] as? Int == 0o600)
        #expect(try FileManager.default.contentsOfDirectory(atPath: dir.path) == ["spaces-control.json"])
    }
}
