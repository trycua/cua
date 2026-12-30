// Package policy decides, for every connection a guest opens, whether the
// gateway dials it.
//
// The decision has three parts, in this order (the first that answers
// wins):
//
//  1. Locked denies the gateway applies whatever the rules say: the host's
//     loopback (127.0.0.0/8, ::1), 0.0.0.0/8, the cloud metadata endpoints,
//     multicast, broadcast and the virtual network's own subnet.
//  2. The host itself: the virtual network's host address (which the
//     gateway maps to the host's loopback) and, unless BlockHostAddrs is
//     off, the host's own interface addresses. Only a rule whose network
//     is exactly that one address (a /32 or /128) may open them, so a
//     broad allow such as 0.0.0.0/0 never reaches the host.
//  3. The rules file: an ordered list, first match wins, then the default.
//
// The rules file is written by cua (crates/cua-vmm, netgw.rs) and may be
// replaced at any time; see Store.
package policy

import (
	"encoding/json"
	"fmt"
	"net/netip"
	"os"
	"slices"
	"strings"
)

// Proto is a transport protocol.
type Proto string

const (
	TCP Proto = "tcp"
	UDP Proto = "udp"
)

// Rule is one entry of the rules file.
type Rule struct {
	// Net is an address or a CIDR (IPv4 or IPv6).
	Net string `json:"net"`
	// Ports limits the rule to these destination ports (empty: every port).
	Ports []uint16 `json:"ports,omitempty"`
	// Proto limits the rule to one protocol ("tcp", "udp"; empty: both).
	Proto Proto `json:"proto,omitempty"`
	// Accept dials a matching connection; false refuses it.
	Accept bool `json:"accept"`
	// Reason is the id reported when this rule refuses a connection
	// ("user:deny", "default:lan", ...).
	Reason string `json:"reason,omitempty"`

	prefix netip.Prefix
}

// File is the rules file.
type File struct {
	// Version is 1.
	Version int `json:"version"`
	// Rules, in order; the first match wins.
	Rules []Rule `json:"rules"`
	// DefaultAccept is the verdict when no rule matches.
	DefaultAccept bool `json:"default_accept"`
	// DefaultReason is reported when the default refuses ("default:none").
	DefaultReason string `json:"default_reason,omitempty"`
	// BlockHostAddrs refuses the host's own interface addresses unless an
	// exact rule opens one (on unless the file says false).
	BlockHostAddrs *bool `json:"block_host_addrs,omitempty"`
	// Domains are rules by name (exact, or `*.example.com` for its
	// subdomains): see DomainVerdict.
	Domains *Domains `json:"domains,omitempty"`
}

// Domains are the rules by name. A denied name gets REFUSED from the
// gateway's resolver, and the addresses it resolved to are refused. An
// allowed name is resolved, and the addresses it resolved to (for as long
// as the answer lives) are reachable where only the catch-all
// "default:none" would refuse them. Every other refusal still wins (the
// platform's, the host, private and reserved ranges, the user's own address
// denies), and an answer in a refused range is still removed.
type Domains struct {
	Allow []string `json:"allow,omitempty"`
	Deny  []string `json:"deny,omitempty"`
}

// MaxDomains is the most names one list may hold.
const MaxDomains = 1024

// ValidDomain reports whether p is a name rule: `example.com` or
// `*.example.com` (letters, digits, `-`, dots; at least two labels).
func ValidDomain(p string) bool {
	p = strings.TrimPrefix(normalDomain(p), "*.")
	labels := strings.Split(p, ".")
	if len(labels) < 2 || len(p) > 253 {
		return false
	}
	for _, l := range labels {
		if l == "" || len(l) > 63 || strings.HasPrefix(l, "-") || strings.HasSuffix(l, "-") {
			return false
		}
		for _, c := range l {
			if !(c >= 'a' && c <= 'z' || c >= '0' && c <= '9' || c == '-') {
				return false
			}
		}
	}
	return true
}

// normalDomain is a name rule as matchDomain compares it: lowercase, without
// the space around it or the root dot. Parse stores the rules this way, so
// every rule ValidDomain accepts also takes effect.
func normalDomain(p string) string {
	return strings.TrimSuffix(strings.ToLower(strings.TrimSpace(p)), ".")
}

// matchDomain reports whether name matches pattern: exactly, or for
// `*.example.com` any subdomain of example.com (not example.com itself).
func matchDomain(pattern, name string) bool {
	pattern = normalDomain(pattern)
	name = strings.TrimSuffix(strings.ToLower(name), ".")
	if rest, ok := strings.CutPrefix(pattern, "*."); ok {
		return strings.HasSuffix(name, "."+rest)
	}
	return name == pattern
}

