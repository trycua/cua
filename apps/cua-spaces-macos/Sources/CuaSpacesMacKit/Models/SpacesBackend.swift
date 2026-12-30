// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import AppKit
import CuaSDK
import CuaSpacesFFI
import CuaSpaces
import CuaSpacesStreaming
import Foundation

/// The platform side of Spaces: the cua SDK calls the app makes. Every
/// decision about what they mean (names, status, grouping, what is allowed)
/// is the app core's; this only moves data.
/// What the repo cache holds and saved, in the plain words Settings shows
/// (the SDK's `repo_cache_status`; never a repository name).
public struct RepoCacheState: Equatable, Sendable {
    public var enabled: Bool
    public var repos: UInt32
    public var bytes: UInt64
    public var capBytes: UInt64
    /// `auto`, or the number of GB.
    public var sizeSetting: String
    /// `Repos: 3, 1.2 GB of 5 GB`.
    public var summary: String
    /// `Last week: 80% of clones came from the cache, about 2 minutes saved`.
    public var week: String
    public var hits: UInt32
    public var misses: UInt32
    public var secondsSaved: UInt64

    public init(enabled: Bool, repos: UInt32, bytes: UInt64, capBytes: UInt64, sizeSetting: String,
                summary: String, week: String, hits: UInt32, misses: UInt32, secondsSaved: UInt64) {
        self.enabled = enabled; self.repos = repos; self.bytes = bytes; self.capBytes = capBytes
        self.sizeSetting = sizeSetting; self.summary = summary; self.week = week
        self.hits = hits; self.misses = misses; self.secondsSaved = secondsSaved
    }
}

public protocol SpacesBackend: AnyObject, Sendable {
    /// The registry, one row per Space, with a bounded reachability probe.
    func rows() async throws -> [AppSpaceRow]
    /// [`rows`] with how far the read got (the SDK's `Spaces.list_known`):
    /// this Mac's Spaces at once, your other computers as they answer.
    func listRead() async throws -> AppListRead
    /// Calls `onChange` (on an SDK thread) when the Space list changed, and
    /// once at the start (`Spaces.watch_list`): the daemon pushes it, so the
    /// list is read again when something happened. The watch lasts while the
    /// returned handle is kept; `nil` when this backend cannot push.
    func watchList(_ onChange: @escaping @Sendable () -> Void) async -> AnyObject?
    /// Creates a Space (`create_space`), reporting the SDK's create progress
    /// (pulling, booting, waiting for cua-spacesd, connecting) to `progress`
    /// on an SDK thread until it is ready; returns its id. `createId` (the
    /// pending row's id) is what `cancelCreate` finds it by. A cancelled
    /// create throws `CuaError.Cancelled`.
    func create(_ args: AppCreateSpaceArgs, createId: String,
                progress: @escaping @Sendable (SpaceCreateProgress) -> Void) async throws -> String
    /// Cancels a create still running (`cancel_create`, by the `createId`
    /// it was started with): returns once what it made is removed.
    func cancelCreate(createId: String) async throws
    /// The GPU option of each local runtime that has one (the SDK's
    /// `gpu_support`), for the New Space wizard; `nil` when unknown.
    func gpuChoices() async -> [AppGpuChoice]?
    /// Your machines that provide Spaces (the SDK's `Spaces.hosts()`), for
    /// the New Space wizard's Run on menu. Throws when they cannot be read
    /// or the lookup times out.
    func hosts() async throws -> [AppSpaceHost]
    /// The hostname a reachable Space's cua-spacesd reported at the last
    /// `rows()` probe (a relay machine's, to match its enrolled device).
    func reportedHostname(id: String) -> String?
    /// Adds a machine that already runs cua-spacesd.
    func add(url: String, token: String?, name: String?) async throws
    /// Deletes a created Space, or forgets one added by address.
    func remove(id: String, removeOnly: Bool) async throws
    /// Deletes several Spaces (`Spaces.delete_many`: running ones are
    /// turned off first); one result per id, in order.
    func deleteMany(ids: [String]) async -> [SpaceBulkResult]
    /// Takes you off Spaces shared with you (`Spaces.leave_many`); one
    /// result per id, in order.
    func leave(ids: [String]) async -> [SpaceBulkResult]
    /// Gives a Space a new name (`Spaces.rename`); its id stays the same.
    /// Only its owner can: a Space shared with you is refused.
    func rename(id: String, name: String) async throws
    /// A Space's network, clipboard and Volume settings as the web page's
    /// `network.get` answers them (`Spaces.network` and the Space's row).
    func network(id: String) async throws -> [String: Any]
    /// `network.set`: the preset word and lists (`Spaces.set_network`);
    /// `now` or `next_start`.
    func setNetwork(id: String, word: String, allow: [String], deny: [String], widen: Bool, tree: Bool, via: String?) async throws -> String
    /// `network.log`: what a Space tried to reach and its network blocked.
    func networkLog(id: String) async throws -> [[String: Any]]
    /// `network.ackNotice`: the one-time notice about the new default was shown.
    func ackNetworkNotice(id: String) async throws
    /// The Spaces on this machine whose "Exit through" is this machine (the
    /// notch's hotspot indicator stays on while there are any).
    func exitsThroughThisMachine() async -> [String]
    /// `spaces.setAccess`: a Space's clipboard and/or Volume setting.
    func setAccess(id: String, clipboard: String?, volume: String?) async throws
    /// `spaces.tree`: every Space's parent, depth and whether it may make
    /// children (`Spaces.list_known`).
    func spaceTree() async throws -> [[String: Any]]
    /// `children.set`: lets a Space make child Spaces, or stops it.
    func setChildren(id: String, enabled: Bool) async throws
    /// `budget.get` / `budget.set`: a Space's tree's budget and use.
    func treeBudget(id: String) async throws -> [String: Any]
    func setTreeBudget(id: String, limits: [String: Any]) async throws -> [String: Any]
    /// `services.list` / `services.control`: the commands a Space keeps running.
    func services(id: String) async throws -> [[String: Any]]
    func controlService(id: String, name: String, action: String) async throws
    /// Takes one of your machines (`relay:<machine>`) off the relay
    /// directory (`Spaces.relay_unregister`): Remove from account on the
    /// Machines page. The relay refuses one that is online.
    func relayUnregister(id: String) async throws
    /// The same for one of your computers, choosing what happens to the
    /// Spaces made on it (`Spaces.relay_unregister_computer`): detached
    /// (they come back when it is added again), or with `deleteSpaces`
    /// deleted too.
    func relayUnregisterComputer(id: String, deleteSpaces: Bool) async throws
    /// A machine's health as its own cua daemon checks it
    /// (`Spaces.machine_health`): `nil` for this Mac, else another of your
    /// machines by id, asked over the relay or mesh. The Machines page
    /// shows its warnings and failures as the machine's issues.
    func machineHealth(machine: String?) async throws -> AppMachinesViewHealth
    /// Turns a Space off (`on` false: suspended or stopped, as its provider
    /// can) or back on (`stop_space` / `start_space`).
    func setPower(id: String, on: Bool) async throws
    /// A stream source for the Space (desktop and per-window streams).
    func streamProvider(id: String) async throws -> SpaceStreamSourceProviding
    /// Local runtimes that are ready (`local_status().backends`), when known.
    func localBackends() async -> [String]?
    /// The local runtime doctor, when known: the ready backends and, for
    /// each one that is not, why (the check's detail).
    func localRuntimes() async -> (ready: [String], details: [String: String])?
    /// Which Lume macOS Spaces run on (`runtime.lume`: `auto`, `builtin`,
    /// `system`), when known.
    func lumeSource() async -> String?
    /// Sets `runtime.lume`.
    func setLumeSource(_ value: String) async throws
    /// Which engine local Linux Spaces run on (`runtime.linux`: `auto`,
    /// `builtin`, `system`), when known.
    func linuxSource() async -> String?
    /// Sets `runtime.linux`.
    func setLinuxSource(_ value: String) async throws
    /// Whether Spaces created without a location overflow into your linked
    /// clouds when this Mac is full (`placement.overflow`), when known.
    func placementOverflow() async -> Bool?
    /// Sets `placement.overflow`.
    func setPlacementOverflow(_ on: Bool) async throws
    /// Each kind of Space's runtime setting (`runtime.<kind>`, its path) and
    /// what is installed on this Mac for it (`runtime_kinds`), when known.
    func runtimeKinds() async -> [AppRuntimeKindInput]?
    /// What `path` is for `kind` (`container`, `vm`, `microvm`).
    func runtimeCheckPath(kind: String, path: String) async throws -> AppRuntimePathCheck
    /// Writes a runtime setting (`runtime.container`, `runtime.vm_path`), or
    /// unsets it (`nil`).
    func setRuntimeSetting(key: String, value: String?) async throws
    /// The repo cache (Settings, General): on or off, what it holds and what
    /// the last week saved; `nil` when this backend has none.
    func repoCacheStatus() async -> RepoCacheState?
    /// Turns the repo cache on or off (`cache.repos`) and sets its size
    /// (`cache.repos_size_gb`: `auto` or a number of GB); `nil` keeps a value.
    func setRepoCache(enabled: Bool?, size: String?) async throws -> RepoCacheState?
    /// Deletes every repository the repo cache holds.
    func clearRepoCache() async throws -> RepoCacheState?
    /// Free space where local Spaces are written and which images are
    /// pulled (`local().storage()`), when known.
    func localStorage() async -> LocalStorage?
    /// macOS VMs running on this Mac now (Lume's, Spaces or not: Apple's
    /// license counts every one), when Lume says.
    func runningMacosVms() async -> Int?
    /// The SDK's teleport handle and the Space handle, for "Teleport an app".
    func teleportContext(id: String) async throws -> (CuaSpacesFFI.Teleport, CuaSDK.Space)?
    /// The SDK's teleport handle, for drops (no Space needed).
    func teleportHandle() -> CuaSpacesFFI.Teleport?
    /// Sends files into the Space's `~/Downloads`; what landed (verified).
    func sendFiles(id: String, paths: [String]) async throws -> [AppSentFileInfo]
    /// The Space's coding-agent runs as rows (the app core's mapping of the
    /// SDK's run records, attention first).
    func agentRuns(id: String) async throws -> [AppSpaceAgentRun]
    /// One run's events after `cursor`, as the `agent_events` JSON
    /// (`events`, `cursor`, `caught_up`, `status`, `phase`).
    func agentEvents(id: String, runId: String, cursor: UInt64) async throws -> String
    /// The Space's latest thumbnail from the SDK's shared cache (the cua
    /// daemon's): no older than `maxAgeMs` (nil: any age), captured fresh
    /// when the cache is older; `nil` when there is none and the Space
    /// cannot capture.
    func thumbnail(id: String, maxAgeMs: UInt64?) async -> SpaceThumbnailData?
    /// Icons the Space's desktop shows for many apps, in order (the SDK's
    /// `Space.appIcons`, through its one icon cache): 64 px PNG or SVG
    /// bytes, `nil` where the Space has none.
    func appIcons(id: String, requests: [SpaceAppIconRequest]) async -> [Data?]
    /// The Space's primary display size (its display list), or `nil`.
    func primaryDisplay(id: String) async -> AppStreamDisplay?
    /// Memory and storage use now (the SDK's `Space.usage`), or `nil`.
    func usage(id: String) async -> AppSpaceUsage?
    /// Whether the Space can take work now (the SDK's app method
    /// `spaces.reach`: the relay's word and a health check), as the SDK
    /// answers it (`reachable`, `listed_offline`, `reason`).
    func reach(id: String) async throws -> [String: Any]
    /// Processor, memory and disk (the SDK's `Spaces.resources`, the
    /// daemon's one sampler): this Mac, its Spaces, your other computers'
    /// summaries and what your Spaces there take on them. `visible` says a
    /// window shows them. `nil` when the SDK can't say.
    func resources(visible: Bool) async -> CuaSDK.ResourcesSnapshot?
    /// Who the Space is shared with (`space_shares`).
    func shares(id: String) async throws -> [AppShareEntryInput]
    /// Shares the Space with `who` as `role` (`share_space`; presence first).
    func share(id: String, who: String, role: String) async throws -> [AppShareEntryInput]
    /// Stops sharing with `who` (`unshare_space`).
    func unshare(id: String, who: String) async throws -> [AppShareEntryInput]
    /// Links to things you run (`cua share`), owned by the cua daemon.
    func links() async throws -> [ShareLink]
    /// Shares `target` (a port, `space:NAME:PORT`, or an absolute path) and returns the link.
    func createLink(target: String, access: String?, ttlSeconds: UInt32?, name: String?) async throws -> ShareLink
    /// Stops one link by id, or every link for `"all"`; the ids stopped.
    func stopLink(id: String) async throws -> [String]
    /// Shares a TCP service in a Space (`space:NAME:PORT`) at a public
    /// address (Labs: Public TCP shares).
    func createTcpLink(target: String, service: String?, ttlSeconds: UInt32?, name: String?, options: TcpShareOptions) async throws -> ShareLink
    /// A waiting TCP share goes live; `always`: its Space may share without
    /// asking from now on.
    func approveLink(id: String, always: Bool) async throws -> ShareLink
    /// Turns down a waiting TCP share.
    func denyLink(id: String) async throws
    /// The public TCP share settings, with today's data and the share edge.
    func shareSettings() async throws -> ShareSettingsRow
    /// Saves the settings (the read-only fields are ignored); the saved ones.
    func setShareSettings(_ settings: ShareSettingsRow) async throws -> ShareSettingsRow
    /// Removes the share edge from the owner's cloud; the ids of the shares that ended.
    func removeShareEdge() async throws -> [String]
}

