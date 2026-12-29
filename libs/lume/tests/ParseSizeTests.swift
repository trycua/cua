import ArgumentParser
import Foundation
import Testing

@testable import lume

/// The `ValidationError` that `body` throws, or nil if it throws none.
private func thrown(_ body: () throws -> Void) -> ValidationError? {
    do {
        try body()
        return nil
    } catch {
        return error as? ValidationError
    }
}

struct ParseSizeTests {
    @Test(arguments: [
        ("0", 0),
        ("8", 8 << 30),
        ("8GB", 8 << 30),
        (" 8 gb ", 8 << 30),
        ("+8GB", 8 << 30),
        ("8.0GB", 8 << 30),
        ("8192MB", 8 << 30),
        ("1.5TB", 3 << 39),
        (".5kb", 512),
        ("5.kb", 5120),
        ("64KB", 65536),
        ("123b", 123),
        ("0.1GB", 107_374_182),
        ("0.4b", 0),
        ("0.5b", 1),
        ("0.99999999999999999999999999b", 1),
        // Above 2^53, where a Double would drop the last digits.
        ("9007199254740993b", 9_007_199_254_740_993),
        ("17179869183GB", 17_179_869_183 << 30),
        ("18446744073709551615b", UInt64.max),
        ("18446744073709551615.4b", UInt64.max),
    ] as [(String, UInt64)])
    func validSizesAreExact(input: String, bytes: UInt64) throws {
        #expect(try parseSize(input) == bytes)
    }

    @Test(arguments: [
        "17179869184GB", "17179869184", "16777216TB", "18446744073709551616b",
        "18446744073709551615.5b", "18446744073709551615TB",
        "99999999999999999999999999999999999999999999999999GB",
    ])
    func overflowIsAValidationError(input: String) {
        let error = thrown { _ = try parseSize(input) }
        #expect(error?.message.contains("too large") == true)
    }

    @Test(arguments: [
        "", " ", "GB", ".", ".GB", "-1", "-1GB", "-0", "nan", "NaNGB", "inf", "infinityGB", "-inf",
        "1e400", "1e3GB", "0x10", "1.2.3GB", "1,5GB", "1 0GB", "8GiB", "8PB", "eightGB", "++8",
        "\u{0663}GB",
    ])
    func malformedSizesAreValidationErrors(input: String) {
        let error = thrown { _ = try parseSize(input) }
        #expect(error?.message.contains("Malformed") == true)
    }
}
