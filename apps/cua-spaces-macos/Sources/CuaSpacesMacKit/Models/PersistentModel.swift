// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import AppKit
import CuaSDK
import CuaSpacesFFI
import Foundation
import Observation
import UserNotifications

/// What every feature that needs this app's background service (`cua daemon`)
/// says when it isn't running: one plain line, never "daemon".
public let serviceDownMessage = "Cua\u{2019}s background service isn\u{2019}t running. Reopen Cua Spaces."

/// Runs one Spaces tool (the daemon's `CallSpaceTool`) and answers its JSON.
public protocol AgentsToolRunning: AnyObject, Sendable {
    func agentsTool(_ tool: String, _ args: [String: Any]) async throws -> Any
}

/// A tool's error, as the daemon worded it.
public struct AgentsToolError: LocalizedError {
    public let message: String
    public var errorDescription: String? { message }
}

extension LiveSpacesBackend: AgentsToolRunning {
    public func agentsTool(_ tool: String, _ args: [String: Any]) async throws -> Any {
        let data = try JSONSerialization.data(withJSONObject: args)
        let r = try await cua.spaces().callToolJson(tool: tool, argumentsJson: String(decoding: data, as: UTF8.self))
        if r.isError {
            throw AgentsToolError(message: r.text.hasPrefix("error: ") ? String(r.text.dropFirst(7)) : r.text)
        }
        return (try? JSONSerialization.jsonObject(with: Data(r.text.utf8))) ?? r.text
    }
}

private func json(_ v: Any) -> String {
    (try? JSONSerialization.data(withJSONObject: v)).map { String(decoding: $0, as: UTF8.self) } ?? "{}"
}

private extension Dictionary where Key == String, Value == Any {
    func arr(_ k: String) -> [[String: Any]] { (self[k] as? [Any] ?? []).compactMap { $0 as? [String: Any] } }
}

/// The Agents, Drive and Notifications pages: the app core's `agents.*`,
/// `drive.*` and `notifications.*` over the daemon's tools. Allowing an agent
/// on a computer and approving a drive request ask for presence in the
/// daemon (Touch ID) first.
@MainActor @Observable
public final class PersistentModel {
    private let tools: AgentsToolRunning?
    /// This machine's Space id when it is set up for access.
    public var thisMachine: String?
    var agentsInput: [String: Any] = ["agents": []]
    public private(set) var agentsState = appAgentsInitial()
    var driveInput: [String: Any] = ["requests": [], "grants": [], "home": userHome()]
    public private(set) var driveState = appDriveInitial()
    /// Shows a path in Finder (the mount, a conflict's copy).
    public var reveal: (String) -> Void = { path in
        // The daemon may answer `~/Cua Volume`.
        let full = homeExpanded(path)
        NSWorkspace.shared.activateFileViewerSelecting([URL(fileURLWithPath: full)])
    }
    public private(set) var feed: [AppNotificationInput] = []
    /// The Space each feed entry is about, by id (the core's input has no
    /// Space; the web page's Open Space reads it).
    private var feedSpaces: [String: String] = [:]
    /// Cua Volume's sync status (the menu bar's sync line), when read.
    public private(set) var driveSync: AppDriveSyncInput?
    /// `volume_storage`'s backend (the menu hides sync on this Mac's store
    /// with no other device).
    public private(set) var driveBackend: String?
    /// Posts one system notification.
    public var post: ((AppSystemNote) -> Void)?
    /// Reads and writes the last-seen marker (the app settings file).
    public var seenMs: () -> UInt64 = { 0 }
    public var saveSeenMs: (UInt64) -> Void = { _ in }
    /// The clock the pages' relative times read (tests pin it).
    public var now: () -> Date = Date.init

    public init(tools: AgentsToolRunning?) {
        self.tools = tools
    }

