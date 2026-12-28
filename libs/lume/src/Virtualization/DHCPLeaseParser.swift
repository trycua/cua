import Foundation

/// Represents a DHCP lease entry from the system's DHCP lease file
private struct DHCPLease {
    let macAddress: String
    let ipAddress: String
    let expirationDate: Date
    
    /// Creates a lease entry from raw DHCP lease file key-value pairs
    /// - Parameter dict: Dictionary containing the raw lease data
    /// - Returns: A DHCPLease instance if the data is valid, nil otherwise
    static func from(_ dict: [String: String]) -> DHCPLease? {
        guard let hwAddress = dict["hw_address"],
              let ipAddress = dict["ip_address"],
              let lease = dict["lease"] else {
            return nil
        }
        
        // Parse MAC address from hw_address field (format can be "1,xx:xx:xx:xx:xx:xx" or "ff,...")
        let hwParts = hwAddress.split(separator: ",")
        guard hwParts.count >= 2 else { return nil }
        
        // Get the MAC part after the prefix and normalize it
        let rawMacAddress = String(hwParts[1]).trimmingCharacters(in: .whitespaces)
        
        let normalizedMacAddress = DHCPLeaseParser.normalizedMAC(rawMacAddress)
        
        // Convert hex timestamp to Date. Only the prefix goes: a trailing zero
        // is part of the number.
        let timestampHex = lease.lowercased().hasPrefix("0x") ? String(lease.dropFirst(2)) : lease
        guard let timestamp = UInt64(timestampHex, radix: 16) else { return nil }
        let expirationDate = Date(timeIntervalSince1970: TimeInterval(timestamp))
        
        return DHCPLease(
            macAddress: normalizedMacAddress,
            ipAddress: ipAddress,
            expirationDate: expirationDate
        )
    }
    
    /// Whether the lease is still valid at `date`
    func isValid(at date: Date) -> Bool {
        expirationDate > date
    }
}

/// Parses DHCP lease files to retrieve IP addresses for VMs based on their MAC addresses
enum DHCPLeaseParser {
    private static let leasePath = "/var/db/dhcpd_leases"
    private static let arpTimeout: TimeInterval = 2
    
    /// Retrieves the IP address for a given MAC address.
    /// First checks vmnet's DHCP leases (for NAT mode), then falls back to the
    /// system ARP table (for bridged mode where the VM gets its IP from the
    /// physical network's DHCP server).
    /// - Parameter macAddress: The MAC address to look up
    /// - Returns: The IP address if found, nil otherwise
    static func getIPAddress(forMAC macAddress: String) -> String? {
        // Normalize the input MAC address to ensure consistent format
        let normalizedMacAddress = normalizedMAC(macAddress)

        // Check both sources: vmnet DHCP leases (NAT mode) and ARP table (bridged mode)
        let dhcpIP: String? = {
            guard let leaseContents = try? String(contentsOfFile: leasePath, encoding: .utf8) else {
                return nil
            }
            return leasedAddress(in: leaseContents, forMAC: normalizedMacAddress)
        }()
        let arpIP = getIPFromARP(forMAC: normalizedMacAddress)

        // If ARP has an entry, the VM is actively communicating on the physical
        // network (bridged mode). Prefer ARP since DHCP may contain a stale NAT
        // lease from a previous session.
        if let arpIP = arpIP {
            return arpIP
        }

        // No ARP entry means NAT mode (vmnet traffic doesn't appear in host ARP table)
        return dhcpIP
    }

    /// The address of the newest unexpired lease for `macAddress` in the
    /// contents of a lease file. The file keeps old entries, so the first one
    /// for a MAC address may name an address another VM has by now.
    static func leasedAddress(
        in contents: String, forMAC macAddress: String, now: Date = Date()
    ) -> String? {
        let mac = normalizedMAC(macAddress)
        return parseDHCPLeases(contents)
            .filter { $0.macAddress == mac && $0.isValid(at: now) }
            .max { $0.expirationDate < $1.expirationDate }?
            .ipAddress
    }

    /// Lowercase, with two digits in each component (the lease file drops
    /// leading zeros).
    static func normalizedMAC(_ macAddress: String) -> String {
        macAddress.lowercased().split(separator: ":")
            .map { $0.count == 1 ? "0\($0)" : String($0) }
            .joined(separator: ":")
    }