extension SpacesBackend {
    public func createTcpLink(target: String, service: String?, ttlSeconds: UInt32?, name: String?, options: TcpShareOptions) async throws -> ShareLink {
        throw FixtureError(message: "Public TCP shares are not available here")
    }
    public func approveLink(id: String, always: Bool) async throws -> ShareLink {
        throw FixtureError(message: "Public TCP shares are not available here")
    }
    public func denyLink(id: String) async throws {
        throw FixtureError(message: "Public TCP shares are not available here")
    }
    public func shareSettings() async throws -> ShareSettingsRow {
        throw FixtureError(message: "Public TCP shares are not available here")
    }
    public func setShareSettings(_ settings: ShareSettingsRow) async throws -> ShareSettingsRow {
        throw FixtureError(message: "Public TCP shares are not available here")
    }
    public func removeShareEdge() async throws -> [String] {
        throw FixtureError(message: "Public TCP shares are not available here")
    }
}

/// Options of a public TCP share beyond its target and game.
public struct TcpShareOptions: Equatable, Sendable {
    /// `auto` (nil), `host`, `edge` or `relay`.
    public var route: String?
    /// Addresses (CIDRs) that may connect; empty: anyone.
    public var allow: [String]
    public var checkHost: Bool
    /// Agrees to a share edge's cost now instead of being asked.
    public var consent: Bool

    public init(route: String? = nil, allow: [String] = [], checkHost: Bool = false, consent: Bool = false) {
        (self.route, self.allow, self.checkHost, self.consent) = (route, allow, checkHost, consent)
    }
}

/// The public TCP share settings, as the page's `shares.settings.*`
/// operations carry them. The last four fields are read only.
public struct ShareSettingsRow: Codable, Equatable, Sendable {
    /// `auto`, `only_my_cloud` or `allow_relay`.
    public var landing: String
    public var relayFallback: Bool
    public var dailyCapMib: UInt64
    public var defaultAllow: [String]
    public var approveAgentShares: Bool
    public var alwaysAllowSpaces: [String]
    public var edgeConsent: [String]
    public var usedToday: UInt64
    public var edgeCloud: String?
    public var edgeHost: String?
    public var edgeMonthlyUsd: Double?

    public init(landing: String, relayFallback: Bool, dailyCapMib: UInt64, defaultAllow: [String], approveAgentShares: Bool, alwaysAllowSpaces: [String], edgeConsent: [String], usedToday: UInt64, edgeCloud: String?, edgeHost: String?, edgeMonthlyUsd: Double?) {
        self.landing = landing
        self.relayFallback = relayFallback
        self.dailyCapMib = dailyCapMib
        self.defaultAllow = defaultAllow
        self.approveAgentShares = approveAgentShares
        self.alwaysAllowSpaces = alwaysAllowSpaces
        self.edgeConsent = edgeConsent
        self.usedToday = usedToday
        self.edgeCloud = edgeCloud
        self.edgeHost = edgeHost
        self.edgeMonthlyUsd = edgeMonthlyUsd
    }

    init(_ s: ShareSettings) {
        let landing: String
        switch s.landing {
        case .auto: landing = "auto"
        case .onlyMyCloud: landing = "only_my_cloud"
        case .allowRelay: landing = "allow_relay"
        }
        self.init(landing: landing, relayFallback: s.relayFallback, dailyCapMib: s.dailyCapMib, defaultAllow: s.defaultAllow,
                  approveAgentShares: s.approveAgentShares, alwaysAllowSpaces: s.alwaysAllowSpaces, edgeConsent: s.edgeConsent,
                  usedToday: s.usedToday, edgeCloud: s.edgeCloud, edgeHost: s.edgeHost, edgeMonthlyUsd: s.edgeMonthlyUsd)
    }

    var sdk: ShareSettings {
        let l: ShareLanding
        switch landing {
        case "only_my_cloud": l = .onlyMyCloud
        case "allow_relay": l = .allowRelay
        default: l = .auto
        }
        return ShareSettings(landing: l, relayFallback: relayFallback, dailyCapMib: dailyCapMib, defaultAllow: defaultAllow,
                             approveAgentShares: approveAgentShares, alwaysAllowSpaces: alwaysAllowSpaces, edgeConsent: edgeConsent,
                             usedToday: 0, edgeCloud: nil, edgeHost: nil, edgeMonthlyUsd: nil)
    }
}

/// A link to something you run, as the page's `links.*` operations carry it.
public struct ShareLink: Codable, Equatable, Sendable {
    public var id: String
    public var url: String
    public var name: String?
    public var access: String
    public var kind: String
    public var target: String
    public var owner: String
    public var createdAtUnix: Int64?
    public var expiresAtUnix: Int64?
    /// A public TCP share: what people connect to (a name or host:port).
    public var tcpConnectWith: String?
    /// A public TCP share: host:port on the relay.
    public var tcpAddress: String?
    /// A public TCP share's route: `host`, `edge` or `relay`.
    public var route: String?
    /// The route in plain words ("Through your AWS account", "Through Cua").
    public var routeLine: String?
    /// Addresses (CIDRs) that may connect; empty: anyone.
    public var allow: [String]
    /// `approval` or `consent` while the share is not live.
    public var waiting: String?
    public var waitingText: String?

    public init(id: String, url: String, name: String?, access: String, kind: String, target: String, owner: String, createdAtUnix: Int64?, expiresAtUnix: Int64?, tcpConnectWith: String? = nil, tcpAddress: String? = nil, route: String? = nil, routeLine: String? = nil, allow: [String] = [], waiting: String? = nil, waitingText: String? = nil) {
        (self.id, self.url, self.name, self.access, self.kind, self.target, self.owner) = (id, url, name, access, kind, target, owner)
        (self.createdAtUnix, self.expiresAtUnix) = (createdAtUnix, expiresAtUnix)
        (self.tcpConnectWith, self.tcpAddress) = (tcpConnectWith, tcpAddress)
        (self.route, self.routeLine, self.allow, self.waiting, self.waitingText) = (route, routeLine, allow, waiting, waitingText)
    }

    init(_ s: Share) {
        let access: String
        switch s.access {
        case .private: access = "private"
        case .team: access = "team"
        case .public: access = "public"
        }
        self.init(id: s.id, url: s.url, name: s.name, access: access, kind: s.kind, target: s.target, owner: s.owner,
                  createdAtUnix: s.createdAtUnix, expiresAtUnix: s.expiresAtUnix,
                  tcpConnectWith: s.tcpConnectWith, tcpAddress: s.tcpAddress,
                  route: s.route, routeLine: s.routeLine, allow: s.allow, waiting: s.waiting, waitingText: s.waitingText)
    }
}

/// One read of the Space list and how far it got (the SDK's `SpaceList`).
public struct AppListRead: Sendable {
    public var rows: [AppSpaceRow]
    /// Some of your computers have not answered yet: not "no Spaces".
    public var incomplete: Bool
    /// How many computers are still being reached (0 when unknown).
    public var reaching: UInt32
    /// Your other computers' rows are the last known ones.
    public var stale: Bool
    /// Why your other computers could not be read, when they could not.
    public var notice: String
    /// Spaces your other computers are creating now (`SpaceList.creating`, CUA-2349).
    public var creating: [SpaceCreatingElsewhere]

    public init(rows: [AppSpaceRow], incomplete: Bool = false, reaching: UInt32 = 0, stale: Bool = false, notice: String = "",
                creating: [SpaceCreatingElsewhere] = []) {
        self.creating = creating
        self.rows = rows
        self.incomplete = incomplete
        self.reaching = reaching
        self.stale = stale
        self.notice = notice
    }
}

/// One Space's outcome of a bulk delete or leave.
public struct SpaceBulkResult: Equatable, Sendable {
    public let id: String
    public let ok: Bool
    public let error: String?

    public init(id: String, ok: Bool, error: String? = nil) {
        self.id = id
        self.ok = ok
        self.error = error
    }

    /// The bridge's `{id, ok, error?}`.
    var json: [String: Any] {
        var out: [String: Any] = ["id": id, "ok": ok]
        if let error { out["error"] = error }
        return out
    }
}

