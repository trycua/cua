import CoreGraphics
import CoreText
import Foundation
import ImageIO
import Testing
import UniformTypeIdentifiers

@testable import lume

@MainActor private final class MockRecoveryVNCDriver: RecoveryVNCDriving {
    static let defaultUtilities = VNCTextLocation(
        text: "Utilities",
        normalizedBounds: CGRect(x: 440.0 / 1920.0, y: 20.0 / 1440.0, width: 80.0 / 1920.0, height: 20.0 / 1440.0),
        point: VNCFramebufferPoint(x: 480, y: 30),
        framebufferSize: VNCFramebufferSize(width: 1920, height: 1440))

    static let defaultTerminal = VNCTextLocation(
        text: "Terminal",
        normalizedBounds: CGRect(x: 447.0 / 1920.0, y: 182.0 / 1440.0, width: 80.0 / 1920.0, height: 20.0 / 1440.0),
        point: VNCFramebufferPoint(x: 487, y: 192),
        framebufferSize: VNCFramebufferSize(width: 1920, height: 1440))

    var events: [String] = []
    var receivedSensitiveInput = false
    var usesDirectAccountPrompt = false
    var immediateLocations: [String: VNCTextLocation] = [:]
    var polledLocations: [String: VNCTextLocation] = [
        "Utilities": defaultUtilities,
        "Terminal": defaultTerminal,
    ]
    var failLocationTargets: Swift.Set<String> = []
    var locationQueries: [(target: String, region: CGRect?)] = []

    func waitForListening(deadlineSeconds: Double, heartbeat: () throws -> Void) async throws {
        try heartbeat()
        events.append("listening")
    }

    func waitForFramebuffer(minSize: Int, deadlineSeconds: Double, label: String, heartbeat: () throws -> Void)
        async throws
    {
        try heartbeat()
        events.append("framebuffer:\(label)")
    }

    func waitForText(
        containing expectedPhrases: [String], rejecting failurePhrases: [String], deadlineSeconds: Double,
        label: String, heartbeat: () throws -> Void
    ) async throws -> String {
        try heartbeat()
        let text: String
        if label == "csrutil prompt" {
            text = usesDirectAccountPrompt ? expectedPhrases.last ?? "" : "[y/n]"
        } else {
            text = expectedPhrases.first ?? ""
        }
        events.append("text:\(text)")
        return text
    }

    func locateText(matching target: String, in normalizedTopLeftRegion: CGRect?) throws -> VNCTextLocation? {
        events.append("locate:\(target)")
        locationQueries.append((target, normalizedTopLeftRegion))
        return immediateLocations[target]
    }

    func waitForTextLocation(
        matching target: String, in normalizedTopLeftRegion: CGRect?, deadlineSeconds: Double,
        label: String, heartbeat: () throws -> Void
    ) async throws -> VNCTextLocation {
        try heartbeat()
        events.append("wait-location:\(target)")
        locationQueries.append((target, normalizedTopLeftRegion))
        if failLocationTargets.contains(target) {
            throw VNCDriverError.timeout("Framebuffer for '\(label)' did not contain '\(target)'")
        }
        guard let location = polledLocations[target] else {
            throw VNCDriverError.timeout("Missing mock location for '\(target)'")
        }
        return location
    }

    func type(_ text: String) throws { events.append("type:\(text)") }

    func typeSensitive(_ text: String) throws {
        receivedSensitiveInput = !text.isEmpty
        events.append("sensitive-input")
    }

    func key(_ name: String) throws { events.append("key:\(name)") }

    func click(x: Int, y: Int) throws { events.append("click:\(x),\(y)") }

    func snapshot(_ tag: String) throws { events.append("snapshot:\(tag)") }
}

