// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

import Combine
import CoreGraphics
import CoreVideo
import Cua
import CuaSpaces
import Foundation

/// One live view of a Space, owning the transport for whichever source is
/// selected and publishing decoded frames.
///
/// The session is deliberately **not** owned by a view. Both the in-app view and
/// the PiP pop-out observe the same `LiveStreamSession`, so popping out and
/// back in is a change of which view is mounted, not a reconnect: the media
/// session, the decoder and the input sequence all survive it. That is the
/// only way to pop out without dropping frames or restarting the H.264 GOP.
///
/// The transport is the cua SDK's `SpaceStreamSession` (rcdp wire v2, ticketed,
/// keyframe-gated per codec epoch in Rust): it hands this class encoded access
/// units on its delivery thread, and this class decodes and publishes them.
@MainActor
public final class LiveStreamSession: ObservableObject {
    public enum Status: Equatable {
        case idle
        case connecting
        case streaming
        case suspended(String)
        case failed(String)

        var isLive: Bool { self == .streaming }
    }

    // MARK: - Published state

    @Published public private(set) var frame: CVPixelBuffer?
    /// Size of the surface currently being decoded. Authoritative for the
    /// coordinate mapping — see `StreamGeometry`.
    @Published public private(set) var surfaceSize: CGSize = .zero
    @Published public private(set) var status: Status = .idle
    @Published public private(set) var windows: [StreamWindow] = []
    /// Why the last window list failed (`nil` once one is read).
    @Published public private(set) var windowsFailure: String?
    @Published public private(set) var source: StreamSource = .desktop
    @Published public private(set) var title: String = ""
    /// True while a stream that dropped opens again by itself (its Space or
    /// the local `cua daemon` went away), until its first frame. The status
    /// says `.connecting` meanwhile, never `.failed`, unless every try fails.
    @Published public private(set) var isReconnecting = false
    /// True while the PiP window holds this session.
    @Published public var isPoppedOut = false

    // MARK: - Presence

    /// Everyone else on this Space's daemon, with their last known cursor —
    /// other viewers, the person at the physical machine (`isHost`) and the CUA
    /// agent (`isAgent`).
    ///
    /// This is the piece that was missing: the streaming layer carried a single
    /// local cursor overlay, so an SDK consumer could not build the shipped
    /// multi-participant primitive. Presence now rides the Space's
    /// `PresenceService` through the SDK (`SpacePresence`).
    /// The SDK keeps the model; **drawing is still the app's**, which is why
    /// this is data and not a view.
    @Published public private(set) var participants: [Participant] = []
    /// This client's own identity, as the daemon assigned it on `join`.
    @Published public private(set) var localParticipant: Participant?
    /// The display name this session joined under, if it has joined.
    @Published public private(set) var presenceName: String?
    /// The color asked for with that name: every open joins again with it.
    private var presenceColor: String?
    /// The SDK's presence model (interpolated cursors, shapes, idle fade,
    /// staleness), fed every event of this session. `PresenceOverlay` draws
    /// it. Nil until presence is joined.
    @Published public private(set) var presenceView: PresenceView?
    /// The window presence cursors are reported against, nil for the desktop.
    public var presenceWindowID: String? { currentTargetHandle?.value }

    /// Every roster and cursor change, for a consumer that wants the events
    /// rather than the snapshot.
    public let presenceEvents = PassthroughSubject<PresenceEvent, Never>()

    // MARK: - Evidence counters

    @Published public private(set) var decodedFrameCount = 0
    @Published public private(set) var droppedBeforeKeyframeCount = 0
    @Published public private(set) var decodeFailureCount = 0
    @Published public private(set) var inputEventsSent = 0
    @Published public private(set) var inputEventsAcknowledged: UInt64 = 0
    /// Why the Space refused the last input batch (`nil` once one is
    /// delivered). Input failures used to be silent: the acknowledgement's
    /// name did not match, so a viewer whose every click was refused looked
    /// exactly like one whose clicks landed.
    @Published public private(set) var inputFailure: String?
    /// True once the Space refused background input to the streamed window
    /// (`would_require_activation`) and the session was reopened with
    /// `allow_activation`: input now activates that window on the Space, as
    /// it does on the desktop stream. Reset by a source switch or a stop.
    @Published public private(set) var activatesOnInput = false
    @Published public private(set) var lastFrameDimensions: CGSize = .zero
    /// When the newest frame arrived from the SDK (`ProcessInfo.systemUptime`,
    /// s; 0 before the first): the video bench times arrival to presented.
    /// Not published: it changes every frame and no view draws it.
    public private(set) var lastFrameReceivedAt: TimeInterval = 0

    // MARK: - Internals

