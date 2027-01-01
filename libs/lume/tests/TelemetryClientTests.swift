import Darwin
import Foundation
import Testing

@testable import lume

private actor TelemetryRequestRecorder {
  private(set) var payloads: [[String: Any]] = []
  var accepted = true

  func post(_ request: URLRequest) -> Bool {
    if let data = request.httpBody,
      let payload = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
    {
      payloads.append(payload)
    }
    return accepted
  }

  func count() -> Int { payloads.count }

  func setAccepted(_ value: Bool) { accepted = value }

  func events() -> [String] {
    payloads.compactMap { $0["event"] as? String }
  }

  func hasContentFreePayload(event: String) -> Bool {
    guard
      let payload = payloads.first(where: { $0["event"] as? String == event }),
      let properties = payload["properties"] as? [String: Any]
    else { return false }
    return properties["image_name"] == nil
      && properties["headless"] as? Bool == true
      && properties["$process_person_profile"] as? Bool == false
      && properties["$geoip_disable"] as? Bool == true
  }

  func hasV3Envelope(event: String, transport: String = "cli") -> Bool {
    guard
      let payload = payloads.first(where: { $0["event"] as? String == event }),
      let properties = payload["properties"] as? [String: Any]
    else { return false }
    return properties["telemetry_schema_version"] as? Int == 3
      && properties["os_family"] as? String == "macos"
      && Int(properties["os_major"] as? String ?? "") != nil
      && properties["os"] == nil
      && properties["os_version"] == nil
      && properties["transport"] as? String == transport
      && properties["is_synthetic"] as? Bool == false
      && (properties["process_session_id"] as? String).flatMap(UUID.init(uuidString:)) != nil
  }

  func stringProperty(event: String, key: String) -> String? {
    guard
      let payload = payloads.first(where: { $0["event"] as? String == event }),
      let properties = payload["properties"] as? [String: Any]
    else { return nil }
    return properties[key] as? String
  }

  func boolProperty(event: String, key: String) -> Bool? {
    guard
      let payload = payloads.first(where: { $0["event"] as? String == event }),
      let properties = payload["properties"] as? [String: Any]
    else { return nil }
    return properties[key] as? Bool
  }

  struct RecordedEvent: Sendable {
    let event: String
    let operation: String?
    let transport: String?
    let phase: String?
    let success: Bool?
    let errorClass: String?
    let guestOS: String?
    let osType: String?
    let cpu: Int?
    let headless: Bool?
  }

  func recordedEvents() -> [RecordedEvent] {
    payloads.compactMap { payload in
      guard let event = payload["event"] as? String else { return nil }
      let properties = payload["properties"] as? [String: Any]
      return RecordedEvent(
        event: event,
        operation: properties?["operation"] as? String,
        transport: properties?["transport"] as? String,
        phase: properties?["phase"] as? String,
        success: properties?["success"] as? Bool,
        errorClass: properties?["error_class"] as? String,
        guestOS: properties?["guest_os"] as? String,
        osType: properties?["os_type"] as? String,
        cpu: properties?["cpu"] as? Int,
        headless: properties?["headless"] as? Bool
      )
    }
  }

  func allHaveNoPersonProfile() -> Bool {
    payloads.allSatisfy { payload in
      let properties = payload["properties"] as? [String: Any]
      return properties?["$process_person_profile"] as? Bool == false
    }
  }

  func distinctIds() -> [String] {
    payloads.compactMap { $0["distinct_id"] as? String }
  }
}

private final class TestClock: @unchecked Sendable {
  private let lock = NSLock()
  private var current: Date

  init(_ initial: Date = Date(timeIntervalSince1970: 1_766_534_400)) {
    self.current = initial
  }

  func now() -> Date {
    lock.lock()
    defer { lock.unlock() }
    return current
  }

  func advance(by seconds: TimeInterval) {
    lock.lock()
    current = current.addingTimeInterval(seconds)
    lock.unlock()
  }
}

private func telemetryTempDirectory() throws -> URL {
  let url = FileManager.default.temporaryDirectory.appendingPathComponent(
    "lume-telemetry-tests-\(UUID().uuidString)", isDirectory: true)
  try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
  return url
}

private func makeTestClient(
  home: URL,
  recorder: TelemetryRequestRecorder,
  persistedEnabled: Bool = true,
  environment: [String: String] = [:],
  clock: TestClock = TestClock(),
  dailyEventLimit: Int = TelemetryClient.defaultDailyEventLimit
) -> TelemetryClient {
  TelemetryClient(
    homeDirectory: home,
    poster: { request in await recorder.post(request) },
    preferenceProvider: { persistedEnabled },
    environmentProvider: { environment },
    nowProvider: { clock.now() },
    dailyEventLimit: dailyEventLimit
  )
}