@Test("sip validates VM state and target status") func sipValidation() throws {
    let stoppedMac = vmDetails(os: "macOS", status: "stopped")
    try Sip.validateInitialState(stoppedMac, expectedName: "test-vm")
    #expect(Sip.statusMatches("System Integrity Protection status: disabled.", expected: .off))
    #expect(Sip.statusMatches("System Integrity Protection status: enabled.", expected: .on))
    #expect(!Sip.statusMatches("System Integrity Protection status: enabled.", expected: .off))
    let customized = """
        System Integrity Protection status: enabled (Custom Configuration).
        Filesystem Protections: disabled
        Debugging Restrictions: enabled
        """
    #expect(!Sip.statusMatches(customized, expected: .off))
    #expect(!Sip.statusMatches(customized, expected: .on))

    #expect(throws: SipError.self) {
        try Sip.validateInitialState(vmDetails(os: "linux", status: "stopped"), expectedName: "test-vm")
    }
    #expect(throws: SipError.self) {
        try Sip.validateInitialState(vmDetails(os: "macOS", status: "running"), expectedName: "test-vm")
    }
    #expect(throws: SipError.self) { try Sip.requireVNCExecutable(nil) }
    #expect(throws: SipError.self) { try Sip.validateVNCPasswordCharacters("Uppercase") }

    let vncPasswords = Swift.Set<String>((0..<8).map { _ in Sip.makeVNCPassword() })
    #expect(vncPasswords.allSatisfy { $0.utf8.count == 8 })
    #expect(vncPasswords.count > 1)
}

@MainActor @Test("recovery automation enters the requested csrutil command and verifies its result")
func sipRecoveryAutomation() async throws {
    for state in [Sip.State.off, .on] {
        let driver = MockRecoveryVNCDriver()
        driver.usesDirectAccountPrompt = state == .on
        var heartbeats = 0
        let automator = SipRecoveryAutomator(sleeper: { _ in })

        try await automator.perform(
            driver: driver, state: state, adminUser: "lume", adminPassword: "secret", heartbeat: { heartbeats += 1 },
            timeout: { limit, _ in limit })

        let verb = state == .off ? "disable" : "enable"
        let result = state == .off ? "off" : "on"
        #expect(driver.events.contains("type:csrutil \(verb)"))
        let expectedPrompt = state == .off ? "text:enter password for user lume:" : "text:password"
        #expect(driver.events.contains(expectedPrompt))
        #expect(driver.events.contains("key:y") == (state == .off))
        #expect(driver.events.contains("text:system integrity protection is \(result)."))
        #expect(driver.events.contains("sensitive-input"))
        #expect(driver.receivedSensitiveInput)
        #expect(driver.events.contains("click:480,30"))
        #expect(driver.events.contains("click:487,192"))
        #expect(!driver.events.contains("click:243,14"))
        #expect(!driver.events.contains("key:down"))
        #expect(driver.events.contains("snapshot:02-recoveryOS-menu"))
        #expect(driver.events.contains("snapshot:03-utilities-menu"))
        #expect(driver.events.suffix(3).contains("type:sync; shutdown -h now"))
        #expect(heartbeats > 0)

        let expectedDropdown = VNCOCRGeometry.dropdownRegion(
            below: MockRecoveryVNCDriver.defaultUtilities.normalizedBounds)
        #expect(
            driver.locationQueries.contains { $0.target == "Utilities" && $0.region == VNCOCRGeometry.menuBarRegion })
        #expect(driver.locationQueries.contains { $0.target == "Terminal" && $0.region == expectedDropdown })
    }
}

@MainActor @Test("sensitive VNC input is sent on stdin and never in argv") func vncSensitiveInputUsesStdin() throws {
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(
        "lume-sip-vnc-test-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: directory) }

    let executable = directory.appendingPathComponent("vncdo")
    let argumentsLog = directory.appendingPathComponent("arguments")
    let stdinLog = directory.appendingPathComponent("stdin")
    let script = """
        #!/bin/sh
        printf '%s\\n' "$@" > '\(argumentsLog.path)'
        head -c 262144 /dev/zero
        cat > '\(stdinLog.path)'
        """
    try script.write(to: executable, atomically: true, encoding: .utf8)
    try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: executable.path)

    let secret = "sentinel-secret"
    let driver = VNCDriver(
        vncdo: executable.path, host: "127.0.0.1", port: 5999, password: "transient-vnc-password", screenshotDir: nil)
    try driver.typeSensitive(secret)

    let arguments = try String(contentsOf: argumentsLog, encoding: .utf8)
    let standardInput = try String(contentsOf: stdinLog, encoding: .utf8)
    #expect(!arguments.contains(secret))
    #expect(arguments.contains("typefile\n-"))
    #expect(standardInput == secret)
}

@MainActor @Test("lume child output cannot fill an undrained pipe") func sipChildProcessHandlesLargeOutput()
    async throws
{
    let child = try SipChildProcess(
        executable: "/bin/sh", arguments: ["-c", "yes output | head -c 262144"], label: "large-output-test")
    defer { child.cleanup() }

    try child.start()
    for _ in 0..<100 where child.isRunning { try await Task.sleep(for: .milliseconds(20)) }
    if child.isRunning { await child.terminateAndWait() }

    #expect(!child.isRunning)
    #expect(child.terminationStatus == 0)
    #expect(!child.outputTail(redacting: []).isEmpty)
}

