// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package policy

import (
	"net/netip"
	"testing"
)

const allowed = "api.example.com."

// An allowed name with a catch-all refusal, in every form the catch-all
// takes: as rules, as the default, and behind the ranges cua lists.
var underNone = map[string]string{
	"rules": `{"version":1,"default_accept":true,"rules":[
		{"net":"0.0.0.0/0","accept":false,"reason":"default:none"},
		{"net":"::/0","accept":false,"reason":"default:none"}],
		"domains":{"allow":["*.example.com"]}}`,
	"default": `{"version":1,"default_accept":false,"rules":[],
		"domains":{"allow":["*.example.com"]}}`,
	"compiled": `{"version":1,"default_accept":true,"rules":[
		{"net":"169.254.169.254/32","accept":false,"reason":"platform:metadata"},
		{"net":"10.0.0.0/8","accept":false,"reason":"default:lan"},
		{"net":"192.168.0.0/16","accept":false,"reason":"default:lan"},
		{"net":"198.18.0.0/15","accept":false,"reason":"default:reserved"},
		{"net":"0.0.0.0/0","accept":false,"reason":"default:none"},
		{"net":"::/0","accept":false,"reason":"default:none"}],
		"domains":{"allow":["*.example.com"]}}`,
}

// both judges dst as an answer and as a connection for names, and fails
// unless they agree.
func both(t *testing.T, f *File, dst netip.Addr, names ...string) (bool, string) {
	t.Helper()
	strip, reason := f.StripAnswer(testNet, dst, names)
	for _, proto := range []Proto{TCP, UDP} {
		if v := f.DecideNamed(testNet, proto, dst, 443, names); v.Accept == strip || v.Reason != reason {
			t.Errorf("%s for %v: the answer is stripped=%v (%q), %s is %+v", dst, names, strip, reason, proto, v)
		}
	}
	return !strip, reason
}

func TestAnAllowedNameOpensPublicAddressesUnderNone(t *testing.T) {
	for form, rules := range underNone {
		f := mustParse(t, rules)
		for _, ip := range []string{"93.184.216.34", "2606:2800:220:1::1"} {
			if ok, reason := both(t, f, a(ip), allowed); !ok {
				t.Errorf("%s: %s refused for an allowed name: %s", form, ip, reason)
			}
			for _, names := range [][]string{nil, {"other.example.net."}} {
				if ok, reason := both(t, f, a(ip), names...); ok || reason != ReasonDefaultNone {
					t.Errorf("%s: %s for %v: accept=%v %q", form, ip, names, ok, reason)
				}
			}
		}
	}
}

// DNS rebinding: whoever runs an allowed name points it at an address of
// their choice. None of these may open, listed by a rule or not.
func TestAnAllowedNameNeverOpensAPrivateAddress(t *testing.T) {
	private := []netip.Addr{
		netip.AddrFrom4([4]byte{100, 64, 0, 1}), // CGNAT
		netip.AddrFrom4([4]byte{100, 127, 255, 254}),
		netip.AddrFrom4([4]byte{100, 100, 100, 200}),
	}
	for _, ip := range []string{
		"127.0.0.1", "127.8.8.8", "0.0.0.0", "::1", "::",
		"::ffff:127.0.0.1", "64:ff9b::7f00:1", "::127.0.0.1",
		"169.254.169.254", "169.254.170.2", "fd00:ec2::254", "168.63.129.16",
		"::ffff:169.254.169.254", "64:ff9b::a9fe:a9fe", "2002:a9fe:a9fe::1",
		"169.254.1.1", "fe80::1", "fec0::1",
		"10.0.0.1", "172.16.9.9", "172.31.255.254", "192.168.4.4", "fd12:3456::1",
		"::ffff:10.0.0.1", "64:ff9b::a00:1", "64:ff9b:1::a00:1",
		"192.0.0.1", "198.18.0.1", "198.19.0.7", "224.0.0.251", "240.0.0.1", "255.255.255.255", "ff02::1",
		"172.16.0.1", "172.16.0.6", // the gateway and the host's place on testNet
		"192.168.1.20", // the host's own address
	} {
		private = append(private, a(ip))
	}
	for form, rules := range underNone {
		f := mustParse(t, rules)
		for _, ip := range private {
			if ok, reason := both(t, f, ip, allowed); ok || reason == "" {
				t.Errorf("%s: %s opened for an allowed name", form, ip)
			}
		}
	}
}

// Only the catch-all yields to an allowed name.
func TestAnAllowedNameOverridesNoOtherDeny(t *testing.T) {
	ip := a("93.184.216.34")
	for _, reason := range []string{ReasonUserDeny, "default:lan", "default:reserved", "default:exit", "platform:other-tree"} {
		for _, net := range []string{"93.184.216.0/24", "0.0.0.0/0"} {
			f := mustParse(t, `{"version":1,"default_accept":true,"rules":[
				{"net":"`+net+`","accept":false,"reason":"`+reason+`"}],
				"domains":{"allow":["*.example.com"]}}`)
			if ok, got := both(t, f, ip, allowed); ok || got != reason {
				t.Errorf("%s %s: accept=%v %q", reason, net, ok, got)
			}
		}
	}
	// A narrower refusal is a deny of that range, whatever it is called.
	f := mustParse(t, `{"version":1,"default_accept":true,"rules":[
		{"net":"93.184.216.0/24","accept":false,"reason":"default:none"}],
		"domains":{"allow":["*.example.com"]}}`)
	if ok, _ := both(t, f, ip, allowed); ok {
		t.Error("a CIDR deny opened")
	}
	// A denied name wins over an allowed one with the same address.
	f = mustParse(t, `{"version":1,"default_accept":true,"rules":[],
		"domains":{"allow":["*.example.com"],"deny":["bad.example.com"]}}`)
	if ok, got := both(t, f, ip, allowed, "bad.example.com."); ok || got != ReasonUserDeny {
		t.Errorf("denied name: accept=%v %q", ok, got)
	}
}

// An exact rule opens the host for connections; an answer naming the host
// is still removed.
func TestAHostRuleKeepsNoAnswer(t *testing.T) {
	f := mustParse(t, `{"version":1,"default_accept":true,"rules":[
		{"net":"172.16.0.6/32","accept":true},{"net":"192.168.1.20/32","accept":true}],
		"domains":{"allow":["*.example.com"]}}`)
	for _, ip := range []string{"172.16.0.6", "192.168.1.20"} {
		if strip, _ := f.StripAnswer(testNet, a(ip), []string{allowed}); !strip {
			t.Errorf("%s kept in an answer", ip)
		}
		if v := f.Decide(testNet, TCP, a(ip), 80); !v.Accept {
			t.Errorf("%s: %+v", ip, v)
		}
	}
}

// A rule ValidDomain accepts takes effect however it is written: a deny with
// a space in it passed the check and then matched nothing.
func TestDomainsAreNormalized(t *testing.T) {
	f, err := Parse([]byte(`{"version":1,"rules":[],"default_accept":true,
		"domains":{"deny":[" Evil.example. ","\t*.Bad.example"],"allow":[" ok.example "]}}`))
	if err != nil {
		t.Fatal(err)
	}
	for name, want := range map[string]int{
		"evil.example.":  -1,
		"a.bad.example.": -1,
		"ok.example.":    1,
		"other.example.": 0,
	} {
		if got := f.DomainVerdict(name); got != want {
			t.Errorf("%s: %d, want %d", name, got, want)
		}
	}
	if f.DNSAllowed("evil.example.") {
		t.Error("a denied name is resolved")
	}
}