@Test("installation and release markers are written only after accepted requests")
func installationMarkersRequireAcceptedRequests() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)

  await client.recordInstallation(channel: "install_script")

  let events = await recorder.events()
  #expect(
    Swift.Set(events) == Swift.Set([TelemetryEvent.install, TelemetryEvent.releaseInstalled]))
  #expect(
    FileManager.default.fileExists(
      atPath: home.appendingPathComponent(".installation_recorded").path))
  #expect(
    FileManager.default.fileExists(
      atPath: home.appendingPathComponent(".telemetry_releases/\(Lume.Version.current)").path
    ))

  await client.recordInstallation(channel: "install_script")
  #expect(await recorder.count() == 2)
}

@Test("concurrent lifecycle registration is serialized by the filesystem lock")
func concurrentLifecycleRegistrationIsSerialized() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  let first = makeTestClient(home: home, recorder: recorder)
  let second = makeTestClient(home: home, recorder: recorder)

  async let firstRegistration: Void = first.recordInstallation(channel: "install_script")
  async let secondRegistration: Void = second.recordInstallation(channel: "install_script")
  _ = await (firstRegistration, secondRegistration)

  #expect(await recorder.count() == 2)
  #expect(
    Swift.Set(await recorder.events())
      == Swift.Set([TelemetryEvent.install, TelemetryEvent.releaseInstalled]))
}

@Test("failed installation requests defer retries without writing success markers")
func failedInstallationRequestsDeferRetries() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  await recorder.setAccepted(false)
  let client = makeTestClient(home: home, recorder: recorder)

  await client.recordInstallation(channel: "install_script")

  #expect(await recorder.count() == 2)
  #expect(
    !FileManager.default.fileExists(
      atPath: home.appendingPathComponent(".installation_recorded").path))
  #expect(
    !FileManager.default.fileExists(atPath: home.appendingPathComponent(".telemetry_releases").path)
  )
  #expect(
    FileManager.default.fileExists(
      atPath: home.appendingPathComponent(".telemetry_retry_after").path))

  await recorder.setAccepted(true)
  await client.recordInstallation(channel: "install_script")
  #expect(await recorder.count() == 2)
}

@Test("disabled telemetry creates no ID, request, or marker")
func disabledTelemetryHasNoSideEffects() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder, persistedEnabled: false)

  await client.recordInstallation(channel: "install_script")
  client.record(event: TelemetryEvent.run, properties: ["headless": true])
  await client.flush()

  #expect(await recorder.count() == 0)
  #expect(
    !FileManager.default.fileExists(atPath: home.appendingPathComponent(".telemetry_id").path))
  #expect(
    !FileManager.default.fileExists(
      atPath: home.appendingPathComponent(".telemetry_daily_quota").path))
}

@Test("reset deletes identity and markers while preserving preference")
func resetIdentityPreservesPreference() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)
  await client.recordInstallation(channel: "install_script")

  try client.resetInstallationId()

  let status = client.status()
  #expect(status.persistedEnabled)
  #expect(!status.installationIdPresent)
  #expect(
    !FileManager.default.fileExists(
      atPath: home.appendingPathComponent(".installation_recorded").path))
  #expect(
    !FileManager.default.fileExists(atPath: home.appendingPathComponent(".telemetry_releases").path)
  )
}

@Test("routine payload drops user-derived string properties")
func routinePayloadIsContentFree() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)

  client.record(
    event: TelemetryEvent.pull,
    properties: ["image_name": "private/customer-image", "headless": true])
  #expect(await client.flush())

  #expect(await recorder.hasContentFreePayload(event: TelemetryEvent.pull))

  #expect(await recorder.hasV3Envelope(event: TelemetryEvent.pull))
}