@MainActor @Test("recovery automation skips language-chooser Enter when Utilities is already visible")
func sipRecoverySkipsLanguageEnterWhenMenuVisible() async throws {
    let driver = MockRecoveryVNCDriver()
    let utilities = VNCTextLocation(
        text: "Utilities",
        normalizedBounds: CGRect(x: 220.0 / 1024.0, y: 8.0 / 768.0, width: 50.0 / 1024.0, height: 12.0 / 768.0),
        point: VNCFramebufferPoint(x: 245, y: 14),
        framebufferSize: VNCFramebufferSize(width: 1024, height: 768))
    driver.immediateLocations["Utilities"] = utilities
    let automator = SipRecoveryAutomator(sleeper: { _ in })

    try await automator.perform(
        driver: driver, state: .off, adminUser: "lume", adminPassword: "secret", heartbeat: {},
        timeout: { limit, _ in limit })

    let languageIndex = try #require(driver.events.firstIndex(of: "framebuffer:language"))
    let clickIndex = try #require(driver.events.firstIndex(of: "click:245,14"))
    let between = driver.events[(languageIndex + 1)..<clickIndex]
    #expect(!between.contains("key:enter"))
    #expect(!between.contains("wait-location:Utilities"))
    #expect(driver.events.contains("click:487,192"))
}

@MainActor @Test("recovery automation snapshots and aborts cleanly when Utilities or Terminal is missing")
func sipRecoveryAbortsOnMissingMenuText() async {
    let missingUtilities = MockRecoveryVNCDriver()
    missingUtilities.failLocationTargets = ["Utilities"]
    let automator = SipRecoveryAutomator(sleeper: { _ in })

    await #expect(throws: VNCDriverError.self) {
        try await automator.perform(
            driver: missingUtilities, state: .off, adminUser: "lume", adminPassword: "secret", heartbeat: {},
            timeout: { limit, _ in limit })
    }
    #expect(missingUtilities.events.contains("snapshot:02-recoveryOS-menu"))
    #expect(missingUtilities.events.allSatisfy { !$0.hasPrefix("click:") })

    let missingTerminal = MockRecoveryVNCDriver()
    missingTerminal.failLocationTargets = ["Terminal"]

    await #expect(throws: VNCDriverError.self) {
        try await automator.perform(
            driver: missingTerminal, state: .off, adminUser: "lume", adminPassword: "secret", heartbeat: {},
            timeout: { limit, _ in limit })
    }
    #expect(missingTerminal.events.filter { $0.hasPrefix("click:") } == ["click:480,30"])
    #expect(missingTerminal.events.contains("snapshot:03-utilities-menu"))
    #expect(!missingTerminal.events.contains("key:down"))
}