    func typedAgents() -> AppAgentsInput {
        var i = agentsInput
        i["thisMachine"] = thisMachine
        return (try? appAgentsInputFromJson(json: json(i))) ?? appAgentsInputFromJsonFallback()
    }

    private func appAgentsInputFromJsonFallback() -> AppAgentsInput {
        try! appAgentsInputFromJson(json: "{\"agents\":[]}")
    }

    public func agentsView() -> AppAgentsView {
        appAgentsView(input: typedAgents(), state: agentsState, nowMs: UInt64(now().timeIntervalSince1970 * 1000))
    }

    public func driveView() -> AppDriveView {
        var i = driveInput
        i["nowMs"] = UInt64(now().timeIntervalSince1970 * 1000)
        return appDriveView(input: (try? appDriveInputFromJson(json: json(i))) ?? (try! appDriveInputFromJson(json: "{}")),
                            state: driveState)
    }

    public func notificationsView() -> AppNotificationsView {
        appNotificationsView(feed: feed, nowMs: UInt64(now().timeIntervalSince1970 * 1000))
    }

    // MARK: - Agents

    private func call(_ tool: String, _ args: [String: Any] = [:]) async throws -> [String: Any] {
        guard let tools else { throw AgentsToolError(message: serviceDownMessage) }
        return (try await tools.agentsTool(tool, args) as? [String: Any]) ?? [:]
    }

    /// Persistent agents on this machine, once listed.
    public var agentCount: Int { (agentsInput["agents"] as? [Any])?.count ?? 0 }

    public func loadAgents() async {
        _ = try? await listAgents()
    }

    /// Reads the agents again and answers them (`PersistentAgentInput`
    /// records); a failed read throws and leaves the list as it was.
    @discardableResult
    func listAgents() async throws -> [[String: Any]] {
        let r = try await call("persistent_agent_list")
        let agents = r.arr("agents").map { a in
            ["name": a["name"] ?? "", "harness": a["harness"] ?? "", "space": a["space"] ?? "",
             "paused": a["paused"] ?? false, "spaceState": a["space_state"] ?? "running",
             "runId": a["run_id"] ?? NSNull(), "savedMs": a["saved_ms"] ?? 0,
             "lastError": a["last_error"] ?? NSNull()] as [String: Any]
        }
        agentsInput["agents"] = agents
        return agents
    }

    /// The daemon's tools answer here (no daemon: the agents can't be read).
    var canCallTools: Bool { tools != nil }

    /// One of the daemon's tools, its answer as is (the web UI's Volume,
    /// Storage and Notifications read the same tools this model runs).
    func daemonTool(_ tool: String, _ args: [String: Any] = [:]) async throws -> Any {
        guard let tools else { throw AgentsToolError(message: serviceDownMessage) }
        return try await tools.agentsTool(tool, args)
    }

    /// One run's events after `cursor`: the `agent_events` tool's answer as is.
    func runEvents(space: String, runId: String, cursor: UInt64, max: UInt32?) async throws -> [String: Any] {
        var args: [String: Any] = ["space": space, "run_id": runId, "cursor": cursor]
        if let max { args["max"] = max }
        return try await call("agent_events", args)
    }

    /// Starts a coding agent in a Space (`agent_start`): its answer as is
    /// (`run_id`, `agent`, `space`, ...). Saved provider keys the harness
    /// reads are forwarded by the daemon without being named here.
    /// With `resumeSession`, the run continues that session of the agent's
    /// own (a chat from `agent_threads`) in `cwd`, its folder.
    func startRun(space: String, agent: String, prompt: String, repo: String?, branch: String?, model: String?,
                  envFromHost: [String], cwd: String? = nil, resumeSession: String? = nil,
                  resumeContext: String? = nil, effort: String? = nil) async throws -> [String: Any] {
        var args: [String: Any] = ["space": space, "agent": agent, "prompt": prompt]
        if let repo { args["repo"] = repo }
        if let branch { args["branch"] = branch }
        if let model { args["model"] = model }
        if let effort { args["effort"] = effort }
        if !envFromHost.isEmpty { args["env_from_host"] = envFromHost }
        if let cwd { args["cwd"] = cwd }
        if let resumeSession { args["resume_session"] = resumeSession }
        if let resumeContext { args["resume_context"] = resumeContext }
        return try await call("agent_start", args)
    }

