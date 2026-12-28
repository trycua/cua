// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package gateway

import (
	"net"
	"net/netip"
	"slices"
	"strings"
	"sync"
	"testing"

	"github.com/miekg/dns"

	"github.com/trycua/cua/libs/cua/netgw/internal/config"
	"github.com/trycua/cua/libs/cua/netgw/internal/policy"
)

// nameserver is a host name server that records what it is asked and
// answers with records (zone file lines).
type nameserver struct {
	addr string
	mu   sync.Mutex
	got  []string
}

func newNameserver(t *testing.T, records ...string) *nameserver {
	t.Helper()
	pc, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	n := &nameserver{addr: pc.LocalAddr().String()}
	var rrs []dns.RR
	for _, s := range records {
		rr, err := dns.NewRR(s)
		if err != nil {
			t.Fatal(err)
		}
		rrs = append(rrs, rr)
	}
	srv := &dns.Server{PacketConn: pc, Handler: dns.HandlerFunc(func(w dns.ResponseWriter, req *dns.Msg) {
		n.mu.Lock()
		n.got = append(n.got, req.Question[0].Name)
		n.mu.Unlock()
		m := new(dns.Msg)
		m.SetReply(req)
		m.Answer = rrs
		_ = w.WriteMsg(m)
	})}
	go func() { _ = srv.ActivateAndServe() }()
	t.Cleanup(func() { _ = srv.Shutdown() })
	return n
}

func (n *nameserver) asked() []string {
	n.mu.Lock()
	defer n.mu.Unlock()
	return slices.Clone(n.got)
}

// bareResolver is a gateway's resolver without its network, forwarding to
// up.
func bareResolver(t *testing.T, rules string, up *nameserver) *resolver {
	t.Helper()
	f, err := policy.Parse([]byte(rules))
	if err != nil {
		t.Fatal(err)
	}
	return &resolver{
		g: &Gateway{
			cfg:     &config.Config{HostIP: hostIP},
			rules:   policy.Static(f),
			bound:   newBindings(),
			network: policy.Network{HostIP: netip.MustParseAddr(hostIP)},
		},
		upstreams: openUpstreams([]string{up.addr}, ""),
		client:    &dns.Client{Timeout: patience},
	}
}

func reverse(t *testing.T, ip string) string {
	t.Helper()
	name, err := dns.ReverseAddr(ip)
	if err != nil {
		t.Fatal(err)
	}
	return name
}

func question(name string, qtype, qclass uint16) *dns.Msg {
	q := new(dns.Msg)
	q.SetQuestion(name, qtype)
	q.Question[0].Qclass = qclass
	return q
}

const lanRefused = `{"version":1,"default_accept":true,"rules":[
	{"net":"192.168.0.0/16","accept":false,"reason":"default:lan"},
	{"net":"fc00::/7","accept":false,"reason":"default:lan"}],
	"domains":{"deny":["*.denied.example"]}}`

func TestReverseNamesFollowTheRules(t *testing.T) {
	up := newNameserver(t, "answer.example. 60 IN TXT ok")
	for _, c := range []struct {
		name, rules, q string
		rcode          int
	}{
		{"public v4", lanRefused, reverse(t, "93.184.216.34"), dns.RcodeSuccess},
		{"public v6", lanRefused, reverse(t, "2606:2800:220:1::1"), dns.RcodeSuccess},
		{"ordinary name", lanRefused, "www.example.com.", dns.RcodeSuccess},
		{"lan", lanRefused, reverse(t, "192.168.1.1"), dns.RcodeNameError},
		{"lan, mixed case", lanRefused, "1.1.168.192.In-Addr.ARPA.", dns.RcodeNameError},
		{"lan v6", lanRefused, reverse(t, "fd00::7"), dns.RcodeNameError},
		{"nat64 of a lan address", lanRefused, reverse(t, "64:ff9b::c0a8:101"), dns.RcodeNameError},
		{"loopback", lanRefused, reverse(t, "127.0.0.1"), dns.RcodeNameError},
		{"metadata", lanRefused, reverse(t, "169.254.169.254"), dns.RcodeNameError},
		{"host address", lanRefused, reverse(t, hostIP), dns.RcodeNameError},
		{"lan zone", lanRefused, "168.192.in-addr.arpa.", dns.RcodeRefused},
		{"service under a lan zone", lanRefused, "lb._dns-sd._udp.0.1.168.192.in-addr.arpa.", dns.RcodeRefused},
		{"label under a lan address", lanRefused, "x.1.1.168.192.in-addr.arpa.", dns.RcodeRefused},
		{"not the canonical octet", lanRefused, "01.1.168.192.in-addr.arpa.", dns.RcodeRefused},
		{"v6 zone", lanRefused, "0.0.d.f.ip6.arpa.", dns.RcodeRefused},
		{"the whole tree", lanRefused, "in-addr.arpa.", dns.RcodeRefused},
		{"denied name", lanRefused, "x.denied.example.", dns.RcodeRefused},

		// Nothing is reachable by default: a question could carry data out.
		{"none: any name", noneButExample, "secret.attacker.example.", dns.RcodeRefused},
		{"none: public address", noneButExample, reverse(t, "93.184.216.34"), dns.RcodeRefused},
		{"none: allowed name", noneButExample, "api.example.com.", dns.RcodeSuccess},
	} {
		r := bareResolver(t, c.rules, up)
		// Every type gets the same answer (A and AAAA do not go to up).
		for _, qtype := range []uint16{dns.TypePTR, dns.TypeANY, dns.TypeTXT, dns.TypeSOA, dns.TypeCNAME} {
			before := len(up.asked())
			m := r.answer(question(c.q, qtype, dns.ClassINET))
			if m.Rcode != c.rcode {
				t.Errorf("%s, %s: %s, not %s", c.name, dns.TypeToString[qtype],
					dns.RcodeToString[m.Rcode], dns.RcodeToString[c.rcode])
			}
			if left := len(up.asked()) > before; left != (c.rcode == dns.RcodeSuccess) {
				t.Errorf("%s, %s: asked upstream: %v", c.name, dns.TypeToString[qtype], left)
			}
		}
	}
}

