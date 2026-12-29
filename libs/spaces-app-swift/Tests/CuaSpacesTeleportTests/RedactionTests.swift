// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

// Printing an app value must not print the secrets in it.
import CuaSpacesFFI
import Testing

@Suite struct RedactionTests {
    private func printed(_ value: Any) -> [String] {
        [String(describing: value), String(reflecting: value), "\(value)", "\([value])", "\(["k": value])"]
    }

    @Test func secretsAreMaskedHoweverAValueIsPrinted() {
        let secret = "s3cret"
        let update = AppDriveStorageUpdate(backend: "s3", s3: nil, accessKeyId: "id", secretAccessKey: secret, dryRun: true)
        let values: [Any] = [
            AppAddressForm(url: "10.0.0.5:3211", token: secret, name: "", busy: false, error: nil),
            AppAddressSubmit(url: "10.0.0.5:3211", token: secret, name: nil),
            AppStorageForm(backend: "s3", endpoint: "", region: "", bucket: "b", root: "", pathStyle: false,
                           accessKeyId: "id", secretAccessKey: secret),
            update,
            AppStorageRequest.test(update: update),
            AppStorageAction.setField(field: .secretAccessKey, value: secret),
            AppWizardAction.setToken(token: secret),
            KvOutcome.recoveryKey(key: secret),
        ]
        for value in values {
            for text in printed(value) {
                #expect(!text.contains(secret), "\(type(of: value))")
                #expect(text.contains("***"), "\(type(of: value))")
            }
        }
    }

    @Test func everythingElseIsStillPrinted() {
        #expect("\(AppAddressSubmit(url: "h:1", token: "s3cret", name: nil))"
            == "AppAddressSubmit(url: \"h:1\", token: ***, name: nil)")
        #expect("\(AppStorageAction.setField(field: .bucket, value: "photos"))".contains("photos"))
        #expect("\(AppStorageAction.save)" == "AppStorageAction.save")
        #expect("\(AppWizardAction.next)" == "AppWizardAction.next")
        #expect("\(KvOutcome.done)" == "KvOutcome.done")
        #expect("\(KvOutcome.revoked(count: 2))" == "KvOutcome.revoked(count: 2)")
    }
}