@Test("Vision OCR geometry flips bottom-left bounds into clamped VNC pixel coordinates")
func ocrGeometryCoordinateConversion() {
    let topLeft = VNCOCRGeometry.normalizedTopLeftRect(fromVisionRect: CGRect(x: 0.0, y: 0.9, width: 0.1, height: 0.1))
    #expect(abs(topLeft.minX - 0.0) < 1e-9)
    #expect(abs(topLeft.minY - 0.0) < 1e-9)
    #expect(abs(topLeft.width - 0.1) < 1e-9)
    #expect(abs(topLeft.height - 0.1) < 1e-9)

    let bottomRight = VNCOCRGeometry.normalizedTopLeftRect(
        fromVisionRect: CGRect(x: 0.9, y: 0.0, width: 0.1, height: 0.1))
    #expect(abs(bottomRight.minX - 0.9) < 1e-9)
    #expect(abs(bottomRight.minY - 0.9) < 1e-9)

    // macOS 27 HiDPI 1920x1440 framebuffer: Utilities at top-left pixels x=440..520, y=20..40.
    let hiDPIVision = CGRect(
        x: 440.0 / 1920.0,
        y: (1440.0 - 40.0) / 1440.0,
        width: 80.0 / 1920.0,
        height: 20.0 / 1440.0)
    let hiDPITopLeft = VNCOCRGeometry.normalizedTopLeftRect(fromVisionRect: hiDPIVision)
    #expect(
        VNCOCRGeometry.centerPoint(in: hiDPITopLeft, framebufferSize: VNCFramebufferSize(width: 1920, height: 1440))
            == VNCFramebufferPoint(x: 480, y: 30))

    // Standard 1024x768 framebuffer: Utilities at top-left pixels x=218..268, y=6..22.
    let standardVision = CGRect(
        x: 218.0 / 1024.0,
        y: (768.0 - 22.0) / 768.0,
        width: 50.0 / 1024.0,
        height: 16.0 / 768.0)
    let standardTopLeft = VNCOCRGeometry.normalizedTopLeftRect(fromVisionRect: standardVision)
    #expect(
        VNCOCRGeometry.centerPoint(in: standardTopLeft, framebufferSize: VNCFramebufferSize(width: 1024, height: 768))
            == VNCFramebufferPoint(x: 243, y: 14))

    // Clamping outside [0, 1] and right/bottom pixel edge.
    let overflow = VNCOCRGeometry.normalizedTopLeftRect(
        fromVisionRect: CGRect(x: -0.05, y: -0.05, width: 0.1, height: 0.1))
    #expect(abs(overflow.minX - 0.0) < 1e-9)
    #expect(abs(overflow.maxY - 1.0) < 1e-9)

    let edge = VNCOCRGeometry.centerPoint(
        in: CGRect(x: 1.0, y: 1.0, width: 0.0, height: 0.0),
        framebufferSize: VNCFramebufferSize(width: 1920, height: 1440))
    #expect(edge == VNCFramebufferPoint(x: 1919, y: 1439))
    #expect(
        VNCOCRGeometry.centerPoint(
            in: CGRect(x: 0.5, y: 0.5, width: 0.1, height: 0.1),
            framebufferSize: VNCFramebufferSize(width: 0, height: 768)) == nil)
}

@Test("Vision OCR word matching respects whole-word boundaries and ignores case")
func ocrGeometryWordRanges() {
    let menuLine = "Recovery  File  Edit  Utilities  Window"
    let ranges = VNCOCRGeometry.wordRanges(of: "utilities", in: menuLine)
    #expect(ranges.map { String(menuLine[$0]) } == ["Utilities"])

    let shortcutLine = "Terminal ⇧⌘T"
    #expect(VNCOCRGeometry.wordRanges(of: "Terminal", in: shortcutLine).map { String(shortcutLine[$0]) } == ["Terminal"])
    #expect(VNCOCRGeometry.wordRanges(of: "Terminal", in: "Terminal...").count == 1)
    #expect(VNCOCRGeometry.wordRanges(of: "Utilities", in: "DiskUtilities").isEmpty)
    #expect(VNCOCRGeometry.wordRanges(of: "Utilities", in: "Utilities2").isEmpty)
    #expect(VNCOCRGeometry.wordRanges(of: "Terminal", in: "Terminals SubTerminal").isEmpty)
    #expect(VNCOCRGeometry.wordRanges(of: "   ", in: menuLine).isEmpty)
}