public extension SpacesBackend {
    /// A backend without the SDK can't tell: it says reachable, so no job is held back.
    func reach(id: String) async throws -> [String: Any] { ["reachable": true, "listed_offline": false] }
    /// A backend that lists complete lists only.
    func listRead() async throws -> AppListRead { AppListRead(rows: try await rows()) }
    /// A backend that cannot push: the list poll alone keeps it fresh.
    func watchList(_ onChange: @escaping @Sendable () -> Void) async -> AnyObject? { nil }
    /// One `remove` per id (backends without the SDK's bulk delete).
    func deleteMany(ids: [String]) async -> [SpaceBulkResult] {
        var out: [SpaceBulkResult] = []
        for id in ids {
            do {
                try await remove(id: id, removeOnly: false)
                out.append(SpaceBulkResult(id: id, ok: true))
            } catch {
                out.append(SpaceBulkResult(id: id, ok: false, error: LiveSpacesBackend.words(error)))
            }
        }
        return out
    }
    func leave(ids: [String]) async -> [SpaceBulkResult] {
        ids.map { SpaceBulkResult(id: $0, ok: false, error: "Leaving a Space isn't available here.") }
    }
    func thumbnail(id: String, maxAgeMs: UInt64?) async -> SpaceThumbnailData? { nil }
    func rename(id: String, name: String) async throws {
        throw FixtureError(message: "Renaming a Space is not available here")
    }
    func network(id: String) async throws -> [String: Any] {
        throw FixtureError(message: "Network settings are not available here")
    }
    func setNetwork(id: String, word: String, allow: [String], deny: [String], widen: Bool, tree: Bool, via: String?) async throws -> String {
        throw FixtureError(message: "Network settings are not available here")
    }
    func networkLog(id: String) async throws -> [[String: Any]] { [] }
    func ackNetworkNotice(id: String) async throws {}
    func setAccess(id: String, clipboard: String?, volume: String?) async throws {
        throw FixtureError(message: "These settings are not available here")
    }
    func spaceTree() async throws -> [[String: Any]] { [] }
    func setChildren(id: String, enabled: Bool) async throws {
        throw FixtureError(message: "Child Spaces are not available here")
    }
    func treeBudget(id: String) async throws -> [String: Any] {
        throw FixtureError(message: "Child Spaces are not available here")
    }
    func setTreeBudget(id: String, limits: [String: Any]) async throws -> [String: Any] {
        throw FixtureError(message: "Child Spaces are not available here")
    }
    func services(id: String) async throws -> [[String: Any]] { [] }
    func controlService(id: String, name: String, action: String) async throws {
        throw FixtureError(message: "Services are not available here")
    }
    func appIcons(id: String, requests: [SpaceAppIconRequest]) async -> [Data?] { requests.map { _ in nil } }
    func primaryDisplay(id: String) async -> AppStreamDisplay? { nil }
    func usage(id: String) async -> AppSpaceUsage? { nil }
    func resources(visible: Bool) async -> CuaSDK.ResourcesSnapshot? { nil }
    func gpuChoices() async -> [AppGpuChoice]? { nil }
    func hosts() async throws -> [AppSpaceHost] { [] }
    func reportedHostname(id: String) -> String? { nil }
    func localRuntimes() async -> (ready: [String], details: [String: String])? {
        await localBackends().map { (ready: $0, details: [:]) }
    }
    func shares(id: String) async throws -> [AppShareEntryInput] { [] }
    func share(id: String, who: String, role: String) async throws -> [AppShareEntryInput] { [] }
    func unshare(id: String, who: String) async throws -> [AppShareEntryInput] { [] }
    func links() async throws -> [ShareLink] { [] }
    func createLink(target: String, access: String?, ttlSeconds: UInt32?, name: String?) async throws -> ShareLink {
        throw FixtureError(message: "Links are not available here")
    }
    func stopLink(id: String) async throws -> [String] { [] }
    func agentEvents(id: String, runId: String, cursor: UInt64) async throws -> String {
        throw FixtureError(message: "This Space's runs can't be read here")
    }
    func lumeSource() async -> String? { nil }
    func relayUnregister(id: String) async throws {
        throw FixtureError(message: "Machines can't be removed here")
    }
    func relayUnregisterComputer(id: String, deleteSpaces: Bool) async throws {
        try await relayUnregister(id: id)
    }
    func machineHealth(machine: String?) async throws -> AppMachinesViewHealth {
        throw FixtureError(message: "Machines can't be checked here")
    }
    func runningMacosVms() async -> Int? { nil }
    func setLumeSource(_ value: String) async throws {}
    func linuxSource() async -> String? { nil }
    func setLinuxSource(_ value: String) async throws {}
    func placementOverflow() async -> Bool? { nil }
    func setPlacementOverflow(_ on: Bool) async throws {}
    func runtimeKinds() async -> [AppRuntimeKindInput]? { nil }
    func runtimeCheckPath(kind: String, path: String) async throws -> AppRuntimePathCheck {
        throw FixtureError(message: "Runtimes can't be checked here")
    }
    func setRuntimeSetting(key: String, value: String?) async throws {}
    func repoCacheStatus() async -> RepoCacheState? { nil }
    func setRepoCache(enabled: Bool?, size: String?) async throws -> RepoCacheState? { nil }
    func clearRepoCache() async throws -> RepoCacheState? { nil }
}

/// The wizard's GPU choices from the SDK's `gpu_support`: the first option
/// of each runtime that has one (a runtime with none gets no GPU row).
func appGpuChoices(_ support: [GpuSupport]) -> [AppGpuChoice] {
    support.compactMap { s in
        guard let o = s.options.first else { return nil }
        let reason = o.reason.trimmingCharacters(in: .whitespacesAndNewlines)
        return AppGpuChoice(runtime: s.runtime, id: o.id, label: o.label, experimental: o.experimental,
                            supported: o.supported, reason: reason.isEmpty ? nil : reason,
                            learnMore: o.learnMore)
    }
}

/// A create ended because it was cancelled (here, or elsewhere:
/// `cua spaces cancel`), not because it failed.
func isCancelled(_ error: Error) -> Bool {
    if case CuaError.Cancelled = error { return true }
    return false
}

/// The SDK's share rows as the app core reads them.
func appShareRows(_ s: SpaceShares) -> [AppShareEntryInput] {
    s.shares.map { AppShareEntryInput(who: $0.who, role: $0.role, connected: $0.connected) }
}

extension SpacesBackend {
    /// No Space exits through this machine (a backend with no network
    /// settings).
    public func exitsThroughThisMachine() async -> [String] { [] }
}

/// The live backend: the cua SDK in this process, connected to a running
/// `cua daemon` when there is one (so the CLI, MCP clients and this app share
/// Spaces), else embedded.
public final class LiveSpacesBackend: SpacesBackend, @unchecked Sendable {
    public let cua: Cua
    private let connection: SpacesConnection

    public init(cua: Cua) {
        self.cua = cua
        self.connection = SpacesConnection(cua: cua)
    }

    /// `cua daemon` when it accepts connections, else the runtime in this
    /// process. `Cua.auto` probes the daemon's socket, so files left by a
    /// daemon that exited (`daemon.json`, `cua.sock`) fall back to embedded
    /// instead of failing every call. The signed-in session drives the relay
    /// account.
    public static func make() throws -> LiveSpacesBackend {
        LiveSpacesBackend(cua: try Cua.auto(config: CuaConfig(accountFromSession: true)))
    }

    public func rows() async throws -> [AppSpaceRow] { try await listRead().rows }

    public func watchList(_ onChange: @escaping @Sendable () -> Void) async -> AnyObject? {
        cua.spaces().watchList(listener: ListChangeListener(onChange))
    }

    /// This Mac's Spaces at once, your other computers as far as they
    /// answered (`Spaces.list_known`): a slow relay or a daemon still
    /// reaching your computers never empties the list.
    public func listRead() async throws -> AppListRead {
        let list = try await cua.spaces().listKnown()
        return AppListRead(rows: await probe(list.spaces), incomplete: list.incomplete,
                           reaching: list.reaching, stale: list.stale, notice: list.notice,
                           creating: list.creating)
    }

    /// The rows of `infos`, each with a bounded reachability probe.
    private func probe(_ infos: [CuaSDK.SpaceInfo]) async -> [AppSpaceRow] {
        let spaces = cua.spaces()
        return await withTaskGroup(of: (Int, AppSpaceRow).self) { group in
            for (index, info) in infos.enumerated() {
                group.addTask {
                    var row = AppSpaceRow(
                        id: info.id, name: info.name,
                        displayName: info.displayName.isEmpty ? nil : info.displayName,
                        provider: info.provider,
                        spacesdVersion: info.spacesdVersion, features: info.features,
                        addedAt: info.addedAt, os: AppSpaceOs(word: info.os),
                        osName: info.osName.isEmpty ? nil : info.osName,
                        osPrettyName: info.osPrettyName.isEmpty ? nil : info.osPrettyName,
                        image: info.image.isEmpty ? nil : info.image,
                        imageDigest: info.imageDigest.isEmpty ? nil : info.imageDigest,
                        kind: AppSpaceKind(word: info.kind), arch: info.arch.isEmpty ? nil : info.arch,
                        // The home warming for Home's prompt box (label `cua.hidden`): no list shows it.
                        hidden: info.labels["cua.hidden"] != nil, reachable: false, error: nil, host: info.host.isEmpty ? nil : info.host, hostName: info.hostName.isEmpty ? nil : info.hostName,
                        power: info.power.isEmpty ? nil : info.power,
                        powerState: info.powerState.isEmpty ? nil : info.powerState,
                        cloud: info.cloud.isEmpty ? nil : info.cloud,
                        cloudPlace: info.cloudPlace.isEmpty ? nil : info.cloudPlace,
                        cloudDelete: info.cloudDelete.isEmpty ? nil : info.cloudDelete,
                        stopReason: info.stopReason.isEmpty ? nil : info.stopReason,
                        sharing: info.sharing.map(Self.sharingFacts),
                        parent: info.parent)
                    // Turned off on purpose: no probe (it would only time out).
                    if ["suspended", "stopped"].contains(info.powerState) {
                        return (index, row)
                    }
                    // Bounded connect: an unreachable Space must not stall the list.
                    let probe = await withTimeout(seconds: 4) {
                        try await spaces.space(space: info.id)
                    }
                    switch probe {
                    case .success(let space):
                        row.reachable = true
                        let info = space.info()
                        row.os = AppSpaceOs(word: info.os)
                        row.osName = info.osName.isEmpty ? nil : info.osName
                        row.osPrettyName = info.osPrettyName.isEmpty ? nil : info.osPrettyName
                        if !info.image.isEmpty { row.image = info.image }
                        if !info.imageDigest.isEmpty { row.imageDigest = info.imageDigest }
                        if let kind = AppSpaceKind(word: info.kind) { row.kind = kind }
                        if !info.arch.isEmpty { row.arch = info.arch }
                        // What it answered with just now (a machine on the
                        // relay lists none until it is reached): one that
                        // does not share its desktop reports the desktop's
                        // features unsupported.
                        let caps = try? space.capabilitiesJson()
                        if let live = Self.supportedFeatures(capabilitiesJson: caps) {
                            row.features = live
                        }
                        self.remember(hostname: Self.hostname(capabilitiesJson: caps), for: info.id)
                    case .failure(let error):
                        row.error = Self.words(error)
                    }
                    return (index, row)
                }
            }
            var out = [(Int, AppSpaceRow)]()
            for await r in group { out.append(r) }
            return out.sorted { $0.0 < $1.0 }.map(\.1)
        }
    }

    /// What each reachable Space's cua-spacesd last said its hostname is.
    private let hostnameLock = NSLock()
    private var hostnames: [String: String] = [:]

    public func reportedHostname(id: String) -> String? {
        hostnameLock.withLock { hostnames[id] }
    }

    private func remember(hostname: String?, for id: String) {
        guard let hostname, !hostname.isEmpty else { return }
        hostnameLock.withLock { hostnames[id] = hostname }
    }

    /// The guest hostname of a `GetCapabilities` answer (proto3 JSON).
    static func hostname(capabilitiesJson json: String?) -> String? {
        guard let data = json?.data(using: .utf8),
              let caps = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let name = caps["hostname"] as? String else { return nil }
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        return trimmed.isEmpty ? nil : trimmed
    }

    /// The supported feature names of a `GetCapabilities` answer (proto3
    /// JSON); nil when it cannot be read.
    static func supportedFeatures(capabilitiesJson json: String?) -> [String]? {
        guard let data = json?.data(using: .utf8),
              let caps = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let features = caps["features"] as? [[String: Any]] else { return nil }
        return features.compactMap { f in
            (f["supported"] as? Bool) == true ? f["name"] as? String : nil
        }
    }

    public func create(_ args: AppCreateSpaceArgs, createId: String,
                       progress: @escaping @Sendable (SpaceCreateProgress) -> Void) async throws -> String {
        var options = SpaceCreateOptions(
            image: args.image, on: args.on, kind: args.kind.word, runtime: args.runtime.word,
            name: args.name, cpus: args.cpus, memoryMb: args.memoryMb.map(UInt64.init),
            diskGb: args.diskGb, timeoutMs: nil, wait: nil, reuse: false, command: nil, env: [:], services: [:],
            spacesd: args.spacesd, gpu: args.gpu, createId: createId)
        // The New Space's Network choice (`config.network`), by create id.
        // Kept until the whole create is over: the model runs a failed one once more.
        if let word = CreateNetworks.shared.get(createId) {
            options.networkSettings = Self.networkSettings(word: word, allow: [], deny: [])
        }
        // An agent home: the spawn capability and its `cua.home.*` labels (CUA-2630).
        if let extras = CreateExtras.shared.get(createId) {
            if extras.children { options.children = true }
            if !extras.labels.isEmpty { options.labels = extras.labels }
        }
        let result = try await cua.spaces().createWithProgress(
            options: options, listener: CreateListener(progress))
        return result.space?.id ?? result.pendingId ?? ""
    }

    public func cancelCreate(createId: String) async throws {
        _ = try await cua.spaces().cancelCreate(space: createId)
    }

