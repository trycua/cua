import Foundation
import Testing

@testable import lume

/// The VMs a tracker finds on disk.
private final class ReadableVMs: @unchecked Sendable {
    private let lock = NSLock()
    private var paths: Swift.Set<String> = []

    func insert(_ vm: VMDirectory) { lock.withLock { _ = paths.insert(vm.canonicalPath) } }
    func contains(_ name: String, _ target: String?) -> Bool {
        lock.withLock {
            paths.contains { path in
                target.map { $0 == path } ?? path.hasSuffix("/\(name)")
            }
        }
    }
}

struct PullProgressTrackerTests {
    private let readable = ReadableVMs()
    private let tracker: PullProgressTracker
    private let one = VMDirectory(Path("/nonexistent/one/vm"))
    private let two = VMDirectory(Path("/nonexistent/two/vm"))

    init() {
        let readable = readable
        tracker = PullProgressTracker(isReadable: { readable.contains($0, $1) })
    }

    private func progress(_ percent: Double) -> PullProgress {
        PullProgress(percent: percent, downloadedBytes: 1, totalBytes: 2, bytesPerSecond: 3)
    }

    /// An async pull that runs until it is cancelled.
    private func startPull(target: VMDirectory) async -> (UUID, Task<Void, Never>) {
        let tracker = tracker
        let token = await tracker.begin(name: "vm", target: target, cancellable: true)
        let task = Task {
            while !Task.isCancelled { try? await Task.sleep(nanoseconds: 5_000_000) }
            await tracker.finish(name: "vm", token: token, outcome: .cancelled)
        }
        await tracker.attach(task, name: "vm", token: token)
        return (token, task)
    }

    @Test("overlapping pulls keep their own progress and cancel handle")
    func overlappingPulls() async {
        let (first, firstTask) = await startPull(target: one)
        let (second, secondTask) = await startPull(target: two)
        await tracker.setProgress(progress(10), for: "vm", token: first)
        await tracker.setProgress(progress(20), for: "vm", token: second)
        #expect(await tracker.getProgress(for: "vm", target: one) == 10)
        #expect(await tracker.getProgress(for: "vm", target: two) == 20)
        #expect(await tracker.getProgress(for: "vm") == 20)

        #expect(await tracker.cancel(name: "vm", target: one, timeout: 5) == .cancelled)
        #expect(firstTask.isCancelled)
        #expect(!secondTask.isCancelled)
        #expect(await tracker.isPulling("vm", target: two))
        #expect(await tracker.cancel(name: "vm", timeout: 5) == .cancelled)
        #expect(secondTask.isCancelled)
        #expect(await !tracker.isPulling("vm"))
        #expect(await tracker.cancel(name: "vm", timeout: 5) == .notFound)
    }

    @Test("cancelling by name reaches a pull that a newer one joined")
    func cancelReachesOlderPull() async {
        let (_, firstTask) = await startPull(target: one)
        let (_, secondTask) = await startPull(target: one)
        #expect(await tracker.cancel(name: "vm", timeout: 5) == .cancelled)
        #expect(await tracker.cancel(name: "vm", timeout: 5) == .cancelled)
        #expect(firstTask.isCancelled && secondTask.isCancelled)
    }

    @Test("a pull that fails does not end or fail another one")
    func failureStaysWithItsPull() async {
        let (second, _) = await startPull(target: two)
        let first = await tracker.begin(name: "vm", target: one, cancellable: false)
        await tracker.setProgress(progress(20), for: "vm", token: second)
        await tracker.finish(name: "vm", token: first, outcome: .failed("no such image"))
        #expect(await tracker.getError(for: "vm", target: one) == "no such image")
        #expect(await tracker.getError(for: "vm", target: two) == nil)
        #expect(await tracker.getProgress(for: "vm", target: two) == 20)
        #expect(await tracker.cancel(name: "vm", timeout: 5) == .cancelled)
    }

    @Test("a VM that is there is never hidden by a pull over it")
    func existingVMStaysReadable() async {
        readable.insert(one)
        let token = await tracker.begin(name: "vm", target: one, cancellable: false)
        await tracker.setProgress(progress(50), for: "vm", token: token)
        #expect(await tracker.getPullProgress(for: "vm", target: one) == nil)
        await tracker.finish(name: "vm", token: token, outcome: .failed("refused"))
        #expect(await tracker.getError(for: "vm", target: one) == nil)
        #expect(await tracker.getError(for: "vm") == nil)
    }

    @Test("a new VM shows its pull until the pull ends")
    func newVMShowsPull() async {
        let token = await tracker.begin(name: "vm", target: one, cancellable: false)
        readable.insert(one)
        #expect(await tracker.getPullProgress(for: "vm", target: one) == .zero)
        await tracker.finish(name: "vm", token: token, outcome: .completed)
        #expect(await tracker.getPullProgress(for: "vm", target: one) == nil)
    }
}