// DomainVerdict is the rule by name for name: -1 denied, 1 allowed, 0 none.
// A deny wins over an allow.
func (f *File) DomainVerdict(name string) int {
	if f.Domains == nil {
		return 0
	}
	for _, p := range f.Domains.Deny {
		if matchDomain(p, name) {
			return -1
		}
	}
	for _, p := range f.Domains.Allow {
		if matchDomain(p, name) {
			return 1
		}
	}
	return 0
}

// defaultsToNone reports whether what no rule names is refused (the
// `none` preset, `custom` from none).
func (f *File) defaultsToNone() bool {
	if !f.DefaultAccept {
		return true
	}
	for i := range f.Rules {
		if f.Rules[i].Reason == ReasonDefaultNone {
			return true
		}
	}
	return false
}

// DNSAllowed reports whether the gateway's resolver answers a question for
// name: never for a denied name; for an allowed one always; otherwise
// unless nothing is reachable by default (so a Space with no network can't
// carry data out in its questions).
func (f *File) DNSAllowed(name string) bool {
	switch f.DomainVerdict(name) {
	case -1:
		return false
	case 1:
		return true
	}
	return !f.defaultsToNone()
}

// MaxRules is the most rules one file may hold.
const MaxRules = 4096

// Reasons the gateway reports on its own.
const (
	ReasonLoopback     = "platform:loopback"
	ReasonMetadata     = "platform:metadata"
	ReasonGateway      = "platform:gateway"
	ReasonMulticast    = "platform:multicast"
	ReasonHostLoopback = "default:host-loopback"
	ReasonHostAddress  = "default:host-address"
	ReasonUserDeny     = "user:deny"
	ReasonDefaultNone  = "default:none"
	// ReasonFlowLimit: the VM has as many connections and flows open as it
	// may.
	ReasonFlowLimit = "platform:flow-limit"
)

// Parse checks a rules file.
func Parse(data []byte) (*File, error) {
	var f File
	dec := json.NewDecoder(strings.NewReader(string(data)))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&f); err != nil {
		return nil, fmt.Errorf("rules: %w", err)
	}
	if f.Version != 1 {
		return nil, fmt.Errorf("rules: version %d (this gateway reads version 1)", f.Version)
	}
	if len(f.Rules) > MaxRules {
		return nil, fmt.Errorf("rules: %d rules, at most %d", len(f.Rules), MaxRules)
	}
	for i := range f.Rules {
		r := &f.Rules[i]
		p, err := parseNet(r.Net)
		if err != nil {
			return nil, fmt.Errorf("rules[%d]: %w", i, err)
		}
		r.prefix = p
		switch r.Proto {
		case "", TCP, UDP:
		default:
			return nil, fmt.Errorf("rules[%d]: proto %q (tcp, udp or none)", i, r.Proto)
		}
		if r.Reason == "" && !r.Accept {
			r.Reason = ReasonUserDeny
		}
	}
	if f.DefaultReason == "" {
		f.DefaultReason = ReasonDefaultNone
	}
	if d := f.Domains; d != nil {
		if len(d.Allow) > MaxDomains || len(d.Deny) > MaxDomains {
			return nil, fmt.Errorf("rules: at most %d names in a list", MaxDomains)
		}
		for _, list := range [][]string{d.Allow, d.Deny} {
			for i, p := range list {
				if !ValidDomain(p) {
					return nil, fmt.Errorf("rules: domain %q (example.com or *.example.com)", p)
				}
				list[i] = normalDomain(p)
			}
		}
	}
	return &f, nil
}

// Load reads and checks a rules file.
func Load(path string) (*File, error) {
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	return Parse(data)
}

func parseNet(s string) (netip.Prefix, error) {
	s = strings.TrimSpace(s)
	if strings.Contains(s, "/") {
		p, err := netip.ParsePrefix(s)
		if err != nil {
			return netip.Prefix{}, fmt.Errorf("net %q: %w", s, err)
		}
		return normalizePrefix(p.Masked()), nil
	}
	a, err := netip.ParseAddr(s)
	if err != nil {
		return netip.Prefix{}, fmt.Errorf("net %q: %w", s, err)
	}
	a = a.Unmap()
	return netip.PrefixFrom(a, a.BitLen()), nil
}

// normalizePrefix turns ::ffff:a.b.c.d/96+n into a.b.c.d/n, so mapped
// forms are judged as IPv4. The whole mapped space (::ffff:0:0/96, a
// "reserved" rule's way of naming it) is left as an IPv6 prefix: it would
// turn into 0.0.0.0/0 and refuse every IPv4 destination, while Normalize
// already judges a mapped address as the IPv4 address it carries.
func normalizePrefix(p netip.Prefix) netip.Prefix {
	if p.Addr().Is4In6() && p.Bits() > 96 {
		return netip.PrefixFrom(p.Addr().Unmap(), p.Bits()-96)
	}
	return p
}