@Test("schema v3 completion events contain only bounded comparison fields")
func completionEventsUseBoundedSchema() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)

  client.recordOperationCompleted(
    operation: "run",
    transport: .http,
    success: true,
    errorClass: .none,
    elapsed: 0.75,
    guestOS: "windows"
  )
  client.recordMCPToolCompleted(
    toolName: "lume_exec",
    success: false,
    errorClass: .operationError,
    elapsed: 12
  )
  client.recordVMStarted(transport: .mcpStdio, guestOS: "macos")
  client.recordUpdateChecked(
    source: "mcp", outcome: "available", targetVersion: "v1.2.3", cacheHit: true)
  #expect(await client.flush())

  #expect(
    await recorder.hasV3Envelope(event: TelemetryEvent.operationCompleted, transport: "http"))
  #expect(
    await recorder.stringProperty(event: TelemetryEvent.operationCompleted, key: "operation")
      == "run")
  #expect(
    await recorder.boolProperty(event: TelemetryEvent.operationCompleted, key: "success") == true)
  #expect(
    await recorder.stringProperty(event: TelemetryEvent.operationCompleted, key: "duration_bucket")
      == "500ms_1_999ms")
  #expect(
    await recorder.stringProperty(event: TelemetryEvent.operationCompleted, key: "guest_os")
      == "windows")

  #expect(
    await recorder.stringProperty(event: TelemetryEvent.mcpToolCompleted, key: "tool_name")
      == "lume_exec")
  #expect(
    await recorder.stringProperty(event: TelemetryEvent.mcpToolCompleted, key: "operation")
      == "exec")
  #expect(
    await recorder.stringProperty(event: TelemetryEvent.mcpToolCompleted, key: "error_class")
      == "operation_error")
  #expect(
    await recorder.stringProperty(event: TelemetryEvent.mcpToolCompleted, key: "duration_bucket")
      == "gte_10s")

  #expect(await recorder.boolProperty(event: TelemetryEvent.vmStarted, key: "success") == true)
  #expect(
    await recorder.stringProperty(event: TelemetryEvent.vmStarted, key: "guest_os") == "macos")

  #expect(
    await recorder.stringProperty(event: TelemetryEvent.updateChecked, key: "target_version")
      == "1.2.3")
  #expect(
    await recorder.boolProperty(event: TelemetryEvent.updateChecked, key: "cache_hit") == true)
  #expect(
    await recorder.stringProperty(event: TelemetryEvent.updateChecked, key: "transport")
      == "mcp_stdio")
}

@Test("telemetry mappings remain bounded and stable")
func telemetryMappingsAreBounded() {
  #expect(TelemetryClient.commandOperation(arguments: ["private-command"]) == "other")
  #expect(TelemetryClient.durationBucket(0.099) == "lt_100ms")
  #expect(TelemetryClient.durationBucket(0.1) == "100_499ms")
  #expect(TelemetryClient.provisioningDurationBucket(900) == "15_29min")
  #expect(TelemetryClient.strictReleaseVersion("v1.2.3") == "1.2.3")
  #expect(TelemetryClient.strictReleaseVersion("customer/path") == nil)
}

@Test("invalid persisted installation ID is replaced and never emitted")
func invalidPersistedIdentityIsReplaced() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let secret = "private-customer-secret"
  try secret.write(
    to: home.appendingPathComponent(".telemetry_id"), atomically: true, encoding: .utf8)
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)

  client.record(event: TelemetryEvent.run, properties: ["headless": true])
  #expect(await client.flush())

  let ids = await recorder.distinctIds()
  #expect(ids.count == 1)
  #expect(ids.first != secret)
  #expect(ids.first.flatMap(UUID.init(uuidString:)) != nil)
}

@Test("image refs become catalog ids or custom, never the reference")
func imageRefsBecomeCatalogIdsOrCustom() {
  #expect(TelemetryClient.imageId("macos-tahoe-vanilla:latest") == "macos-tahoe-vanilla")
  #expect(TelemetryClient.imageId("ghcr.io/trycua/macos:26") == "macos:26")
  #expect(TelemetryClient.imageId("macos-sequoia-cua:15.4") == "macos-sequoia-cua")
  #expect(TelemetryClient.imageId("macos-tahoe-cua@sha256:abc") == "macos-tahoe-cua")
  // Anything a user named, or from another registry or org, is custom.
  #expect(TelemetryClient.imageId("private/customer-image:prod") == "custom")
  #expect(TelemetryClient.imageId("acme-secret-build:latest") == "custom")
  #expect(TelemetryClient.imageId("macos-tahoe-vanilla:my-branch") == "custom")
  #expect(TelemetryClient.imageId("macos:beta") == "custom")
  #expect(
    TelemetryClient.imageId("macos-tahoe-vanilla:latest", organization: "acme-corp") == "custom")
  #expect(
    TelemetryClient.imageId("macos-tahoe-vanilla:latest", registry: "registry.acme.io")
      == "custom")
  #expect(TelemetryClient.imageId("") == "custom")
}