    /// Bounded, as the other probes the New Space sheet waits for.
    public func gpuChoices() async -> [AppGpuChoice]? {
        let result = await withTimeout(seconds: Self.probeSeconds) { [cua] in
            try await cua.spaces().gpuSupport(on: "local")
        }
        return (try? result.get()).map(appGpuChoices)
    }

    /// Bounded: each machine is asked for its limits (the SDK waits a few
    /// seconds for each, all at once). Throws on SDK errors or timeout so
    /// callers can surface discovery failures instead of an empty picker.
    public func hosts() async throws -> [AppSpaceHost] {
        try await Self.boundedHosts { [cua] in
            try await cua.spaces().hosts().map { appSpaceHost(host: $0) }
        }
    }

    static func boundedHosts(seconds: Double = probeSeconds,
                             deadline: DeadlineScheduler = dispatchDeadline,
                             _ fetch: @escaping @Sendable () async throws -> [AppSpaceHost]) async throws -> [AppSpaceHost] {
        try await withTimeout(seconds: seconds, deadline: deadline, fetch).get()
    }

    public func add(url: String, token: String?, name: String?) async throws {
        _ = try await cua.spaces().add(url: url, token: token, name: name)
    }

    public func relayUnregister(id: String) async throws {
        _ = try await cua.spaces().relayUnregister(space: id)
    }

    public func relayUnregisterComputer(id: String, deleteSpaces: Bool) async throws {
        _ = try await cua.spaces().relayUnregisterComputer(space: id, deleteSpaces: deleteSpaces)
    }

    public func machineHealth(machine: String?) async throws -> AppMachinesViewHealth {
        let h = try await cua.spaces().machineHealth(machine: machine)
        return AppMachinesViewHealth(
            id: "",
            checks: h.checks.map {
                AppMachinesViewCheck(id: $0.id, status: $0.status, message: $0.message,
                                     remediation: $0.remediation, facts: $0.facts)
            },
            cuaVersion: h.cuaVersion, error: nil)
    }

    public func remove(id: String, removeOnly: Bool) async throws {
        if removeOnly {
            try await cua.spaces().remove(space: id)
        } else {
            _ = try await cua.spaces().delete(space: id)
        }
    }

    public func deleteMany(ids: [String]) async -> [SpaceBulkResult] {
        do {
            return Self.bulk(ids, try await cua.spaces().deleteMany(ids: ids))
        } catch {
            return ids.map { SpaceBulkResult(id: $0, ok: false, error: Self.words(error)) }
        }
    }

    public func leave(ids: [String]) async -> [SpaceBulkResult] {
        do {
            return Self.bulk(ids, try await cua.spaces().leaveMany(ids: ids))
        } catch {
            return ids.map { SpaceBulkResult(id: $0, ok: false, error: Self.words(error)) }
        }
    }

    /// The SDK's results, one per asked id (in order).
    static func bulk(_ ids: [String], _ results: [CuaSDK.BulkResult]) -> [SpaceBulkResult] {
        ids.map { id in
            guard let r = results.first(where: { $0.id == id }) else {
                return SpaceBulkResult(id: id, ok: false, error: "No answer.")
            }
            return SpaceBulkResult(id: id, ok: r.ok, error: r.ok ? nil : (r.error ?? "It didn't go through."))
        }
    }

    /// The SDK's sharing facts as the core's row field (empty texts absent).
    static func sharingFacts(_ s: CuaSDK.SpaceSharing) -> AppSpaceSharingFacts {
        let text = { (v: String) -> String? in v.isEmpty ? nil : v }
        return AppSpaceSharingFacts(
            ownerId: s.ownerId, ownerEmail: text(s.ownerEmail), ownerName: text(s.ownerName),
            role: s.role, team: text(s.team), teamName: text(s.teamName),
            editors: s.editors, viewers: s.viewers,
            teams: s.teams.map { AppSpaceTeamFact(key: $0.key, name: $0.name, role: $0.role) })
    }

    public func rename(id: String, name: String) async throws {
        _ = try await cua.spaces().rename(space: id, name: name)
    }

    public func network(id: String) async throws -> [String: Any] {
        let spaces = cua.spaces()
        let n = try await spaces.network(space: id)
        let row = (try? await spaces.listKnown())?.spaces.first { $0.id == id }
        return [
            "preset": n.settings.preset.isEmpty ? "internet" : n.settings.preset,
            "localhostPorts": n.settings.localhostPorts.map(Int.init),
            "allLocalhostPorts": n.settings.allLocalhostPorts,
            "allow": n.settings.allow,
            "deny": n.settings.deny,
            "customBase": n.settings.customBase,
            "widenedBy": n.settings.widenedBy as Any,
            "summary": n.summary,
            "widenings": n.widenings,
            "enforcement": n.enforcement,
            "point": n.point,
            "note": n.note as Any,
            "parent": n.parent as Any,
            "root": n.root as Any,
            "alwaysBlocked": n.alwaysBlocked,
            "noticePending": n.noticePending,
            "via": n.settings.via as Any,
            "topologyJson": n.topologyJson,
            "clipboard": row.map { $0.clipboard.isEmpty ? "viewing" : $0.clipboard } ?? "viewing",
            "volume": row.map { $0.volume.isEmpty ? "own" : $0.volume } ?? "own",
        ]
    }

    public func setNetwork(id: String, word: String, allow: [String], deny: [String], widen: Bool, tree: Bool, via: String?) async throws -> String {
        let r = try await cua.spaces().setNetwork(
            space: id, settings: Self.networkSettings(word: word, allow: allow, deny: deny, via: via), widen: widen, tree: tree)
        return r.applied == "now" ? "now" : "next_start"
    }

    public func exitsThroughThisMachine() async -> [String] {
        let spaces = cua.spaces()
        guard let all = try? await spaces.list() else { return [] }
        var out: [String] = []
        for s in all where s.id.hasPrefix("local:") {
            if let n = try? await spaces.network(space: s.id), n.settings.via == "this-machine" {
                out.append(s.id)
            }
        }
        return out
    }

    public func networkLog(id: String) async throws -> [[String: Any]] {
        try await cua.spaces().networkLog(space: id).map { e in
            [
                "reason": e.reason, "dst": e.dst, "proto": e.proto as Any,
                "count": Int(e.count), "lastUnix": e.lastUnix.map { Int($0) } as Any,
            ]
        }
    }

    public func ackNetworkNotice(id: String) async throws {
        try await cua.spaces().ackNetworkNotice(space: id)
    }

    public func setAccess(id: String, clipboard: String?, volume: String?) async throws {
        if let clipboard { try await cua.spaces().setClipboard(space: id, clipboard: clipboard) }
        if let volume { try await cua.spaces().setVolume(space: id, volume: volume) }
    }

    public func spaceTree() async throws -> [[String: Any]] {
        try await cua.spaces().listKnown().spaces.map { s in
            // `home`: the agent an agent home (labelled `cua.home`) was made for, so a home is found again by its label.
            let home: Any = s.labels["cua.home"] == "1" ? (s.labels["cua.home.agent"] ?? "") : NSNull()
            return ["id": s.id, "parent": s.parent as Any, "depth": Int(s.depth), "children": s.children, "home": home]
        }
    }

    public func setChildren(id: String, enabled: Bool) async throws {
        try await cua.spaces().setChildren(space: id, enabled: enabled)
    }

    public func treeBudget(id: String) async throws -> [String: Any] {
        Self.budgetJSON(try await cua.spaces().treeBudget(space: id))
    }

    public func setTreeBudget(id: String, limits: [String: Any]) async throws -> [String: Any] {
        Self.budgetJSON(try await cua.spaces().setTreeBudget(space: id, limits: Self.budgetLimits(limits)))
    }

    /// The page's limits as the SDK's. A number past what a field holds is the
    /// most it holds; for memory, the largest whole number the page itself holds exactly.
    static func budgetLimits(_ limits: [String: Any]) -> CuaSDK.TreeBudgetLimits {
        let n = { (k: String) -> Double? in (limits[k] as? NSNumber).map(\.doubleValue).flatMap { $0 >= 0 && $0.isFinite ? $0 : nil } }
        return CuaSDK.TreeBudgetLimits(
            maxSpaces: n("maxSpaces").map { UInt32(min($0, Double(UInt32.max))) },
            maxVcpus: n("maxVcpus").map { UInt32(min($0, Double(UInt32.max))) },
            maxMemoryMb: n("maxMemoryMb").map { UInt64(min($0, 9_007_199_254_740_991)) },
            usdPerHour: n("usdPerHour"),
            usdTotal: n("usdTotal"))
    }

    public func services(id: String) async throws -> [[String: Any]] {
        try await cua.spaces().space(space: id).keptServices().map { s in
            [
                "name": s.name, "command": s.command, "state": s.state, "restarts": Int(s.restarts),
                "lastEnd": s.lastEnd, "probeError": s.probeError,
            ]
        }
    }

    public func controlService(id: String, name: String, action: String) async throws {
        let space = try await cua.spaces().space(space: id)
        switch action {
        case "start": _ = try await space.startService(name: name)
        case "stop": _ = try await space.stopService(name: name)
        case "restart": _ = try await space.restartService(name: name)
        case "remove": try await space.deleteService(name: name)
        default: throw FixtureError(message: "No service action \(action)")
        }
    }

    /// The SDK's `TreeBudget` as the web page's `budget.get` answers it.
    static func budgetJSON(_ b: CuaSDK.TreeBudget) -> [String: Any] {
        [
            "root": b.root,
            "set": [
                "maxSpaces": b.set.maxSpaces.map { Int($0) } as Any,
                "maxVcpus": b.set.maxVcpus.map { Int($0) } as Any,
                "maxMemoryMb": b.set.maxMemoryMb.map { Int($0) } as Any,
                "usdPerHour": b.set.usdPerHour as Any,
                "usdTotal": b.set.usdTotal as Any,
            ] as [String: Any],
            "maxSpaces": Int(b.maxSpaces), "maxVcpus": Int(b.maxVcpus), "maxMemoryMb": Int(b.maxMemoryMb),
            "usdPerHour": b.usdPerHour, "usdTotal": b.usdTotal as Any,
            "spaces": Int(b.spaces), "vcpus": Int(b.vcpus), "memoryMb": Int(b.memoryMb),
            "usdPerHourUsed": b.usdPerHourUsed, "usdSpent": b.usdSpent,
        ]
    }

    /// The SDK's `NetworkSettings` for a preset word (`internet`, `none`,
    /// `localhost:5432,3000`, `localhost:all`, `lan`, `localhost+lan:5432,3000`,
    /// `custom`, `custom:none`, `unprotected`) and lists.
    /// `via`: where its internet traffic leaves (`internet`, `this-machine`,
    /// `space:<id>`, `socks5://...`); nil keeps the exit it has.
    static func networkSettings(word: String, allow: [String], deny: [String], via: String? = nil) -> CuaSDK.NetworkSettings {
        let parts = word.trimmingCharacters(in: .whitespaces).lowercased().split(separator: ":", maxSplits: 1).map(String.init)
        let preset = parts.first ?? "internet"
        let rest = parts.count > 1 ? parts[1] : ""
        let opensLocalhost = preset == "localhost" || preset == "localhost+lan"
        let all = opensLocalhost && rest == "all"
        let ports: [UInt16] = opensLocalhost && !all
            ? rest.split(separator: ",").compactMap { UInt16($0.trimmingCharacters(in: .whitespaces)) }.filter { $0 > 0 }
            : []
        return CuaSDK.NetworkSettings(
            preset: preset, localhostPorts: ports, allLocalhostPorts: all, allow: allow, deny: deny,
            customBase: preset == "custom" && rest == "none" ? "none" : "", widenedBy: nil, via: via)
    }

    /// Through the Spaces connection, which forgets its handle to the Space
    /// (a suspended Space answers nothing; a resumed one is attached again).
    public func setPower(id: String, on: Bool) async throws {
        if on {
            try await connection.startSpace(SpaceID(id))
        } else {
            try await connection.stopSpace(SpaceID(id))
        }
    }