    private let provider: SpaceStreamSourceProviding
    private var media: SpaceStreamSession?
    private var relay: FrameRelay?
    private var decoder: H264Decoder?
    /// The current open's frame mailbox (tests read how much it holds).
    private(set) var mailbox: FrameMailbox?
    private var sessionID: SessionID?
    /// The window presence cursors are reported against. `nil` for the desktop
    /// source, which is what the protocol wants for a screen-wide cursor.
    private var currentTargetHandle: TargetHandle?
    private var presence: SpacePresence?
    private var presenceTask: Task<Void, Never>?
    /// The generation whose presence join is in flight. A join left behind by
    /// a stop must not keep the next open from joining.
    private var presenceJoining: UInt64?
    private var roster = PresenceRoster()
    private var nextInputSequence: UInt64 = 1
    /// Recent batches by first sequence, so the ones the Space refused as
    /// would-require-activation are resent after the activation reopen.
    private var sentBatches: [(first: UInt64, events: [InteractiveInputEvent])] = []
    private static let resendableBatches = 32
    /// Input waiting for a paste's clipboard to reach the Space (`paste`).
    private var heldInput: [HeldInput]?
    private enum HeldInput {
        case input([InteractiveInputEvent])
        case paste([InteractiveInputEvent], String)
    }
    /// Input for the stream `reopenActivating` is opening again: the refused
    /// batches, then whatever is sent until it is up. Nil when none is.
    private var reopenInput: [[InteractiveInputEvent]]?
    /// Counts those reopens: one that was dropped leaves the next one's input.
    private var reopens: UInt64 = 0
    /// Clipboard transfers started and the newest one that landed, and its
    /// text while the stream lasts.
    private var clipboardStarted: UInt64 = 0
    private var newestLanded: UInt64 = 0
    private var newestClipboard: String?
    private var pasteGeneration: UInt64 = 0
    /// How long a paste waits for the clipboard before its keys go anyway.
    var pasteWait: Duration = .seconds(2)
    private var lastKeyframeRequest = Date.distantPast
    /// Bumped by every open, stop and source switch. An `open` that finds it
    /// changed after its `await` was superseded: it closes what it opened and
    /// touches nothing else, and its decoder's frames are dropped. Without
    /// this, a stop (or a second start) racing an open in flight left two
    /// transports running, and the stale one's frames and status won.
    private var generation: UInt64 = 0
    /// The open in flight, so a second `start()` joins it instead of opening
    /// a second transport on the same Space.
    private var opening: Task<Void, Never>?
    /// The reopen of a stream that dropped, while it runs.
    private var reconnecting: Task<Void, Never>?
    /// Why the last open failed, while reconnecting (the status stays
    /// `.connecting` between tries).
    private var lastOpenFailure: String?
    /// Why the transport a reopen brought up dropped again before that reopen
    /// was over: the try failed, whatever the status says.
    private var lostWhileReopening: String?
    /// The streamed target closed. A frame of it still in the decoder is not
    /// a sign that it is back.
    private var targetClosed = false
    /// The wait before each reopen of a stream that dropped; after the last
    /// try fails, the stream fails (Try again). About half a minute in all:
    /// the app's supervisor starts a daemon that died again within seconds.
    var reconnectDelays: [Duration] = [.milliseconds(500), .seconds(1), .seconds(2),
                                       .seconds(4), .seconds(8), .seconds(15)]

    /// Whether this session's frames are actually on screen, and how many of
    /// them have been presented rather than merely decoded.
    ///
    /// `FRICTION.md` §18 — a session decodes perfectly well into a view that
    /// was never mounted, and every counter above this one would say the
    /// stream was "working" in that case. This one would not.
    public let presentation = StreamPresentation()

    /// The `stream.open` span of the latest open (see `StreamOpenClock`).
    public private(set) var openClock = StreamOpenClock()

    /// `source`: what the first open streams (the desktop unless a window is given). Nothing opens
    /// until `start()`, so a window slot that is paused does not open the desktop on resume.
    public init(provider: SpaceStreamSourceProviding, source: StreamSource = .desktop) {
        self.provider = provider
        self.source = source
        if source != .desktop { title = source.label }
    }

    /// Stream a Space directly. This is the call `FRICTION.md` §10 says was
    /// missing: "hand me its frames", separate from the display tools that
    /// draw on the operator's own machine.
    ///
    /// It also removes the three-layer routing §10 records — the tiers
    /// depended on a screen source, which carried a session, which was built
    /// against a two-method protocol the Spaces client did not implement.
    /// Here the Space *is* the provider.
    public convenience init(space: CuaSpaces.Space) {
        self.init(provider: SpaceStreamProvider(space: space))
    }

    // MARK: - Lifecycle

    /// Stamps a hop of the `stream.open` span that happened before this
    /// session existed (the click, the resolved source) or after it opened
    /// (the first painted frame). Logs the span once, at the first paint.
    public func stampOpen(_ hop: StreamOpenClock.Hop, at time: TimeInterval = ProcessInfo.processInfo.systemUptime,
                          space: String = "", tier: String = "") {
        openClock.mark(hop, at: time)
        if hop == .painted, !openReported {
            openReported = true
            openClock.report(space: space, tier: tier)
        }
    }
    private var openReported = false

    /// Reads the windows the source menu offers. A list that could not be
    /// read says why in `windowsFailure` and keeps the last one; it is not
    /// the stream's failure: the picture and its reconnects go on.
    public func refreshWindows() async {
        _ = try? await listWindows()
    }