@Test("pull payloads carry the image id and drop anything else")
func pullPayloadCarriesOnlyTheImageId() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)
  client.record(
    event: TelemetryEvent.pull,
    properties: ["image": TelemetryClient.imageId("private/customer-image:prod")])
  client.recordOperationCompleted(
    operation: "pull",
    transport: .http,
    success: true,
    errorClass: .none,
    elapsed: 1.0,
    additionalProperties: [
      "image": TelemetryClient.imageId("macos-tahoe-vanilla:latest")
    ])
  // A raw reference smuggled into the allowed key is replaced.
  client.record(event: TelemetryEvent.push, properties: ["image": "acme/secret:1"])
  #expect(await client.flush())
  #expect(await recorder.stringProperty(event: TelemetryEvent.pull, key: "image") == "custom")
  #expect(
    await recorder.stringProperty(event: TelemetryEvent.operationCompleted, key: "image")
      == "macos-tahoe-vanilla")
  #expect(
    await recorder.stringProperty(event: TelemetryEvent.push, key: "image") == "unknown")
}

@Test("read-only polling events and operations are suppressed without disk side effects")
func readOnlyPollingTelemetryIsSuppressed() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)

  #expect(!TelemetryEvent.allowed.contains("lume_api_vm_list"))
  #expect(!TelemetryEvent.allowed.contains("lume_api_vm_get"))
  #expect(!TelemetryEvent.allowed.contains("lume_api_images"))

  client.record(event: "lume_api_vm_list")
  client.record(event: "lume_api_vm_get")
  client.record(event: "lume_api_images")

  for operation in TelemetryClient.readOnlyOperations {
    client.recordOperationCompleted(
      operation: operation,
      transport: .cli,
      success: true,
      errorClass: .none,
      elapsed: 0.01
    )
    client.recordOperationCompleted(
      operation: operation,
      transport: .http,
      success: true,
      errorClass: .none,
      elapsed: 0.01
    )
    client.record(
      event: TelemetryEvent.operationCompleted,
      properties: ["operation": operation, "transport": "http"]
    )
  }
  #expect(await client.flush())

  #expect(await recorder.count() == 0)
  #expect(
    !FileManager.default.fileExists(atPath: home.appendingPathComponent(".telemetry_id").path))
  #expect(
    !FileManager.default.fileExists(
      atPath: home.appendingPathComponent(".telemetry_daily_quota").path))

  // Lifecycle operations continue to be emitted.
  let lifecycleOps = ["create", "run", "pull", "push", "clone", "delete", "stop"]
  for operation in lifecycleOps {
    client.recordOperationCompleted(
      operation: operation,
      transport: .cli,
      success: true,
      errorClass: .none,
      elapsed: 0.2
    )
  }
  #expect(await client.flush())
  #expect(await recorder.count() == lifecycleOps.count)
}

@Test("CLI completion gating skips read-only and telemetry management commands")
func cliCompletionGatingSkipsReadOnlyCommands() {
  for args in [
    [], ["ls"], ["ls", "--format", "json"], ["get", "vm-1"], ["images"], ["ipsw"],
    ["logs"], ["help"], ["--help"], ["-h"], ["dump-docs"], ["config", "telemetry", "status"],
  ] {
    #expect(!Lume.shouldRecordCommandCompletion(arguments: args))
  }

  for args in [
    ["create", "vm-1"], ["run", "vm-1"], ["pull", "macos:26"], ["push", "vm-1"],
    ["clone", "a", "b"], ["delete", "vm-1"], ["stop", "vm-1"], ["set", "vm-1"], ["prune"],
  ] {
    #expect(Lume.shouldRecordCommandCompletion(arguments: args))
  }
}

@Test("HTTP read-only endpoints emit zero telemetry events")
func httpReadOnlyEndpointsEmitZeroEvents() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)
  let server = Server(port: 0, apiToken: testAPIToken, telemetryClient: client)

  let paths = [
    "/lume/vms",
    "/lume/vms/nonexistent-\(UUID().uuidString)",
    "/lume/host/status",
    "/lume/images",
    "/lume/config",
    "/lume/config/locations",
    "/lume/logs",
  ]
  for path in paths {
    _ = try await server.handleRequest(HTTPRequest(method: "GET", path: path, headers: testAPIHeaders, body: nil))
  }
  #expect(await client.flush())
  #expect(await recorder.count() == 0)
}

