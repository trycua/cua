// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package tree

import (
	"context"
	"io"
	"net/netip"
	"sync"
)

const (
	// MaxLinks is the most tree connections one VM carries in each
	// direction.
	MaxLinks = 2048
	// maxLinksPerMember is the most one member has open to this VM, so no
	// member can take the places of the others.
	maxLinksPerMember = 512
)

// Links are the tree connections that are open or being made, by the member
// at the other end: a change of the peers file ends the ones it no longer
// allows, and their number is limited.
type Links struct {
	limit, perMember int

	mu      sync.Mutex
	open    map[*Link]struct{}
	members map[netip.Addr]int
}

// NewLinks holds at most limit connections, perMember of them with one
// member.
func NewLinks(limit, perMember int) *Links {
	return &Links{
		limit:     limit,
		perMember: perMember,
		open:      map[*Link]struct{}{},
		members:   map[netip.Addr]int{},
	}
}

// Link is one connection. Its context ends with it, and with that a dial in
// progress.
type Link struct {
	Ctx    context.Context
	cancel context.CancelFunc
	links  *Links
	member netip.Addr

	mu    sync.Mutex
	ended bool
	parts []io.Closer
}

// Add registers a connection with member, before it is judged: a change of
// the peers file is then seen either by that judgement or by EndUnless.
// False: at the limit.
func (l *Links) Add(member netip.Addr) (*Link, bool) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if len(l.open) >= l.limit || l.members[member] >= l.perMember {
		return nil, false
	}
	k := &Link{links: l, member: member}
	k.Ctx, k.cancel = context.WithCancel(context.Background())
	l.open[k] = struct{}{}
	l.members[member]++
	return k, true
}

// EndUnless ends the connections with the members keep refuses.
func (l *Links) EndUnless(keep func(member netip.Addr) bool) {
	l.mu.Lock()
	var gone []*Link
	for k := range l.open {
		if !keep(k.member) {
			gone = append(gone, k)
		}
	}
	l.mu.Unlock()
	for _, k := range gone {
		k.End()
	}
}

func (l *Links) remove(k *Link) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if _, ok := l.open[k]; !ok {
		return
	}
	delete(l.open, k)
	if l.members[k.member]--; l.members[k.member] == 0 {
		delete(l.members, k.member)
	}
}

// Attach makes c end with the connection. False: it has ended, and c is
// closed.
func (k *Link) Attach(c io.Closer) bool {
	k.mu.Lock()
	ended := k.ended
	if !ended {
		k.parts = append(k.parts, c)
	}
	k.mu.Unlock()
	if ended {
		c.Close()
	}
	return !ended
}

// End closes the connection and gives up its place. Safe to call more than
// once.
func (k *Link) End() {
	k.mu.Lock()
	parts := k.parts
	k.ended, k.parts = true, nil
	k.mu.Unlock()
	k.cancel()
	for _, c := range parts {
		c.Close()
	}
	k.links.remove(k)
}