// An allowed reverse name opens what any allowed name does: public
// addresses under the catch-all, never private ones.
func TestAnAllowedReverseNameOpensPublicAddressesOnly(t *testing.T) {
	up := newNameserver(t)
	r := bareResolver(t, strings.Replace(noneButExample, "*.example.com", "*.in-addr.arpa", 1), up)
	for ip, want := range map[string]int{
		"93.184.216.34": dns.RcodeSuccess,
		"192.168.1.1":   dns.RcodeNameError,
		"127.0.0.1":     dns.RcodeNameError,
	} {
		if m := r.answer(question(reverse(t, ip), dns.TypePTR, dns.ClassINET)); m.Rcode != want {
			t.Errorf("%s: %s", ip, dns.RcodeToString[m.Rcode])
		}
	}
}

// Whoever runs a name can point it at a LAN address's reverse name, which
// the host's name server then follows.
func TestACNAMEDoesNotReachALANReverseName(t *testing.T) {
	up := newNameserver(t,
		"trick.example.com. 60 IN CNAME 1.1.168.192.in-addr.arpa.",
		"1.1.168.192.in-addr.arpa. 60 IN PTR nas.home.example.")
	r := bareResolver(t, lanRefused, up)
	m := r.answer(question("trick.example.com.", dns.TypePTR, dns.ClassINET))
	if len(m.Answer) != 1 || m.Answer[0].Header().Rrtype != dns.TypeCNAME {
		t.Fatalf("answers: %v", m.Answer)
	}
}

// Networks smaller than a /24 delegate their reverse names through a CNAME
// (RFC 2317).
func TestClasslessReverseDelegationsAreKept(t *testing.T) {
	up := newNameserver(t,
		"34.216.184.93.in-addr.arpa. 60 IN CNAME 34.32/27.216.184.93.in-addr.arpa.",
		"34.32/27.216.184.93.in-addr.arpa. 60 IN PTR www.example.com.")
	r := bareResolver(t, lanRefused, up)
	if m := r.answer(question(reverse(t, "93.184.216.34"), dns.TypePTR, dns.ClassINET)); len(m.Answer) != 2 {
		t.Fatalf("answers: %v", m.Answer)
	}
}

func TestOtherClassesAreRefused(t *testing.T) {
	up := newNameserver(t)
	r := bareResolver(t, openRules, up)
	for _, class := range []uint16{dns.ClassCHAOS, dns.ClassANY} {
		if m := r.answer(question("hostname.bind.", dns.TypeTXT, class)); m.Rcode != dns.RcodeRefused {
			t.Errorf("class %d: %s", class, dns.RcodeToString[m.Rcode])
		}
	}
	if got := up.asked(); len(got) != 0 {
		t.Fatalf("asked upstream: %v", got)
	}
}

func TestReverseAddr(t *testing.T) {
	for _, c := range []struct {
		name, ip  string
		whole, ok bool
	}{
		{"4.3.2.1.in-addr.arpa.", "1.2.3.4", true, true},
		{"2.1.in-addr.arpa.", "1.2.0.0", false, true},
		{"5.4.3.2.1.in-addr.arpa.", "1.2.3.4", false, true},
		{"256.2.1.in-addr.arpa.", "1.2.0.0", false, true},
		{"ip6.arpa.", "::", false, true},
		{"8.b.d.0.1.0.0.2.ip6.arpa.", "2001:db8::", false, true},
		{"10.8.b.d.0.1.0.0.2.ip6.arpa.", "2001:db8::", false, true},
		{"arpa.", "", false, false},
		{".", "", false, false},
		{"in-addr.arpa.example.com.", "", false, false},
		{"xin-addr.arpa.", "", false, false},
	} {
		ip, whole, ok := reverseAddr(c.name)
		if ok != c.ok || whole != c.whole || ok && ip.String() != c.ip {
			t.Errorf("%s: %v %v %v", c.name, ip, whole, ok)
		}
	}
	for _, s := range []string{"10.0.0.7", "2606:2800:220:1:248:1893:25c8:1946"} {
		if ip, whole, _ := reverseAddr(reverse(t, s)); !whole || ip != netip.MustParseAddr(s) {
			t.Errorf("%s: %v %v", s, ip, whole)
		}
	}
}