    public func streamProvider(id: String) async throws -> SpaceStreamSourceProviding {
        // Not `attach(to:)`: that lists every Space on every machine (and
        // waits for the relay) before the stream is even asked for.
        let space = try await connection.attachForStream(to: SpaceID(id))
        return SpaceStreamProvider(space: space)
    }

    /// Bounded: the New Space sheet waits for these, and a hung engine
    /// probe (`docker info`, `lume --version`) must not keep it shut.
    public func localBackends() async -> [String]? {
        await localRuntimes()?.ready
    }

    public func localRuntimes() async -> (ready: [String], details: [String: String])? {
        let result = await withTimeout(seconds: Self.probeSeconds) { [cua] in
            try await cua.local().doctor()
        }
        guard case .success(let report) = result else { return nil }
        // External runtime providers installed on this Mac join the New
        // Space catalog (none: nothing changes). Their doctor check is
        // named after them, so a ready one is among the ready names.
        _ = appWizardUseDoctorReport(reportJson: report.reportJson)
        // Lume and the built-in Linux runtime count as ready when cua sets
        // them up by itself on the first create that needs them (or boots
        // them): nothing for the person to do.
        // Apple's container for microVMs too (cua downloads it on first use),
        // and Firecracker on a Linux host with KVM (installed on first use).
        let setsUpItself: Set<String> = ["lume", "managed", "containerization", "firecracker"]
        let ready = report.checks
            .filter { $0.status == .ok || ($0.status == .installable && setsUpItself.contains($0.name.lowercased())) }
            .map { $0.name.lowercased() }
        var details: [String: String] = [:]
        for check in report.checks where check.status != .ok { details[check.name.lowercased()] = check.detail }
        return (ready: ready, details: details)
    }

    public func lumeSource() async -> String? {
        (try? configGet(key: "runtime.lume"))?.value
    }

    public func setLumeSource(_ value: String) async throws {
        _ = try configSet(key: "runtime.lume", value: value)
    }

    public func linuxSource() async -> String? {
        (try? configGet(key: "runtime.linux"))?.value
    }

    public func setLinuxSource(_ value: String) async throws {
        _ = try configSet(key: "runtime.linux", value: value)
    }

    public func placementOverflow() async -> Bool? {
        (try? configGet(key: "placement.overflow")).map { $0.value != "off" }
    }

    public func runtimeKinds() async -> [AppRuntimeKindInput]? {
        let result = await withTimeout(seconds: Self.probeSeconds) { [cua] in try await cua.local().runtimeKinds() }
        guard case .success(let kinds) = result else { return nil }
        return kinds.map(Self.runtimeKind)
    }

    public func runtimeCheckPath(kind: String, path: String) async throws -> AppRuntimePathCheck {
        Self.pathCheck(try await cua.local().runtimeCheckPath(kind: kind, path: path))
    }

    public func setRuntimeSetting(key: String, value: String?) async throws {
        if let value { _ = try configSet(key: key, value: value) } else { _ = try configUnset(key: key) }
    }

    static func repoCache(_ s: RepoCacheStatus) -> RepoCacheState {
        RepoCacheState(enabled: s.enabled, repos: s.repos, bytes: s.bytes, capBytes: s.capBytes,
                       sizeSetting: s.sizeSetting, summary: s.summary, week: s.week,
                       hits: s.hits, misses: s.misses, secondsSaved: s.secondsSaved)
    }

    public func repoCacheStatus() async -> RepoCacheState? {
        (try? CuaSDK.repoCacheStatus()).map(Self.repoCache)
    }

    public func setRepoCache(enabled: Bool?, size: String?) async throws -> RepoCacheState? {
        if let enabled { _ = try configSet(key: "cache.repos", value: enabled ? "on" : "off") }
        if let size { _ = try configSet(key: "cache.repos_size_gb", value: size) }
        return await repoCacheStatus()
    }

    public func clearRepoCache() async throws -> RepoCacheState? {
        Self.repoCache(try CuaSDK.repoCacheClear())
    }

    /// The SDK's kind as the app core's Settings input takes it.
    static func runtimeKind(_ k: RuntimeKindState) -> AppRuntimeKindInput {
        AppRuntimeKindInput(
            kind: k.kind, source: k.source, path: k.path,
            detected: k.detected.map {
                AppDetectedRuntime(tool: $0.tool, name: $0.name, path: $0.path, version: $0.version, guests: $0.guests)
            },
            check: k.check.map(pathCheck), expected: k.expected)
    }

    static func pathCheck(_ p: RuntimePathProbe) -> AppRuntimePathCheck {
        AppRuntimePathCheck(path: p.path, exists: p.exists, executable: p.executable, tool: p.tool, name: p.name,
                            version: p.version, minVersion: p.minVersion, expected: p.expected, guests: p.guests)
    }

    public func setPlacementOverflow(_ on: Bool) async throws {
        _ = try configSet(key: "placement.overflow", value: on ? "on" : "off")
    }

    public func localStorage() async -> LocalStorage? {
        let result = await withTimeout(seconds: Self.probeSeconds) { [cua] in
            try await cua.local().storage()
        }
        return try? result.get()
    }

    /// How long a probe the New Space sheet waits for may take.
    static let probeSeconds: Double = 10

    /// From `lume serve` (`$LUME_API`, else its default address), bounded.
    /// Its list reads every VM's disk, so it can take seconds on a busy Mac.
    public func runningMacosVms() async -> Int? {
        let base = ProcessInfo.processInfo.environment["LUME_API"] ?? "http://127.0.0.1:7777"
        guard let url = URL(string: base.trimmingCharacters(in: CharacterSet(charactersIn: "/")) + "/lume/vms") else { return nil }
        var request = URLRequest(url: url, timeoutInterval: Self.probeSeconds)
        if let token = Self.lumeAPIToken(for: url) {
            request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        let answer = await withTimeout(seconds: Self.probeSeconds) { [request] in try await URLSession.shared.data(for: request).0 }
        guard case .success(let data) = answer else { return nil }
        return Self.runningMacosVms(lumeVms: data)
    }

    /// The API token the `lume serve` at `url` requires: `$LUME_API_TOKEN`,
    /// else `server.token` in the Lume home. The file holds this Mac's token,
    /// so it goes to loopback addresses only.
    static func lumeAPIToken(
        for url: URL, environment: [String: String] = ProcessInfo.processInfo.environment,
        home: URL = FileManager.default.homeDirectoryForCurrentUser
    ) -> String? {
        func trimmed(_ value: String?) -> String? {
            let value = value?.trimmingCharacters(in: .whitespacesAndNewlines)
            return value?.isEmpty == false ? value : nil
        }
        if let given = trimmed(environment["LUME_API_TOKEN"]) { return given }
        guard ["localhost", "127.0.0.1", "::1"].contains(url.host() ?? "") else { return nil }
        let homes = [trimmed(environment["LUME_HOME"]).map { URL(fileURLWithPath: $0) }, home.appending(path: ".lume")]
        return homes.compactMap { $0 }.lazy.compactMap {
            trimmed(try? String(contentsOf: $0.appending(path: "server.token"), encoding: .utf8))
        }.first
    }

    /// The running macOS VMs in `GET /lume/vms`.
    static func runningMacosVms(lumeVms data: Data) -> Int? {
        guard let vms = (try? JSONSerialization.jsonObject(with: data)) as? [[String: Any]] else { return nil }
        return vms.filter {
            ($0["os"] as? String)?.lowercased() == "macos" && ($0["status"] as? String)?.lowercased() == "running"
        }.count
    }

    public func teleportContext(id: String) async throws -> (CuaSpacesFFI.Teleport, CuaSDK.Space)? {
        (cua.teleport(), try await cua.spaces().space(space: id))
    }

    public func teleportHandle() -> CuaSpacesFFI.Teleport? { cua.teleport() }

    public func sendFiles(id: String, paths: [String]) async throws -> [AppSentFileInfo] {
        let space = try await cua.spaces().space(space: id)
        var sent: [AppSentFileInfo] = []
        for path in paths {
            let report = try await space.sendFile(localPath: path, options: SpaceSendFileOptions(
                targetDirectory: nil, respectIgnoreFiles: true, conflict: nil))
            sent.append(appSentFile(report: report))
        }
        return sent
    }

    public func shares(id: String) async throws -> [AppShareEntryInput] {
        appShareRows(try await cua.spaces().space(space: id).shares())
    }

    public func links() async throws -> [ShareLink] { try await cua.shares().map(ShareLink.init) }

    public func createLink(target: String, access: String?, ttlSeconds: UInt32?, name: String?) async throws -> ShareLink {
        let a: ShareAccess?
        switch access {
        case "team": a = .team
        case "public": a = .public
        default: a = nil
        }
        return ShareLink(try await cua.share(target: target, access: a, ttlSeconds: ttlSeconds, name: name))
    }

    public func createTcpLink(target: String, service: String?, ttlSeconds: UInt32?, name: String?, options: TcpShareOptions) async throws -> ShareLink {
        ShareLink(try await cua.shareTcp(target: target, service: service, ttlSeconds: ttlSeconds, name: name,
                                         route: options.route, allow: options.allow.isEmpty ? nil : options.allow,
                                         checkHost: options.checkHost, consent: options.consent))
    }

    public func approveLink(id: String, always: Bool) async throws -> ShareLink {
        ShareLink(try await cua.approveShare(id: id, always: always))
    }

    public func denyLink(id: String) async throws {
        try await cua.denyShare(id: id)
    }

    public func shareSettings() async throws -> ShareSettingsRow {
        ShareSettingsRow(try await cua.shareSettings())
    }

    public func setShareSettings(_ settings: ShareSettingsRow) async throws -> ShareSettingsRow {
        ShareSettingsRow(try await cua.setShareSettings(settings: settings.sdk))
    }

    public func removeShareEdge() async throws -> [String] {
        try await cua.removeShareEdge()
    }

    public func stopLink(id: String) async throws -> [String] {
        id == "all" ? try await cua.stopAllShares() : try await cua.stopShare(id: id)
    }

    public func share(id: String, who: String, role: String) async throws -> [AppShareEntryInput] {
        appShareRows(try await cua.spaces().space(space: id).share(who: who, role: role))
    }

    public func unshare(id: String, who: String) async throws -> [AppShareEntryInput] {
        appShareRows(try await cua.spaces().space(space: id).unshare(who: who))
    }

    public func agentRuns(id: String) async throws -> [AppSpaceAgentRun] {
        let runs = try await cua.spaces().space(space: id).agentList()
        return appAgentRows(runsJson: runs.map(\.json))
    }

    public func agentEvents(id: String, runId: String, cursor: UInt64) async throws -> String {
        try await cua.spaces().space(space: id).agentEvents(runId: runId, cursor: cursor, max: nil)
    }

    public func thumbnail(id: String, maxAgeMs: UInt64?) async -> SpaceThumbnailData? {
        let result = await withTimeout(seconds: 5) { [cua] in
            try await cua.spaces().space(space: id).thumbnail(maxAgeMs: maxAgeMs)
        }
        guard let t = try? result.get() else { return nil }
        return SpaceThumbnailData(image: t.image,
                                  capturedAt: Date(timeIntervalSince1970: TimeInterval(t.capturedAtMs) / 1000))
    }

    public func appIcons(id: String, requests: [SpaceAppIconRequest]) async -> [Data?] {
        let result = await withTimeout(seconds: 30) { [cua] in
            try await cua.spaces().space(space: id).appIcons(requests: requests)
        }
        guard let icons = try? result.get() else { return requests.map { _ in nil } }
        return icons.map { $0?.bytes }
    }

    public func reach(id: String) async throws -> [String: Any] {
        (try await agentsTool("spaces.reach", ["space": id]) as? [String: Any]) ?? [:]
    }

    public func usage(id: String) async -> AppSpaceUsage? {
        let result = await withTimeout(seconds: 5) { [cua] in
            try await cua.spaces().space(space: id).usage()
        }
        guard let u = try? result.get() else { return nil }
        return AppSpaceUsage(cpuCount: u.cpuCount, cpuPercent: u.cpuPercent, loadAverage1m: u.loadAverage1m,
                             memoryUsed: u.memoryUsed, memoryTotal: u.memoryTotal, memoryLimited: u.memoryLimited,
                             diskUsed: u.diskUsed, diskTotal: u.diskTotal, diskLimited: u.diskLimited)
    }

    public func resources(visible: Bool) async -> CuaSDK.ResourcesSnapshot? {
        let result = await withTimeout(seconds: 10) { [cua] in
            try await cua.spaces().resources(visible: visible)
        }
        return try? result.get()
    }

    public func primaryDisplay(id: String) async -> AppStreamDisplay? {
        let result = await withTimeout(seconds: 5) { [cua] in
            try await cua.spaces().space(space: id).displays()
        }
        guard let d = (try? result.get())?.first, d.widthPx > 0, d.heightPx > 0 else { return nil }
        return AppStreamDisplay(widthPx: d.widthPx, heightPx: d.heightPx)
    }

    static func words(_ error: Error) -> String {
        // Every CuaError case carries one `message`: show it, not the case.
        if let e = error as? CuaError {
            if let message = Mirror(reflecting: e).children.first?.value,
               let text = Mirror(reflecting: message).children.first?.value as? String ?? message as? String {
                return text
            }
            return e.localizedDescription
        }
        if let e = error as? LocalizedError, let text = e.errorDescription { return text }
        return String(describing: error)
    }
}

/// The SDK's list changes, to a closure.
final class ListChangeListener: SpacesListListener {
    private let forward: @Sendable () -> Void
    init(_ forward: @escaping @Sendable () -> Void) { self.forward = forward }
    func onChanged(generation: UInt64) { forward() }
}

/// The SDK's create progress, to a closure.
final class CreateListener: SpaceCreateListener {
    private let forward: @Sendable (SpaceCreateProgress) -> Void
    init(_ forward: @escaping @Sendable (SpaceCreateProgress) -> Void) { self.forward = forward }
    func onProgress(progress: SpaceCreateProgress) { forward(progress) }
}

enum TimeoutError: Error { case timedOut }

/// Calls `fire` once, `seconds` from now.
typealias DeadlineScheduler = @Sendable (_ seconds: Double, _ fire: @escaping @Sendable () -> Void) -> Void

/// A dispatch timer, not a sleeping task: the deadline holds even when
/// every cooperative thread is blocked (a synchronous SDK call).
let dispatchDeadline: DeadlineScheduler = { seconds, fire in
    DispatchQueue.global().asyncAfter(deadline: .now() + seconds, execute: fire)
}

/// Runs `body`, giving up after `seconds`.
///
/// The bound holds even when `body` never returns: an SDK call (a UniFFI
/// future) does not stop when its task is cancelled, and a task group
/// waits for every child before it returns, so racing the two in a group
/// waited as long as the call did (a Space list that never came back hung
/// the list poll for good). `body` keeps running after the timeout, and its
/// result is dropped.
///
/// It runs on the caller's actor (`isolation`), so a main-actor caller sets
/// its deadline at once and is resumed straight on the main actor: neither
/// needs one of the cooperative threads a blocked SDK call may be holding.
/// `deadline` is the timer (tests fire it by hand).
func withTimeout<T: Sendable>(seconds: Double, isolation: isolated (any Actor)? = #isolation,
                              deadline: DeadlineScheduler = dispatchDeadline,
                              _ body: @escaping @Sendable () async throws -> T) async -> Result<T, Error> {
    let first = FirstResult<T>()
    return await withCheckedContinuation(isolation: isolation) { (done: CheckedContinuation<Result<T, Error>, Never>) in
        first.set(done)
        let work = Task {
            let r: Result<T, Error>
            do { r = .success(try await body()) } catch { r = .failure(error) }
            first.resume(r)
        }
        deadline(seconds) {
            if first.resume(.failure(TimeoutError.timedOut)) { work.cancel() }
        }
    }
}

/// Runs `op` on the main actor for at most `seconds`: true when it
/// finished, false when it was still running (it keeps running).
@MainActor
@discardableResult
func withDeadline(seconds: Double, deadline: DeadlineScheduler = dispatchDeadline,
                  _ op: @escaping @MainActor () async -> Void) async -> Bool {
    let result = await withTimeout(seconds: seconds, deadline: deadline) { await op() }
    if case .success = result { return true }
    return false
}

/// Resumes a continuation once, with whichever result comes first.
private final class FirstResult<T: Sendable>: @unchecked Sendable {
    private let lock = NSLock()
    private var continuation: CheckedContinuation<Result<T, Error>, Never>?
    private var early: Result<T, Error>?
    private var done = false