    /// The Space's windows now, or why they could not be listed.
    @discardableResult
    func listWindows() async throws -> [StreamWindow] {
        do {
            let listed = try await provider.availableWindows()
            windows = listed
            windowsFailure = nil
            return listed
        } catch {
            windowsFailure = "could not list windows: \(error)"
            throw error
        }
    }

    /// Switch sources without disturbing anything the new source does not need.
    public func select(_ newSource: StreamSource) async {
        guard newSource != source || status == .idle else { return }
        cancelReconnect()
        dropHeldInput()
        let old = detachTransport()
        if newSource != source { activatesOnInput = false }
        source = newSource
        title = newSource.label
        status = .connecting
        let generation = generation
        await old.close()
        // Stopped, started or switched again while the old one closed: that
        // call decides what is open now.
        guard self.generation == generation else {
            await opening?.value
            return
        }
        await begin()
    }

    /// Opens the current source. A start while one is in flight joins it;
    /// a start while streaming does nothing; one after a failure closes the
    /// transport that failed and opens another.
    public func start() async {
        // A stream that dropped is already opening again.
        if reconnecting != nil { return }
        if let opening {
            await opening.value
            return
        }
        // A transport already open (streaming or suspended) stays.
        if media != nil {
            guard case .failed = status else { return }
            let old = detachTransport()
            status = .connecting
            let generation = generation
            await old.close()
            // Stopped, started or switched while the old one closed: that
            // call decides what is open now.
            guard self.generation == generation else {
                await opening?.value
                return
            }
        }
        await begin()
    }

    /// The view showing this session went away while the session was popped
    /// out: nothing is left to stop it but the panel, when it closes.
    private(set) var stopsWhenPoppedIn = false

    /// The screen view for this session appeared: starts the stream unless it
    /// runs already. `name`: who joins presence. Runs in the view's `.task`,
    /// so it is cancelled when the view goes away.
    func screenAppeared(as name: String?) async {
        stopsWhenPoppedIn = false
        if let name { await joinPresence(as: name) }
        await refreshWindows()
        // The view went away while the window list was on its way, and its
        // stop has already run: a stream opened now is one nobody would stop.
        guard !Task.isCancelled else { return }
        if status == .idle { await start() }
    }

    /// The screen view for this session went away.
    func screenDisappeared() async {
        if isPoppedOut {
            stopsWhenPoppedIn = true
        } else {
            await stop()
        }
    }

    /// The pop-out showing this session closed.
    func poppedIn() {
        isPoppedOut = false
        guard stopsWhenPoppedIn else { return }
        stopsWhenPoppedIn = false
        Task { await stop() }
    }

    public func stop() async {
        cancelReconnect()
        dropHeldInput()
        // Idle at once: a start that arrives while the old transport closes
        // opens a new one, which nothing below may touch.
        let old = detachTransport()
        activatesOnInput = false
        status = .idle
        frame = nil
        decodedFrameCount = 0
        droppedBeforeKeyframeCount = 0
        decodeFailureCount = 0
        await old.close()
    }

    /// A fresh open of the current source, superseding any in flight. False
    /// when it was itself superseded.
    @discardableResult
    private func begin() async -> Bool {
        generation &+= 1
        let generation = generation
        targetClosed = false
        status = .connecting
        frame = nil
        let carried = openClock
        openClock = StreamOpenClock()
        for hop in [StreamOpenClock.Hop.slot, .resolved] { if let t = carried.marks[hop] { openClock.mark(hop, at: t) } }
        openReported = false
        openClock.mark(.begun)
        let source = source
        let task = Task { @MainActor [weak self] in
            guard let self else { return }
            await self.open(source, generation: generation)
        }
        opening = task
        await task.value
        guard self.generation == generation else { return false }
        opening = nil
        return true
    }

    /// The stream dropped while it was up: open it again, backing off, with
    /// `isReconnecting` set and the status `.connecting`; `.failed` only
    /// when every try fails.
    private func transportLost(_ why: String) {
        guard reconnecting == nil else {
            // The reopen under way brought this one up: that try failed.
            lostWhileReopening = why
            status = .connecting
            frame = nil
            return
        }
        guard !reconnectDelays.isEmpty else {
            status = .failed(why)
            return
        }
        isReconnecting = true
        status = .connecting
        frame = nil
        reconnecting = Task { @MainActor [weak self] in
            await self?.reconnect(after: why)
        }
    }

    private func reconnect(after lost: String) async {
        var why = lost
        for delay in reconnectDelays {
            // Cancelled: the session belongs to whoever cancelled this.
            if Task.isCancelled { return }
            let old = detachTransport()
            status = .connecting
            await old.close()
            try? await Task.sleep(for: delay)
            if Task.isCancelled { return }
            lastOpenFailure = nil
            lostWhileReopening = nil
            await begin()
            if Task.isCancelled { return }
            if targetClosed {
                // The window is gone: another try cannot bring it back.
                reconnecting = nil
                isReconnecting = false
                return
            }
            if let lost = lostWhileReopening {
                why = lost
                continue
            }
            if media != nil, status == .streaming {
                // Open again; `isReconnecting` lasts until its first frame.
                reconnecting = nil
                return
            }
            why = lastOpenFailure ?? why
        }
        reconnecting = nil
        fail(why)
    }

