import Foundation
import Testing

@testable import lume

/// GPTs a guest could craft: checksums are valid, locations are not.
@Suite("GPT bounds")
struct GPTBoundsTests {
  private static let lastLBA = GPTFixtures.defaultTotalSectors - 1

  /// Applies `mutate` to the header at `lba`, with a valid checksum.
  private func rewriteHeader(
    _ handle: FileHandle, lba: UInt64, _ mutate: (inout GPTHeader) -> Void
  ) throws {
    var header = try #require(GPTHeader.parse(sector: GPTTable.readSector(handle, lba: lba)))
    mutate(&header)
    try handle.seek(toOffset: lba * 512)
    try handle.write(contentsOf: Data(header.serializedSector()))
  }

  private func expectRejected(
    _ label: String, _ craft: (FileHandle) throws -> Void
  ) throws {
    let (url, _) = try GPTFixtures.makeDisk(fillRecovery: false)
    defer { GPTFixtures.remove(url) }
    let handle = try FileHandle(forUpdating: url)
    defer { try? handle.close() }
    try craft(handle)
    #expect(throws: DiskResizeError.self, "\(label)") {
      _ = try GPTTable.read(from: handle, fileSizeBytes: GPTFixtures.fileSize(url))
    }
  }

  @Test("an invalid header size with a zero checksum is rejected, in either copy")
  func invalidHeaderSize() throws {
    for size: UInt32 in [0, 91, 513, .max] {
      var bytes = [UInt8](repeating: 0, count: 8)  // size, then checksum 0
      for i in 0..<4 { bytes[i] = UInt8((size >> (8 * i)) & 0xFF) }
      for lba in [1, Self.lastLBA] {
        try expectRejected("header size \(size) at LBA \(lba)") { handle in
          try handle.seek(toOffset: lba * 512 + 12)
          try handle.write(contentsOf: Data(bytes))
          let sector = try GPTTable.readSector(handle, lba: lba)
          let header = try #require(GPTHeader.parse(sector: sector))
          #expect(header.headerSize == size && header.headerCRC32 == 0)
          #expect(!header.crcIsValid(sector: sector))
        }
      }
    }
  }

  @Test("header sizes from 92 bytes to a full sector are accepted")
  func validHeaderSizes() throws {
    let (url, _) = try GPTFixtures.makeDisk(fillRecovery: false)
    defer { GPTFixtures.remove(url) }
    let handle = try FileHandle(forUpdating: url)
    defer { try? handle.close() }
    for size: UInt32 in [92, 512] {
      for lba in [1, Self.lastLBA] { try rewriteHeader(handle, lba: lba) { $0.headerSize = size } }
      let table = try GPTTable.read(from: handle, fileSizeBytes: GPTFixtures.fileSize(url))
      #expect(table.header.headerSize == size)
    }
  }

  @Test("header locations that overflow or leave the disk are rejected")
  func headerLocations() throws {
    // 1 << 55 sectors is exactly 1 << 64 bytes: it would wrap to offset 0.
    for lba: UInt64 in [.max, .max / 512, 1 << 55, 1 << 54, Self.lastLBA + 1] {
      try expectRejected("alternateLBA \(lba)") {
        try rewriteHeader($0, lba: 1) { $0.alternateLBA = lba }
      }
      try expectRejected("primary partitionEntryLBA \(lba)") {
        try rewriteHeader($0, lba: 1) { $0.partitionEntryLBA = lba }
      }
      try expectRejected("backup partitionEntryLBA \(lba)") {
        try rewriteHeader($0, lba: Self.lastLBA) { $0.partitionEntryLBA = lba }
      }
      try expectRejected("firstUsableLBA \(lba)") { handle in
        for copy in [1, Self.lastLBA] {
          try rewriteHeader(handle, lba: copy) { $0.firstUsableLBA = lba }
        }
      }
      try expectRejected("lastUsableLBA \(lba)") { handle in
        for copy in [1, Self.lastLBA] {
          try rewriteHeader(handle, lba: copy) { $0.lastUsableLBA = lba }
        }
      }
    }
    try expectRejected("myLBA") { try rewriteHeader($0, lba: 1) { $0.myLBA = 7 } }
    try expectRejected("alternateLBA 0") { try rewriteHeader($0, lba: 1) { $0.alternateLBA = 0 } }
  }

  @Test("partitions outside the usable area are rejected")
  func entryLocations() throws {
    let bad: [(UInt64, UInt64)] = [
      (0, .max), (2_088, .max), (.max, .max), (3_000, 2_999), (33, 100), (2_088, Self.lastLBA),
    ]
    for (start, end) in bad {
      let (url, original) = try GPTFixtures.makeDisk(fillRecovery: false)
      defer { GPTFixtures.remove(url) }
      let handle = try FileHandle(forUpdating: url)
      defer { try? handle.close() }
      var table = original
      table.entries[1].startingLBA = start
      table.entries[1].endingLBA = end
      try table.write(to: handle)
      #expect(throws: DiskResizeError.self, "\(start)...\(end)") {
        _ = try GPTTable.read(from: handle, fileSizeBytes: GPTFixtures.fileSize(url))
      }
    }
  }

  @Test("write refuses a table that does not fit, and leaves the image unchanged")
  func writeBounds() throws {
    let (url, original) = try GPTFixtures.makeDisk(fillRecovery: false)
    defer { GPTFixtures.remove(url) }
    let before = try Data(contentsOf: url)
    let handle = try FileHandle(forUpdating: url)
    defer { try? handle.close() }

    let mutations: [(String, (inout GPTTable) -> Void)] = [
      ("alternate max", { $0.header.alternateLBA = .max }),
      ("alternate wraps", { $0.header.alternateLBA = 1 << 55 }),
      ("alternate past end", { $0.header.alternateLBA += 1 }),
      ("alternate too small", { $0.header.alternateLBA = 3 }),
      ("last usable max", { $0.header.lastUsableLBA = .max }),
      ("last usable in backup array", { $0.header.lastUsableLBA += 1 }),
      ("first usable in primary array", { $0.header.firstUsableLBA = 33 }),
      ("header size", { $0.header.headerSize = 0 }),
      ("entry size", { $0.header.sizeOfPartitionEntry = 256 }),
      ("missing entry", { $0.entries.removeLast() }),
      ("entry count", { $0.header.numberOfPartitionEntries = .max }),
    ]
    for (label, mutate) in mutations {
      var table = original
      mutate(&table)
      #expect(throws: DiskResizeError.self, "\(label)") { try table.write(to: handle) }
    }
    #expect(try Data(contentsOf: url) == before)
  }

  @Test("an entry array that is not a whole number of sectors round-trips")
  func partialSectorArray() throws {
    let (url, original) = try GPTFixtures.makeDisk(fillRecovery: false)
    defer { GPTFixtures.remove(url) }
    let handle = try FileHandle(forUpdating: url)
    defer { try? handle.close() }
    var table = original
    table.entries = Array(table.entries.prefix(5))
    table.header.numberOfPartitionEntries = 5
    try table.write(to: handle)
    let read = try GPTTable.read(from: handle, fileSizeBytes: GPTFixtures.fileSize(url))
    #expect(read.entries == table.entries)
  }
}
