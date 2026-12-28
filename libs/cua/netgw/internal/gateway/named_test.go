// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package gateway

import (
	"context"
	"fmt"
	"net"
	"net/netip"
	"testing"
	"time"

	"github.com/miekg/dns"

	"github.com/trycua/cua/libs/cua/netgw/internal/config"
	"github.com/trycua/cua/libs/cua/netgw/internal/events"
	"github.com/trycua/cua/libs/cua/netgw/internal/policy"
)

// What cua writes for `none` with one allowed name.
const noneButExample = `{"version":1,"default_accept":true,"rules":[
	{"net":"0.0.0.0/0","accept":false,"reason":"default:none"},
	{"net":"::/0","accept":false,"reason":"default:none"}],
	"domains":{"allow":["*.example.com"]}}`

// ask sends one question over a connection of the guest to the resolver;
// edns is the UDP size to offer (0: none).
func (h *harness) ask(network, name string, qtype, edns uint16) *dns.Msg {
	h.t.Helper()
	var c net.Conn
	if network == "tcp" {
		var err error
		if c, err = h.dialTCP(gwIP, 53); err != nil {
			h.t.Fatal(err)
		}
	} else {
		c = h.dialUDP(gwIP, 53)
	}
	defer c.Close()
	_ = c.SetDeadline(time.Now().Add(patience))
	q := new(dns.Msg)
	q.SetQuestion(name, qtype)
	if edns > 0 {
		q.SetEdns0(edns, false)
	}
	// gonet's UDPConn is a net.PacketConn, so dns.Conn frames TCP only.
	dc := &dns.Conn{Conn: c, UDPSize: 65535}
	if err := dc.WriteMsg(q); err != nil {
		h.t.Fatal(err)
	}
	m, err := dc.ReadMsg()
	if err != nil {
		h.t.Fatal(err)
	}
	return m
}

func (h *harness) reload(rules string) {
	h.t.Helper()
	h.writeRules(rules)
	if changed, err := h.store.Reload(); !changed || err != nil {
		h.t.Fatalf("reload: %v %v", changed, err)
	}
}

// dialsTo sends every outbound dial to addr instead.
func (h *harness) dialsTo(addr string) {
	h.gw.dial = func(ctx context.Context, network, _ string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, network, addr)
	}
}

func TestAnAllowedNameWorksUnderNone(t *testing.T) {
	port := echo(t, "127.0.0.1:0")
	h := newHarness(t, noneButExample)
	h.dialsTo("127.0.0.1:" + itoa(port))
	h.gw.dns.lookup = func(context.Context, string, string) ([]netip.Addr, error) {
		return []netip.Addr{netip.MustParseAddr("93.184.216.34")}, nil
	}
	// The address alone is refused.
	_, err := h.dialTCP("93.184.216.34", 443)
	refused(t, err)
	if m := h.ask("udp", "other.example.net.", dns.TypeA, 0); m.Rcode != dns.RcodeRefused {
		t.Fatalf("a name no rule allows: %v", m)
	}
	m := h.ask("udp", "api.example.com.", dns.TypeA, 0)
	if len(m.Answer) != 1 || m.Answer[0].(*dns.A).A.String() != "93.184.216.34" {
		t.Fatalf("answers: %v", m)
	}
	c, err := h.dialTCP("93.184.216.34", 443)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	roundTrip(t, c)
	_, err = h.dialTCP("93.184.216.35", 443)
	refused(t, err)

	// The connection holds after its name's binding has expired, through a
	// change of rules that still allows the name...
	h.gw.bound.mu.Lock()
	h.gw.bound.now = func() time.Time { return time.Now().Add(time.Hour) }
	h.gw.bound.mu.Unlock()
	h.reload(noneButExample + "\n")
	roundTrip(t, c)
	// ... and ends with one that does not.
	h.reload(`{"version":1,"default_accept":false,"rules":[]}`)
	_ = c.SetReadDeadline(time.Now().Add(patience))
	if _, err := c.Read(make([]byte, 1)); err == nil {
		t.Fatal("the connection stayed open")
	}
}

// An allowed name whose owner points it at private addresses: no answer,
// no binding, no connection.
func TestAnAllowedNameCannotRebind(t *testing.T) {
	h := newHarness(t, noneButExample)
	h.gw.dial = func(_ context.Context, _, addr string) (net.Conn, error) {
		t.Errorf("dialled %s", addr)
		return nil, net.ErrClosed
	}
	v4 := []netip.Addr{
		netip.MustParseAddr("127.0.0.1"),
		netip.MustParseAddr("169.254.169.254"),
		netip.MustParseAddr("169.254.7.7"),
		netip.MustParseAddr("10.0.0.7"),
		netip.MustParseAddr("192.168.77.7"),
		netip.MustParseAddr("198.18.0.7"),
		netip.AddrFrom4([4]byte{100, 64, 0, 7}),
		netip.MustParseAddr(hostIP),
	}
	v6 := []netip.Addr{
		netip.MustParseAddr("::1"),
		netip.MustParseAddr("fd00:ec2::254"),
		netip.MustParseAddr("fe80::7"),
		netip.MustParseAddr("fd00::7"),
		netip.MustParseAddr("64:ff9b::7f00:1"),
	}
	h.gw.dns.lookup = func(_ context.Context, network, _ string) ([]netip.Addr, error) {
		if network == "ip6" {
			return v6, nil
		}
		return v4, nil
	}
	for _, qtype := range []uint16{dns.TypeA, dns.TypeAAAA} {
		if m := h.ask("udp", "rebind.example.com.", qtype, 0); len(m.Answer) != 0 {
			t.Fatalf("answers: %v", m.Answer)
		}
	}
	h.waitEvent(events.DNSStripped, policy.ReasonLoopback, "127.0.0.1")
	h.waitEvent(events.DNSStripped, policy.ReasonMetadata, "169.254.169.254")
	h.waitEvent(events.DNSStripped, policy.ReasonMetadata, "fd00:ec2::254")
	for _, ip := range append(v4, v6...) {
		if names := h.gw.bound.names(ip); len(names) != 0 {
			t.Errorf("%s bound to %v", ip, names)
		}
		// Even bound, it does not open.
		h.gw.bound.add(ip, "rebind.example.com.", time.Minute)
	}
	for _, ip := range v4[1:] { // (a guest kernel keeps 127.0.0.0/8 to itself)
		_, err := h.dialTCP(ip.String(), 80)
		refused(t, err)
	}
}