    /// The stream failed. Unless the reopen loop is still trying, nothing is
    /// reconnecting any more.
    private func fail(_ why: String) {
        if reconnecting == nil { isReconnecting = false }
        status = .failed(why)
    }

    private func cancelReconnect() {
        reconnecting?.cancel()
        reconnecting = nil
        isReconnecting = false
        lastOpenFailure = nil
    }

    /// What `detachTransport` took out of the session, still to be closed.
    private struct Detached {
        var presence: SpacePresence?
        var media: SpaceStreamSession?

        func close() async {
            if let presence { try? await presence.leave() }
            if let media { _ = try? await media.close() }
        }
    }

    /// Takes the transport out of the session and resets its state, all before
    /// the first await: closing takes a round trip to the Space, and a start,
    /// stop or switch that arrives during it must find nothing half torn down.
    private func detachTransport() -> Detached {
        // Anything opening now is superseded; it closes its own transport.
        generation &+= 1
        let detached = Detached(presence: presence, media: media)
        opening = nil
        presenceTask?.cancel()
        clearPresence()
        relay?.detach()
        relay = nil
        media = nil
        sessionID = nil
        currentTargetHandle = nil
        nextInputSequence = 1
        sentBatches = []
        inputFailure = nil
        targetClosed = false
        decoder?.reset()
        decoder = nil
        // A frame still waiting for the main actor is let go now.
        mailbox?.clear()
        mailbox = nil
        return detached
    }

    // MARK: - Source

    private func open(_ source: StreamSource, generation: UInt64) async {
        let decoder = H264Decoder()
        // Frames and events of a superseded open never reach this session.
        //
        // Decoded frames go through a one-slot mailbox, newest wins: at most
        // one hop to the main actor is queued, and it takes whatever frame is
        // newest when it runs. A hop per frame queued one decoded IOSurface
        // per frame for as long as the main actor was busy (VideoToolbox
        // allocates a fresh surface for each), with no bound.
        let mailbox = FrameMailbox()
        self.mailbox = mailbox
        decoder.onFrame = { [weak self] buffer, descriptor in
            guard mailbox.post(buffer, descriptor) else { return }
            Task { @MainActor [weak self] in
                guard let (frame, skipped) = mailbox.take() else { return }
                guard let self, self.generation == generation else { return }
                self.ingest(frame.buffer, descriptor: frame.descriptor, skipped: skipped)
            }
        }
        // One keyframe request queued at a time (the decoder asks once per
        // dropped frame).
        let keyframeAsk = Coalescer()
        decoder.onNeedsKeyframe = { [weak self] in
            guard keyframeAsk.arm() else { return }
            Task { @MainActor [weak self] in
                keyframeAsk.disarm()
                guard let self, self.generation == generation else { return }
                self.requestKeyframeThrottled()
            }
        }
        let relay = FrameRelay(decoder: decoder) { [weak self] event in
            Task { @MainActor [weak self] in
                guard let self, self.generation == generation else { return }
                self.handle(event)
            }
        }
        do {
            // Join presence before the stream opens: the SDK names this
            // viewer's participant when it opens the media session, so the
            // Space attributes this viewer's input to its own presence cursor
            // (never an agent's) and draws no agent cursor for it.
            if let presenceName, presence == nil { await startPresence(presenceName, color: presenceColor, upTo: Self.presenceWait) }
            openClock.mark(.presence)
            guard self.generation == generation else { return }
            let policy = activatesOnInput ? "allow_activation" : SpaceStreamProvider.inputPolicy(for: source)
            let media = try await provider.openSession(source, policy: policy, frames: relay, audio: nil)
            guard self.generation == generation else {
                // Stopped, restarted or switched while this was opening.
                relay.detach()
                _ = try? await media.close()
                return
            }
            openClock.mark(.opened)
            self.decoder = decoder
            self.relay = relay
            self.media = media
            let id = SessionID(media.mediaSessionId())
            sessionID = id
            relay.setSession(id)
            if case let .window(window) = source {
                currentTargetHandle = TargetHandle(window.id)
                if let size = StreamGeometry.surface(window.surfaceSize) { surfaceSize = size }
            } else {
                title = "Full desktop"
            }
            guard media.codec() == "h264" else {
                fail("the server selected \(media.codec()); this client decodes h264")
                return
            }
            // The window closed while this was opening: the stream has failed,
            // and nothing more comes on it.
            guard !targetClosed else { return }
            status = .streaming
            // A session joined mid-GOP sees only P-frames until the next
            // natural keyframe. The SDK gates on a keyframe; ask for one now.
            try? media.requestKeyframe()
            if let presenceName { await joinPresence(as: presenceName) }
        } catch {
            relay.detach()
            guard self.generation == generation else { return }
            if reconnecting != nil {
                // The reopen loop tries again (or fails with this).
                lastOpenFailure = "\(error)"
            } else {
                fail("\(error)")
            }
        }
    }