// Normalize judges IPv4-mapped (::ffff:0:0/96) and NAT64 (64:ff9b::/96)
// addresses as the IPv4 address they carry.
func Normalize(a netip.Addr) netip.Addr {
	a = a.Unmap()
	if a.Is6() {
		b := a.As16()
		if b[0] == 0x00 && b[1] == 0x64 && b[2] == 0xff && b[3] == 0x9b &&
			b[4]|b[5]|b[6]|b[7]|b[8]|b[9]|b[10]|b[11] == 0 {
			return netip.AddrFrom4([4]byte{b[12], b[13], b[14], b[15]})
		}
	}
	return a
}

var (
	loopbackNets = []netip.Prefix{
		netip.MustParsePrefix("127.0.0.0/8"),
		netip.MustParsePrefix("0.0.0.0/8"),
		netip.MustParsePrefix("::1/128"),
		netip.MustParsePrefix("::/128"),
	}
	metadataNets = []netip.Prefix{
		netip.MustParsePrefix("169.254.169.254/32"),
		netip.MustParsePrefix("169.254.170.2/32"),
		// The EKS Pod Identity Agent: hands out the pod's AWS credentials.
		netip.MustParsePrefix("169.254.170.23/32"),
		netip.MustParsePrefix("fd00:ec2::23/128"),
		netip.MustParsePrefix("fd00:ec2::254/128"),
		// Google Cloud's metadata server on IPv6-only instances.
		netip.MustParsePrefix("fd20:ce::254/128"),
		netip.MustParsePrefix("168.63.129.16/32"),
		netip.MustParsePrefix("100.100.100.200/32"),
	}
	multicastNets = []netip.Prefix{
		netip.MustParsePrefix("224.0.0.0/4"),
		netip.MustParsePrefix("240.0.0.0/4"),
		netip.MustParsePrefix("ff00::/8"),
	}
	// Private, link-local, shared, benchmark, documentation and other
	// special ranges: an allowed name never opens an address in one (an
	// address rule still can).
	nonPublicNets = []netip.Prefix{
		netip.MustParsePrefix("10.0.0.0/8"),
		netip.PrefixFrom(netip.AddrFrom4([4]byte{100, 64, 0, 0}), 10), // CGNAT
		netip.MustParsePrefix("169.254.0.0/16"),
		netip.MustParsePrefix("172.16.0.0/12"),
		netip.MustParsePrefix("192.0.0.0/24"),
		netip.MustParsePrefix("192.0.2.0/24"),
		netip.MustParsePrefix("192.168.0.0/16"),
		netip.MustParsePrefix("198.18.0.0/15"),
		netip.MustParsePrefix("198.51.100.0/24"),
		netip.MustParsePrefix("203.0.113.0/24"),
		// IPv6 forms that carry an IPv4 address (compatible, local NAT64,
		// Teredo, 6to4), then documentation, unique, link and site local.
		netip.MustParsePrefix("::/96"),
		netip.MustParsePrefix("64:ff9b:1::/48"),
		netip.MustParsePrefix("2001::/32"),
		netip.MustParsePrefix("2002::/16"),
		netip.MustParsePrefix("2001:db8::/32"),
		netip.MustParsePrefix("fc00::/7"),
		netip.MustParsePrefix("fe80::/10"),
		netip.MustParsePrefix("fec0::/10"),
	}
)

func inAny(nets []netip.Prefix, a netip.Addr) bool {
	for _, n := range nets {
		if n.Contains(a) {
			return true
		}
	}
	return false
}

// Network is what the gateway knows about its own network.
type Network struct {
	// Subnet is the virtual network the guest is on.
	Subnet netip.Prefix
	// HostIP is the address in Subnet the gateway maps to the host's
	// loopback (invalid: none).
	HostIP netip.Addr
	// HostAddrs returns the host's own interface addresses (nil: none).
	HostAddrs func() []netip.Addr
}

// Verdict is the answer for one connection.
type Verdict struct {
	Accept bool
	// Reason is set when Accept is false.
	Reason string
	// ToHostLoopback: dial the host's loopback instead (the destination was
	// HostIP).
	ToHostLoopback bool
}

// Decide answers whether the guest may open proto to dst:port.
func (f *File) Decide(n *Network, proto Proto, dst netip.Addr, port uint16) Verdict {
	return f.DecideNamed(n, proto, dst, port, nil)
}

