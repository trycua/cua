import Testing
@testable import CuaSpacesTranscript

@Suite struct CharacterWidthTests {
    @Test func testTheTablesAreTheRustOnes() {
        var digest: UInt64 = 0xcbf2_9ce4_8422_2325
        for value in UInt32(0)...0x10ffff {
            guard let scalar = Unicode.Scalar(value) else { continue }
            digest ^= UInt64(scalar.cellWidth) | (scalar.isNarrowEmoji ? 4 : 0)
            digest = digest &* 0x100_0000_01b3
        }
        #expect(digest == 0x7956_095a_194d_6fd9)
    }
}
