import Foundation
import Testing
import Virtualization
@testable import lume

@MainActor
@Test("VMVirtualizationService starts correctly")
func testVMVirtualizationServiceStart() async throws {
    let service = MockVMVirtualizationService()
    
    // Initial state
    #expect(await service.state == .stopped)
    #expect(await service.startCallCount == 0)
    
    // Start service
    try await service.start()
    #expect(await service.state == .running)
    #expect(await service.startCallCount == 1)
}

@MainActor
@Test("VMVirtualizationService stops correctly")
func testVMVirtualizationServiceStop() async throws {
    let service = MockVMVirtualizationService()
    
    // Start then stop
    try await service.start()
    try await service.stop()
    
    #expect(await service.state == .stopped)
    #expect(await service.stopCallCount == 1)
}

@MainActor
@Test("VMVirtualizationService handles pause and resume")
func testVMVirtualizationServicePauseResume() async throws {
    let service = MockVMVirtualizationService()
    
    // Start and pause
    try await service.start()
    try await service.pause()
    #expect(await service.state == .paused)
    #expect(await service.pauseCallCount == 1)
    
    // Resume
    try await service.resume()
    #expect(await service.state == .running)
    #expect(await service.resumeCallCount == 1)
}

@MainActor
@Test("VMVirtualizationService handles operation failures")
func testVMVirtualizationServiceFailures() async throws {
    let service = MockVMVirtualizationService()
    await service.configure(shouldFail: true)
    
    // Test start failure
    do {
        try await service.start()
        #expect(Bool(false), "Expected start to throw")
    } catch let error as VMError {
        switch error {
        case .internalError(let message):
            #expect(message == "Mock operation failed")
        default:
            #expect(Bool(false), "Unexpected error type: \(error)")
        }
    }
    
    #expect(await service.state == .stopped)
    #expect(await service.startCallCount == 1)
}

@MainActor
@Test("macOS automount directories keep a live-update placeholder and disambiguate names")
func testSharedDirectoryGrouping() throws {
    let tag = VZVirtioFileSystemDeviceConfiguration.macOSGuestAutomountTag
    let sharedDirectories = [
        SharedDirectory(hostPath: "/tmp/first/Shared", tag: tag, readOnly: false),
        SharedDirectory(hostPath: "/tmp/second/Shared", tag: tag, readOnly: true),
    ]

    let devices = BaseVirtualizationService.createDirectorySharingDevices(
        sharedDirectories: sharedDirectories,
        withLiveUpdatePlaceholder: true
    )
    let device = try #require(devices.first as? VZVirtioFileSystemDeviceConfiguration)
    let share = try #require(device.share as? VZMultipleDirectoryShare)

    #expect(devices.count == 1)
    #expect(device.tag == tag)
    let names = Swift.Set<String>(share.directories.keys)
    #expect(names == Swift.Set([".lume-live-share", "Shared", "Shared (2)"]))
    #expect(share.directories[".lume-live-share"]?.isReadOnly == true)
    #expect(share.directories[".lume-live-share"]?.url.path == "/var/empty")
    #expect(share.directories["Shared"]?.isReadOnly == false)
    #expect(share.directories["Shared (2)"]?.isReadOnly == true)
}

@MainActor
@Test("Only live macOS automount shares receive the placeholder")
func testLiveSharePlaceholderScope() throws {
    let tag = VZVirtioFileSystemDeviceConfiguration.macOSGuestAutomountTag
    let automountShare = try #require(
        BaseVirtualizationService.createDirectoryShare(
            [],
            withLiveUpdatePlaceholder: true
        ) as? VZMultipleDirectoryShare
    )
    let regularShare = try #require(
        BaseVirtualizationService.createDirectoryShare([]) as? VZMultipleDirectoryShare
    )

    #expect(Swift.Set(automountShare.directories.keys) == [".lume-live-share"])
    #expect(regularShare.directories.isEmpty)

    let regularDevices = BaseVirtualizationService.createDirectorySharingDevices(
        sharedDirectories: [
            SharedDirectory(hostPath: "/tmp/regular", tag: tag, readOnly: false)
        ]
    )
    let regularDevice = try #require(
        regularDevices.first as? VZVirtioFileSystemDeviceConfiguration
    )
    let regularDeviceShare = try #require(regularDevice.share as? VZMultipleDirectoryShare)
    #expect(regularDeviceShare.directories[".lume-live-share"] == nil)
}

@Test("Stop completion error in a terminal VM state finishes the lifecycle monitor (#6644)")
func testResolveStopCompletionTerminalStates() async throws {
    for terminalState in [VZVirtualMachine.State.stopped, .error] {
        let monitor = VMVirtualMachineLifecycleMonitor()
        let outcome = BaseVirtualizationService.resolveStopCompletion(
            error: VMError.internalError(
                "Internal Virtualization error. The virtual machine stopped unexpectedly."),
            machineState: terminalState,
            monitor: monitor
        )
        switch outcome {
        case .success:
            break
        case .failure(let error):
            Issue.record("Expected terminal state \(terminalState.rawValue) to succeed, got \(error)")
        }
        try await monitor.waitForStop()
    }
}

@Test("Stop completion error in a non-terminal VM state propagates without ending lifecycle (#6644)")
func testResolveStopCompletionNonTerminalStates() async throws {
    actor WaitState {
        var finished = false
        func markFinished() { finished = true }
    }

    for activeState in [VZVirtualMachine.State.running, .stopping] {
        let monitor = VMVirtualMachineLifecycleMonitor()
        let waitState = WaitState()
        let waitTask = Task {
            try await monitor.waitForStop()
            await waitState.markFinished()
        }
        let outcome = BaseVirtualizationService.resolveStopCompletion(
            error: VMError.internalError("Stop refused"),
            machineState: activeState,
            monitor: monitor
        )
        switch outcome {
        case .success:
            Issue.record("Expected non-terminal state \(activeState.rawValue) to propagate failure")
        case .failure:
            break
        }
        try await Task.sleep(for: .milliseconds(20))
        #expect(await waitState.finished == false)
        monitor.stoppedByHost()
        try await waitTask.value
        #expect(await waitState.finished == true)
    }
}