    private func handle(_ event: MediaEvent) {
        let payload = (try? JSONSerialization.jsonObject(with: Data(event.json.utf8)))
            .flatMap { $0 as? [String: Any] } ?? [:]
        let body = payload["payload"] as? [String: Any] ?? payload
        switch event.kind {
        case "lifecycle":
            let kind = body["kind"] as? String ?? body["event"] as? String ?? ""
            if let g = body["geometry"] as? [String: Any],
               let w = (g["width_px"] as? NSNumber)?.doubleValue,
               let h = (g["height_px"] as? NSNumber)?.doubleValue,
               let size = StreamGeometry.surface(CGSize(width: w, height: h)) {
                // Authoritative for the coordinate space — see `StreamGeometry`.
                surfaceSize = size
                decoder?.reset()
                requestKeyframeThrottled(force: true)
            }
            if let newTitle = body["title"] as? String, !newTitle.isEmpty { title = newTitle }
            if kind.contains("suspend") { status = .suspended(body["reason"] as? String ?? kind) }
            if kind.contains("resume") { status = .streaming }
            if kind.contains("close") {
                targetClosed = true
                fail("the streamed target closed")
            }
        case "interactive_input_acknowledgement", "interactive_input_ack", "input_ack":
            if let through = (body["through_sequence"] as? NSNumber)?.uint64Value {
                inputEventsAcknowledged = through
            }
            // The video keeps streaming whatever happened to the input, so
            // this is not a stream status: it is its own, shown over it.
            if body["delivered"] as? Bool == false {
                let error = body["error"] as? [String: Any]
                if error?["code"] as? String == "would_require_activation",
                   case .window = source, !activatesOnInput {
                    let through = (body["through_sequence"] as? NSNumber)?.uint64Value ?? 0
                    reopenActivating(resending: through)
                    return
                }
                inputFailure = (error?["message"] as? String).flatMap { $0.isEmpty ? nil : $0 }
                    ?? "input was not delivered"
            } else {
                inputFailure = nil
            }
        case "error":
            fail("stream \(body["code"] ?? "error"): \(body["message"] ?? "")")
        case "closed":
            // The transport dropped under a stream that was up (the Space or
            // the local daemon went away): it opens again by itself.
            let up: Bool
            switch status {
            case .streaming, .connecting, .suspended: up = true
            case .idle, .failed: up = false
            }
            if up { transportLost("connection closed \(body["reason"] ?? "")") }
        default:
            break
        }
    }

    // MARK: - Presence

    /// Announce this client as a participant, so the cursor it publishes is
    /// attributed rather than dropped. Needs the Space's `presence` feature.
    public func joinPresence(as name: String, color: String? = nil) async {
        // The screen view joins by name alone: the color stays that name's.
        if color != nil || name != presenceName { presenceColor = color }
        presenceName = name
        guard presence == nil, media != nil else { return }
        await startPresence(name, color: presenceColor)
    }

    /// The longest a stream's open waits for presence to join before it opens
    /// without it (the join goes on behind the open). A join takes a few
    /// milliseconds; one that does not (a daemon or Space slow to answer) must
    /// never hold the picture back for its whole timeout.
    static let presenceWait: Duration = .milliseconds(500)