    /// Looks up an IP address in the system ARP table by MAC address.
    /// Used for bridged networking where the VM gets its IP from the physical
    /// network's DHCP server instead of vmnet.
    private static func getIPFromARP(forMAC macAddress: String) -> String? {
        guard
            let output = processOutput(
                executableURL: URL(fileURLWithPath: "/usr/sbin/arp"),
                arguments: ["-an"],
                timeout: arpTimeout)
        else {
            return nil
        }

        return arpAddress(in: output, forMAC: macAddress)
    }

    /// The address `arp -an` output gives for `macAddress`, from lines such as
    /// `? (192.168.14.18) at be:bd:fd:9d:8b:8 on en0 ifscope [ethernet]`.
    /// Like the lease file, `arp` drops leading zeros.
    static func arpAddress(in output: String, forMAC macAddress: String) -> String? {
        let mac = normalizedMAC(macAddress)
        for line in output.split(separator: "\n") {
            let fields = line.split(separator: " ")
            guard fields.count >= 4, fields[2] == "at", normalizedMAC(String(fields[3])) == mac,
                fields[1].hasPrefix("("), fields[1].hasSuffix(")")
            else { continue }
            return String(fields[1].dropFirst().dropLast())
        }
        return nil
    }

    /// Runs a small lookup process without allowing a stalled system utility to
    /// block every VM status or clone operation indefinitely. Output is drained
    /// while the process runs: one that fills the pipe never exits otherwise.
    /// Returns `nil` past `timeout` or `maxOutputBytes`.
    static func processOutput(
        executableURL: URL,
        arguments: [String],
        timeout: TimeInterval,
        maxOutputBytes: Int = 8 << 20
    ) -> String? {
        let process = Process()
        process.executableURL = executableURL
        process.arguments = arguments

        let pipe = Pipe()
        process.standardOutput = pipe
        process.standardError = FileHandle.nullDevice

        do {
            try process.run()
        } catch {
            return nil
        }

        // Monotonic: a wall-clock change must not move the deadline.
        let deadline = ProcessInfo.processInfo.systemUptime + timeout
        guard
            let output = drain(
                pipe.fileHandleForReading.fileDescriptor, deadline: deadline, limit: maxOutputBytes)
        else {
            process.terminate()
            return nil
        }
        // The output ended, so the process is exiting (or closed it early).
        while process.isRunning && ProcessInfo.processInfo.systemUptime < deadline {
            Thread.sleep(forTimeInterval: 0.005)
        }
        guard !process.isRunning else {
            process.terminate()
            return nil
        }
        return String(data: output, encoding: .utf8)
    }

    /// Everything readable from `fd` up to its end, or `nil` when the end does
    /// not come by `deadline` (system uptime) or within `limit` bytes.
    private static func drain(_ fd: Int32, deadline: TimeInterval, limit: Int) -> Data? {
        var output = Data()
        var buffer = [UInt8](repeating: 0, count: 64 * 1024)
        while true {
            let left = deadline - ProcessInfo.processInfo.systemUptime
            guard left > 0 else { return nil }
            var p = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
            let ready = poll(&p, 1, Int32(min(left * 1000, Double(Int32.max)).rounded(.up)))
            if ready < 0 && errno != EINTR { return nil }
            if ready <= 0 { continue }
            let n = read(fd, &buffer, buffer.count)
            if n < 0 && errno == EINTR { continue }
            if n < 0 { return nil }
            if n == 0 { return output }
            guard output.count + n <= limit else { return nil }
            output.append(contentsOf: buffer[0..<n])
        }
    }
    
    /// Parses the contents of a DHCP lease file into lease entries
    /// - Parameter contents: The raw contents of the lease file
    /// - Returns: Array of parsed lease entries
    private static func parseDHCPLeases(_ contents: String) -> [DHCPLease] {
        var leases: [DHCPLease] = []
        var currentLease: [String: String] = [:]
        var inLeaseBlock = false
        
        let lines = contents.components(separatedBy: .newlines)
        
        for line in lines {
            let trimmedLine = line.trimmingCharacters(in: .whitespaces)
            
            if trimmedLine == "{" {
                inLeaseBlock = true
                currentLease = [:]
            } else if trimmedLine == "}" {
                if let lease = DHCPLease.from(currentLease) {
                    leases.append(lease)
                }
                inLeaseBlock = false
            } else if inLeaseBlock {
                let parts = trimmedLine.split(separator: "=", maxSplits: 1)
                if parts.count == 2 {
                    let key = String(parts[0]).trimmingCharacters(in: .whitespaces)
                    let value = String(parts[1]).trimmingCharacters(in: .whitespaces)
                    currentLease[key] = value
                }
            }
        }
        
        return leases
    }
}