    /// Sends a reply to a run (`agent_message`): queued while a turn runs,
    /// or the turn is interrupted first with `force`.
    func sendMessage(space: String, runId: String, text: String, force: Bool) async throws -> [String: Any] {
        var args: [String: Any] = ["space": space, "run_id": runId, "text": text]
        if force { args["force"] = true }
        return try await call("agent_message", args)
    }

    /// The selected agent's home (`agents/<name>/`, recursively, files only),
    /// its routines, every computer grant and the recent audit: the core's
    /// input records (`AgentsInput`). The web UI's `agents.detail` answers it.
    func detail(_ name: String) async throws -> [String: Any] {
        var files: [[String: Any]] = []
        var queue = ["agents/\(name)/"]
        var folders = 0
        while !queue.isEmpty, folders < 50, files.count < 500 {
            folders += 1
            let path = queue.removeFirst()
            for e in try await call("volume_ls", ["path": path]).arr("entries") {
                if e["folder"] as? Bool == true { queue.append(e["path"] as? String ?? "") }
                else { files.append(["path": e["path"] ?? "", "name": e["name"] ?? "", "size": e["size"] ?? 0]) }
            }
        }
        let routines = try await call("routine_list", ["agent": name]).arr("routines").map { r in
            ["id": r["id"] ?? "", "title": r["title"] ?? "", "label": r["label"] ?? "",
             "enabled": (r["isEnabled"] as? Bool) ?? true] as [String: Any]
        }
        let access = try await call("computer_access_list", ["audit": 20])
        return [
            "home": files,
            "routines": routines,
            "grants": access.arr("grants").map { ["agent": $0["agent"] ?? "", "machine": $0["machine"] ?? "", "revoked": $0["revoked"] ?? false] },
            "audit": access.arr("audit").map { ["tsMs": $0["ts_ms"] ?? 0, "action": $0["action"] ?? "", "principal": $0["principal"] ?? "", "path": $0["path"] ?? "", "detail": $0["detail"] ?? ""] },
        ]
    }

    private func loadDetail(_ name: String) async throws {
        for (k, v) in try await detail(name) { agentsInput[k] = v }
    }

    /// A home file's text and versions (`OpenFileInput`).
    func readFile(_ path: String) async throws -> [String: Any] {
        async let f = call("volume_read", ["path": path])
        async let h = call("volume_history", ["path": path])
        let (file, history) = try await (f, h)
        let binary = file["encoding"] as? String == "base64"
        return ["path": path, "text": binary ? "" : (file["content"] ?? ""), "binary": binary,
                "versions": history.arr("versions").map { ["version": $0["version"] ?? "", "modifiedMs": $0["modified_ms"] ?? 0, "deleted": $0["deleted"] ?? false, "latest": $0["latest"] ?? false] }]
    }

    /// Runs one of the core's changes (`AgentsRequest`) with the daemon's tools.
    func perform(_ request: AppAgentsRequest) async throws {
        switch request {
        case .load, .readFile: break
        case let .pause(name): _ = try await call("agent_pause", ["name": name])
        case let .resume(name): _ = try await call("agent_resume", ["name": name])
        case let .restore(path, version):
            _ = try await call("volume_restore", ["path": path, "version": version])
        case let .addRoutine(agent, title, prompt, everyMinutes, dailyAt, weeklyOn):
            var args: [String: Any] = ["agent": agent, "title": title, "prompt": prompt]
            if let m = everyMinutes { args["every_minutes"] = m }
            if let d = dailyAt { args["daily_at"] = d }
            if let w = weeklyOn { args["weekly_on"] = w }
            _ = try await call("routine_add", args)
        case let .setRoutine(id, enabled): _ = try await call("routine_set_enabled", ["id": id, "enabled": enabled])
        case let .removeRoutine(id): _ = try await call("routine_remove", ["id": id])
        case let .allow(agent, machine): _ = try await call("computer_access_grant", ["agent": agent, "machine": machine])
        case let .revoke(agent, machine): _ = try await call("computer_access_revoke", ["agent": agent, "machine": machine])
        }
    }