    /// Joins presence, waiting at most `limit` for it (nil: until it is done).
    private func startPresence(_ name: String, color: String?, upTo limit: Duration?) async {
        guard let limit else { return await startPresence(name, color: color) }
        let gate = ResumeOnce()
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            gate.set(continuation)
            Task { @MainActor [weak self] in
                await self?.startPresence(name, color: color)
                gate.resume()
            }
            Task {
                try? await Task.sleep(for: limit)
                gate.resume()
            }
        }
    }

    private func startPresence(_ name: String, color: String?) async {
        // One join at a time: the stream's open and the view may both ask.
        let generation = generation
        guard presence == nil, presenceJoining != generation else { return }
        presenceJoining = generation
        defer { if presenceJoining == generation { presenceJoining = nil } }
        do {
            let session = try await provider.joinPresence(name: name, color: color, source: source)
            // Stopped or switched during the join: nothing would ever leave it.
            guard self.generation == generation, presence == nil else {
                try? await session.leave()
                return
            }
            presence = session
            presenceView = session.view()
            let me: PresenceParticipant, members: [PresenceMember]
            do {
                me = try await session.me()
                members = try await session.roster()
            } catch {
                return presenceEnded(session)
            }
            // Torn down during those reads: teardown left it already.
            guard presence === session else { return }
            publish(roster.apply(me: me, members: members, surfaceSize: surfaceSize))
            presenceTask = Task { [weak self] in
                // Bounded per call; ends with the task (teardown cancels it),
                // when the presence stream ends, or after repeated failures.
                //
                // `nextEvent` answers nil at once, every time, once the
                // stream has ended (a Space or daemon restart, sleep, the
                // network): this loop used to `continue` straight into the
                // next call, spinning the main actor on SDK calls for as
                // long as the stream stayed open.
                var failures = 0
                while !Task.isCancelled, self != nil {
                    let event: CuaSDK.PresenceEvent?
                    do {
                        event = try await session.nextEvent(timeoutMs: 1_000)
                        failures = 0
                    } catch CuaError.Timeout {
                        failures = 0
                        continue
                    } catch {
                        failures += 1
                        guard failures < Self.presenceRetries else { break }
                        try? await Task.sleep(for: Self.presenceBackoff(failures))
                        continue
                    }
                    guard let event else { break }
                    self?.apply(event, from: session)
                }
                guard !Task.isCancelled else { return }
                // A session released without `stop()` still leaves.
                guard let self else { return _ = try? await session.leave() }
                self.presenceEnded(session)
            }
        } catch {
            // Presence is optional: a Space without it still streams.
        }
    }

    /// Consecutive presence failures before presence is given up on (until
    /// the next open joins again), and the wait before each retry.
    static let presenceRetries = 5
    static func presenceBackoff(_ failures: Int) -> Duration {
        .milliseconds(min(250 << min(failures, 6), 5_000))
    }

    /// The presence stream ended: drop its cursors. The next open (a
    /// reconnect or a source switch) joins again.
    private func presenceEnded(_ session: SpacePresence) {
        guard presence === session else { return }
        clearPresence()
        Task { try? await session.leave() }
    }

    private func clearPresence() {
        presenceTask = nil
        presence = nil
        // It names the window of the stream that is going away.
        pendingCursor = nil
        presenceView = nil
        roster = PresenceRoster()
        participants = []
        localParticipant = nil
    }

    private func apply(_ event: CuaSDK.PresenceEvent, from session: SpacePresence) {
        // Torn down while this event was on its way: the roster is another
        // session's now, or nobody's, and nothing would take it out again.
        guard presence === session else { return }
        _ = presenceView?.apply(event: event, localMs: presenceNowMs())
        publish(roster.apply(event: event, surfaceSize: surfaceSize))
    }

    private func publish(_ events: [PresenceEvent]) {
        localParticipant = roster.me
        participants = roster.others
        for e in events { presenceEvents.send(e) }
    }

    /// The color an agent shows as right now, for its avatar and its cursor
    /// alike (`PresenceRoster.colorOf(principalID:)` over this session's
    /// roster).
    public func color(ofAgent principalID: String) -> String {
        roster.colorOf(principalID: principalID)
    }

    /// Publish the local pointer over the streamed surface.
    ///
    /// Takes a point **in the view**, and converts it with the same
    /// `StreamGeometry` that maps a click — so a presence cursor and the click
    /// it precedes cannot land in different places.
    public func publishCursor(viewPoint: CGPoint, in viewSize: CGSize,
                              visible: Bool = true, pressed: Bool = false) async {
        movePresenceCursor(viewPoint: viewPoint, in: viewSize, visible: visible, pressed: pressed)
        await cursorSend?.value
    }

    /// `publishCursor` without waiting: the newest position replaces any not
    /// yet sent, one send is in flight at a time, and the SDK throttles to
    /// 30 Hz without dropping the final position or a hide.
    public func movePresenceCursor(viewPoint: CGPoint, in viewSize: CGSize,
                                   visible: Bool = true, pressed: Bool = false) {
        guard presence != nil else { return }
        let geometry = StreamGeometry(surfaceSize: surfaceSize, viewSize: viewSize)
        let normalized = geometry.normalized(for: viewPoint)
        // Outside the letterboxed content the pointer has left the surface:
        // a hide, never a dropped update (a swallowed hide strands the cursor
        // on every other viewer).
        let isVisible = visible && normalized != nil
        let point = normalized ?? .zero
        pendingCursor = PresenceCursor(
            displayId: "", windowId: currentTargetHandle?.value,
            x: Double(point.x), y: Double(point.y), visible: isVisible,
            pressed: pressed, shape: "arrow", shapeSource: "unspecified", atMs: 0, receivedMs: 0)
        guard cursorSend == nil else { return }
        cursorSend = Task { [weak self] in
            while let self, let presence = self.presence, let next = self.pendingCursor {
                self.pendingCursor = nil
                try? await presence.updateCursor(cursor: next)
            }
            self?.cursorSend = nil
        }
    }

    private var pendingCursor: PresenceCursor?
    private var cursorSend: Task<Void, Never>?

    /// Publishes one decoded frame. Internal for tests.
    func ingest(_ buffer: CVPixelBuffer, descriptor: VideoFrameDescriptor, skipped: Int = 0) {
        guard !targetClosed else { return }
        lastFrameReceivedAt = descriptor.receivedAt
        openClock.mark(.decoded)
        frame = buffer
        // Every assignment to a `@Published` property re-renders each view
        // observing the session, equal or not: set only what changed, so a
        // frame costs one render and the main thread keeps up.
        let dimensions = CGSize(width: CVPixelBufferGetWidth(buffer), height: CVPixelBufferGetHeight(buffer))
        if lastFrameDimensions != dimensions { lastFrameDimensions = dimensions }
        let surface = StreamGeometry.surface(CGSize(width: descriptor.width_px, height: descriptor.height_px))
            ?? dimensions
        if surfaceSize != surface { surfaceSize = surface }
        // Counted here rather than read from the decoder, which is replaced on
        // every source switch; frames the mailbox replaced were decoded too.
        decodedFrameCount += 1 + skipped
        let dropped = decoder?.droppedBeforeKeyframeCount ?? droppedBeforeKeyframeCount
        if droppedBeforeKeyframeCount != dropped { droppedBeforeKeyframeCount = dropped }
        let failures = decoder?.decodeFailureCount ?? decodeFailureCount
        if decodeFailureCount != failures { decodeFailureCount = failures }
        if status != .streaming { status = .streaming }
        if isReconnecting { isReconnecting = false }
    }

    private func requestKeyframeThrottled(force: Bool = false) {
        guard let media else { return }
        let now = Date()
        guard force || now.timeIntervalSince(lastKeyframeRequest) > 1 else { return }
        lastKeyframeRequest = now
        try? media.requestKeyframe()
    }

    // MARK: - Input

    /// Send pointer/scroll/key input, already normalized by the view's own
    /// `StreamGeometry` (the session never invents one, which keeps the
    /// single-scale rule true across the in-app view and the PiP window).
    /// Desktop and window sources take the same `interactive_input` batches.
    /// On a Linux or Windows guest ⌘ chords go as Control chords
    /// (`SpaceStreamSourceProviding.commandAsControl`), whichever view sent them.
    public func send(_ events: [InteractiveInputEvent]) {
        if heldInput != nil {
            heldInput?.append(.input(events))
            return
        }
        if reopenInput != nil {
            reopenInput?.append(events)
            return
        }
        let mapped = provider.commandAsControl ? InputEncoder.commandAsControl(events) : events
        let batch = mapped.filter(\.isDispatchable)
        guard !batch.isEmpty, let media, let sessionID else { return }
        guard let text = try? interactiveInputText(
            session: sessionID, firstSequence: nextInputSequence, events: batch) else { return }
        do {
            try media.sendText(json: text)
        } catch {
            // It never left: not counted as sent, and said like a refusal.
            inputFailure = "input was not sent: \(error)"
            return
        }
        sentBatches.append((first: nextInputSequence, events: batch))
        if sentBatches.count > Self.resendableBatches { sentBatches.removeFirst() }
        nextInputSequence += UInt64(batch.count)
        inputEventsSent += batch.count
    }

    /// Send a paste chord after putting this Mac's clipboard `text` on the
    /// Space, empty too: the Space's own clipboard is what its paste inserts.
    /// Input sent meanwhile, another paste too, waits behind the chord for
    /// at most `pasteWait`, so a slow or failed transfer still delivers the
    /// keys, in order. Super+V on a Linux or Windows guest (the right ⌘) is
    /// the desktop's own shortcut and goes as keys.
    public func paste(_ events: [InteractiveInputEvent], text: String) {
        if provider.commandAsControl, events.contains(where: \.hasSuperKey) {
            send(events)
            return
        }
        if heldInput != nil {
            heldInput?.append(.paste(events, text))
            return
        }
        beginPaste(events, text: text)
    }

    private func beginPaste(_ events: [InteractiveInputEvent], text: String) {
        heldInput = [.input(events)]
        pasteGeneration &+= 1
        let generation = pasteGeneration
        newestClipboard = text
        Task { @MainActor [weak self] in
            await self?.transferClipboard(text)
            self?.releaseHeldInput(generation)
        }
        Task { @MainActor [weak self, pasteWait] in
            try? await Task.sleep(for: pasteWait)
            self?.releaseHeldInput(generation)
        }
    }

    private func releaseHeldInput(_ generation: UInt64) {
        guard generation == pasteGeneration, var held = heldInput else { return }
        heldInput = nil
        while !held.isEmpty {
            switch held.removeFirst() {
            case let .input(events):
                send(events)
            case let .paste(events, text):
                beginPaste(events, text: text)
                if heldInput != nil {
                    heldInput?.append(contentsOf: held)
                    return
                }
            }
        }
    }

    /// Puts `text` on the Space. A transfer that outlived its wait can land
    /// after a newer one (the call cannot be recalled): the newest text then
    /// goes again, as a transfer of its own, so however late any of them
    /// lands the Space ends with the last paste's clipboard.
    private func transferClipboard(_ text: String) async {
        clipboardStarted &+= 1
        let transfer = clipboardStarted
        _ = try? await provider.sendClipboard(text)
        clipboardLanded(transfer)
    }

    private func clipboardLanded(_ transfer: UInt64) {
        guard transfer < newestLanded, let newest = newestClipboard else {
            newestLanded = max(newestLanded, transfer)
            return
        }
        clipboardStarted &+= 1
        let repair = clipboardStarted
        Task { @MainActor [weak self, provider] in
            _ = try? await provider.sendClipboard(newest)
            self?.clipboardLanded(repair)
        }
    }

    /// Input held for a paste or a reopen was meant for the stream that is
    /// going away.
    private func dropHeldInput() {
        heldInput = nil
        reopenInput = nil
        pasteGeneration &+= 1
        newestClipboard = nil
    }

    /// The Space can reach the streamed window only by activating it: reopen
    /// the window with `allow_activation` and resend the refused batch and
    /// everything sent after it, during the reopen too.
    private func reopenActivating(resending through: UInt64) {
        activatesOnInput = true
        reopenInput = sentBatches
            .filter { $0.first + UInt64($0.events.count) > through }
            .map(\.events)
        reopens &+= 1
        let reopen = reopens
        let old = detachTransport()
        status = .connecting
        let generation = generation
        Task { @MainActor [weak self] in
            await old.close()
            guard let self else { return }
            // Stopped or switched meanwhile: that stays, and dropped the
            // input. Started meanwhile: that open is the same window's.
            if self.generation == generation {
                await self.begin()
            } else {
                await self.opening?.value
            }
            guard reopen == self.reopens, let input = self.reopenInput else { return }
            self.reopenInput = nil
            guard self.media != nil else { return }
            for events in input { self.send(events) }
        }
    }
}