// DecideNamed is Decide for a destination the gateway's resolver answered
// for `names` (live answers only): a denied name refuses it, an allowed
// name lets it through where only the catch-all "default:none" would
// refuse it.
func (f *File) DecideNamed(n *Network, proto Proto, dst netip.Addr, port uint16, names []string) Verdict {
	return f.judge(n, dst, names, &endpoint{proto: proto, port: port})
}

// StripAnswer reports whether a DNS answer of dst to a question for one of
// `names` (none: judged by address alone) should be removed, and why: the
// address is refused on every port, so a name that resolves to it (a
// rebinding answer such as 127.0.0.1 or 10.0.0.1) never reaches the guest.
// Rules limited to ports or one protocol do not count, and the host's
// addresses are removed even where a rule opens them.
func (f *File) StripAnswer(n *Network, dst netip.Addr, names []string) (bool, string) {
	v := f.judge(n, dst, names, nil)
	return !v.Accept, v.Reason
}

// endpoint is the protocol and port of a connection.
type endpoint struct {
	proto Proto
	port  uint16
}

// judge is the one order of precedence, for connections (DecideNamed) and
// for DNS answers (StripAnswer; to is nil: the address as a whole).
func (f *File) judge(n *Network, dst netip.Addr, names []string, to *endpoint) Verdict {
	dst = Normalize(dst)
	switch {
	case inAny(loopbackNets, dst):
		return Verdict{Reason: ReasonLoopback}
	case inAny(metadataNets, dst):
		return Verdict{Reason: ReasonMetadata}
	case inAny(multicastNets, dst):
		return Verdict{Reason: ReasonMulticast}
	}
	if n.HostIP.IsValid() && dst == n.HostIP {
		v := f.judgeHost(dst, to, ReasonHostLoopback)
		v.ToHostLoopback = v.Accept
		return v
	}
	if n.Subnet.IsValid() && n.Subnet.Contains(dst) {
		return Verdict{Reason: ReasonGateway}
	}
	if f.blockHostAddrs() && n.HostAddrs != nil && slices.Contains(n.HostAddrs(), dst) {
		return f.judgeHost(dst, to, ReasonHostAddress)
	}
	named := false
	for _, name := range names {
		switch f.DomainVerdict(name) {
		case -1:
			return Verdict{Reason: ReasonUserDeny}
		case 1:
			named = true
		}
	}
	// What an allowed name opens: the catch-all, and only for a public
	// address. Whoever runs the name picks its addresses, so it must not
	// reach a private one even when no rule lists that range.
	opens := named && !inAny(nonPublicNets, dst)
	for i := range f.Rules {
		r := &f.Rules[i]
		if !r.matches(dst, to) {
			continue
		}
		if r.Accept || opens && r.catchAll() {
			return Verdict{Accept: true}
		}
		return Verdict{Reason: r.Reason}
	}
	if f.DefaultAccept || opens && f.DefaultReason == ReasonDefaultNone {
		return Verdict{Accept: true}
	}
	return Verdict{Reason: f.DefaultReason}
}

// judgeHost judges one of the host's addresses: only an exact rule opens
// it, and never for a DNS answer.
func (f *File) judgeHost(dst netip.Addr, to *endpoint, reason string) Verdict {
	if to != nil {
		if r := f.exact(dst, to); r != nil {
			if r.Accept {
				return Verdict{Accept: true}
			}
			reason = r.Reason
		}
	}
	return Verdict{Reason: reason}
}

func (f *File) blockHostAddrs() bool {
	return f.BlockHostAddrs == nil || *f.BlockHostAddrs
}

// exact is the first rule that names exactly dst (a /32 or /128) and
// matches to.
func (f *File) exact(dst netip.Addr, to *endpoint) *Rule {
	for i := range f.Rules {
		r := &f.Rules[i]
		if r.prefix.Bits() == dst.BitLen() && r.prefix.Addr() == dst && r.matches(dst, to) {
			return r
		}
	}
	return nil
}

// catchAll reports whether r is the refusal of everything no other rule
// names (cua writes it as 0.0.0.0/0 and ::/0).
func (r *Rule) catchAll() bool {
	return !r.Accept && r.prefix.Bits() == 0 && r.Reason == ReasonDefaultNone
}

// matches reports whether r decides dst. Without an endpoint (a DNS
// answer) only a rule for every port and protocol does.
func (r *Rule) matches(dst netip.Addr, to *endpoint) bool {
	if !r.prefix.Contains(dst) {
		return false
	}
	if to == nil {
		return r.Proto == "" && len(r.Ports) == 0
	}
	if r.Proto != "" && r.Proto != to.proto {
		return false
	}
	return len(r.Ports) == 0 || slices.Contains(r.Ports, to.port)
}
