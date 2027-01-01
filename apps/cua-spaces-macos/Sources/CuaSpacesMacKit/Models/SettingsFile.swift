// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import CuaSpacesFFI
import Foundation

/// settings.json as the app reads and saves it. The core keeps a damaged file
/// as `.damaged`; one that is there but could not be read (its permissions, a
/// disk error) reads as the defaults too, and saving those would replace
/// settings nobody has seen. So nothing is written over such a file: changes
/// hold for the run, and join what it holds once it can be read.
struct SettingsFile {
    let path: String
    /// What the run started from while the file could not be read; nil once
    /// its settings are known.
    private var unread: AppSettings?

    init(path: String) { self.path = path }

    /// The file is there but cannot be read.
    static func unreadable(_ path: String) -> Bool {
        let fd = open(path, O_RDONLY | O_CLOEXEC)
        guard fd < 0 else {
            close(fd)
            return false
        }
        return errno != ENOENT
    }

    mutating func load() -> AppSettings {
        let blocked = Self.unreadable(path)
        let settings = appSettingsLoad(path: path)
        unread = blocked ? settings : nil
        return settings
    }

    /// Saves `settings` and returns them, joined with the file's own when it
    /// could not be read before.
    mutating func save(_ settings: AppSettings) -> AppSettings {
        var next = settings
        if let start = unread {
            guard !Self.unreadable(path) else { return settings }
            next = Self.join(changes: settings, since: start, into: appSettingsLoad(path: path))
            unread = nil
        }
        try? appSettingsSave(path: path, settings: next)
        return next
    }

    /// `saved` with every setting that differs between `start` and `now`.
    static func join(changes now: AppSettings, since start: AppSettings, into saved: AppSettings) -> AppSettings {
        var joined = saved
        for take in fields { take(now, start, &joined) }
        return joined
    }

    typealias Take = @Sendable (_ now: AppSettings, _ start: AppSettings, _ joined: inout AppSettings) -> Void

    private static func field<T: Equatable>(_ key: WritableKeyPath<AppSettings, T> & Sendable) -> Take {
        { now, start, joined in
            if now[keyPath: key] != start[keyPath: key] { joined[keyPath: key] = now[keyPath: key] }
        }
    }

    /// One per setting (a test counts them against `AppSettings`). The
    /// experiments go one by one: each is its own switch.
    static let fields: [Take] = experimentFields + [
        field(\.hotkey), field(\.menuBar), field(\.theme), field(\.defaultLocation), field(\.hideInFullScreen),
        field(\.notificationsSeenMs), field(\.lastSeenVersion), field(\.updateChannel), field(\.launchAtLogin),
        field(\.dismissedAccess), field(\.notchPinned), field(\.keyvaultSiteIcons), field(\.teleportChoices),
        field(\.autoConnect), field(\.currentTeamId), field(\.tips), field(\.agentMenuShown),
        field(\.agentMenuHidden), field(\.agentMenuSeen), field(\.closeWindowKeepsRunning), field(\.closeNoticeOff),
    ]
    static let experimentFields: [Take] = [
        field(\.experiments.cuaVolume), field(\.experiments.ciRunners), field(\.experiments.tcpShares),
        field(\.experiments.mobile),
    ]
}