/// A decoded frame on its way to the main actor. VideoToolbox never writes a
/// buffer it has handed out, so sharing it is safe.
struct DecodedFrame: @unchecked Sendable {
    let buffer: CVPixelBuffer
    var descriptor: VideoFrameDescriptor
}

/// Hands decoded frames from the decoder's queue to the main actor, holding
/// at most one: a newer frame replaces (and releases) one not yet taken.
/// `post` answers whether the caller must schedule a `take`; while one is
/// scheduled, later posts only replace the frame, so however far the main
/// actor falls behind, one frame and one hop are pending, never a backlog.
final class FrameMailbox: @unchecked Sendable {
    private let lock = NSLock()
    private var pending: DecodedFrame?
    private var scheduled = false
    private var replaced = 0

    /// Leaves `buffer` as the newest frame. True: schedule a `take`.
    func post(_ buffer: CVPixelBuffer, _ descriptor: VideoFrameDescriptor) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if pending != nil { replaced += 1 }
        pending = DecodedFrame(buffer: buffer, descriptor: descriptor)
        if scheduled { return false }
        scheduled = true
        return true
    }

    /// The newest frame and how many it replaced since the last take.
    func take() -> (DecodedFrame, Int)? {
        lock.lock()
        defer { lock.unlock() }
        scheduled = false
        guard let frame = pending else { return nil }
        let skipped = replaced
        pending = nil
        replaced = 0
        return (frame, skipped)
    }

    /// Drops the waiting frame.
    func clear() {
        lock.lock()
        pending = nil
        replaced = 0
        lock.unlock()
    }

    /// Frames held (0 or 1).
    var held: Int {
        lock.lock()
        defer { lock.unlock() }
        return pending == nil ? 0 : 1
    }
}