@Test("Vision OCR region filtering isolates menu bar and dropdown matches")
func ocrGeometryRegionFiltering() throws {
    let size = VNCFramebufferSize(width: 1920, height: 1440)
    let menuBarUtilities = RecognizedTextMatch(
        text: "Utilities",
        line: "Recovery File Edit Utilities Window",
        normalizedBounds: CGRect(x: 0.229, y: 0.014, width: 0.042, height: 0.014))
    let bodyUtilities = RecognizedTextMatch(
        text: "Utilities",
        line: "Utilities",
        normalizedBounds: CGRect(x: 0.45, y: 0.25, width: 0.1, height: 0.03))

    // Even though body text is an exact standalone line, menuBarRegion excludes it.
    let pickedMenu = try #require(
        VNCOCRGeometry.selectBestMatch(
            from: [bodyUtilities, menuBarUtilities], in: VNCOCRGeometry.menuBarRegion, framebufferSize: size))
    #expect(pickedMenu.point == VNCFramebufferPoint(x: 480, y: 30))
    #expect(
        VNCOCRGeometry.selectBestMatch(
            from: [bodyUtilities], in: VNCOCRGeometry.menuBarRegion, framebufferSize: size) == nil)

    let dropdown = VNCOCRGeometry.dropdownRegion(below: menuBarUtilities.normalizedBounds)
    let menuBarStray = RecognizedTextMatch(
        text: "Terminal",
        line: "Terminal",
        normalizedBounds: CGRect(x: 0.24, y: 0.014, width: 0.04, height: 0.012))
    let farRightStray = RecognizedTextMatch(
        text: "Terminal",
        line: "Terminal",
        normalizedBounds: CGRect(x: 0.85, y: 0.13, width: 0.04, height: 0.014))
    let farBottomStray = RecognizedTextMatch(
        text: "Terminal",
        line: "Terminal",
        normalizedBounds: CGRect(x: 0.25, y: 0.85, width: 0.04, height: 0.014))
    let dropdownItem = RecognizedTextMatch(
        text: "Terminal",
        line: "Terminal ⇧⌘T",
        normalizedBounds: CGRect(x: 447.0 / 1920.0, y: 182.0 / 1440.0, width: 80.0 / 1920.0, height: 20.0 / 1440.0))

    let pickedTerminal = try #require(
        VNCOCRGeometry.selectBestMatch(
            from: [menuBarStray, farRightStray, farBottomStray, dropdownItem], in: dropdown, framebufferSize: size))
    #expect(pickedTerminal.point == VNCFramebufferPoint(x: 487, y: 192))

    // Exact line wins over longer line inside the same region.
    let longerDropdownItem = RecognizedTextMatch(
        text: "Terminal",
        line: "Open Terminal Window",
        normalizedBounds: CGRect(x: 0.25, y: 0.08, width: 0.04, height: 0.014))
    let exactDropdownItem = RecognizedTextMatch(
        text: "Terminal",
        line: "Terminal",
        normalizedBounds: CGRect(x: 0.25, y: 0.14, width: 0.04, height: 0.014))
    let preferred = try #require(
        VNCOCRGeometry.selectBestMatch(
            from: [longerDropdownItem, exactDropdownItem], in: dropdown, framebufferSize: size))
    #expect(preferred.normalizedBounds == exactDropdownItem.normalizedBounds)
}

@MainActor @Test("Vision OCR locates Utilities in a 1920x1440 menu bar and Terminal in its dropdown")
func visionOCRLocatesRecoveryMenuItems() async throws {
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(
        "lume-sip-ocr-test-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: directory) }

    // 1920x1440 image mirroring macOS 27 Recovery's HiDPI framebuffer.
    let menuPNG = directory.appendingPathComponent("menu.png")
    let drawnUtilities = try renderTextImage(
        width: 1920,
        height: 1440,
        items: [
            RenderedText(text: "Recovery   File   Edit   Utilities   Window", topLeftX: 48, topLeftY: 16, fontSize: 28),
            RenderedText(text: "macOS Utilities", topLeftX: 760, topLeftY: 420, fontSize: 40),
        ],
        targetSubstring: "Utilities",
        targetItemIndex: 0,
        to: menuPNG)

    let menuResult = try VNCDriver.recognizeTextLocation(
        matching: "Utilities", in: VNCOCRGeometry.menuBarRegion, at: menuPNG.path)
    let utilities = try #require(menuResult.location)
    #expect(utilities.framebufferSize == VNCFramebufferSize(width: 1920, height: 1440))
    #expect(abs(utilities.point.x - Int(drawnUtilities.midX.rounded())) <= 24)
    #expect(abs(utilities.point.y - Int(drawnUtilities.midY.rounded())) <= 18)

    // Dropdown menu below Utilities on 1024x768, with a stray "Terminal" at bottom-right.
    let dropdownPNG = directory.appendingPathComponent("dropdown.png")
    let drawnTerminal = try renderTextImage(
        width: 1024,
        height: 768,
        items: [
            RenderedText(text: "Recovery   File   Edit   Utilities   Window", topLeftX: 28, topLeftY: 8, fontSize: 16),
            RenderedText(text: "Startup Security Utility", topLeftX: 215, topLeftY: 48, fontSize: 16),
            RenderedText(text: "Terminal", topLeftX: 215, topLeftY: 96, fontSize: 16),
            RenderedText(text: "Terminal", topLeftX: 820, topLeftY: 640, fontSize: 18),
        ],
        targetSubstring: "Terminal",
        targetItemIndex: 2,
        to: dropdownPNG)

    let smallUtilities = try #require(
        try VNCDriver.recognizeTextLocation(
            matching: "Utilities", in: VNCOCRGeometry.menuBarRegion, at: dropdownPNG.path
        ).location)
    let terminal = try #require(
        try VNCDriver.recognizeTextLocation(
            matching: "Terminal", in: VNCOCRGeometry.dropdownRegion(below: smallUtilities.normalizedBounds),
            at: dropdownPNG.path
        ).location)
    #expect(abs(terminal.point.x - Int(drawnTerminal.midX.rounded())) <= 20)
    #expect(abs(terminal.point.y - Int(drawnTerminal.midY.rounded())) <= 14)

    // End-to-end waitForTextLocation timeout reports visible non-English OCR text.
    let germanPNG = directory.appendingPathComponent("german.png")
    _ = try renderTextImage(
        width: 1024,
        height: 768,
        items: [
            RenderedText(
                text: "Wiederherstellung   Ablage   Bearbeiten   Dienstprogramme", topLeftX: 28, topLeftY: 8, fontSize: 16)
        ],
        targetSubstring: "Dienstprogramme",
        targetItemIndex: 0,
        to: germanPNG)

    let fakeVncdo = directory.appendingPathComponent("vncdo")
    let script = """
        #!/bin/sh
        while [ "$#" -gt 0 ]; do
            if [ "$1" = "capture" ]; then
                cp '\(germanPNG.path)' "$2"
                exit 0
            fi
            shift
        done
        exit 0
        """
    try script.write(to: fakeVncdo, atomically: true, encoding: .utf8)
    try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fakeVncdo.path)

    let driver = VNCDriver(
        vncdo: fakeVncdo.path, host: "127.0.0.1", port: 5999, password: "pw", screenshotDir: nil)
    do {
        _ = try await driver.waitForTextLocation(
            matching: "Utilities", in: VNCOCRGeometry.menuBarRegion, deadlineSeconds: 0.2, label: "Utilities menu")
        Issue.record("Expected timeout when menu bar is not in English")
    } catch let error as VNCDriverError {
        let message = error.description.lowercased()
        #expect(message.contains("utilities"))
        #expect(message.contains("dienstprogramme"))
    }
}