@Test("HTTP mutating endpoints emit at most one event with no double-counting")
func httpMutatingEndpointsDoNotDoubleCount() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let storage = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: storage) }

  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)
  let server = Server(port: 0, apiToken: testAPIToken, telemetryClient: client)
  let missingVM = "nonexistent-\(UUID().uuidString)"

  let createBody = try JSONSerialization.data(withJSONObject: [
    "name": missingVM,
    "os": "macOS",
    "cpu": 2,
    "memory": "4GB",
    "diskSize": "not-a-size",
    "display": "1024x768",
    "storage": storage.path,
  ] as [String: Any])
  let cloneBody = try JSONSerialization.data(withJSONObject: [
    "name": missingVM,
    "newName": "\(missingVM)-clone",
    "sourceLocation": storage.path,
    "destLocation": storage.path,
  ])
  let setBody = try JSONSerialization.data(withJSONObject: ["storage": storage.path])
  let runBody = try JSONSerialization.data(withJSONObject: [
    "noDisplay": true,
    "network": "invalid-network-mode",
    "storage": storage.path,
  ] as [String: Any])
  let invalidJSON = Data("not-json".utf8)

  let cases: [(String, String, Data?, String)] = [
    ("DELETE", "/lume/vms/\(missingVM)", nil, "delete"),
    ("POST", "/lume/vms", createBody, "create"),
    ("POST", "/lume/vms/clone", cloneBody, "clone"),
    ("PATCH", "/lume/vms/\(missingVM)", setBody, "set"),
    ("POST", "/lume/vms/\(missingVM)/run", runBody, "run"),
    ("POST", "/lume/vms/\(missingVM)/stop", nil, "stop"),
    ("POST", "/lume/pull", invalidJSON, "pull"),
    ("POST", "/lume/pull/start", invalidJSON, "pull_start"),
    ("POST", "/lume/vms/push", invalidJSON, "push"),
  ]

  for (method, path, body, _) in cases {
    let response = try await server.handleRequest(
      HTTPRequest(method: method, path: path, headers: testAPIHeaders, body: body))
    #expect(response.statusCode == .badRequest)
  }
  #expect(await client.flush())

  let recorded = await recorder.recordedEvents()
  #expect(recorded.count == cases.count)
  #expect(recorded.allSatisfy { $0.event == TelemetryEvent.operationCompleted })
  #expect(recorded.allSatisfy { $0.transport == "http" })
  #expect(Swift.Set(recorded.compactMap(\.operation)) == Swift.Set(cases.map(\.3)))
  #expect(await recorder.allHaveNoPersonProfile())

  // Bounded request metadata survives on the single operation_completed event.
  let createEvent = recorded.first(where: { $0.operation == "create" })
  #expect(createEvent?.guestOS == "macos")
  #expect(createEvent?.osType == "macos")
  #expect(createEvent?.cpu == 2)
  #expect(createEvent?.success == false)
  #expect(createEvent?.errorClass == "invalid_params")
  let runEvent = recorded.first(where: { $0.operation == "run" })
  #expect(runEvent?.headless == true)

  let pullBody = try JSONSerialization.data(withJSONObject: [
    "image": "macos-tahoe-vanilla:latest"
  ])
  let pullDetails = Server.operationTelemetryDetails(operation: "pull", body: pullBody)
  #expect(pullDetails.properties["image"] as? String == "macos-tahoe-vanilla")
  let defaultRunDetails = Server.operationTelemetryDetails(operation: "run", body: nil)
  #expect(defaultRunDetails.properties["headless"] as? Bool == false)
}

@Test("async HTTP push emits one terminal event and joined pull_start emits none")
func asyncHttpOperationsDoNotDoubleCount() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let storage = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: storage) }

  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)
  let server = Server(port: 0, apiToken: testAPIToken, telemetryClient: client)

  // Joining an already-active pull returns 202 without starting a new operation.
  let activeVM = "active-pull-\(UUID().uuidString)"
  let token = await PullProgressTracker.shared.begin(name: activeVM, cancellable: true)
  let joinBody = try JSONSerialization.data(withJSONObject: [
    "image": "macos-tahoe-vanilla:latest",
    "name": activeVM,
  ])
  let joinResponse = try await server.handleRequest(
    HTTPRequest(method: "POST", path: "/lume/pull/start", headers: testAPIHeaders, body: joinBody))
  await PullProgressTracker.shared.finish(name: activeVM, token: token, outcome: .cancelled)
  #expect(joinResponse.statusCode == .accepted)
  #expect(await client.flush())
  #expect(await recorder.count() == 0)

  // Async push for a nonexistent VM returns 202 and emits only the terminal completed event.
  let pushBody = try JSONSerialization.data(withJSONObject: [
    "name": "missing-push-\(UUID().uuidString)",
    "imageName": "test-image",
    "tags": ["latest"],
    "storage": storage.path,
  ] as [String: Any])
  let pushResponse = try await server.handleRequest(
    HTTPRequest(method: "POST", path: "/lume/vms/push", headers: testAPIHeaders, body: pushBody))
  #expect(pushResponse.statusCode == .accepted)

  let deadline = ContinuousClock().now.advanced(by: .seconds(5))
  while await recorder.count() == 0, ContinuousClock().now < deadline {
    _ = await client.flush()
    try await Task.sleep(for: .milliseconds(20))
  }
  // Brief pause to confirm no duplicate event arrives.
  try await Task.sleep(for: .milliseconds(50))
  #expect(await client.flush())

  let recorded = await recorder.recordedEvents()
  #expect(recorded.count == 1)
  #expect(recorded.first?.event == TelemetryEvent.operationCompleted)
  #expect(recorded.first?.operation == "push")
  #expect(recorded.first?.phase == "completed")
  #expect(recorded.first?.success == false)
}

