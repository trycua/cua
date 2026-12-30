import Foundation

/// The VM's saved machine identifier. A checkpoint only restores into a VM
/// with the identifier it was taken with, so a saved one is never replaced.
public enum MachineID {
    /// The identifier in `file`. Only when there is no such file, and the VM
    /// is not being restored, is a new one made and saved.
    public static func load(_ file: URL, restoring: Bool, create: () -> Data) throws -> Data {
        do {
            return try Data(contentsOf: file)
        } catch CocoaError.fileReadNoSuchFile where !restoring {
            let id = create()
            try id.write(to: file, options: .atomic)
            return id
        }
    }
}