@Test("recovery language parsing, classification, and shell escaping handle edge cases")
func sipRecoveryLanguageHelpers() {
    #expect(SipRecoveryLanguage.parseReadResult(SSHResult(exitCode: 0, output: "prev-lang:kbd\ten:0\n")) == .value("en:0"))
    #expect(
        SipRecoveryLanguage.parseReadResult(SSHResult(exitCode: 0, output: "prev-lang:kbd\tde-DE:3%00\r\n"))
            == .value("de-DE:3%00"))
    #expect(SipRecoveryLanguage.parseReadResult(SSHResult(exitCode: 0, output: "prev-lang:kbd\t\n")) == .value(""))
    #expect(SipRecoveryLanguage.parseReadResult(SSHResult(exitCode: 0, output: "unexpected\n")) == nil)
    #expect(
        SipRecoveryLanguage.parseReadResult(
            SSHResult(
                exitCode: 1,
                output: "nvram: Error getting variable - 'prev-lang:kbd': (iokit/common) data was not found\n"))
            == .unset)
    #expect(SipRecoveryLanguage.parseReadResult(SSHResult(exitCode: 1, output: "permission denied\n")) == nil)

    for english in ["en:0", "en-US:0", "en_US:0", "en-GB:2", "en-AU:15", "en-CA:29", "en:252", "en-US:252", "en-US:0%00", "EN-us:0%00%00"] {
        #expect(SipRecoveryLanguage.isEnglishQWERTY(english), "Expected \(english) to be accepted as English QWERTY")
    }
    for nonEnglish in ["de-DE:3", "de:0", "fr:1", "en-DE:3", "en-US:19", "en-US", "en-US:", "english:0", "", "en-US:0:extra"] {
        #expect(!SipRecoveryLanguage.isEnglishQWERTY(nonEnglish), "Expected \(nonEnglish) to require override")
    }

    let setCmd = SipRecoveryLanguage.setCommand(value: "de'$(id)", password: "pa'ss")
    #expect(
        setCmd
            == "printf '%s\\n' 'pa'\\''ss' | /usr/bin/sudo -S -p '' /usr/sbin/nvram 'prev-lang:kbd=de'\\''$(id)'")
    #expect(
        SipRecoveryLanguage.deleteCommand(password: "lume")
            == "printf '%s\\n' 'lume' | /usr/bin/sudo -S -p '' /usr/sbin/nvram -d 'prev-lang:kbd'")
    #expect(
        SipRecoveryLanguage.syncCommand(password: "lume")
            == "printf '%s\\n' 'lume' | /usr/bin/sudo -S -p '' /usr/sbin/nvram -s")
    #expect(RecoveryLanguageState.unset.manualRestoreHint == "sudo /usr/sbin/nvram -d prev-lang:kbd && sudo /usr/sbin/nvram -s")
    #expect(
        RecoveryLanguageState.value("de-DE:3").manualRestoreHint
            == "sudo /usr/sbin/nvram 'prev-lang:kbd=de-DE:3' && sudo /usr/sbin/nvram -s")
}