    public func send(_ action: AppAgentsAction) async {
        let before = agentsState
        agentsState = appAgentsReduce(input: typedAgents(), state: before, action: action)
        guard !before.busy, let request = agentsState.request else { return }
        do {
            switch request {
            case let .load(name): try await loadDetail(name)
            case let .readFile(path): agentsInput["file"] = try await readFile(path)
            case .pause, .resume:
                try await perform(request); await loadAgents()
            default:
                try await perform(request)
                if let n = agentsState.selected { try? await loadDetail(n) }
            }
            agentsState = appAgentsReduce(input: typedAgents(), state: agentsState, action: .done)
        } catch {
            agentsState = appAgentsReduce(input: typedAgents(), state: agentsState,
                                          action: .failed(error: error.localizedDescription))
        }
    }

    // MARK: - Drive

    public func sendDrive(_ action: AppDriveAction?) async {
        let before = driveState
        if let action { driveState = appDriveReduce(state: before, action: action) }
        guard action == nil || !before.busy, let request = driveState.request else { return }
        do {
            switch request {
            case .load: break
            case .mountAndReveal:
                let status = try await call("volume_mount")
                guard status["state"] as? String == "mounted", let path = status["path"] as? String else {
                    throw AgentsToolError(message: status["detail"] as? String ?? "The volume could not be mounted")
                }
                reveal(path)
            case let .approve(id): _ = try await call("volume_approve", ["request_id": id])
            case let .deny(id): _ = try await call("volume_deny", ["request_id": id])
            case let .revoke(id): _ = try await call("volume_revoke", ["grant_id": id])
            case let .reveal(path): reveal(path)
            case let .resolve(path): _ = try await call("volume_sync_resolve", ["path": path])
            }
            async let rq = call("volume_requests")
            async let gr = call("volume_grants")
            let (q, g) = try await (rq, gr)
            await refreshDriveSync()
            let listed: [String: Any] = [
                "requests": q.arr("requests").map { ["id": $0["id"] ?? "", "principal": $0["principal"] ?? "", "prefix": $0["prefix"] ?? "", "mode": $0["mode"] ?? "r", "reason": $0["reason"] ?? ""] },
                "grants": g.arr("grants").map { ["id": $0["id"] ?? "", "principal": $0["principal"] ?? "", "prefix": $0["prefix"] ?? "", "mode": $0["mode"] ?? "r", "revoked": $0["revoked"] ?? false] },
            ]
            for (k, v) in listed { driveInput[k] = v }
            driveState = appDriveReduce(state: driveState, action: .done)
        } catch {
            driveState = appDriveReduce(state: driveState, action: .failed(error: error.localizedDescription))
        }
    }

    /// Reads the mount and the sync status (each on its own: a daemon
    /// without them leaves the page as it was, with no mount and no sync).
    public func refreshDriveSync() async {
        async let m = try? call("volume_mount_status")
        async let s = try? call("volume_sync_status")
        let (mount, sync) = await (m, s)
        driveInput["mount"] = mount ?? NSNull()
        driveInput["sync"] = sync ?? NSNull()
        driveSync = sync.flatMap { try? appDriveSyncFromJson(json: json($0)) }
    }

    /// Reads the sync status alone (the menu bar polls it).
    public func refreshSync() async {
        driveBackend = (try? await call("volume_storage"))?["backend"] as? String
        let sync = try? await call("volume_sync_status")
        driveSync = sync.flatMap { try? appDriveSyncFromJson(json: json($0)) }
    }

