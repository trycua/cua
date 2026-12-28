import Foundation
import Testing

@testable import lume

/// A chunked push that lost disk chunks published a manifest whose layers
/// leave holes (ghcr.io/trycua/macos:26-20260927-9a3828d lacks parts 31, 63
/// and 64); pulled, the holes read as zeros and the guest booted into
/// recoveryOS. Pull refuses such a manifest and push never writes one.
struct OCIDiskCoverageTests {
  private let chunk: UInt64 = 512

  private func manifest(parts: [Int], total: UInt64) -> Manifest {
    let layers = parts.map { part in
      Layer(
        mediaType: OCIMediaType.disk,
        digest: "sha256:\(part)",
        size: 10,
        annotations: [
          OCIAnnotation.partNumber: String(part),
          OCIAnnotation.partOffset: String(UInt64(part) * chunk),
          "org.trycua.lume.content.uncompressed-size": String(chunk),
        ])
    }
    return Manifest(
      layers: layers, config: nil, mediaType: "application/vnd.oci.image.manifest.v1+json",
      schemaVersion: 2,
      annotations: ["org.trycua.lume.total-uncompressed-size": String(total)])
  }

  @Test func contiguousChunksCoverTheDisk() throws {
    #expect(diskChunkCoverageGap([(0, 512), (512, 512), (1024, 100)], total: 1124) == nil)
    _ = try OCIDiskLayout(manifest(parts: [0, 1, 2, 3], total: 4 * chunk))
  }

  @Test func aMissingChunkIsAGap() {
    #expect(
      diskChunkCoverageGap([(0, 512), (1024, 512)], total: 1536)
        == "bytes 512..<1024 are in no disk layer")
    #expect(
      diskChunkCoverageGap([(0, 512)], total: 1024) == "bytes 512..<1024 are in no disk layer")
    #expect(diskChunkCoverageGap([(0, 512), (256, 512)], total: 768) != nil)
    #expect(diskChunkCoverageGap([(0, 2048)], total: 1024) != nil)
  }

  @Test func pullRefusesAManifestWithMissingParts() {
    #expect(throws: PullError.self) {
      _ = try OCIDiskLayout(manifest(parts: [0, 1, 3], total: 4 * chunk))
    }
  }

  private func layout(_ layers: [[String: String]], total: String? = nil) throws -> OCIDiskLayout {
    try OCIDiskLayout(
      Manifest(
        layers: layers.map {
          Layer(mediaType: OCIMediaType.disk, digest: "sha256:a", size: 1, annotations: $0)
        },
        config: nil, mediaType: "application/vnd.oci.image.manifest.v1+json", schemaVersion: 2,
        annotations: total.map { [OCIDiskLayout.totalSizeAnnotation: $0] }))
  }

  @Test func missingLabelsAreDerivedOrRefused() throws {
    let size = OCIDiskLayout.sizeAnnotation
    let offset = OCIAnnotation.partOffset
    // One layer is the whole disk; sizes alone give the offsets and the total.
    #expect(try layout([[:]], total: "4096").offsets == [0])
    let sized = try layout([[size: "512"], [size: "100"]])
    #expect(sized.offsets == [0, 512])
    #expect(sized.totalSize == 612)

    for (layers, total) in [
      ([], "4096"), ([[:]], nil), ([[:], [:]], "4096"), ([[offset: "0"], [:]], "4096"),
      ([[size: "512"]], "4096"), ([[size: "x"]], "4096"), ([[:]], "0"), ([[:]], "x"),
      ([[OCIAnnotation.partTotal: "2"]], "4096"), ([[offset: "4096"]], "4096"),
      ([[offset: "0", size: "18446744073709551615"], [offset: "9", size: "18446744073709551615"]],
        "4096"),
    ] as [([[String: String]], String?)] {
      #expect(throws: PullError.self, "\(layers)") { try layout(layers, total: total) }
    }
  }

  @Test func unpackedBytesMustFillTheDisk() throws {
    let layout = try layout([[OCIAnnotation.partOffset: "0"], [OCIAnnotation.partOffset: "512"]], total: "1024")
    try layout.requireCoverage([512, 512])
    #expect(throws: PullError.self) { try layout.requireCoverage([512, 511]) }
    #expect(throws: PullError.self) { try layout.requireCoverage([100, 512]) }
  }
}