    func set(_ c: CheckedContinuation<Result<T, Error>, Never>) {
        let now: Result<T, Error>? = lock.withLock {
            if let early { return early }
            continuation = c
            return nil
        }
        if let now { c.resume(returning: now) }
    }

    /// True when this result was the first.
    @discardableResult
    func resume(_ r: Result<T, Error>) -> Bool {
        let c: CheckedContinuation<Result<T, Error>, Never>?? = lock.withLock {
            guard !done else { return .none }
            done = true
            if let continuation { self.continuation = nil; return .some(continuation) }
            early = r
            return .some(nil)
        }
        guard case .some(let waiting) = c else { return false }
        waiting?.resume(returning: r)
        return true
    }
}

extension AppSpaceOs {
    init?(word: String) {
        switch word.lowercased() {
        case "macos", "darwin": self = .macos
        case "windows": self = .windows
        case "linux": self = .linux
        default: return nil
        }
    }

    public var label: String {
        switch self {
        case .macos: return "macOS"
        case .windows: return "Windows"
        case .linux: return "Linux"
        case .unknown: return "Unknown"
        }
    }
}

extension AppLocation {
    var word: String {
        switch self {
        case .local: "local"
        case .yours: "yours"
        case .host: "host"
        case .auto: "auto"
        }
    }
}
extension AppSpaceKind {
    var word: String {
        switch self {
        case .container: return "container"
        case .vm: return "vm"
        case .microvm: return "microvm"
        }
    }

    /// The SDK's `container` / `vm` / `microvm`; `nil` when empty or unknown.
    public init?(word: String) {
        switch word {
        case "container": self = .container
        case "vm": self = .vm
        case "microvm": self = .microvm
        default: return nil
        }
    }
}
extension AppRuntime {
    var word: String {
        switch self {
        case .auto: return "auto"
        case .gvisor: return "gvisor"
        case .runc: return "runc"
        case .qemu: return "qemu"
        case .lume: return "lume"
        case .firecracker: return "firecracker"
        case .vz: return "vz"
        case .containerization: return "containerization"
        case .other(let name): return name
        }
    }

    /// The SDK's `runtime` word: a built-in engine, else an external
    /// runtime provider's name (empty: automatic).
    public init(word: String) {
        switch word {
        case "", "auto": self = .auto
        case "gvisor": self = .gvisor
        case "runc": self = .runc
        case "qemu": self = .qemu
        case "lume": self = .lume
        case "firecracker": self = .firecracker
        case "vz": self = .vz
        case "containerization": self = .containerization
        default: self = .other(word)
        }
    }
}

/// A fixture failure, worded like the SDK's.
public struct FixtureError: Error, CustomStringConvertible {
    public let message: String
    public var description: String { message }
}

/// Synthetic Spaces for previews, tests and snapshot references. Never
/// contacts anything. Its state lives on the main actor: the async calls
/// hop there, so a test reading it races nothing.
public final class FixtureSpacesBackend: SpacesBackend, @unchecked Sendable {
    public private(set) var fixtureLinks: [ShareLink] = []
    /// Refuse a new link as a machine that is not on the relay does.
    public var linksNeedRelay = false
    public func links() async throws -> [ShareLink] { fixtureLinks }
    public func createLink(target: String, access: String?, ttlSeconds: UInt32?, name: String?) async throws -> ShareLink {
        if linksNeedRelay { throw FixtureError(message: "this machine is not on your cua.ai relay. Run `cua host setup`") }
        let id = "share-\(String(format: "%012x", fixtureLinks.count + 1))"
        let link = ShareLink(id: id, url: "https://s\(id).m.relay.example/", name: name, access: access ?? "private",
                             kind: target.hasPrefix("space:") ? "space_port" : "port", target: target, owner: "ada@example.com",
                             createdAtUnix: 1_000, expiresAtUnix: ttlSeconds.map { 1_000 + Int64($0) })
        fixtureLinks.insert(link, at: 0)
        return link
    }
    public func createTcpLink(target: String, service: String?, ttlSeconds: UInt32?, name: String?, options: TcpShareOptions) async throws -> ShareLink {
        let id = "share-\(String(format: "%012x", fixtureLinks.count + 1))"
        let link = ShareLink(id: id, url: "tcp://tcp.m.relay.example:26001", name: name, access: "public", kind: "space_port", target: target,
                             owner: "ada@example.com", createdAtUnix: 1_000, expiresAtUnix: ttlSeconds.map { 1_000 + Int64($0) },
                             tcpConnectWith: "tcp.m.relay.example:26001", tcpAddress: "tcp.m.relay.example:26001",
                             route: options.route ?? "relay", routeLine: "Through Cua", allow: options.allow)
        fixtureLinks.insert(link, at: 0)
        return link
    }
    /// The Spaces whose exit is this machine, as `exitsThroughThisMachine` reports them.
    public var fixtureExits: [String] = []
    public func exitsThroughThisMachine() async -> [String] { fixtureExits }
    public func stopLink(id: String) async throws -> [String] {
        let gone = fixtureLinks.filter { id == "all" || $0.id == id }.map(\.id)
        fixtureLinks.removeAll { gone.contains($0.id) }
        return gone
    }
    public func approveLink(id: String, always: Bool) async throws -> ShareLink {
        ShareLink(id: id, url: "tcp://tcp.m.relay.example:26001", name: nil, access: "public", kind: "space_port",
                  target: "space:dev:25565", owner: "ada@example.com", createdAtUnix: 1_000, expiresAtUnix: 1_000 + 86_400,
                  tcpConnectWith: "tcp.m.relay.example:26001", tcpAddress: "tcp.m.relay.example:26001",
                  route: "relay", routeLine: "Through Cua")
    }
    public func denyLink(id: String) async throws {}
    public private(set) var fixtureShareSettings = ShareSettingsRow(
        landing: "auto", relayFallback: true, dailyCapMib: 2048, defaultAllow: [], approveAgentShares: true,
        alwaysAllowSpaces: [], edgeConsent: [], usedToday: 0, edgeCloud: nil, edgeHost: nil, edgeMonthlyUsd: nil)
    public func shareSettings() async throws -> ShareSettingsRow { fixtureShareSettings }
    public func setShareSettings(_ settings: ShareSettingsRow) async throws -> ShareSettingsRow {
        var saved = settings
        (saved.usedToday, saved.edgeCloud, saved.edgeHost, saved.edgeMonthlyUsd) =
            (fixtureShareSettings.usedToday, fixtureShareSettings.edgeCloud, fixtureShareSettings.edgeHost, fixtureShareSettings.edgeMonthlyUsd)
        fixtureShareSettings = saved
        return saved
    }
    public func removeShareEdge() async throws -> [String] { [] }

