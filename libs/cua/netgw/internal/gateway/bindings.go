// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package gateway

// Which names the gateway's resolver answered with which addresses, for as
// long as each answer lives: a rule by name applies to the addresses its
// name resolved to here, never to an address the guest found elsewhere.
// (The pattern of binding allowed names to the addresses a resolver the
// platform controls returned follows perplexityai/SPACE, Apache-2.0; no
// code is taken from it.)

import (
	"net/netip"
	"slices"
	"sync"
	"time"
)

const (
	// The life of a binding, whatever the answer's TTL says.
	minBindTTL = 60 * time.Second
	maxBindTTL = 300 * time.Second
	// Limits, so a guest can't grow the table without bound.
	maxBoundAddrs   = 4096
	maxNamesPerAddr = 32
)

type bindings struct {
	mu  sync.Mutex
	now func() time.Time
	m   map[netip.Addr]map[string]time.Time
}

func newBindings() *bindings {
	return &bindings{now: time.Now, m: map[netip.Addr]map[string]time.Time{}}
}

// add binds name to ip for ttl (clamped to 60..300 s).
func (b *bindings) add(ip netip.Addr, name string, ttl time.Duration) {
	ttl = min(max(ttl, minBindTTL), maxBindTTL)
	b.mu.Lock()
	defer b.mu.Unlock()
	now := b.now()
	names := b.m[ip]
	if names == nil {
		if len(b.m) >= maxBoundAddrs {
			b.makeRoomLocked(now)
		}
		names = map[string]time.Time{}
		b.m[ip] = names
	}
	if _, ok := names[name]; !ok && len(names) >= maxNamesPerAddr {
		// The expired and the next to expire give way: an address many
		// names share (a CDN's) must keep taking new ones.
		first := ""
		for n, until := range names {
			if !until.After(now) {
				delete(names, n)
			} else if first == "" || until.Before(names[first]) {
				first = n
			}
		}
		if len(names) >= maxNamesPerAddr {
			delete(names, first)
		}
	}
	names[name] = now.Add(ttl)
}

// names are the live names bound to ip.
func (b *bindings) names(ip netip.Addr) []string {
	b.mu.Lock()
	defer b.mu.Unlock()
	now := b.now()
	var out []string
	for name, until := range b.m[ip] {
		if until.After(now) {
			out = append(out, name)
		}
	}
	return out
}

// makeRoomLocked drops the expired bindings, and when that is not enough,
// the eighth of the addresses that would expire first (so a full table is
// not searched for every new address).
func (b *bindings) makeRoomLocked(now time.Time) {
	type bound struct {
		ip    netip.Addr
		until time.Time
	}
	live := make([]bound, 0, len(b.m))
	for ip, names := range b.m {
		var last time.Time
		for name, until := range names {
			if !until.After(now) {
				delete(names, name)
			} else if until.After(last) {
				last = until
			}
		}
		if len(names) == 0 {
			delete(b.m, ip)
		} else {
			live = append(live, bound{ip, last})
		}
	}
	if len(live) < maxBoundAddrs {
		return
	}
	slices.SortFunc(live, func(x, y bound) int { return x.until.Compare(y.until) })
	for _, x := range live[:maxBoundAddrs/8] {
		delete(b.m, x.ip)
	}
}
