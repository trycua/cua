package gateway

// The guest's resolver, on the gateway address (and any more DNS addresses
// of the configuration), port 53 (UDP and TCP).
//
// Questions are answered from the host: A and AAAA through the host's own
// resolver (so the host's VPN and split DNS apply), other types forwarded
// to the name servers the host uses now (upstreams). Before an answer goes
// back, every address in it (A, AAAA, and the address hints of SVCB/HTTPS
// records) that the rules refuse on every port for that name is removed, so
// a name that resolves to 127.0.0.1, 10.0.0.1 or a metadata address (DNS
// rebinding) never reaches the guest.
// The cloud metadata names get NXDOMAIN.
//
// Names under in-addr.arpa and ip6.arpa follow the rules by name like any
// other, whatever the type asked for, and then the rules by address: the
// reverse name of a refused address gets NXDOMAIN, and one that is not a
// whole address (a zone, a service browsed for under one) gets REFUSED,
// since it could cover refused addresses. Records of a refused address's
// reverse name are removed from every reply, so a CNAME does not get at
// them either.
//
// Names are never logged: the events carry the reason and the removed
// address only.
//
// Two kinds of names are answered here and never leave the gateway:
//
//   - `host`: the machine that runs the Space, at the host address (only
//     the ports its rules open answer there);
//   - `<space>.<tree>`: a member of the VM's own tree, at its tree address
//     (from the peers file). A name of another tree is not known here.

import (
	"context"
	"errors"
	"net"
	"net/netip"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/miekg/dns"
	log "github.com/sirupsen/logrus"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"

	"github.com/trycua/cua/libs/cua/netgw/internal/events"
	"github.com/trycua/cua/libs/cua/netgw/internal/policy"
)

// answerTTL is the TTL of answers made from the host's resolver.
const answerTTL = 60

// Names that always get NXDOMAIN (cloud metadata).
var blockedNames = map[string]bool{
	"metadata.google.internal.":   true,
	"metadata.":                   true,
	"instance-data.":              true,
	"instance-data.ec2.internal.": true,
}

type resolver struct {
	g         *Gateway
	upstreams *upstreams
	client    *dns.Client
	lookup    func(ctx context.Context, network, host string) ([]netip.Addr, error)
	// slots are the questions that may be answered at once.
	slots chan struct{}
}

const (
	// maxQuestions is the most questions of one VM answered at once: each
	// may hold sockets and a thread of the host for seconds.
	maxQuestions = 256
	// maxDNSConns is the most TCP connections open to one resolver address
	// (forwarded connections count as flows; these are the gateway's own).
	maxDNSConns = 128
)

func newResolver(g *Gateway) (*resolver, error) {
	r := &resolver{
		g:         g,
		upstreams: openUpstreams(g.cfg.DNSUpstream, resolvConf),
		client:    &dns.Client{Timeout: 5 * time.Second},
		lookup:    net.DefaultResolver.LookupNetIP,
		slots:     make(chan struct{}, maxQuestions),
	}
	mux := dns.HandlerFunc(r.serve)
	for _, ip := range append([]string{g.cfg.GatewayIP}, g.cfg.DNSIPs...) {
		addr := tcpip.FullAddress{
			NIC:  1,
			Addr: tcpip.AddrFrom4(netip.MustParseAddr(ip).As4()),
			Port: 53,
		}
		udpConn, err := gonet.DialUDP(g.stack, &addr, nil, ipv4.ProtocolNumber)
		if err != nil {
			return nil, err
		}
		tcpLn, err := gonet.ListenTCP(g.stack, addr, ipv4.ProtocolNumber)
		if err != nil {
			return nil, err
		}
		go func() {
			if err := (&dns.Server{PacketConn: udpConn, Handler: mux}).ActivateAndServe(); err != nil && !g.isClosed() {
				log.Errorf("dns (udp): %v", err)
			}
		}()
		go func() {
			if err := (&dns.Server{Listener: limitListener(tcpLn, maxDNSConns), Handler: mux}).ActivateAndServe(); err != nil && !g.isClosed() {
				log.Errorf("dns (tcp): %v", err)
			}
		}()
	}
	go r.upstreams.watch(upstreamInterval, g.closed, func(err error) {
		log.Warnf("host name servers not reloaded (the previous ones stay): %v", err)
	})
	return r, nil
}

