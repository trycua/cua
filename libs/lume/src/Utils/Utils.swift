import Foundation
import ArgumentParser

extension Collection {
  subscript (safe index: Index) -> Element? {
    indices.contains(index) ? self[index] : nil
  }
}

func resolveBinaryPath(_ name: String) -> URL? {
  guard let path = ProcessInfo.processInfo.environment["PATH"] else {
    return nil
  }

  for pathComponent in path.split(separator: ":") {
    let url = URL(fileURLWithPath: String(pathComponent))
      .appendingPathComponent(name, isDirectory: false)

    if FileManager.default.fileExists(atPath: url.path) {
      return url
    }
  }

  return nil
}

/// Parses a size such as `8`, `8GB`, `1.5 tb` or `8192MB` into bytes. Units are
/// binary, and a number without one is in GB. The arithmetic is exact, and a
/// fraction of a byte rounds to the nearest byte.
func parseSize(_ input: String) throws -> UInt64 {
    let units: [(suffix: String, bytes: UInt64)] = [
        ("tb", 1 << 40), ("gb", 1 << 30), ("mb", 1 << 20), ("kb", 1 << 10), ("b", 1),
    ]
    let lowercased = input.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    let unit = units.first { lowercased.hasSuffix($0.suffix) }
    let multiplier = unit?.bytes ?? 1 << 30
    var number = lowercased.dropLast(unit?.suffix.count ?? 0)
        .trimmingCharacters(in: .whitespacesAndNewlines)
    if number.hasPrefix("+") { number.removeFirst() }

    let parts = number.split(separator: ".", maxSplits: 1, omittingEmptySubsequences: false)
        .map { Array($0.utf8) }
    let isDigit = { (byte: UInt8) in (UInt8(ascii: "0")...UInt8(ascii: "9")).contains(byte) }
    guard parts.contains(where: { !$0.isEmpty }), parts.allSatisfy({ $0.allSatisfy(isDigit) }) else {
        throw ValidationError(
            "Malformed size input: \(input). Expected a non-negative number with an optional unit "
                + "(B, KB, MB, GB, TB), such as 8GB.")
    }
    let digits = parts.map { $0.map { UInt64($0 - UInt8(ascii: "0")) } }

    // Long multiplication of the fraction, last digit first: the final carry is
    // its whole bytes, and the last digit produced is its tenths of a byte.
    var fractionBytes: UInt64 = 0
    var tenths: UInt64 = 0
    for digit in (digits.count > 1 ? digits[1] : []).reversed() {
        let product = digit * multiplier + fractionBytes
        tenths = product % 10
        fractionBytes = product / 10
    }
    if tenths >= 5 { fractionBytes += 1 }

    let outOfRange = ValidationError(
        "Size is too large: \(input). The maximum is \(UInt64.max) bytes.")
    var whole: UInt64 = 0
    for digit in digits[0] {
        let (shifted, shiftOverflow) = whole.multipliedReportingOverflow(by: 10)
        let (sum, sumOverflow) = shifted.addingReportingOverflow(digit)
        guard !shiftOverflow, !sumOverflow else { throw outOfRange }
        whole = sum
    }
    let (wholeBytes, multiplyOverflow) = whole.multipliedReportingOverflow(by: multiplier)
    let (total, addOverflow) = wholeBytes.addingReportingOverflow(fractionBytes)
    guard !multiplyOverflow, !addOverflow else { throw outOfRange }
    return total
}