@Test("DO_NOT_TRACK and CI environment variables disable telemetry with expected precedence")
func doNotTrackAndCIDisableTelemetry() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()

  for value in ["1", "true", "TRUE", "yes"] {
    let client = makeTestClient(
      home: home,
      recorder: recorder,
      persistedEnabled: true,
      environment: ["DO_NOT_TRACK": value, "LUME_TELEMETRY_ENABLED": "1"]
    )
    let status = client.status()
    #expect(!status.enabled)
    #expect(status.source == "do_not_track")
    await client.recordInstallation(channel: "first_run")
    client.record(event: TelemetryEvent.run)
    #expect(await client.flush())
  }

  let ciVars: [(String, String)] = [
    ("CI", "true"),
    ("CI", "1"),
    ("CONTINUOUS_INTEGRATION", "true"),
    ("GITHUB_ACTIONS", "true"),
    ("BUILDKITE", "true"),
    ("GITLAB_CI", "true"),
    ("CIRCLECI", "true"),
    ("JENKINS_URL", "https://ci.example.com"),
    ("TF_BUILD", "True"),
    ("TEAMCITY_VERSION", "2024.1"),
    ("TRAVIS", "true"),
    ("APPVEYOR", "True"),
    ("BITBUCKET_BUILD_NUMBER", "42"),
    ("CODEBUILD_BUILD_ID", "build-1"),
    ("DRONE", "true"),
    ("HUDSON_URL", "https://hudson.example.com"),
  ]
  for (key, value) in ciVars {
    let client = makeTestClient(
      home: home,
      recorder: recorder,
      persistedEnabled: true,
      environment: [key: value]
    )
    let status = client.status()
    #expect(!status.enabled, "expected \(key)=\(value) to disable telemetry")
    #expect(status.source == "ci")
    client.record(event: TelemetryEvent.run)
    #expect(await client.flush())
  }

  #expect(await recorder.count() == 0)
  #expect(
    !FileManager.default.fileExists(atPath: home.appendingPathComponent(".telemetry_id").path))
  #expect(
    !FileManager.default.fileExists(
      atPath: home.appendingPathComponent(".telemetry_daily_quota").path))

  // Falsy DO_NOT_TRACK / CI values do not disable telemetry.
  for env in [
    ["DO_NOT_TRACK": "0"],
    ["DO_NOT_TRACK": "false"],
    ["DO_NOT_TRACK": ""],
    ["CI": "false"],
    ["CI": "0"],
    ["CI": ""],
  ] {
    let client = makeTestClient(home: home, recorder: recorder, environment: env)
    #expect(client.status().enabled)
    #expect(client.status().source == "persisted")
  }

  // Explicit LUME_TELEMETRY_ENABLED overrides CI and persisted state (unless DO_NOT_TRACK is set).
  let disableOverride = makeTestClient(
    home: home,
    recorder: recorder,
    environment: ["LUME_TELEMETRY_ENABLED": "0"]
  )
  #expect(!disableOverride.status().enabled)
  #expect(disableOverride.status().source == "environment")

  let overrideClient = makeTestClient(
    home: home,
    recorder: recorder,
    environment: ["CI": "true", "LUME_TELEMETRY_ENABLED": "1"]
  )
  #expect(overrideClient.status().enabled)
  #expect(overrideClient.status().source == "environment")
  overrideClient.record(event: TelemetryEvent.run)
  #expect(await overrideClient.flush())
  #expect(await recorder.count() == 1)
}