func (r *resolver) serve(w dns.ResponseWriter, req *dns.Msg) {
	var m *dns.Msg
	select {
	case r.slots <- struct{}{}:
		m = r.answer(req)
		<-r.slots
	default:
		// The guest asks again later.
		m = new(dns.Msg).SetRcode(req, dns.RcodeServerFailure)
	}
	size := dns.MinMsgSize
	if _, ok := w.RemoteAddr().(*net.TCPAddr); ok {
		// The size a client gives with EDNS is for UDP only.
		size = dns.MaxMsgSize
	} else if e := req.IsEdns0(); e != nil {
		size = int(e.UDPSize())
	}
	m.Truncate(size)
	if err := w.WriteMsg(m); err != nil {
		log.Debugf("dns reply: %v", err)
	}
}

// answer resolves req and filters the reply.
func (r *resolver) answer(req *dns.Msg) *dns.Msg {
	m := new(dns.Msg)
	m.SetReply(req)
	m.RecursionAvailable = true
	if len(req.Question) != 1 {
		m.Rcode = dns.RcodeFormatError
		return m
	}
	q := req.Question[0]
	if q.Qclass != dns.ClassINET {
		// Other classes only describe the host's name servers (CHAOS
		// hostname.bind, version.bind).
		m.Rcode = dns.RcodeRefused
		return m
	}
	name := strings.ToLower(q.Name)
	if blockedNames[name] {
		m.Rcode = dns.RcodeNameError
		return m
	}
	if ip, ok := r.localName(name); ok {
		if q.Qtype == dns.TypeA && ip.IsValid() {
			hdr := dns.RR_Header{Name: q.Name, Rrtype: dns.TypeA, Class: dns.ClassINET, Ttl: 5}
			m.Answer = append(m.Answer, &dns.A{Hdr: hdr, A: net.IP(ip.AsSlice())})
		} else if !ip.IsValid() {
			m.Rcode = dns.RcodeNameError
		}
		// Any other type: the name exists with no such record.
		return m
	}
	if rcode := r.refusal(r.g.rules.Current(), name); rcode != dns.RcodeSuccess {
		// The question goes no further.
		m.Rcode = rcode
		return m
	}
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	switch q.Qtype {
	case dns.TypeA, dns.TypeAAAA:
		network := "ip4"
		if q.Qtype == dns.TypeAAAA {
			network = "ip6"
		}
		ips, err := r.lookup(ctx, network, q.Name)
		if err != nil {
			var de *net.DNSError
			if errors.As(err, &de) && de.IsNotFound {
				// No such name, or no address of this family.
				if len(ips) == 0 && r.exists(ctx, q.Name) {
					break
				}
				m.Rcode = dns.RcodeNameError
			} else {
				m.Rcode = dns.RcodeServerFailure
			}
			break
		}
		for _, ip := range ips {
			hdr := dns.RR_Header{Name: q.Name, Class: dns.ClassINET, Ttl: answerTTL}
			if q.Qtype == dns.TypeA && ip.Unmap().Is4() {
				hdr.Rrtype = dns.TypeA
				m.Answer = append(m.Answer, &dns.A{Hdr: hdr, A: net.IP(ip.Unmap().AsSlice())})
			} else if q.Qtype == dns.TypeAAAA && ip.Is6() && !ip.Is4In6() {
				hdr.Rrtype = dns.TypeAAAA
				m.Answer = append(m.Answer, &dns.AAAA{Hdr: hdr, AAAA: net.IP(ip.AsSlice())})
			}
		}
	default:
		got := r.forward(req)
		if got == nil {
			m.Rcode = dns.RcodeServerFailure
			return m
		}
		got.Id = req.Id
		m = got
	}
	// The rules may have changed during the lookup: the reply goes by the
	// ones in force now.
	rules := r.g.rules.Current()
	if rcode := r.refusal(rules, name); rcode != dns.RcodeSuccess {
		refused := new(dns.Msg)
		refused.SetRcode(req, rcode)
		refused.RecursionAvailable = true
		return refused
	}
	r.filter(m, rules, name)
	return m
}

