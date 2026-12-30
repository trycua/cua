import Cua
import Foundation

/// A connection to a Spaces backend, and the only thing in the SDK that can
/// create or destroy a Space.
///
/// The two calls that matter are deliberately different calls:
///
/// * `attach(to:)` takes a `SpaceID` and reaches **that** Space or throws.
/// * `createSpace(options:)` is the only call that can cost money, and where
///   it runs (`on: .local` or `on: .cloud`) is a required argument.
///
/// `FRICTION.md` §5, §28 and §33 are all the same bug wearing different hats:
/// the recommended entry point could silently create a cloud sandbox, it could
/// not see a local Space at all, and a harness that took a `<space>` argument
/// and threaded it nowhere attached to a cloud sandbox instead of the macOS Space
/// it had been handed. §33's fix in the app was an environment variable read
/// deep inside the resolver; here, a caller with a Space in hand has an
/// argument to pass, and a caller without one gets an error rather than an
/// invoice.
public actor SpacesConnection {

    private let transport: SpacesTransport
    /// The generated Spaces object, when this connection runs on the cua SDK
    /// (always, outside tests). Typed primitives — shell, files, streams,
    /// presence — use it directly; everything else goes through `transport`.
    public nonisolated let native: CuaSDK.Spaces?
    private var handles: [SpaceID: CuaSDK.Space] = [:]
    /// Last-known snapshot per run, which is what lets the cheap roster call
    /// report a `reason` it was not given (`FRICTION.md` §22).
    private var lastSnapshots: [RunID: RunSnapshot] = [:]
    private var endpointCache: [SpaceID: StreamEndpoint] = [:]
    /// Which `cua daemon` the cached handles and endpoints came from (its pid
    /// and loopback URL), when this connection runs through one.
    ///
    /// Through a daemon, a `CuaSDK.Space` handle carries the env passthrough
    /// the daemon minted for it: `http://127.0.0.1:<port>/v1/spaces/…/env`
    /// with that daemon's bearer token. A daemon started again (the app's
    /// supervisor does within seconds) listens on a new random port with a
    /// new token, so every handle cached before it fails for good: each
    /// stream open, Try again and reopened viewer reused it, and only a new
    /// process recovered. The caches are kept per daemon instead.
    private let daemonIdentity: (@Sendable () async -> String?)?
    private var cachedFor: String?
    /// Bumped whenever cached handles or endpoints are dropped. What a call
    /// brings back is kept only when nothing was dropped while it ran: it may
    /// belong to the daemon, or the running Space, that is gone.
    private var cacheEpoch: UInt64 = 0

    /// The Spaces contract's tool names (`libs/cua/spaces-contract`), from the
    /// SDK linked into this process. 79 tools.
    public static var contractTools: [String] {
        spacesToolMethods().map(\.tool)
    }

    /// A connection over any transport (tests pass an in-process fake).
    ///
    /// `daemonIdentity` names the daemon behind `transport` (`nil` when
    /// there is none, or when it cannot be reached); handles and stream
    /// endpoints cached under another name are dropped before use.
    public init(transport: SpacesTransport,
                daemonIdentity: (@Sendable () async -> String?)? = nil) {
        self.transport = transport
        self.native = (transport as? CuaSpacesTransport)?.spaces
        self.daemonIdentity = daemonIdentity
    }

    /// A connection over the cua SDK: `Cua.embedded(...)` runs the Spaces
    /// runtime in this process, `Cua.connect(...)` uses a running
    /// `cua daemon`, whose registry, hotspots and host reads are shared by
    /// every process on the machine.
    public init(cua: Cua) {
        var identity: (@Sendable () async -> String?)?
        if cua.mode() == .daemon {
            identity = { await SpacesConnection.identity(of: cua) }
        }
        self.init(transport: CuaSpacesTransport(cua: cua), daemonIdentity: identity)
    }

    /// The running daemon's pid and loopback URL, both new when it starts
    /// again; `nil` when it does not answer.
    static func identity(of cua: Cua) async -> String? {
        guard let info = try? await cua.info() else { return nil }
        return "\(info.daemonPid.map(String.init) ?? "?") \(info.loopbackUrl ?? "")"
    }

    /// Drops every cached handle and stream endpoint when the daemon behind
    /// this connection is not the one they came from (or does not answer).
    private func dropCachesFromAnotherDaemon() async {
        guard let daemonIdentity else { return }
        let now = await daemonIdentity()
        guard now == nil || now != cachedFor else { return }
        cacheEpoch &+= 1
        handles.removeAll()
        endpointCache.removeAll()
        cachedFor = now
    }

    /// Drops what is cached for one Space.
    private func dropCaches(of id: SpaceID) {
        cacheEpoch &+= 1
        handles[id] = nil
        endpointCache[id] = nil
    }

    /// The epoch a call starts in, for `cacheEndpoint(_:for:since:)`.
    func currentCacheEpoch() async -> UInt64 {
        await dropCachesFromAnotherDaemon()
        return cacheEpoch
    }

    /// The Spaces runtime in this process (registry `~/.cua` unless
    /// `spacesHome` says otherwise).
    public static func embedded(spacesHome: String? = nil,
                                teleportHome: String? = nil) throws -> SpacesConnection {
        SpacesConnection(cua: try Cua.embedded(
            spacesHome: spacesHome, teleportHome: teleportHome))
    }

    /// A running `cua daemon` (`nil` address: `~/.cua/daemon.json`, then
    /// `~/.cua/cua.sock`).
    public static func daemon(address: String? = nil, token: String? = nil) throws -> SpacesConnection {
        SpacesConnection(cua: try Cua.connect(address: address, token: token))
    }

    /// The tool names the backend offers. Useful as a liveness probe and to
    /// check a tool exists before depending on it.
    public func availableTools() async throws -> [String] {
        try await transport.availableTools()
    }

    /// Register a machine that already runs cua-spacesd (`host:port` or
    /// `http(s)://…`), after a capabilities handshake. Never creates anything.
    public func add(url: String, token: String? = nil, name: String? = nil) async throws -> Space {
        var args: [String: JSONValue] = ["url": .string(url)]
        if let token { args["token"] = .string(token) }
        if let name { args["name"] = .string(name) }
        let d = try await transport.object("add_space", args)
        guard let raw = d["id"]?.stringValue, !raw.isEmpty else {
            throw SpacesError.malformedResponse(tool: "add_space", detail: "no id in \(JSONValue.object(d).shape)")
        }
        // The Space may have been added before, with another token: a handle or
        // stream endpoint kept from then would go on using the old one.
        dropCaches(of: SpaceID(raw))
        return try await attach(to: SpaceID(raw))
    }

    /// Forget a Space (registry entry and stored token). The machine is not
    /// touched.
    public func remove(_ id: SpaceID) async throws {
        _ = try await transport.callTool("remove_space", ["space": .string(id.rawValue)])
        dropCaches(of: id)
    }

    /// The generated `CuaSDK.Space` handle for `id`, cached per connection.
    /// `nil` when this connection is not backed by the cua SDK (a test fake).
    public func nativeSpace(_ id: SpaceID) async throws -> CuaSDK.Space? {
        guard let native else { return nil }
        await dropCachesFromAnotherDaemon()
        if let cached = handles[id] { return cached }
        let epoch = cacheEpoch
        let handle: CuaSDK.Space
        do {
            handle = try await native.space(space: id.rawValue)
        } catch let error as CuaError {
            throw SpacesError(cua: error, tool: "space")
        }
        // Another call may have found a new daemon, or stopped or removed the
        // Space, meanwhile: this handle is the old one's.
        if cacheEpoch == epoch { handles[id] = handle }
        return handle
    }

    /// When a viewer may send this computer's clipboard to `id` (`viewing`,
    /// `ask` or `off`; empty is `viewing`), from its record now: a handle's
    /// info is a connection-time snapshot. `nil` when this connection is not
    /// backed by the cua SDK.
    public func clipboardSetting(_ id: SpaceID) async throws -> String? {
        guard let native else { return nil }
        do {
            return try await native.resolve(space: id.rawValue).clipboard
        } catch let error as CuaError {
            throw SpacesError(cua: error, tool: "resolve")
        }
    }

    // MARK: - Spaces

    /// Every Space the account can see, from every provider.
    ///
    /// Local, cloud, direct and relay Spaces alike: §5 records that the old
    /// recommended entry point could not see the very Space being demoed from.
    public func spaces() async throws -> [SpaceInfo] {
        try await transport.array("list_spaces", [:], unwrapping: "spaces")
            .compactMap(\.objectValue)
            .map(SpaceInfo.init(row:))
            .filter { !$0.id.isEmpty }
    }

    /// Attach to a Space that already exists. Never creates one.
    ///
    /// - Throws: `SpacesError.spaceUnavailable` when no Space with that id is
    ///   visible, or when it exists but is not ready — a caller learns which,
    ///   rather than getting a handle that fails on first use.
    public func attach(to id: SpaceID, requireReady: Bool = true) async throws -> Space {
        let all = try await spaces()
        guard let info = all.first(where: { $0.id == id }) else {
            throw SpacesError.spaceUnavailable(
                id, "not among the \(all.count) Spaces this account can see")
        }
        if requireReady, !info.isReady {
            throw SpacesError.spaceUnavailable(id, "phase is \(info.rawPhase), not ready")
        }
        return try await space(for: info)
    }

    /// A handle for streaming `id`, without `attach(to:)`'s costs.
    ///
    /// `attach(to:)` lists every Space the account can see, which waits for
    /// the relay directory and the team facts (a slow or unreachable relay
    /// delayed, or failed, opening the desktop of a Space on this Mac), then
    /// asks the guest for its `$HOME`, which a stream never uses. This
    /// resolves just the one Space in the SDK (its own connection cache and
    /// relay presence check decide whether to dial again) and takes its
    /// facts from that handshake. A Space the SDK cannot resolve (still
    /// being created, not registered, or no cua SDK behind this connection)
    /// takes the `attach(to:requireReady:)` path, whose errors say why.
    public func attachForStream(to id: SpaceID) async throws -> Space {
        guard let handle = try? await resolveFresh(id) else {
            return try await attach(to: id, requireReady: false)
        }
        let facts = handle.info()
        let info = SpaceInfo(id: id, provider: SpaceProvider(rawProvider: facts.provider),
                             operatingSystem: facts.os, state: .ready, rawPhase: "ready", ipAddress: nil)
        return Space(info: info, connection: self)
    }

    /// Resolves `id` in the SDK again (cheap: the SDK keeps its own live
    /// connection per Space) and keeps the handle.
    private func resolveFresh(_ id: SpaceID) async throws -> CuaSDK.Space? {
        guard let native else { return nil }
        await dropCachesFromAnotherDaemon()
        let epoch = cacheEpoch
        let handle = try await native.space(space: id.rawValue)
        if cacheEpoch == epoch { handles[id] = handle }
        return handle
    }

    /// A handle, with the guest's real `$HOME` when the SDK can ask for it.
    private func space(for info: SpaceInfo) async throws -> Space {
        guard info.isReady, let handle = try? await nativeSpace(info.id) else {
            return Space(info: info, connection: self)
        }
        let home = try? await handle.home()
        return Space(info: info, connection: self, guestHome: home)
    }

    /// Attach to the first ready Space matching a predicate, without
    /// creating one. Returns `nil` rather than creating one.
    public func attachToFirstReady(
        where matches: @Sendable (SpaceInfo) -> Bool = { _ in true }
    ) async throws -> Space? {
        guard let info = try await spaces().first(where: { $0.isReady && matches($0) })
        else { return nil }
        return try await space(for: info)
    }

    /// Create a new Space where `options.on` says. **A cloud Space is metered**;
    /// a local one is free. `on` has no default, so no call site creates a
    /// billable Space by accident (§28: opening a window used to silently
    /// create billable infrastructure).
    ///
    /// With `options.wait == false` the returned handle is `.starting`; attach
    /// to its id later. `options.reuse` returns a reachable registered Space
    /// in the same location instead of creating one.
    public func createSpace(options: SpaceCreateOptions) async throws -> Space {
        let d = try await transport.object("create_space", options.arguments)
        guard let raw = d["id"]?.stringValue, !raw.isEmpty else {
            throw SpacesError.malformedResponse(tool: "create_space", detail: "no id in \(JSONValue.object(d).shape)")
        }
        var row = d
        if row["provider"] == nil { row["provider"] = .string(options.on.rawValue) }
        if row["phase"] == nil { row["phase"] = .string(options.wait ? "ready" : "starting") }
        return try await space(for: SpaceInfo(row: row))
    }

    /// `createSpace(options:)` spelled inline: `createSpace(on: .local)`.
    public func createSpace(on: SpaceLocation, kind: SpaceKind = .auto,
                            runtime: SpaceRuntime = .auto, image: String? = nil,
                            name: String? = nil, reuse: Bool = false,
                            wait: Bool = true) async throws -> Space {
        try await createSpace(options: SpaceCreateOptions(
            on: on, kind: kind, runtime: runtime, image: image, name: name,
            reuse: reuse, wait: wait))
    }

    /// Delete a Space's sandbox and forget it. Irreversible for a Space that
    /// `createSpace` made (a cloud Space stops metering); a Space added by
    /// address is only forgotten, because cua did not create it. Returns the
    /// server's account of what happened. To forget without deleting, use
    /// `remove(_:)`.
    @discardableResult
    public func deleteSpace(_ id: SpaceID) async throws -> String {
        let result = try await transport.callTool("delete_space", ["space": .string(id.rawValue)])
        dropCaches(of: id)
        return result.stringValue ?? ""
    }

    /// Turn a Space off the way its provider can: a local container or QEMU
    /// VM is suspended (its memory is kept), a Lume VM or a Space one of
    /// your machines provides or one in your own cloud (AWS, Google Cloud, Hetzner)
    /// is stopped (its disk is kept). Modal sandboxes
    /// and Spaces added by address cannot. Returns `space`, `state`,
    /// `power` and `message`.
    @discardableResult
    public func stopSpace(_ id: SpaceID) async throws -> JSONValue {
        let result = try await transport.callTool("stop_space", ["space": .string(id.rawValue)])
        dropCaches(of: id)
        return result
    }

    /// Turn a Space back on: resume a suspended one or boot a stopped one.
    @discardableResult
    public func startSpace(_ id: SpaceID) async throws -> JSONValue {
        let result = try await transport.callTool("start_space", ["space": .string(id.rawValue)])
        dropCaches(of: id)
        return result
    }

    // MARK: - Escape hatch

    /// Call any tool the SDK does not model. Present on purpose: an SDK that
    /// cannot be gone around gets forked instead.
    @discardableResult
    public func callTool(_ name: String, _ arguments: [String: JSONValue] = [:]) async throws -> JSONValue {
        try await transport.callTool(name, arguments)
    }

    // MARK: - Internals used by Space and AgentRun

    func object(_ name: String, _ args: [String: JSONValue]) async throws -> [String: JSONValue] {
        try await transport.object(name, args)
    }

    func array(_ name: String, _ args: [String: JSONValue],
               unwrapping key: String? = nil) async throws -> [JSONValue] {
        try await transport.array(name, args, unwrapping: key)
    }

    func remember(_ snapshot: RunSnapshot) {
        lastSnapshots[snapshot.id] = snapshot
    }

    func lastSnapshot(_ id: RunID) -> RunSnapshot? { lastSnapshots[id] }

    func cachedEndpoint(_ id: SpaceID) async -> StreamEndpoint? {
        await dropCachesFromAnotherDaemon()
        guard let endpoint = endpointCache[id] else { return nil }
        guard endpoint.isUsable() else {
            endpointCache[id] = nil
            return nil
        }
        return endpoint
    }

    /// Keeps `endpoint`, minted by a call that started in `epoch`.
    func cacheEndpoint(_ endpoint: StreamEndpoint, for id: SpaceID, since epoch: UInt64) async {
        await dropCachesFromAnotherDaemon()
        guard cacheEpoch == epoch else { return }
        endpointCache[id] = endpoint
    }

    // MARK: - Transcripts and turn boundaries

    /// The process-local outbox. There is no backend queue; this is it.
    public let outbox = Outbox()

    private var transcripts: [RunID: TranscriptWindow] = [:]
    private var turnRecords: [RunID: [Turn]] = [:]

    /// Runs this process started, so a roster can be "conversations I have
    /// had" rather than "everything happening in the Space".
    private var startedHere: Set<RunID> = []

    func noteStarted(_ id: RunID) { startedHere.insert(id) }

    func runsStartedHere() -> Set<RunID> { startedHere }

    func transcript(of id: RunID) -> TranscriptWindow { transcripts[id] ?? TranscriptWindow() }

    /// Folds one output tail into the run's one transcript. Everything that
    /// reads a run's output comes through here, so all of them number its
    /// lines alike.
    func ingest(_ tail: String?, for id: RunID) -> TranscriptWindow {
        transcripts[id, default: TranscriptWindow()].ingest(tail)
        return transcript(of: id)
    }

    /// The SDK's own record of where a turn began, taken at the moment the
    /// message was delivered — so a boundary does not depend on the app having
    /// been watching.
    @discardableResult
    func openTurn(on id: RunID, message: String?, delivery: Delivery?) -> Turn.ID {
        let window = transcripts[id] ?? TranscriptWindow()
        let began = OutputCursor(line: window.endIndex)
        var turns = turnRecords[id] ?? []
        if let last = turns.indices.last, turns[last].ended == nil {
            let closing = turns[last]
            turns[last] = Turn(id: closing.id, run: id, message: closing.message,
                               startedAt: closing.startedAt, began: closing.began,
                               ended: began, delivery: closing.delivery,
                               outputLost: window.lostBefore)
        }
        let turn = Turn(id: Turn.ID("\(id.rawValue)#\(turns.count)"), run: id,
                        message: message, startedAt: Date(), began: began, ended: nil,
                        delivery: delivery, outputLost: window.lostBefore)
        turns.append(turn)
        turnRecords[id] = turns
        return turn.id
    }

    func currentTurn(of id: RunID) -> Turn.ID? { turnRecords[id]?.last?.id }

    func turns(of id: RunID) -> [Turn] { turnRecords[id] ?? [] }
}
