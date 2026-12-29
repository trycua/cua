//go:build !windows

// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package main

import (
	"bytes"
	"encoding/binary"
	"encoding/json"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"syscall"
	"testing"
	"time"

	"github.com/insomniacslk/dhcp/dhcpv4"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/header"
)

// The tests run the program itself: this binary again, with asMain set.
const (
	asMain         = "CUA_NETGW_TEST_MAIN"
	connectSeconds = "CUA_NETGW_TEST_CONNECT_TIMEOUT"
)

func TestMain(m *testing.M) {
	if os.Getenv(asMain) != "" {
		if d, err := time.ParseDuration(os.Getenv(connectSeconds)); err == nil {
			connectTimeout = d
		}
		main()
		os.Exit(0)
	}
	os.Exit(m.Run())
}

type program struct {
	t    *testing.T
	cmd  *exec.Cmd
	dir  string
	out  *bytes.Buffer
	done chan struct{}
}

// start runs the gateway with the listen endpoint made from kind and waits
// until it listens.
func start(t *testing.T, kind, scheme string, env ...string) *program {
	t.Helper()
	// A short folder: a Unix socket path has a small limit.
	dir, err := os.MkdirTemp("/tmp", "cuanetgw")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	write := func(name string, v any) {
		b, _ := json.Marshal(v)
		if err := os.WriteFile(filepath.Join(dir, name), b, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	write("rules.json", map[string]any{"version": 1, "rules": []any{}, "default_accept": true})
	write("netgw.json", map[string]any{
		"subnet": "172.16.0.0/29", "gateway_ip": "172.16.0.1", "gateway_mac": "5a:94:ef:e4:0c:dd",
		"dhcp": true, "rules": "rules.json", "pid_file": "netgw.pid",
		"listen": map[string]string{kind: scheme + "://" + filepath.Join(dir, "vm.sock")},
	})
	exe, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	p := &program{t: t, dir: dir, out: &bytes.Buffer{}, done: make(chan struct{})}
	p.cmd = exec.Command(exe, "-config", filepath.Join(dir, "netgw.json"))
	p.cmd.Env = append(append(os.Environ(), asMain+"=1"), env...)
	p.cmd.Stderr = p.out
	if err := p.cmd.Start(); err != nil {
		t.Fatal(err)
	}
	go func() { _ = p.cmd.Wait(); close(p.done) }()
	t.Cleanup(func() {
		select {
		case <-p.done:
		default:
			_ = p.cmd.Process.Kill()
			<-p.done
		}
	})
	for range 1000 {
		if _, err := os.Stat(filepath.Join(dir, "netgw.pid")); err == nil {
			return p
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("not listening")
	return nil
}

func (p *program) connect() net.Conn {
	p.t.Helper()
	c, err := net.Dial("unix", filepath.Join(p.dir, "vm.sock"))
	if err != nil {
		p.t.Fatal(err)
	}
	p.t.Cleanup(func() { c.Close() })
	return c
}

func (p *program) ends(within time.Duration) {
	p.t.Helper()
	select {
	case <-p.done:
	case <-time.After(within):
		p.t.Fatalf("still running after %s", within)
	}
}

func TestSIGTERMEndsAGatewayWhoseVMRuns(t *testing.T) {
	p := start(t, "qemu", "unix")
	c := p.connect()
	// An empty broadcast frame; then the gateway waits for the next one.
	if _, err := c.Write(append([]byte{0, 0, 0, 14}, bytes.Repeat([]byte{0xff}, 14)...)); err != nil {
		t.Fatal(err)
	}
	time.Sleep(200 * time.Millisecond)
	if err := p.cmd.Process.Signal(syscall.SIGTERM); err != nil {
		t.Fatal(err)
	}
	p.ends(5 * time.Second)
	if _, err := os.Stat(filepath.Join(p.dir, "netgw.pid")); !os.IsNotExist(err) {
		t.Fatalf("the pid file stayed: %v", err)
	}
}

func TestAGatewayWhoseVMNeverConnectsEnds(t *testing.T) {
	for kind, scheme := range map[string]string{"qemu": "unix", "vfkit": "unixgram"} {
		p := start(t, kind, scheme, connectSeconds+"=500ms")
		p.ends(10 * time.Second)
		if !bytes.Contains(p.out.Bytes(), []byte("did not connect within")) {
			t.Fatalf("%s: %s", kind, p.out)
		}
	}
}

// inform is an Ethernet frame with a DHCP message the gateway does not
// answer (and logs).
func inform(t *testing.T) []byte {
	mac := net.HardwareAddr{0x5a, 0x94, 0xef, 0xe4, 0x0c, 0xee}
	m, err := dhcpv4.NewInform(mac, net.IPv4(172, 16, 0, 2))
	if err != nil {
		t.Fatal(err)
	}
	body := m.ToBytes()
	const hdr = header.EthernetMinimumSize + header.IPv4MinimumSize + header.UDPMinimumSize
	f := make([]byte, hdr+len(body))
	header.Ethernet(f).Encode(&header.EthernetFields{
		SrcAddr: tcpip.LinkAddress(mac), DstAddr: header.EthernetBroadcastAddress, Type: header.IPv4ProtocolNumber,
	})
	ip := header.IPv4(f[header.EthernetMinimumSize:])
	ip.Encode(&header.IPv4Fields{
		TotalLength: uint16(len(ip)), TTL: 64, Protocol: uint8(header.UDPProtocolNumber),
		SrcAddr: tcpip.AddrFrom4([4]byte{172, 16, 0, 2}), DstAddr: header.IPv4Broadcast,
	})
	ip.SetChecksum(^ip.CalculateChecksum())
	header.UDP(ip.Payload()).Encode(&header.UDPFields{SrcPort: 68, DstPort: 67, Length: uint16(header.UDPMinimumSize + len(body))})
	copy(f[hdr:], body)
	return f
}

func TestAGuestCannotFillTheLog(t *testing.T) {
	p := start(t, "qemu", "unix")
	c := p.connect()
	go func() { _, _ = io.Copy(io.Discard, c) }()
	f := inform(t)
	f = append(binary.BigEndian.AppendUint32(nil, uint32(len(f))), f...)
	for i := range 3000 {
		if _, err := c.Write(f); err != nil {
			t.Fatal(err)
		}
		if i%20 == 0 {
			time.Sleep(2 * time.Millisecond)
		}
	}
	time.Sleep(200 * time.Millisecond)
	c.Close()
	p.ends(10 * time.Second)
	lines := bytes.Count(p.out.Bytes(), []byte("\n"))
	if lines == 0 {
		t.Fatal("nothing logged: not the message this test needs")
	}
	if lines > 210 {
		t.Fatalf("%d log lines", lines)
	}
}