// refusal is the rules' answer to a question for name, of any type, that
// must not leave the gateway (RcodeSuccess: it may).
func (r *resolver) refusal(rules *policy.File, name string) int {
	if !rules.DNSAllowed(name) {
		// A denied name, or no network.
		return dns.RcodeRefused
	}
	ip, whole, ok := reverseAddr(name)
	if !ok {
		return dns.RcodeSuccess
	}
	if !whole {
		// Not NXDOMAIN, which would deny every name below it too.
		return dns.RcodeRefused
	}
	if strip, _ := rules.StripAnswer(&r.g.network, ip, []string{name}); strip {
		return dns.RcodeNameError
	}
	return dns.RcodeSuccess
}

// HostName is the name a Space uses for the machine that runs it.
const HostName = "host."

// localName answers the names the gateway owns: `host` (an invalid
// address when this layout has no host address: NXDOMAIN) and the members
// of the VM's tree.
func (r *resolver) localName(name string) (netip.Addr, bool) {
	if name == HostName {
		if r.g.cfg.HostIP == "" {
			return netip.Addr{}, true
		}
		ip, err := netip.ParseAddr(r.g.cfg.HostIP)
		if err != nil {
			return netip.Addr{}, true
		}
		return ip, true
	}
	if r.g.tree != nil && strings.Count(strings.TrimSuffix(name, "."), ".") == 1 {
		if ip, ok := r.g.tree.Lookup(name); ok {
			return ip, true
		}
	}
	return netip.Addr{}, false
}

// exists reports whether name has an address of either family (so a
// missing AAAA is NODATA, not NXDOMAIN).
func (r *resolver) exists(ctx context.Context, name string) bool {
	ips, _ := r.lookup(ctx, "ip", name)
	return len(ips) > 0
}

// forward sends req to the host's name servers in turn (nil: none
// answered).
func (r *resolver) forward(req *dns.Msg) *dns.Msg {
	for _, ns := range r.upstreams.current() {
		resp, _, err := r.client.Exchange(req, ns)
		if err == nil && resp != nil && resp.Truncated {
			tcp := &dns.Client{Net: "tcp", Timeout: r.client.Timeout}
			resp, _, err = tcp.Exchange(req, ns)
		}
		if err == nil && resp != nil {
			return resp
		}
		log.Debugf("dns upstream %s: %v", ns, err)
	}
	return nil
}

// filter removes the refused addresses from every section of m, the reply
// to a question for name. The answer section is judged as name's (through
// any CNAME), and the addresses kept there are bound to it for as long as
// the answer lives: an allowed name's stay reachable, and those of a name
// denied later are refused. The other sections hold other names'
// addresses, judged by address alone.
func (r *resolver) filter(m *dns.Msg, rules *policy.File, name string) {
	answers := &answerFilter{g: r.g, rules: rules, names: []string{name}}
	others := &answerFilter{g: r.g, rules: rules}
	m.Answer = answers.rrs(m.Answer)
	m.Ns = others.rrs(m.Ns)
	m.Extra = others.rrs(m.Extra)
}

// answerFilter judges the addresses of one section of a reply.
type answerFilter struct {
	g     *Gateway
	rules *policy.File
	// names a kept address is bound to ([bindings]).
	names []string
}

