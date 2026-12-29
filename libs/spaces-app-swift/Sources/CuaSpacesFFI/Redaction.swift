// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Keeps secrets out of printed app values, as `Cua` does for the SDK's own
// (libs/cua/swift/Sources/Cua/Redaction.swift): the token typed for a Space's
// address, the bucket's secret key and the Keyvault's recovery key. The
// properties keep their values; only printing masks them, also inside another
// value (the wizard's and the storage section's state).

@_spi(Redaction) import Cua

extension AppAddressForm: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["token"]) }
    public var debugDescription: String { description }
}

extension AppAddressSubmit: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["token"]) }
    public var debugDescription: String { description }
}

extension AppDriveStorageUpdate: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["secretAccessKey"]) }
    public var debugDescription: String { description }
}

extension AppStorageForm: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String { redacted(self, ["secretAccessKey"]) }
    public var debugDescription: String { description }
}

// A case with no values has no children to read its name from, so the enums
// name theirs.

extension AppStorageAction: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String {
        switch self {
        case .test: return "AppStorageAction.test"
        case .save: return "AppStorageAction.save"
        case .clearCache: return "AppStorageAction.clearCache"
        case .done: return "AppStorageAction.done"
        case .setField(.secretAccessKey, _): return redacted(self, ["value"])
        default: return redacted(self, [])
        }
    }
    public var debugDescription: String { description }
}

extension AppWizardAction: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String {
        switch self {
        case .openImageSuggestions: return "AppWizardAction.openImageSuggestions"
        case .pickImageSuggestion: return "AppWizardAction.pickImageSuggestion"
        case .dismissImageSuggestions: return "AppWizardAction.dismissImageSuggestions"
        case .toggleAdvanced: return "AppWizardAction.toggleAdvanced"
        case .resetDisk: return "AppWizardAction.resetDisk"
        case .commitResource: return "AppWizardAction.commitResource"
        case .cancelResource: return "AppWizardAction.cancelResource"
        case .next: return "AppWizardAction.next"
        case .back: return "AppWizardAction.back"
        case .showAddress: return "AppWizardAction.showAddress"
        case .hideAddress: return "AppWizardAction.hideAddress"
        case .submitAddress: return "AppWizardAction.submitAddress"
        default: return redacted(self, ["token"])
        }
    }
    public var debugDescription: String { description }
}

extension KvOutcome: CustomStringConvertible, CustomDebugStringConvertible {
    public var description: String {
        guard self != .done else { return "KvOutcome.done" }
        // Only the recovery key is a `key`.
        return redacted(self, ["key"])
    }
    public var debugDescription: String { description }
}
