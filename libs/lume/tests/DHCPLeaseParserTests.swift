import Foundation
import Testing

@testable import lume

struct DHCPLeaseParserTests {
    @Test func processOutputReturnsCompletedCommandOutput() {
        let output = DHCPLeaseParser.processOutput(
            executableURL: URL(fileURLWithPath: "/bin/echo"),
            arguments: ["reachable"],
            timeout: 1)

        #expect(output == "reachable\n")
    }

    @Test func processOutputReturnsWhenCommandStalls() {
        let startedAt = Date()
        let output = DHCPLeaseParser.processOutput(
            executableURL: URL(fileURLWithPath: "/bin/sleep"),
            arguments: ["10"],
            timeout: 0.05)

        #expect(output == nil)
        #expect(Date().timeIntervalSince(startedAt) < 1)
    }

    @Test("Output larger than a pipe holds is drained, not a deadlock")
    func processOutputDrainsLargeOutput() {
        let output = DHCPLeaseParser.processOutput(
            executableURL: URL(fileURLWithPath: "/bin/sh"),
            arguments: ["-c", "head -c 1000000 /dev/zero | tr '\\000' x; head -c 1000000 /dev/zero >&2"],
            timeout: 10)
        #expect(output?.utf8.count == 1_000_000)
    }

    @Test("Endless output is given up at the limit")
    func processOutputIsBounded() {
        let startedAt = Date()
        let output = DHCPLeaseParser.processOutput(
            executableURL: URL(fileURLWithPath: "/usr/bin/yes"),
            arguments: [], timeout: 30, maxOutputBytes: 1 << 20)
        #expect(output == nil)
        #expect(Date().timeIntervalSince(startedAt) < 10)
    }

    // MARK: - ARP table

    @Test("a bridged VM is found by its MAC address, whose leading zeros arp drops", arguments: [
        ("0a:0b:fd:9d:8b:08", "192.168.14.18"),
        ("0A:0B:FD:9D:8B:08", "192.168.14.18"),
        ("be:bd:fd:9d:8b:38", "192.168.14.19"),
        ("1a:0b:fd:9d:8b:08", nil),
        ("0a:0b:fd:9d:8b:80", nil),
    ])
    func arpAddress(mac: String, expected: String?) {
        let output = """
            ? (192.168.14.17) at (incomplete) on en0 ifscope [ethernet]
            ? (192.168.14.18) at a:b:fd:9d:8b:8 on en0 ifscope [ethernet]
            ? (192.168.14.19) at be:bd:fd:9d:8b:38 on en0 ifscope [ethernet]
            """
        #expect(DHCPLeaseParser.arpAddress(in: output, forMAC: mac) == expected)
    }

    // MARK: - Leases

    private static let now = Date(timeIntervalSince1970: 0x6900_0000)

    private func lease(_ ip: String, mac: String = "1,be:bd:fd:9d:8b:8", expires: String) -> String {
        "{\n\tname=vm\n\tip_address=\(ip)\n\thw_address=\(mac)\n\tidentifier=\(mac)\n\tlease=\(expires)\n}\n"
    }

    private func address(_ contents: String, mac: String = "be:bd:fd:9d:8b:08") -> String? {
        DHCPLeaseParser.leasedAddress(in: contents, forMAC: mac, now: Self.now)
    }

    @Test("An expired lease is not returned")
    func expiredLease() {
        #expect(address(lease("192.168.64.2", expires: "0x68ffffff")) == nil)
        #expect(address(lease("192.168.64.2", expires: "0x69000000")) == nil)
        #expect(address(lease("192.168.64.2", expires: "0x69000001")) == "192.168.64.2")
    }

    @Test("The newest valid lease wins wherever it is in the file")
    func newestLease() {
        let old = lease("192.168.64.2", expires: "0x68000001")
        let current = lease("192.168.64.3", expires: "0x69000101")
        let newest = lease("192.168.64.4", expires: "0x69000201")
        let other = lease("192.168.64.5", mac: "1,aa:bb:cc:dd:ee:ff", expires: "0x69000301")
        #expect(address(old + current + newest + other) == "192.168.64.4")
        #expect(address(other + newest + current + old) == "192.168.64.4")
    }

    @Test("A lease time that ends in zeros is read in full")
    func trailingZeros() {
        #expect(address(lease("192.168.64.2", expires: "0x69100000")) == "192.168.64.2")
    }

    @Test("MAC addresses match whatever their case and leading zeros")
    func macNormalization() {
        let contents = lease("192.168.64.2", expires: "0x69000001")
        #expect(address(contents, mac: "BE:BD:FD:9D:8B:08") == "192.168.64.2")
        #expect(address(contents, mac: "be:bd:fd:9d:8b:8") == "192.168.64.2")
    }
}