func (f *answerFilter) rrs(rrs []dns.RR) []dns.RR {
	out := rrs[:0]
	for _, rr := range rrs {
		if f.refusedReverse(rr.Header().Name) {
			continue
		}
		keep := true
		ttl := time.Duration(rr.Header().Ttl) * time.Second
		switch v := rr.(type) {
		case *dns.A:
			keep = f.keep(v.A, ttl)
		case *dns.AAAA:
			keep = f.keep(v.AAAA, ttl)
		case *dns.SVCB:
			v.Value = f.hints(v.Value, ttl)
		case *dns.HTTPS:
			v.Value = f.hints(v.Value, ttl)
		}
		if keep {
			out = append(out, rr)
		}
	}
	return out
}

// refusedReverse reports whether owner, a record's name, is the reverse
// name of a refused address. A name that is not a whole address (a zone, or
// the classless delegation an address's CNAME leads to) is judged by the
// first address it covers.
func (f *answerFilter) refusedReverse(owner string) bool {
	owner = strings.ToLower(owner)
	ip, _, ok := reverseAddr(owner)
	if !ok {
		return false
	}
	strip, _ := f.rules.StripAnswer(&f.g.network, ip, append(slices.Clone(f.names), owner))
	return strip
}

func (f *answerFilter) hints(kvs []dns.SVCBKeyValue, ttl time.Duration) []dns.SVCBKeyValue {
	out := kvs[:0]
	for _, kv := range kvs {
		switch h := kv.(type) {
		case *dns.SVCBIPv4Hint:
			h.Hint = f.ips(h.Hint, ttl)
			if len(h.Hint) == 0 {
				continue
			}
		case *dns.SVCBIPv6Hint:
			h.Hint = f.ips(h.Hint, ttl)
			if len(h.Hint) == 0 {
				continue
			}
		}
		out = append(out, kv)
	}
	return out
}

func (f *answerFilter) ips(ips []net.IP, ttl time.Duration) []net.IP {
	out := ips[:0]
	for _, ip := range ips {
		if f.keep(ip, ttl) {
			out = append(out, ip)
		}
	}
	return out
}

func (f *answerFilter) keep(ip net.IP, ttl time.Duration) bool {
	a, ok := netip.AddrFromSlice(ip)
	if !ok {
		return false
	}
	a = a.Unmap()
	if strip, reason := f.rules.StripAnswer(&f.g.network, a, f.names); strip {
		f.g.events.Emit(events.DNSStripped, reason, "", netip.AddrPortFrom(a, 0))
		return false
	}
	for _, name := range f.names {
		f.g.bound.add(a, name, ttl)
	}
	return true
}

// reverseAddr reads a name at or under in-addr.arpa or ip6.arpa (lower
// case; ok is false for any other). whole: it names exactly the address ip.
// Otherwise ip is the first address of the block its last labels name.
func reverseAddr(name string) (ip netip.Addr, whole, ok bool) {
	labels := strings.Split(strings.TrimSuffix(name, "."), ".")
	n := len(labels) - 2
	if n < 0 || labels[n+1] != "arpa" {
		return netip.Addr{}, false, false
	}
	used := 0
	switch labels[n] {
	case "in-addr":
		var b [4]byte
		for ; used < min(n, 4); used++ {
			l := labels[n-1-used]
			v, err := strconv.ParseUint(l, 10, 8)
			if err != nil || strconv.FormatUint(v, 10) != l {
				break
			}
			b[used] = byte(v)
		}
		return netip.AddrFrom4(b), used == 4 && n == 4, true
	case "ip6":
		var b [16]byte
		for ; used < min(n, 32); used++ {
			l := labels[n-1-used]
			v, err := strconv.ParseUint(l, 16, 4)
			if err != nil || len(l) != 1 {
				break
			}
			b[used/2] |= byte(v) << (4 * (1 - used%2))
		}
		return netip.AddrFrom16(b), used == 32 && n == 32, true
	}
	return netip.Addr{}, false, false
}