    // Network, child Spaces and kept commands: canned answers in the page's shapes.
    public func network(id: String) async throws -> [String: Any] {
        ["preset": "internet", "localhostPorts": [Int](), "allLocalhostPorts": false, "allow": [String](), "deny": [String](),
         "customBase": "", "widenedBy": NSNull(), "summary": "Internet only", "widenings": [String](),
         "enforcement": "enforced", "point": "the host firewall", "note": NSNull(), "parent": NSNull(), "root": NSNull(),
         "alwaysBlocked": [String](), "noticePending": false, "clipboard": "viewing", "volume": "own"]
    }
    public func setNetwork(id: String, word: String, allow: [String], deny: [String], widen: Bool, tree: Bool, via: String?) async throws -> String { "now" }
    public func setAccess(id: String, clipboard: String?, volume: String?) async throws {}
    public func spaceTree() async throws -> [[String: Any]] {
        await MainActor.run { fixtureRows.map { ["id": $0.id, "parent": NSNull(), "depth": 0, "children": false] as [String: Any] } }
    }
    public func setChildren(id: String, enabled: Bool) async throws {}
    public func treeBudget(id: String) async throws -> [String: Any] {
        ["root": id, "set": [String: Any](), "maxSpaces": 8, "maxVcpus": 16, "maxMemoryMb": 32768, "usdPerHour": 5.0,
         "usdTotal": NSNull(), "spaces": 1, "vcpus": 2, "memoryMb": 4096, "usdPerHourUsed": 0.0, "usdSpent": 0.0]
    }
    public func setTreeBudget(id: String, limits: [String: Any]) async throws -> [String: Any] {
        var b = try await treeBudget(id: id)
        b["set"] = limits
        return b
    }
    public func controlService(id: String, name: String, action: String) async throws {}
    public var fixtureRows: [AppSpaceRow]
    public private(set) var created: [AppCreateSpaceArgs] = []
    public private(set) var added: [String] = []
    public private(set) var removed: [String] = []
    /// The ids of those that were only forgotten (Remove from List).
    public private(set) var forgotten: [String] = []
    /// The machines taken off the relay (Remove from account).
    public private(set) var unregistered: [String] = []

    public func relayUnregister(id: String) async throws {
        await MainActor.run {
            unregistered.append(id)
            fixtureRows.removeAll { $0.id == id }
        }
    }

    /// The machines taken off the relay with their Spaces deleted too.
    public private(set) var unregisteredWithSpaces: [String] = []

    public func relayUnregisterComputer(id: String, deleteSpaces: Bool) async throws {
        try await relayUnregister(id: id)
        if deleteSpaces { await MainActor.run { unregisteredWithSpaces.append(id) } }
    }

    /// What `machineHealth` answers, by machine (`""` for this Mac); a
    /// machine without an entry has no issues.
    public var fixtureHealth: [String: AppMachinesViewHealth] = [:]
    /// The machines `machineHealth` was asked about (`""` for this Mac).
    public private(set) var healthChecked: [String] = []

    public func machineHealth(machine: String?) async throws -> AppMachinesViewHealth {
        let key = machine ?? ""
        return await MainActor.run {
            healthChecked.append(key)
            return fixtureHealth[key] ?? AppMachinesViewHealth(id: "", checks: [], cuaVersion: "", error: nil)
        }
    }
    /// The fixture cloud is connected (`cloud_connect` ran).
    public var fixtureCloudConnected = false
    /// The connected AWS waits for this person's approval of an agent's link.
    public var fixtureCloudWaiting = false
    /// The elastic pool has two cloud hosts (`cloud_hosts`).
    public var fixtureElastic = false
    /// The cloud tools called, in order.
    public internal(set) var fixtureCloudCalls: [String] = []

    public init(rows: [AppSpaceRow] = FixtureSpacesBackend.sample) {
        self.fixtureRows = rows
    }

    public static let sample: [AppSpaceRow] = [
        AppSpaceRow(id: "local:aurora", name: "0123456789ab", displayName: nil, provider: "local", spacesdVersion: "0.4.0",
                    features: ["desktop_stream", "window_stream"], addedAt: "2026-09-25T08:00:00Z",
                    os: .linux, osName: "Ubuntu", osPrettyName: "Ubuntu 24.04.3 LTS",
                    image: "ghcr.io/trycua/linux:24.04",
                    imageDigest: "sha256:4f1c2a9d8e7b6c5a4f3e2d1c0b9a8f7e6d5c4b3a2f1e0d9c8b7a6f5e4d3c2b1a",
                    kind: .container, arch: "arm64", hidden: false, reachable: true, error: nil, host: nil, hostName: nil,
                    power: "suspend", powerState: "running", cloud: nil, cloudPlace: nil, cloudDelete: nil, stopReason: nil, sharing: nil, parent: nil),
        AppSpaceRow(id: "direct:builder", name: "builder", displayName: nil, provider: "direct", spacesdVersion: "0.4.0",
                    features: ["desktop_stream"], addedAt: "2026-09-24T08:00:00Z",
                    os: .linux, osName: "Arch Linux", osPrettyName: nil, image: nil, imageDigest: nil,
                    kind: nil, arch: nil, hidden: false, reachable: false, error: "timed out", host: nil, hostName: nil,
                    power: nil, powerState: nil, cloud: nil, cloudPlace: nil, cloudDelete: nil, stopReason: nil, sharing: nil, parent: nil),
        AppSpaceRow(id: "direct:10.0.0.5:3211", name: "10.0.0.5:3211", displayName: nil, provider: "direct",
                    spacesdVersion: "0.4.0", features: [], addedAt: nil, os: .windows,
                    osName: "Windows", osPrettyName: "Windows Server 2022 Datacenter 10.0.20348",
                    image: nil, imageDigest: nil, kind: nil, arch: nil, hidden: false, reachable: true, error: nil, host: nil, hostName: nil,
                    power: nil, powerState: nil, cloud: nil, cloudPlace: nil, cloudDelete: nil, stopReason: nil, sharing: nil, parent: nil),
    ]

    public func rows() async throws -> [AppSpaceRow] { await MainActor.run { fixtureRows } }
    /// Your other computers still answering, as a daemon reaching them says.
    public var fixtureIncomplete = false
    public var fixtureReaching: UInt32 = 0
    /// Spaces another computer is creating, as its relay meta says.
    public var fixtureCreating: [SpaceCreatingElsewhere] = []
    /// Optional gate awaited on the main actor before returning the Nth
    /// `listRead()` snapshot (tests suspend an in-flight read without sleeping).
    var onListRead: (@MainActor (Int) async -> Void)?
    public func listRead() async throws -> AppListRead {
        let (count, hook, snapshot) = await MainActor.run {
            fixtureListReads += 1
            let snap = AppListRead(rows: fixtureRows, incomplete: fixtureIncomplete, reaching: fixtureReaching, stale: fixtureIncomplete,
                                   creating: fixtureCreating)
            return (fixtureListReads, onListRead, snap)
        }
        guard let hook else { return snapshot }
        await hook(count)
        return snapshot
    }

    /// List reads so far (a push reads the list again).
    public private(set) var fixtureListReads = 0
    private var fixturePush: (@Sendable () -> Void)?
    public func watchList(_ onChange: @escaping @Sendable () -> Void) async -> AnyObject? {
        await MainActor.run { fixturePush = onChange }
        return self
    }
    /// The daemon says the list changed.
    public func pushListChanged() { fixturePush?() }

    /// Progress a fixture create reports, in order (the SDK's words).
    public var createPhases: [SpaceCreateProgress] = [
        SpaceCreateProgress(phase: "preparing", fraction: nil, detail: ""),
        SpaceCreateProgress(phase: "pulling", fraction: 0.5, detail: "ghcr.io/trycua/linux:24.04"),
        SpaceCreateProgress(phase: "booting", fraction: nil, detail: ""),
        SpaceCreateProgress(phase: "ready", fraction: nil, detail: ""),
    ]
    /// Makes the next create fail with this message.
    public var createError: String?
    /// Holds each create until the test releases it (`releaseCreate`).
    public var holdCreates = false
    private var held: [CheckedContinuation<Void, Never>] = []
    private var released = false

    @MainActor public func releaseCreate() {
        released = true
        for c in held { c.resume() }
        held.removeAll()
    }

    /// Optional hook called on the main actor after `create()` records the Nth request.
    var onCreate: (@MainActor (Int) -> Void)?

    public func create(_ args: AppCreateSpaceArgs, createId: String,
                       progress: @escaping @Sendable (SpaceCreateProgress) -> Void) async throws -> String {
        let (phases, hold) = await MainActor.run {
            created.append(args)
            createIds.append(createId)
            onCreate?(created.count)
            return (createPhases, holdCreates)
        }
        for p in phases.dropLast() { progress(p) }
        if hold {
            await withCheckedContinuation { c in
                Task { @MainActor in
                    if self.released { c.resume() } else { self.held.append(c) }
                }
            }
        }
        let (failure, cancelled): (String?, Bool) = await MainActor.run {
            defer { createError = nil }
            return (createError, cancelledCreates.contains(createId))
        }
        if cancelled { throw CuaError.Cancelled(message: "Cancelled \(createId); removed what it made.") }
        if let failure { throw FixtureError(message: failure) }
        if let last = phases.last { progress(last) }
        return await MainActor.run {
            let id = "local:\(args.name ?? "space-\(created.count)")"
            fixtureRows.append(AppSpaceRow(id: id, name: args.name ?? "", displayName: nil, provider: args.on,
                                           spacesdVersion: "0.4.0", features: ["desktop_stream"],
                                           addedAt: nil, os: .linux, osName: nil, osPrettyName: nil,
                                           image: args.image, imageDigest: nil, kind: args.kind, arch: nil,
                                           hidden: false, reachable: true, error: nil, host: nil, hostName: nil,
                                           power: nil, powerState: nil, cloud: nil, cloudPlace: nil, cloudDelete: nil, stopReason: nil, sharing: nil, parent: nil))
            return id
        }
    }

    public func add(url: String, token: String?, name: String?) async throws {
        await MainActor.run { added.append(url) }
    }

    /// The `createId` each create was started with, in order.
    public private(set) var createIds: [String] = []
    /// Creates cancelled (here or "elsewhere": a test adds an id to end
    /// that create cancelled, as `cua spaces cancel` would).
    public var cancelledCreates: Set<String> = []
    /// Makes the next cancel fail with this message.
    public var cancelError: String?
    /// The keys `cancelCreate` was called with.
    public private(set) var cancelRequests: [String] = []

    /// Cancels a held create: it ends with `CuaError.Cancelled` once
    /// released, as the SDK's does after its clean-up.
    public func cancelCreate(createId: String) async throws {
        let failure: String? = await MainActor.run {
            cancelRequests.append(createId)
            defer { cancelError = nil }
            if cancelError == nil { cancelledCreates.insert(createId) }
            return cancelError
        }
        if let failure { throw FixtureError(message: failure) }
        await releaseCreate()
    }

    /// The fixture Mac's GPU options (none: no GPU row).
    public var fixtureGpus: [AppGpuChoice]?
    public func gpuChoices() async -> [AppGpuChoice]? { await MainActor.run { fixtureGpus } }

    /// Holds each remove until the test releases it (`releaseRemove`).
    public var holdRemoves = false
    /// Makes the next remove fail with this message.
    public var removeError: String?
    private var heldRemoves: [CheckedContinuation<Void, Never>] = []

    @MainActor public func releaseRemove() {
        holdRemoves = false
        for c in heldRemoves { c.resume() }
        heldRemoves.removeAll()
    }

    /// `(id, on)` of each power press, in order.
    public private(set) var powerRequests: [(id: String, on: Bool)] = []
    /// Makes the next power action fail with this message.
    public var powerError: String?
    /// Holds each power action until the test releases it (`releasePower`).
    public var holdPower = false
    private var heldPower: [CheckedContinuation<Void, Never>] = []

    @MainActor public func releasePower() {
        holdPower = false
        for c in heldPower { c.resume() }
        heldPower.removeAll()
    }

    /// Records the press, then leaves the row as the SDK would: suspended
    /// or stopped (not answering), or running again.
    public func setPower(id: String, on: Bool) async throws {
        let hold = await MainActor.run {
            powerRequests.append((id: id, on: on))
            return holdPower
        }
        if hold {
            await withCheckedContinuation { c in
                Task { @MainActor in
                    if self.holdPower { self.heldPower.append(c) } else { c.resume() }
                }
            }
        }
        let failure: String? = await MainActor.run {
            defer { powerError = nil }
            return powerError
        }
        if let failure { throw FixtureError(message: failure) }
        await MainActor.run {
            guard let i = fixtureRows.firstIndex(where: { $0.id == id }) else { return }
            let off = fixtureRows[i].power == "stop" ? "stopped" : "suspended"
            fixtureRows[i].powerState = on ? "running" : off
            fixtureRows[i].reachable = on
        }
    }

