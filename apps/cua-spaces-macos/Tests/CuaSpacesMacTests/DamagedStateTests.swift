// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import CuaSpacesFFI
@testable import CuaSpacesMacKit
import Foundation
import Testing

/// Truncated or garbage state files must not crash the app or lose what they
/// held: the app starts from the defaults and keeps the file as
/// `<name>.damaged`, the way the core keeps settings.json.
@MainActor
@Suite("Damaged state files")
struct DamagedStateTests {
    static let garbage = ["{", "{\"completed\": tru", "", "null", "[]", "\u{0}\u{1}garbage", "\"a string\""]

    func temp(_ name: String, _ text: String) throws -> String {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("cua-damaged-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        let path = dir.appendingPathComponent(name).path
        try Data(text.utf8).write(to: URL(fileURLWithPath: path))
        return path
    }

    @Test func aDamagedOnboardingFileMakesTheFirstRunDueAndIsKept() throws {
        for text in Self.garbage {
            let path = try temp("onboarding.json", text)
            let m = OnboardingModel(statePath: path)
            #expect(m.completed == false, "\(text.debugDescription)")
            #expect(String(data: FileManager.default.contents(atPath: path + ".damaged") ?? Data(), encoding: .utf8) == text)
            // Finishing writes a good file over it; the copy stays.
            m.finish(mode: .host)
            #expect(OnboardingModel(statePath: path).completed)
            #expect(FileManager.default.fileExists(atPath: path + ".damaged"))
        }
    }

    @Test func aDamagedChecklistStartsEmptyAndIsKept() throws {
        for text in Self.garbage {
            let path = try temp("checklist.json", text)
            let m = ChecklistModel(path: path)
            #expect(m.state.done.isEmpty && !m.state.dismissed, "\(text.debugDescription)")
            #expect(String(data: FileManager.default.contents(atPath: path + ".damaged") ?? Data(), encoding: .utf8) == text)
        }
    }

    @Test func aGoodOrMissingFileKeepsNothing() throws {
        let good = try temp("onboarding.json", "{\"completed\":true,\"mode\":\"host\"}")
        #expect(OnboardingModel(statePath: good).completed)
        #expect(!FileManager.default.fileExists(atPath: good + ".damaged"))
        let missing = FileManager.default.temporaryDirectory.appendingPathComponent("nope-\(UUID().uuidString)/checklist.json").path
        _ = ChecklistModel(path: missing)
        #expect(!FileManager.default.fileExists(atPath: missing + ".damaged"))
    }

    // MARK: - Settings that are there but cannot be read

    /// Root reads whatever the mode says.
    static let modesHold = getuid() != 0
    private func mode(_ path: String, _ mode: Int) throws {
        try FileManager.default.setAttributes([.posixPermissions: mode], ofItemAtPath: path)
    }
    private func text(_ path: String) -> String? {
        FileManager.default.contents(atPath: path).flatMap { String(data: $0, encoding: .utf8) }
    }
    private static let good = #"{"menuBar":true,"notchPinned":["a"],"dismissedAccess":["imp-1"],"lastSeenVersion":"0.1.0 (1)"}"#
    private func model(_ path: String) -> AppModel {
        AppModel(backend: FixtureSpacesBackend(), keyvault: KeyvaultModel(client: nil, clock: { fixtureNow }),
                 onboarding: OnboardingModel(statePath: nil), settingsPath: path, telemetry: FixtureTelemetry())
    }

    @Test(.enabled(if: modesHold)) func aLaunchNeverWritesOverSettingsItCouldNotRead() throws {
        let path = try temp("settings.json", Self.good)
        try mode(path, 0)
        UpdateRefresh.record(settingsPath: path, version: "0.2.0", build: "2", onboarded: true)
        try mode(path, 0o600)
        #expect(text(path) == Self.good)
        UpdateRefresh.record(settingsPath: path, version: "0.2.0", build: "2", onboarded: true)
        let after = appSettingsLoad(path: path)
        #expect(after.menuBar && after.lastSeenVersion == "0.2.0 (2)")
    }

    @Test(.enabled(if: modesHold)) func changesHoldForTheRunAndJoinTheFileOnceItCanBeRead() throws {
        let path = try temp("settings.json", Self.good)
        try mode(path, 0)
        let m = model(path)
        #expect(!m.settings.menuBar)
        m.settings.autoConnect = false
        m.saveSettings()
        #expect(!m.settings.autoConnect)
        try mode(path, 0o600)
        #expect(text(path) == Self.good)
        m.settings.keyvaultSiteIcons = false
        m.saveSettings()
        let saved = appSettingsLoad(path: path)
        #expect(saved == m.settings)
        #expect(saved.menuBar && saved.notchPinned == ["a"] && saved.lastSeenVersion == "0.1.0 (1)")
        #expect(!saved.autoConnect && !saved.keyvaultSiteIcons)
        #expect(m.keyvault.dismissed == ["imp-1"] && m.notch.state.pinned == ["a"])
        // From here on the app's settings are the file's: a later choice back to the default is kept.
        m.settings.menuBar = false
        m.saveSettings()
        #expect(!appSettingsLoad(path: path).menuBar)
    }

    @Test func everySettingJoins() {
        let s = appSettingsLoad(path: "/nonexistent/settings.json")
        #expect(SettingsFile.experimentFields.count == Mirror(reflecting: s.experiments).children.count)
        #expect(SettingsFile.fields.count - SettingsFile.experimentFields.count == Mirror(reflecting: s).children.count - 1)
    }

    @Test func theLatestDamagedFileReplacesAnOlderCopyAndAnIdenticalOneIsNotCopiedAgain() throws {
        let path = try temp("x.json", "first")
        #expect(DamagedFile.keep(path) == path + ".damaged")
        try Data("second, longer".utf8).write(to: URL(fileURLWithPath: path))
        DamagedFile.keep(path)
        #expect(String(data: FileManager.default.contents(atPath: path + ".damaged") ?? Data(), encoding: .utf8) == "second, longer")
        #expect(DamagedFile.keep(path + "-missing") == nil)
    }
}
