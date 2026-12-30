import Foundation

/// Checks the parts of an image reference that become file names in the image
/// cache or part of a registry URL. Digests come from the registry's answer.
enum OCIReference {
    static func validateDigest(_ digest: String) throws {
        let parts = digest.split(separator: ":", omittingEmptySubsequences: false)
        let length = ["sha256": 64, "sha512": 128][String(parts[0])]
        guard parts.count == 2, let length, parts[1].utf8.count == length,
            parts[1].utf8.allSatisfy({ (0x30...0x39).contains($0) || (0x61...0x66).contains($0) })
        else { throw PullError.invalidDigest(digest) }
    }

    /// An organization, or `organization/name` with any number of components.
    static func validateRepository(_ repository: String) throws {
        let components = repository.split(separator: "/", omittingEmptySubsequences: false)
        guard components.allSatisfy({ isName($0, maximumLength: 255, first: isAlphanumeric) }) else {
            throw PullError.invalidRepositoryName(repository)
        }
    }

    static func validateTag(_ tag: String) throws {
        guard isName(tag[...], maximumLength: 128, first: { isAlphanumeric($0) || $0 == UInt8(ascii: "_") })
        else { throw PullError.invalidImageFormat }
    }

    private static func isName(
        _ name: Substring, maximumLength: Int, first: (UInt8) -> Bool
    ) -> Bool {
        guard let initial = name.utf8.first, first(initial), name.utf8.count <= maximumLength else {
            return false
        }
        return name.utf8.allSatisfy { isAlphanumeric($0) || "._-".utf8.contains($0) }
    }

    private static func isAlphanumeric(_ byte: UInt8) -> Bool {
        (0x30...0x39).contains(byte) || (0x41...0x5a).contains(byte) || (0x61...0x7a).contains(byte)
    }
}