    public func remove(id: String, removeOnly: Bool) async throws {
        let hold = await MainActor.run {
            removed.append(id)
            if removeOnly { forgotten.append(id) }
            return holdRemoves
        }
        if hold {
            await withCheckedContinuation { c in
                Task { @MainActor in
                    if self.holdRemoves { self.heldRemoves.append(c) } else { c.resume() }
                }
            }
        }
        let failure: String? = await MainActor.run {
            defer { removeError = nil }
            return removeError
        }
        if let failure { throw FixtureError(message: failure) }
        await MainActor.run { fixtureRows.removeAll { $0.id == id } }
    }

    /// Every rename asked for, in order.
    public private(set) var renamed: [(id: String, name: String)] = []
    /// What the next rename throws, once (the SDK's error).
    public var renameError: Error?

    public func rename(id: String, name: String) async throws {
        let failure: Error? = await MainActor.run {
            renamed.append((id: id, name: name))
            defer { renameError = nil }
            return renameError
        }
        if let failure { throw failure }
        await MainActor.run {
            if let i = fixtureRows.firstIndex(where: { $0.id == id }) { fixtureRows[i].displayName = name }
        }
    }

    public func streamProvider(id: String) async throws -> SpaceStreamSourceProviding {
        OfflineStreamSourceProvider()
    }

    /// The fixture Spaces' display.
    public var fixtureDisplay: AppStreamDisplay? = AppStreamDisplay(widthPx: 1280, heightPx: 800)
    public func primaryDisplay(id: String) async -> AppStreamDisplay? { await MainActor.run { fixtureDisplay } }

    /// The fixture Spaces' memory and storage: a 4 GB container limit on a
    /// host disk (Storage hides).
    public var fixtureUsage: AppSpaceUsage? = AppSpaceUsage(
        cpuCount: 4, cpuPercent: 12.5, loadAverage1m: 0.5,
        memoryUsed: 2_254_857_830, memoryTotal: 4 << 30, memoryLimited: true,
        diskUsed: 150_000_000_000, diskTotal: 494_000_000_000, diskLimited: false)
    public func usage(id: String) async -> AppSpaceUsage? { await MainActor.run { fixtureUsage } }

    /// The fixture Mac's ready local runtimes.
    public var fixtureBackends: [String] = ["docker"]
    /// The fixture account's other machines that provide Spaces.
    public var fixtureHosts: [AppSpaceHost] = []
    /// When set, `hosts()` throws this error instead of returning `fixtureHosts`.
    public var fixtureHostsError: Error?
    public func hosts() async throws -> [AppSpaceHost] {
        try await MainActor.run {
            if let error = fixtureHostsError { throw error }
            return fixtureHosts
        }
    }
    /// The fixture Mac's `runtime.lume`.
    public var fixtureLumeSource: String? = "auto"
    public func lumeSource() async -> String? { await MainActor.run { fixtureLumeSource } }
    public func setLumeSource(_ value: String) async throws { await MainActor.run { fixtureLumeSource = value } }
    /// The fixture Mac's `runtime.linux`.
    public var fixtureLinuxSource: String? = "auto"
    public func linuxSource() async -> String? { await MainActor.run { fixtureLinuxSource } }
    public func setLinuxSource(_ value: String) async throws { await MainActor.run { fixtureLinuxSource = value } }
    /// The fixture Mac's `placement.overflow`.
    public var fixturePlacementOverflow: Bool? = true
    public func placementOverflow() async -> Bool? { await MainActor.run { fixturePlacementOverflow } }
    public func setPlacementOverflow(_ on: Bool) async throws { await MainActor.run { fixturePlacementOverflow = on } }
    /// The fixture Mac's runtime settings (`runtime.<kind>`, `runtime.<kind>_path`).
    public var fixtureRuntimeSettings: [String: String] = [:]
    /// What the fixture Mac has installed, per kind (path, version).
    public var fixtureInstalled: [String: [AppDetectedRuntime]] = [
        "container": [AppDetectedRuntime(tool: "docker", name: "Docker", path: "/usr/local/bin/docker", version: "27.3.1", guests: nil)],
        "vm": [AppDetectedRuntime(tool: "lume", name: "Lume", path: "/opt/homebrew/bin/lume", version: "0.6.1", guests: "macOS")],
        "microvm": [],
    ]
    static let fixtureExpected = ["container": ["Docker", "Podman"], "vm": ["Lume"], "microvm": ["Apple container"]]
    public func runtimeKinds() async -> [AppRuntimeKindInput]? {
        await MainActor.run {
            ["container", "vm", "microvm"].map { kind in
                let found = fixtureInstalled[kind] ?? []
                let path = fixtureRuntimeSettings["runtime.\(kind)_path"]
                let inUse = path ?? found.first?.path
                return AppRuntimeKindInput(kind: kind, source: fixtureRuntimeSettings["runtime.\(kind)"] ?? "auto", path: path,
                                           detected: found, check: inUse.map { fixtureCheck(kind: kind, path: $0) },
                                           expected: Self.fixtureExpected[kind] ?? [])
            }
        }
    }
    public func runtimeCheckPath(kind: String, path: String) async throws -> AppRuntimePathCheck {
        await MainActor.run { fixtureCheck(kind: kind, path: path) }
    }
    public func setRuntimeSetting(key: String, value: String?) async throws {
        await MainActor.run { fixtureRuntimeSettings[key] = value }
    }
    /// The fixture Mac's repo cache.
    public var fixtureRepoCache = RepoCacheState(
        enabled: true, repos: 3, bytes: 1_288_490_189, capBytes: 5 << 30, sizeSetting: "auto",
        summary: "Repos: 3, 1.2 GB of 5 GB",
        week: "Last week: 80% of clones came from the cache, about 2 minutes saved",
        hits: 8, misses: 2, secondsSaved: 125)
    public func repoCacheStatus() async -> RepoCacheState? { await MainActor.run { fixtureRepoCache } }
    public func setRepoCache(enabled: Bool?, size: String?) async throws -> RepoCacheState? {
        await MainActor.run {
            if let enabled { fixtureRepoCache.enabled = enabled }
            if let size {
                fixtureRepoCache.sizeSetting = size
                let gb = size == "auto" ? 5.0 : (Double(size) ?? 5.0)
                fixtureRepoCache.capBytes = UInt64(gb * 1024 * 1024 * 1024)
                fixtureRepoCache.summary = "Repos: \(fixtureRepoCache.repos), 1.2 GB of \(size == "auto" ? "5" : size) GB"
            }
            return fixtureRepoCache
        }
    }
    public func clearRepoCache() async throws -> RepoCacheState? {
        await MainActor.run {
            fixtureRepoCache.repos = 0
            fixtureRepoCache.bytes = 0
            fixtureRepoCache.summary = "Repos: 0, 0 MB of 5 GB"
            fixtureRepoCache.week = "No clones yet this week"
            return fixtureRepoCache
        }
    }
    func fixtureCheck(kind: String, path: String) -> AppRuntimePathCheck {
        let known = (fixtureInstalled[kind] ?? []).first { $0.path == path }
        return AppRuntimePathCheck(path: path, exists: known != nil, executable: known != nil, tool: known?.tool,
                                   name: known?.name, version: known?.version,
                                   minVersion: known?.tool == "lume" ? "0.6.0" : nil,
                                   expected: Self.fixtureExpected[kind] ?? [], guests: known?.guests)
    }
    public func localBackends() async -> [String]? { await MainActor.run { fixtureBackends } }
    /// Why each of the fixture Mac's runtimes that is not ready is not.
    public var fixtureRuntimeDetails: [String: String] = [:]
    public func localRuntimes() async -> (ready: [String], details: [String: String])? {
        await MainActor.run { (ready: fixtureBackends, details: fixtureRuntimeDetails) }
    }
    /// The fixture Mac's free space and pulled images (none: the wizard
    /// shows no room lines).
    public var fixtureStorage: LocalStorage?
    public func localStorage() async -> LocalStorage? { await MainActor.run { fixtureStorage } }
    /// macOS VMs running on the fixture Mac outside its Spaces (none known).
    public var fixtureMacosVms: Int?
    public func runningMacosVms() async -> Int? { await MainActor.run { fixtureMacosVms } }
    public func teleportContext(id: String) async throws -> (CuaSpacesFFI.Teleport, CuaSDK.Space)? { nil }
    public func teleportHandle() -> CuaSpacesFFI.Teleport? { nil }
    /// Run records (`agent_list` JSON), per Space id.
    public var fixtureRuns: [String: [String]] = [:]
    public var agentRunsError: Error?
    public func agentRuns(id: String) async throws -> [AppSpaceAgentRun] {
        let (error, runs) = await MainActor.run { (agentRunsError, fixtureRuns[id] ?? []) }
        if let error { throw error }
        return appAgentRows(runsJson: runs)
    }
    /// `agent_events` pages, per run id: the whole run, caught up.
    public var fixtureEvents: [String: String] = [:]
    public func agentEvents(id: String, runId: String, cursor: UInt64) async throws -> String {
        let page = await MainActor.run { fixtureEvents[runId] }
        guard let page else { throw FixtureError(message: "no run \(runId) in \(id)") }
        return page
    }
    public private(set) var sent: [String] = []
    public func sendFiles(id: String, paths: [String]) async throws -> [AppSentFileInfo] {
        await MainActor.run { sent += paths }
        return paths.map { p in
            let name = URL(fileURLWithPath: p).lastPathComponent
            return AppSentFileInfo(name: name, dest: "/home/cua/Downloads/\(name)", bytes: 1024)
        }
    }
}

/// The New Space's Network choice by create id, until its create runs
/// (the web page sends it with `spaces.create`'s `config.network`).
final class CreateNetworks: @unchecked Sendable {
    static let shared = CreateNetworks()
    private let lock = NSLock()
    private var words: [String: String] = [:]

    func set(_ id: String, _ word: String) {
        lock.lock(); defer { lock.unlock() }
        words[id] = word
    }

    func get(_ id: String) -> String? {
        lock.lock(); defer { lock.unlock() }
        return words[id]
    }

    func clear(_ id: String) {
        lock.lock(); defer { lock.unlock() }
        words.removeValue(forKey: id)
    }
}

/// What an agent home is created with besides the plan's fields (CUA-2630),
/// by create id, until its create is over (the web page sends it with
/// `spaces.create`'s `config.children` and `labels`).
struct CreateExtrasValue: Equatable, Sendable {
    var children = false
    var labels: [String: String] = [:]

    var isEmpty: Bool { !children && labels.isEmpty }

    /// The extras in a `spaces.create` config; the wrong types are ignored and a label that is not text is dropped.
    static func parse(_ config: [String: Any]) -> CreateExtrasValue {
        var out = CreateExtrasValue()
        out.children = config["children"] as? Bool == true
        if let l = config["labels"] as? [String: Any] {
            for (k, v) in l { if !k.isEmpty, let t = v as? String, !t.isEmpty { out.labels[k] = t } }
        }
        return out
    }
}

final class CreateExtras: @unchecked Sendable {
    static let shared = CreateExtras()
    private let lock = NSLock()
    private var values: [String: CreateExtrasValue] = [:]

    func set(_ id: String, _ v: CreateExtrasValue) {
        lock.lock(); defer { lock.unlock() }
        values[id] = v
    }

    func get(_ id: String) -> CreateExtrasValue? {
        lock.lock(); defer { lock.unlock() }
        return values[id]
    }

    func clear(_ id: String) {
        lock.lock(); defer { lock.unlock() }
        values.removeValue(forKey: id)
    }
}