@MainActor @Test("recovery language manager sets, syncs, and restores guest prev-lang:kbd safely")
func sipRecoveryLanguageLifecycle() async throws {
    let passthroughTimeout: SipRecoveryAutomator.Timeout = { limit, _ in limit }

    // 1. Already English QWERTY: no writes.
    var commands: [String] = []
    let skipped = try await SipRecoveryLanguage.ensureEnglish(password: "lume", timeout: passthroughTimeout) { cmd, _ in
        commands.append(cmd)
        return SSHResult(exitCode: 0, output: "prev-lang:kbd\ten:0\n")
    }
    #expect(skipped == nil)
    #expect(commands == [SipRecoveryLanguage.readCommand])

    // 2. Unset -> set en-US:0 + sync -> restore deletes + syncs.
    commands = []
    let savedUnset = try await SipRecoveryLanguage.ensureEnglish(password: "lume", timeout: passthroughTimeout) {
        cmd, _ in
        commands.append(cmd)
        if commands.count == 1 {
            return SSHResult(exitCode: 1, output: "nvram: Error getting variable - 'prev-lang:kbd': (iokit/common) data was not found")
        }
        return SSHResult(exitCode: 0, output: "")
    }
    #expect(savedUnset == .unset)
    #expect(
        commands == [
            SipRecoveryLanguage.readCommand,
            SipRecoveryLanguage.setCommand(value: "en-US:0", password: "lume"),
            SipRecoveryLanguage.syncCommand(password: "lume"),
        ])

    commands = []
    await SipRecoveryLanguage.restore(.unset, password: "lume", timeout: passthroughTimeout) { cmd, _ in
        commands.append(cmd)
        return SSHResult(exitCode: 0, output: "")
    }
    #expect(
        commands == [
            SipRecoveryLanguage.deleteCommand(password: "lume"),
            SipRecoveryLanguage.syncCommand(password: "lume"),
        ])

    // 3. Non-English -> set en-US:0 + sync -> restore original value + sync.
    commands = []
    let savedGerman = try await SipRecoveryLanguage.ensureEnglish(password: "lume", timeout: passthroughTimeout) {
        cmd, _ in
        commands.append(cmd)
        if commands.count == 1 { return SSHResult(exitCode: 0, output: "prev-lang:kbd\tde-DE:3\n") }
        return SSHResult(exitCode: 0, output: "")
    }
    #expect(savedGerman == .value("de-DE:3"))

    commands = []
    await SipRecoveryLanguage.restore(.value("de-DE:3"), password: "lume", timeout: passthroughTimeout) { cmd, _ in
        commands.append(cmd)
        return SSHResult(exitCode: 0, output: "")
    }
    #expect(
        commands == [
            SipRecoveryLanguage.setCommand(value: "de-DE:3", password: "lume"),
            SipRecoveryLanguage.syncCommand(password: "lume"),
        ])

    // 4. Unreadable response never overwrites.
    commands = []
    let unreadable = try await SipRecoveryLanguage.ensureEnglish(password: "lume", timeout: passthroughTimeout) {
        cmd, _ in
        commands.append(cmd)
        return SSHResult(exitCode: 1, output: "permission denied")
    }
    #expect(unreadable == nil)
    #expect(commands.count == 1)

    // 5. Write failure returns nil and skips sync.
    commands = []
    let writeFailed = try await SipRecoveryLanguage.ensureEnglish(password: "lume", timeout: passthroughTimeout) {
        cmd, _ in
        commands.append(cmd)
        if commands.count == 1 { return SSHResult(exitCode: 0, output: "prev-lang:kbd\tde-DE:3\n") }
        return SSHResult(exitCode: 1, output: "sudo failed")
    }
    #expect(writeFailed == nil)
    #expect(commands.count == 2)

    // 6. Sync failure after a successful write still returns the previous state for restoration.
    commands = []
    let syncFailed = try await SipRecoveryLanguage.ensureEnglish(password: "lume", timeout: passthroughTimeout) {
        cmd, _ in
        commands.append(cmd)
        switch commands.count {
        case 1: return SSHResult(exitCode: 0, output: "prev-lang:kbd\tfr:1\n")
        case 2: return SSHResult(exitCode: 0, output: "")
        default: return SSHResult(exitCode: 1, output: "sync error")
        }
    }
    #expect(syncFailed == .value("fr:1"))

    // 7. Restore failure is best-effort and skips sync when the write itself fails.
    commands = []
    await SipRecoveryLanguage.restore(.value("de-DE:3"), password: "lume", timeout: passthroughTimeout) { cmd, _ in
        commands.append(cmd)
        return SSHResult(exitCode: 1, output: "sudo failed")
    }
    #expect(commands.count == 1)

    // 8. Overall deadline expiration propagates out of ensureEnglish.
    await #expect(throws: SipError.self) {
        _ = try await SipRecoveryLanguage.ensureEnglish(
            password: "lume",
            timeout: { _, op in throw SipError.timedOut(op) },
            run: { _, _ in SSHResult(exitCode: 0, output: "") })
    }
}

