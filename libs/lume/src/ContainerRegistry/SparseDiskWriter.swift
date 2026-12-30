// SPDX-License-Identifier: MIT

import CZlib
import Foundation

/// Writes one unpacked disk layer at every offset that uses it, leaving holes
/// for all-zero blocks. The disk file already has its declared size; a layer
/// that unpacks past it, or past its own declared size, is refused before the
/// excess is written, so a hostile image cannot fill the host's disk.
struct SparseDiskWriter {
    static let blockSize = 4 * 1024 * 1024
    private static let zeroBlock = Data(count: blockSize)

    private let output: FileHandle
    private let offsets: [UInt64]
    private let limit: UInt64
    private(set) var written: UInt64 = 0

    init(output: FileHandle, offsets: [UInt64], declaredSize: UInt64?) throws {
        self.output = output
        self.offsets = offsets
        let diskSize = try output.seekToEnd()
        let room = offsets.map { diskSize > $0 ? diskSize - $0 : 0 }.min() ?? 0
        limit = min(declaredSize ?? room, room)
    }

    mutating func write(_ block: Data) throws {
        // A cancelled pull stops between blocks instead of finishing the layer.
        try Task.checkCancellation()
        guard UInt64(block.count) <= limit - written else {
            throw PullError.incompleteImage("a disk layer unpacks to more than \(limit) bytes")
        }
        if block.count != Self.blockSize || block != Self.zeroBlock {
            for offset in offsets {
                try output.seek(toOffset: offset + written)
                try output.write(contentsOf: block)
            }
        }
        written += UInt64(block.count)
    }
}

/// Unpacks a gzip layer in one bounded stream and writes it sparsely at every
/// offset in `startOffsets` (a layer that several disk parts share, such as an
/// all-zero chunk). Returns the unpacked size.
func gunzipChunkAndWriteSparse(
    inputPath: URL, outputHandle: FileHandle, startOffsets: [UInt64], declaredSize: UInt64? = nil
) throws -> UInt64 {
    let name = inputPath.lastPathComponent
    guard FileManager.default.fileExists(atPath: inputPath.path) else {
        throw PullError.layerDownloadFailed(name)
    }
    let input = try FileHandle(forReadingFrom: inputPath)
    defer { try? input.close() }
    var writer = try SparseDiskWriter(
        output: outputHandle, offsets: startOffsets, declaredSize: declaredSize)

    var stream = CZlib.z_stream()
    // MAX_WBITS + 16: gzip header and trailer, whose checksum zlib verifies.
    guard
        CZlib.inflateInit2_(
            &stream, MAX_WBITS + 16, ZLIB_VERSION, Int32(MemoryLayout<CZlib.z_stream>.size))
            == Z_OK
    else { throw PullError.decompressionFailed(name) }
    defer { CZlib.inflateEnd(&stream) }

    let blockSize = SparseDiskWriter.blockSize
    let block = UnsafeMutablePointer<UInt8>.allocate(capacity: blockSize)
    defer { block.deallocate() }
    stream.next_out = block
    stream.avail_out = UInt32(blockSize)
    func flush() throws {
        let count = blockSize - Int(stream.avail_out)
        try writer.write(Data(bytesNoCopy: block, count: count, deallocator: .none))
        stream.next_out = block
        stream.avail_out = UInt32(blockSize)
    }

    var status = Z_OK
    while try autoreleasepool(invoking: {
        guard var packed = try input.read(upToCount: 1024 * 1024), !packed.isEmpty else {
            return false
        }
        try packed.withUnsafeMutableBytes { bytes in
            stream.next_in = bytes.bindMemory(to: UInt8.self).baseAddress
            stream.avail_in = UInt32(bytes.count)
            var mayHoldOutput: Bool
            repeat {
                // A gzip file may hold several members, one after the other.
                if status == Z_STREAM_END { CZlib.inflateReset(&stream) }
                status = CZlib.inflate(&stream, Z_NO_FLUSH)
                guard status == Z_OK || status == Z_STREAM_END || status == Z_BUF_ERROR else {
                    throw PullError.decompressionFailed(name)
                }
                mayHoldOutput = stream.avail_out == 0 && status != Z_STREAM_END
                if stream.avail_out == 0 { try flush() }
            } while stream.avail_in > 0 || mayHoldOutput
        }
        return true
    }) {}
    guard status == Z_STREAM_END else { throw PullError.decompressionFailed(name) }
    if Int(stream.avail_out) < blockSize { try flush() }
    return writer.written
}

func gunzipChunkAndWriteSparse(
    inputPath: URL, outputHandle: FileHandle, startOffset: UInt64, declaredSize: UInt64? = nil
) throws -> UInt64 {
    try gunzipChunkAndWriteSparse(
        inputPath: inputPath, outputHandle: outputHandle, startOffsets: [startOffset],
        declaredSize: declaredSize)
}

/// Writes an uncompressed disk part the same way.
func writeFileSparse(
    _ url: URL, to outputHandle: FileHandle, startOffset: UInt64, declaredSize: UInt64? = nil
) throws -> UInt64 {
    let input = try FileHandle(forReadingFrom: url)
    defer { try? input.close() }
    var writer = try SparseDiskWriter(
        output: outputHandle, offsets: [startOffset], declaredSize: declaredSize)
    while try autoreleasepool(invoking: {
        guard let block = try input.read(upToCount: SparseDiskWriter.blockSize), !block.isEmpty
        else { return false }
        try writer.write(block)
        return true
    }) {}
    return writer.written
}