@Test("persistent daily cap enforces 50 events per UTC day across instances and resets next day")
func persistentDailyCapIsEnforcedAcrossInstances() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let clock = TestClock()
  let recorder = TelemetryRequestRecorder()

  // Read-only polling does not consume daily quota.
  let first = makeTestClient(home: home, recorder: recorder, clock: clock)
  for _ in 0..<100 {
    first.recordOperationCompleted(
      operation: "list", transport: .http, success: true, errorClass: .none, elapsed: 0.01)
  }

  for _ in 0..<30 {
    first.record(event: TelemetryEvent.run)
  }
  #expect(await first.flush())
  #expect(await recorder.count() == 30)

  // A new client instance sharing the same home shares the persisted counter.
  let second = makeTestClient(home: home, recorder: recorder, clock: clock)
  for _ in 0..<30 {
    second.record(event: TelemetryEvent.run)
  }
  second.recordVMStarted(transport: .cli, guestOS: "macos")
  #expect(await second.flush())
  #expect(await recorder.count() == TelemetryClient.defaultDailyEventLimit)
  #expect(TelemetryClient.defaultDailyEventLimit == 50)
  #expect(
    FileManager.default.fileExists(
      atPath: home.appendingPathComponent(".telemetry_daily_quota").path))

  let third = makeTestClient(home: home, recorder: recorder, clock: clock)
  third.record(event: TelemetryEvent.create)
  #expect(await third.flush())
  #expect(await recorder.count() == 50)

  // Advancing to the next UTC day resets the quota even on an already-exhausted client.
  clock.advance(by: 86_400)
  second.record(event: TelemetryEvent.run)
  #expect(await second.flush())
  #expect(await recorder.count() == 51)
}

@Test("corrupt quota file recovers cleanly and unwritable home fails closed")
func dailyQuotaHandlesCorruptAndUnwritableStorage() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  try "not-valid-json".write(
    to: home.appendingPathComponent(".telemetry_daily_quota"), atomically: true, encoding: .utf8)

  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder, dailyEventLimit: 2)
  client.record(event: TelemetryEvent.run)
  client.record(event: TelemetryEvent.run)
  client.record(event: TelemetryEvent.run)
  #expect(await client.flush())
  #expect(await recorder.count() == 2)

  // When homeDirectory is a regular file, quota locking fails closed.
  let blockingFile = home.appendingPathComponent("not-a-directory")
  try Data("x".utf8).write(to: blockingFile)
  let blockedRecorder = TelemetryRequestRecorder()
  let blockedClient = makeTestClient(home: blockingFile, recorder: blockedRecorder)
  blockedClient.record(event: TelemetryEvent.run)
  #expect(await blockedClient.flush())
  #expect(await blockedRecorder.count() == 0)
}

@Test("$process_person_profile is always false and cannot be overridden")
func processPersonProfileIsAlwaysFalse() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)

  await client.recordInstallation(channel: "first_run")
  client.record(event: TelemetryEvent.run, properties: ["$process_person_profile": true])
  client.recordOperationCompleted(
    operation: "create",
    transport: .cli,
    success: true,
    errorClass: .none,
    elapsed: 0.5,
    additionalProperties: ["$process_person_profile": true]
  )
  #expect(await client.flush())
  #expect(await recorder.count() == 4)
  #expect(await recorder.allHaveNoPersonProfile())
}

@Test("daily quota lock rejects symlinks and non-regular files by failing closed")
func dailyQuotaLockSymlinkFailsClosed() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let targetDir = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: targetDir) }

  let lockURL = home.appendingPathComponent(".telemetry_daily_quota.lock")
  let quotaURL = home.appendingPathComponent(".telemetry_daily_quota")

  // Symlink pointing to an existing regular file must not be followed.
  let existingTarget = targetDir.appendingPathComponent("existing-target")
  try "sentinel".write(to: existingTarget, atomically: true, encoding: .utf8)
  try FileManager.default.createSymbolicLink(at: lockURL, withDestinationURL: existingTarget)

  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)
  client.record(event: TelemetryEvent.run)
  #expect(await client.flush())
  #expect(await recorder.count() == 0)
  #expect(!FileManager.default.fileExists(atPath: quotaURL.path))
  #expect(try String(contentsOf: existingTarget, encoding: .utf8) == "sentinel")

  // Dangling symlink must fail closed without creating its target.
  try FileManager.default.removeItem(at: lockURL)
  let missingTarget = targetDir.appendingPathComponent("missing-target")
  try FileManager.default.createSymbolicLink(at: lockURL, withDestinationURL: missingTarget)

  client.record(event: TelemetryEvent.run)
  #expect(await client.flush())
  #expect(await recorder.count() == 0)
  #expect(!FileManager.default.fileExists(atPath: missingTarget.path))
  #expect(!FileManager.default.fileExists(atPath: quotaURL.path))

  // Non-regular entry (directory) at the lock path also fails closed.
  try FileManager.default.removeItem(at: lockURL)
  try FileManager.default.createDirectory(at: lockURL, withIntermediateDirectories: false)

  client.record(event: TelemetryEvent.run)
  #expect(await client.flush())
  #expect(await recorder.count() == 0)
  #expect(!FileManager.default.fileExists(atPath: quotaURL.path))

  // A FIFO succeeds on non-blocking open and is rejected by the fstat regular-file check.
  try FileManager.default.removeItem(at: lockURL)
  try #require(mkfifo(lockURL.path, S_IRUSR | S_IWUSR) == 0)

  client.record(event: TelemetryEvent.run)
  #expect(await client.flush())
  #expect(await recorder.count() == 0)
  #expect(!FileManager.default.fileExists(atPath: quotaURL.path))
}