    // MARK: - Notifications

    /// Polls overlap (the timer, one after each change): one asked before
    /// the newest answer is dropped.
    @ObservationIgnored private var pollsAsked = 0
    @ObservationIgnored private var pollShown = 0

    /// One poll of the feed: post what the core says, save the marker.
    public func pollNotifications() async {
        pollsAsked += 1
        let read = pollsAsked
        guard let r = try? await call("notifications_list") else { return }
        let rows = r.arr("notifications").map { n in
            ["id": n["id"] ?? "", "atMs": n["at_ms"] ?? 0, "agent": n["agent"] ?? NSNull(), "kind": n["kind"] ?? "",
             "title": n["title"] ?? "", "body": n["body"] ?? "", "read": n["read"] ?? false] as [String: Any]
        }
        guard let typed = try? appNotificationsFromJson(json: json(rows)) else { return }
        guard read >= pollShown else { return }
        pollShown = read
        feed = typed
        feedSpaces = Dictionary(r.arr("notifications").compactMap { n -> (String, String)? in
            guard let id = n["id"] as? String, let space = n["space"] as? String, !space.isEmpty else { return nil }
            return (id, space)
        }, uniquingKeysWith: { a, _ in a })
        let seen = seenMs()
        let plan = appNotificationsPlan(feed: typed, seenMs: seen)
        plan.post.forEach { post?($0) }
        if plan.seenMs != seen { saveSeenMs(plan.seenMs) }
    }

    // A refused change throws: the page must not show it as done.

    public func markAllRead() async throws {
        _ = try await call("notifications_ack", ["ids": [String]()])
        await pollNotifications()
    }

    /// Marks these entries read (one was opened); none marks nothing, never
    /// all (the daemon reads an empty list as every entry).
    public func markRead(ids: [String]) async throws {
        guard !ids.isEmpty else { return }
        _ = try await call("notifications_ack", ["ids": ids])
        await pollNotifications()
    }

    /// Deletes these entries for good; none deletes nothing, never all.
    public func deleteNotifications(ids: [String]) async throws {
        guard !ids.isEmpty else { return }
        _ = try await call("notifications_delete", ["ids": ids])
        await pollNotifications()
    }

    /// Deletes every entry.
    public func deleteAllNotifications() async throws {
        _ = try await call("notifications_delete", ["ids": [String](), "all": true])
        await pollNotifications()
    }

    /// The feed as the web page reads it (`NotificationInput`): the core's
    /// entries, each with the Space it is about when it has one.
    func feedRows() -> [[String: Any]] {
        feed.map { n in
            var row = (BridgeValue.encode(n) as? [String: Any]) ?? [:]
            row["space"] = feedSpaces[n.id] ?? NSNull()
            return row
        }
    }

    /// Polls every `seconds` while the app runs (the daemon owns the feed).
    public func startPolling(every seconds: Double = 5) -> Task<Void, Never> {
        Task { [weak self] in
            while !Task.isCancelled {
                await self?.pollNotifications()
                await self?.refreshSync()
                try? await Task.sleep(for: .seconds(seconds))
            }
        }
    }
}

/// System notifications for the daemon's feed. Only a bundled app posts
/// them (a test process has no notification identity).
@MainActor
final class AgentNotifier {
    static let shared = AgentNotifier()

    func post(_ note: AppSystemNote) {
        guard DeviceNotifier.available else { return }
        let center = UNUserNotificationCenter.current()
        // Its click opens the main UI too.
        center.delegate = DeviceNotifier.shared
        let content = UNMutableNotificationContent()
        content.title = note.title
        content.body = note.body
        let request = UNNotificationRequest(identifier: "agent-\(note.id)", content: content, trigger: nil)
        Task {
            guard await PermissionRequester.notificationsAuthorized(center) else { return }
            try? await center.add(request)
        }
    }
}
