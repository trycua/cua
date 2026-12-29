// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package gateway

// The connections and UDP flows the guest has open, from before each is
// dialled until its last socket is closed: a change of rules ends the ones
// it refuses, and one VM holds at most maxFlows of them.

import (
	"context"
	"io"
	"net/netip"
	"sync"
	"sync/atomic"
	"time"

	"github.com/trycua/cua/libs/cua/netgw/internal/policy"
)

const (
	// maxFlows is the most TCP connections and UDP flows one VM has open
	// together. A browser keeps at most 256 connections and a package
	// install some dozens, so this leaves room for many of both, while the
	// sockets and buffers one guest can take from the host stay bounded.
	maxFlows = 2048
	// udpIdle is how long a UDP flow has carried nothing before it gives
	// its place to a new flow at the limit. (Below the limit it lives for
	// forwarder.UDPConnTrackTimeout.)
	udpIdle = 10 * time.Second
)

// flow is one TCP connection or UDP flow.
type flow struct {
	proto policy.Proto
	dst   netip.Addr
	port  uint16
	// names were bound to dst when the flow opened: they keep standing for
	// it after their binding has expired.
	names []string

	// ctx ends with the flow, and with it a dial in progress.
	ctx    context.Context
	cancel context.CancelFunc

	reg *registry
	// active is when a UDP flow last carried a datagram (registry.clock).
	active atomic.Int64

	mu    sync.Mutex
	ended bool
	parts map[io.Closer]struct{}
}

// newFlow describes a flow the guest asks for; admit registers it.
func (g *Gateway) newFlow(proto policy.Proto, dst netip.Addr, port uint16) *flow {
	ctx, cancel := context.WithCancel(context.Background())
	return &flow{
		proto:  proto,
		dst:    dst,
		port:   port,
		names:  g.bound.names(dst),
		ctx:    ctx,
		cancel: cancel,
		reg:    g.conns,
		parts:  map[io.Closer]struct{}{},
	}
}

// touch notes traffic.
func (f *flow) touch() {
	f.active.Store(int64(f.reg.clock()))
}

// attach makes c end with the flow. False: the flow has ended, and c is
// closed.
func (f *flow) attach(c io.Closer) bool {
	f.mu.Lock()
	ended := f.ended
	if !ended {
		f.parts[c] = struct{}{}
	}
	f.mu.Unlock()
	if ended {
		c.Close()
	}
	return !ended
}

// detach forgets c (it closed on its own).
func (f *flow) detach(c io.Closer) {
	f.mu.Lock()
	defer f.mu.Unlock()
	delete(f.parts, c)
}

// end cancels the flow's dial, closes its parts and gives up its place.
// Safe to call more than once.
func (f *flow) end() {
	f.mu.Lock()
	parts := f.parts
	f.ended, f.parts = true, nil
	f.mu.Unlock()
	f.cancel()
	// Not under the lock: closing a part may detach another.
	for c := range parts {
		c.Close()
	}
	f.reg.remove(f)
}

type registry struct {
	limit int
	// clock is the time since the registry was made (tests change it).
	clock func() time.Duration

	mu   sync.Mutex
	open map[*flow]struct{}
}

func newRegistry(limit int) *registry {
	start := time.Now()
	return &registry{
		limit: limit,
		clock: func() time.Duration { return time.Since(start) },
		open:  map[*flow]struct{}{},
	}
}

// add registers f. At the limit it ends the UDP flow that has been idle
// longest to make room; when none is idle it returns false.
func (r *registry) add(f *flow) bool {
	f.touch()
	r.mu.Lock()
	var evicted *flow
	if len(r.open) >= r.limit {
		if evicted = r.idlestLocked(); evicted == nil {
			r.mu.Unlock()
			return false
		}
		delete(r.open, evicted)
	}
	r.open[f] = struct{}{}
	r.mu.Unlock()
	if evicted != nil {
		evicted.end()
	}
	return true
}

// idlestLocked is the UDP flow idle longest, for at least udpIdle (nil:
// none).
func (r *registry) idlestLocked() *flow {
	var idlest *flow
	oldest := int64(r.clock() - udpIdle)
	for f := range r.open {
		if at := f.active.Load(); f.proto == policy.UDP && at <= oldest {
			idlest, oldest = f, at
		}
	}
	return idlest
}

func (r *registry) remove(f *flow) {
	r.mu.Lock()
	defer r.mu.Unlock()
	delete(r.open, f)
}

func (r *registry) snapshot() []*flow {
	r.mu.Lock()
	defer r.mu.Unlock()
	out := make([]*flow, 0, len(r.open))
	for f := range r.open {
		out = append(out, f)
	}
	return out
}

// Open is the number of open connections and flows (tests).
func (g *Gateway) Open() int {
	return len(g.conns.snapshot())
}