/// At most one queued hop: `arm` is true once until `disarm`.
final class Coalescer: @unchecked Sendable {
    private let lock = NSLock()
    private var armed = false

    func arm() -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if armed { return false }
        armed = true
        return true
    }

    func disarm() {
        lock.lock()
        armed = false
        lock.unlock()
    }
}

/// Receives the SDK's frames on its delivery thread and feeds the decoder in
/// order; control events hop to the session.
final class FrameRelay: FrameSink, @unchecked Sendable {
    // Everything mutable is behind `lock`: the SDK calls `onFrame` on its
    // delivery thread while the session sets the id and detaches on the main
    // actor. (The id used to be a bare `var` written from the main actor and
    // read here: a torn read of a `String`.)
    private let lock = NSLock()
    private var decoder: H264Decoder?
    /// The current open's frame mailbox (tests read how much it holds).
    private(set) var mailbox: FrameMailbox?
    private var session = SessionID("")
    private let onEvent: @Sendable (MediaEvent) -> Void

    init(decoder: H264Decoder, onEvent: @escaping @Sendable (MediaEvent) -> Void) {
        self.decoder = decoder
        self.onEvent = onEvent
    }

    func setSession(_ id: SessionID) {
        lock.lock(); session = id; lock.unlock()
    }

    func detach() {
        lock.lock(); decoder = nil; lock.unlock()
    }

    func onFrame(frame: VideoFrame) {
        lock.lock(); let d = decoder; let id = session; lock.unlock()
        guard let d, frame.codec == "h264" else { return }
        d.decode(payload: frame.data, descriptor: VideoFrameDescriptor(frame, session: id))
    }

    func onEvent(event: MediaEvent) {
        onEvent(event)
    }
}

/// Resumes a continuation once, from whichever of two tasks gets there first.
private final class ResumeOnce: @unchecked Sendable {
    private let lock = NSLock()
    private var continuation: CheckedContinuation<Void, Never>?

    func set(_ c: CheckedContinuation<Void, Never>) {
        lock.lock(); continuation = c; lock.unlock()
    }

    func resume() {
        lock.lock()
        let c = continuation
        continuation = nil
        lock.unlock()
        c?.resume()
    }
}