private struct RenderedText {
    let text: String
    let topLeftX: CGFloat
    let topLeftY: CGFloat
    let fontSize: CGFloat
}

/// Renders dark text onto a white PNG using CoreText and returns the approximate
/// top-left pixel bounding box of `targetSubstring` inside `items[targetItemIndex]`.
private func renderTextImage(
    width: Int,
    height: Int,
    items: [RenderedText],
    targetSubstring: String,
    targetItemIndex: Int,
    to url: URL
) throws -> CGRect {
    let colorSpace = CGColorSpaceCreateDeviceRGB()
    let context = try #require(
        CGContext(
            data: nil,
            width: width,
            height: height,
            bitsPerComponent: 8,
            bytesPerRow: width * 4,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue))
    context.setFillColor(CGColor(red: 1, green: 1, blue: 1, alpha: 1))
    context.fill(CGRect(x: 0, y: 0, width: width, height: height))

    var targetRect = CGRect.zero
    let black = CGColor(red: 0, green: 0, blue: 0, alpha: 1)

    for (index, item) in items.enumerated() {
        let font = CTFontCreateWithName("HelveticaNeue" as CFString, item.fontSize, nil)
        let attributes: [CFString: Any] = [
            kCTFontAttributeName: font,
            kCTForegroundColorAttributeName: black,
        ]
        let attributed = CFAttributedStringCreate(nil, item.text as CFString, attributes as CFDictionary)!
        let line = CTLineCreateWithAttributedString(attributed)
        var ascent: CGFloat = 0
        var descent: CGFloat = 0
        var leading: CGFloat = 0
        _ = CTLineGetTypographicBounds(line, &ascent, &descent, &leading)

        // CoreGraphics uses a bottom-left origin; place the top of ascent at topLeftY.
        let baselineY = CGFloat(height) - item.topLeftY - ascent
        context.textMatrix = .identity
        context.textPosition = CGPoint(x: item.topLeftX, y: baselineY)
        CTLineDraw(line, context)

        if index == targetItemIndex {
            let nsText = item.text as NSString
            let range = nsText.range(of: targetSubstring)
            let startOffset = CTLineGetOffsetForStringIndex(line, range.location, nil)
            let endOffset = CTLineGetOffsetForStringIndex(line, range.location + range.length, nil)
            targetRect = CGRect(
                x: item.topLeftX + startOffset,
                y: item.topLeftY,
                width: endOffset - startOffset,
                height: ascent + descent)
        }
    }

    let image = try #require(context.makeImage())
    let destination = try #require(
        CGImageDestinationCreateWithURL(url as CFURL, UTType.png.identifier as CFString, 1, nil))
    CGImageDestinationAddImage(destination, image, nil)
    #expect(CGImageDestinationFinalize(destination))
    return targetRect
}

private func vmDetails(os: String, status: String) -> VMDetails {
    VMDetails(
        name: "test-vm", os: os, cpuCount: 4, memorySize: 8 * 1024 * 1024 * 1024,
        diskSize: DiskSize(allocated: 1, total: 2), display: "1024x768", status: status, vncUrl: nil, ipAddress: nil,
        locationName: "home")
}