// Forwarded answers: hints are judged and bound as the name's; addresses
// in the additional section belong to other names and get nothing from it.
func TestForwardedAnswersAreJudgedByTheQuestionsName(t *testing.T) {
	pc, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	up := &dns.Server{PacketConn: pc, Handler: dns.HandlerFunc(func(w dns.ResponseWriter, req *dns.Msg) {
		m := new(dns.Msg)
		m.SetReply(req)
		for _, s := range []string{
			`api.example.com. 60 IN HTTPS 1 . ipv4hint=93.184.216.34,10.0.0.7`,
		} {
			rr, err := dns.NewRR(s)
			if err != nil {
				t.Error(err)
			}
			m.Answer = append(m.Answer, rr)
		}
		extra, _ := dns.NewRR(`ns.example.net. 60 IN A 93.184.216.99`)
		m.Extra = append(m.Extra, extra)
		_ = w.WriteMsg(m)
	})}
	go func() { _ = up.ActivateAndServe() }()
	t.Cleanup(func() { _ = up.Shutdown() })
	h := newHarnessWith(t, noneButExample, func(c *config.Config) { c.DNSUpstream = []string{pc.LocalAddr().String()} })
	m := h.ask("udp", "api.example.com.", dns.TypeHTTPS, 0)
	if len(m.Answer) != 1 || len(m.Extra) != 0 {
		t.Fatalf("reply: %v", m)
	}
	hint := m.Answer[0].(*dns.HTTPS).Value[0].(*dns.SVCBIPv4Hint).Hint
	if len(hint) != 1 || hint[0].String() != "93.184.216.34" {
		t.Fatalf("hints: %v", hint)
	}
	if len(h.gw.bound.names(netip.MustParseAddr("93.184.216.34"))) != 1 {
		t.Error("a kept hint is not reachable")
	}
	if len(h.gw.bound.names(netip.MustParseAddr("93.184.216.99"))) != 0 {
		t.Error("another name's address was bound")
	}
}

func TestRulesTightenedDuringALookupApplyToItsAnswer(t *testing.T) {
	h := newHarness(t, noneButExample)
	ip := netip.MustParseAddr("93.184.216.34")
	h.gw.dns.lookup = func(context.Context, string, string) ([]netip.Addr, error) {
		h.reload(`{"version":1,"default_accept":false,"rules":[]}`)
		return []netip.Addr{ip}, nil
	}
	if m := h.ask("udp", "api.example.com.", dns.TypeA, 0); m.Rcode != dns.RcodeRefused || len(m.Answer) != 0 {
		t.Fatalf("reply: %v", m)
	}
	if len(h.gw.bound.names(ip)) != 0 {
		t.Fatal("bound by the old rules")
	}
}

// The size a client offers with EDNS limits UDP replies, never TCP ones.
func TestEDNSSizeDoesNotTruncateTCP(t *testing.T) {
	h := newHarness(t, openRules)
	h.gw.dns.lookup = func(context.Context, string, string) ([]netip.Addr, error) {
		var ips []netip.Addr
		for i := range 20 {
			ips = append(ips, netip.MustParseAddr(fmt.Sprintf("2606:2800:220:1::%x", i+1)))
		}
		return ips, nil
	}
	const name = "many.example.com."
	if m := h.ask("udp", name, dns.TypeAAAA, 512); !m.Truncated || len(m.Answer) >= 20 {
		t.Fatalf("udp over the offered size: truncated=%v, %d answers", m.Truncated, len(m.Answer))
	}
	if m := h.ask("udp", name, dns.TypeAAAA, 1232); m.Truncated || len(m.Answer) != 20 {
		t.Fatalf("udp within the offered size: truncated=%v, %d answers", m.Truncated, len(m.Answer))
	}
	for _, edns := range []uint16{0, 512, 1232} {
		m := h.ask("tcp", name, dns.TypeAAAA, edns)
		if m.Truncated || len(m.Answer) != 20 {
			t.Fatalf("tcp, edns %d: truncated=%v, %d answers", edns, m.Truncated, len(m.Answer))
		}
		seen := map[string]bool{}
		for _, rr := range m.Answer {
			seen[rr.(*dns.AAAA).AAAA.String()] = true
		}
		if len(seen) != 20 {
			t.Fatalf("tcp, edns %d: %d distinct addresses", edns, len(seen))
		}
	}
}