@Test("contended daily quota lock fails closed within a bounded window without hanging")
func dailyQuotaLockContentionFailsClosed() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }

  let lockURL = home.appendingPathComponent(".telemetry_daily_quota.lock")
  let descriptor = Darwin.open(
    lockURL.path, O_CREAT | O_RDWR | O_NOFOLLOW | O_CLOEXEC, S_IRUSR | S_IWUSR)
  try #require(descriptor >= 0)
  try #require(flock(descriptor, LOCK_EX | LOCK_NB) == 0)
  var released = false
  defer {
    if !released {
      _ = flock(descriptor, LOCK_UN)
      _ = close(descriptor)
    }
  }

  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)

  let clock = ContinuousClock()
  let started = clock.now
  client.record(event: TelemetryEvent.run)
  let elapsed = started.duration(to: clock.now)

  #expect(await client.flush())
  #expect(await recorder.count() == 0)
  #expect(elapsed < .seconds(2))

  // Once contention clears, subsequent events are recorded normally.
  _ = flock(descriptor, LOCK_UN)
  _ = close(descriptor)
  released = true

  client.record(event: TelemetryEvent.run)
  #expect(await client.flush())
  #expect(await recorder.count() == 1)
}

@Test("daily quota file uses 0600 permissions atomically and rejects symlinks")
func dailyQuotaFilePermissionsAndSymlinkRejection() async throws {
  let home = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: home) }
  let targetDir = try telemetryTempDirectory()
  defer { try? FileManager.default.removeItem(at: targetDir) }

  let quotaURL = home.appendingPathComponent(".telemetry_daily_quota")
  let recorder = TelemetryRequestRecorder()
  let client = makeTestClient(home: home, recorder: recorder)

  client.record(event: TelemetryEvent.run)
  #expect(await client.flush())
  #expect(await recorder.count() == 1)

  var statInfo = stat()
  #expect(lstat(quotaURL.path, &statInfo) == 0)
  #expect((statInfo.st_mode & S_IFMT) == S_IFREG)
  #expect((statInfo.st_mode & 0o777) == 0o600)

  // A pre-existing file with looser permissions is tightened to 0600 on update.
  try FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: quotaURL.path)
  client.record(event: TelemetryEvent.run)
  #expect(await client.flush())
  #expect(await recorder.count() == 2)
  #expect(lstat(quotaURL.path, &statInfo) == 0)
  #expect((statInfo.st_mode & 0o777) == 0o600)

  // No temporary atomic-write files are left behind.
  let entries = try FileManager.default.contentsOfDirectory(atPath: home.path)
  #expect(entries.allSatisfy { !$0.hasSuffix(".tmp") })

  // Symlink pointing to an existing file fails closed and leaves the target untouched.
  try FileManager.default.removeItem(at: quotaURL)
  let existingTarget = targetDir.appendingPathComponent("quota-target")
  try #"{"day":"2025-12-24","count":0}"#.write(
    to: existingTarget, atomically: true, encoding: .utf8)
  try FileManager.default.createSymbolicLink(at: quotaURL, withDestinationURL: existingTarget)

  client.record(event: TelemetryEvent.run)
  #expect(await client.flush())
  #expect(await recorder.count() == 2)
  #expect(lstat(quotaURL.path, &statInfo) == 0)
  #expect((statInfo.st_mode & S_IFMT) == S_IFLNK)
  #expect(
    try String(contentsOf: existingTarget, encoding: .utf8) == #"{"day":"2025-12-24","count":0}"#)

  // Dangling symlink fails closed without creating its target.
  try FileManager.default.removeItem(at: quotaURL)
  let missingTarget = targetDir.appendingPathComponent("missing-quota-target")
  try FileManager.default.createSymbolicLink(at: quotaURL, withDestinationURL: missingTarget)

  client.record(event: TelemetryEvent.run)
  #expect(await client.flush())
  #expect(await recorder.count() == 2)
  #expect(!FileManager.default.fileExists(atPath: missingTarget.path))
}
