import ArgumentParser
import Foundation
import Testing

@testable import lume

@Test("Stop rejects a negative timeout")
func stopCommandRejectsNegativeTimeout() throws {
    #expect(throws: Error.self) {
        _ = try Stop.parse(["test-vm", "--timeout=-1"])
    }
}
