// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package gateway

import (
	"context"
	"net"
	"net/netip"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/trycua/cua/libs/cua/netgw/internal/events"
	"github.com/trycua/cua/libs/cua/netgw/internal/policy"
)

const (
	remoteIP   = "93.184.216.34"
	denyRemote = `{"version":1,"default_accept":true,"rules":[{"net":"` + remoteIP + `/32","accept":false,"reason":"user:deny"}]}`
)

func eventually(t *testing.T, what string, ok func() bool) {
	t.Helper()
	for deadline := time.Now().Add(patience); time.Now().Before(deadline); time.Sleep(5 * time.Millisecond) {
		if ok() {
			return
		}
	}
	t.Fatalf("never: %s", what)
}

// closeSpy reports when a connection is closed and counts what was written.
type closeSpy struct {
	net.Conn
	once    sync.Once
	closed  chan struct{}
	written atomic.Int64
}

func (c *closeSpy) Write(b []byte) (int, error) {
	c.written.Add(int64(len(b)))
	return c.Conn.Write(b)
}

func (c *closeSpy) Close() error {
	c.once.Do(func() { close(c.closed) })
	return c.Conn.Close()
}

func spy(t *testing.T) *closeSpy {
	near, far := net.Pipe()
	t.Cleanup(func() { far.Close() })
	go func() { _, _ = far.Read(make([]byte, 1500)) }()
	return &closeSpy{Conn: near, closed: make(chan struct{})}
}

func waitClosed(t *testing.T, c <-chan struct{}, what string) {
	t.Helper()
	select {
	case <-c:
	case <-time.After(patience):
		t.Fatalf("%s: not closed", what)
	}
}

func TestTightenedRulesCancelATCPDial(t *testing.T) {
	h := newHarness(t, openRules)
	h.gw.dialTimeout = time.Minute
	dialling := make(chan struct{})
	h.gw.dial = func(ctx context.Context, _, _ string) (net.Conn, error) {
		close(dialling)
		<-ctx.Done()
		return nil, ctx.Err()
	}
	got := make(chan error, 1)
	go func() { _, err := h.dialTCP(remoteIP, 443); got <- err }()
	<-dialling
	if h.gw.Open() != 1 {
		t.Fatal("a connection being dialled is not registered")
	}
	h.reload(denyRemote)
	refused(t, <-got)
	h.waitEvent(events.Blocked, policy.ReasonUserDeny, remoteIP+":443")
	eventually(t, "no flow left", func() bool { return h.gw.Open() == 0 })
}

// The dial that won: it connected as the rules changed.
func TestATCPDialThatOutlivesTheRulesIsNotUsed(t *testing.T) {
	h := newHarness(t, openRules)
	out := spy(t)
	dialling, finish := make(chan struct{}), make(chan struct{})
	h.gw.dial = func(context.Context, string, string) (net.Conn, error) {
		close(dialling)
		<-finish
		return out, nil
	}
	got := make(chan error, 1)
	go func() { _, err := h.dialTCP(remoteIP, 443); got <- err }()
	<-dialling
	h.reload(denyRemote)
	close(finish)
	refused(t, <-got)
	waitClosed(t, out.closed, "the outbound connection")
	if n := out.written.Load(); n != 0 {
		t.Fatalf("%d bytes went out", n)
	}
}

func TestTightenedRulesEndAUDPFlowBeingDialled(t *testing.T) {
	for _, late := range []bool{false, true} {
		h := newHarness(t, openRules)
		out := spy(t)
		dialling := make(chan struct{})
		finish := make(chan struct{})
		var dials atomic.Int32
		h.gw.dial = func(ctx context.Context, _, _ string) (net.Conn, error) {
			if dials.Add(1) == 1 {
				close(dialling)
			}
			if late {
				<-finish
				return out, nil
			}
			<-ctx.Done()
			return nil, ctx.Err()
		}
		c := h.dialUDP(remoteIP, 443)
		defer c.Close()
		_, _ = c.Write([]byte("secret"))
		<-dialling
		reloaded := make(chan struct{})
		go func() { h.reload(denyRemote); close(reloaded) }()
		// Closing the proxy waits for the dialler, so the late dial has to
		// end for the reload to.
		eventually(t, "the new rules", func() bool {
			return !h.store.Current().Decide(&h.gw.network, policy.UDP, netip.MustParseAddr(remoteIP), 443).Accept
		})
		close(finish)
		waitClosed(t, reloaded, "the reload")
		if late {
			waitClosed(t, out.closed, "the outbound socket")
			if n := out.written.Load(); n != 0 {
				t.Fatalf("%d bytes went out", n)
			}
		}
		eventually(t, "no flow left", func() bool { return h.gw.Open() == 0 })
		_, _ = c.Write([]byte("again"))
		h.waitEvent(events.Blocked, policy.ReasonUserDeny, remoteIP+":443")
		if n := dials.Load(); n != 1 {
			t.Fatalf("%d dials", n)
		}
	}
}

// The gap before registration: the rules change after the first answer.
func TestRulesTightenedBeforeAdmissionRefuse(t *testing.T) {
	h := newHarness(t, openRules)
	fl := h.gw.newFlow(policy.TCP, netip.MustParseAddr(remoteIP), 443)
	if !h.gw.decide(fl).Accept {
		t.Fatal("refused")
	}
	h.reload(denyRemote)
	if h.gw.admit(fl) {
		t.Fatal("admitted by the old rules")
	}
	if h.gw.Open() != 0 || fl.ctx.Err() == nil {
		t.Fatal("the refused flow was not ended")
	}
}

// Many connections opened while the rules tighten: none survives.
func TestNoConnectionSurvivesAConcurrentReload(t *testing.T) {
	port := echo(t, "127.0.0.1:0")
	h := newHarness(t, openRules)
	h.dialsTo("127.0.0.1:" + itoa(port))
	var wg sync.WaitGroup
	conns := make(chan net.Conn, 64)
	for i := range 64 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			time.Sleep(time.Duration(i) * 200 * time.Microsecond)
			if c, err := h.dialTCP(remoteIP, 443); err == nil {
				conns <- c
			}
		}()
	}
	time.Sleep(6 * time.Millisecond)
	h.reload(denyRemote)
	wg.Wait()
	close(conns)
	for c := range conns {
		_ = c.SetReadDeadline(time.Now().Add(patience))
		_, err := c.Read(make([]byte, 1))
		if ne, ok := err.(net.Error); err == nil || ok && ne.Timeout() {
			t.Fatal("a connection survived the new rules")
		}
		c.Close()
	}
	eventually(t, "no flow left", func() bool { return h.gw.Open() == 0 })
}

func TestTheRegistryEvictsTheLongestIdleUDPFlow(t *testing.T) {
	now := time.Hour
	r := newRegistry(3)
	r.clock = func() time.Duration { return now }
	g := &Gateway{conns: r, bound: newBindings()}
	open := func(proto policy.Proto) *flow {
		return g.newFlow(proto, netip.MustParseAddr(remoteIP), 443)
	}
	has := func(f *flow) bool { return f.ctx.Err() == nil }

	tcp, first, second := open(policy.TCP), open(policy.UDP), open(policy.UDP)
	for _, f := range []*flow{tcp, first, second} {
		if !r.add(f) {
			t.Fatal("refused below the limit")
		}
		now += time.Second
	}
	// None has been idle for udpIdle yet.
	if r.add(open(policy.TCP)) {
		t.Fatal("admitted over the limit")
	}
	now += udpIdle
	first.touch() // so the second is the idle one
	third := open(policy.TCP)
	if !r.add(third) || has(second) || !has(first) || !has(tcp) {
		t.Fatal("not the idle UDP flow made room")
	}
	if len(r.snapshot()) != 3 {
		t.Fatalf("%d flows open", len(r.snapshot()))
	}
	// The first carried a datagram just now; a TCP connection never yields.
	if r.add(open(policy.UDP)) {
		t.Fatal("an active flow made room")
	}
	now += udpIdle
	if !r.add(open(policy.UDP)) || has(first) {
		t.Fatal("the first is idle now")
	}
	// Ending a flow frees its place, once.
	tcp.end()
	tcp.end()
	if !r.add(open(policy.TCP)) || r.add(open(policy.TCP)) {
		t.Fatal("one place was free")
	}
}

func TestIdleUDPFlowsYieldInOrderOfTheirLastDatagram(t *testing.T) {
	now := time.Hour
	r := newRegistry(16)
	r.clock = func() time.Duration { return now }
	g := &Gateway{conns: r, bound: newBindings()}
	var flows []*flow
	for range 16 {
		f := g.newFlow(policy.UDP, netip.MustParseAddr(remoteIP), 443)
		if !r.add(f) {
			t.Fatal("refused below the limit")
		}
		flows = append(flows, f)
	}
	// Last used in the reverse of the order they opened in.
	for i := len(flows) - 1; i >= 0; i-- {
		now += time.Second
		flows[i].touch()
	}
	now += udpIdle
	for i := len(flows) - 1; i >= 0; i-- {
		if !r.add(g.newFlow(policy.TCP, netip.MustParseAddr(remoteIP), 443)) {
			t.Fatal("no idle flow made room")
		}
		for j, f := range flows {
			if ended := f.ctx.Err() != nil; ended != (j >= i) {
				t.Fatalf("after %d evictions, flow %d ended=%v", len(flows)-i, j, ended)
			}
		}
	}
}

func TestAVMsConnectionsAreLimited(t *testing.T) {
	port := echo(t, "127.0.0.1:0")
	pc, err := net.ListenPacket("udp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer pc.Close()
	h := newHarness(t, openRules)
	var skew atomic.Int64
	clock := h.gw.conns.clock
	h.gw.conns.clock = func() time.Duration { return clock() + time.Duration(skew.Load()) }
	h.gw.conns.limit = 2
	h.gw.dial = func(ctx context.Context, network, _ string) (net.Conn, error) {
		addr := "127.0.0.1:" + itoa(port)
		if network == "udp" {
			addr = pc.LocalAddr().String()
		}
		return (&net.Dialer{}).DialContext(ctx, network, addr)
	}
	first, err := h.dialTCP(remoteIP, 443)
	if err != nil {
		t.Fatal(err)
	}
	defer first.Close()
	u := h.dialUDP(remoteIP, 443)
	defer u.Close()
	if _, err := u.Write([]byte("hi")); err != nil {
		t.Fatal(err)
	}
	_ = pc.SetReadDeadline(time.Now().Add(patience))
	if _, _, err := pc.ReadFrom(make([]byte, 16)); err != nil {
		t.Fatal(err)
	}
	// Full, both in use: a reset, and an event that says why.
	_, err = h.dialTCP(remoteIP, 444)
	refused(t, err)
	h.waitEvent(events.Blocked, policy.ReasonFlowLimit, remoteIP+":444")
	roundTrip(t, first)

	// The UDP flow goes idle: it makes room.
	skew.Store(int64(udpIdle))
	second, err := h.dialTCP(remoteIP, 444)
	if err != nil {
		t.Fatal(err)
	}
	defer second.Close()
	roundTrip(t, second)
	roundTrip(t, first)
	if n := h.gw.Open(); n != 2 {
		t.Fatalf("%d open, at most 2", n)
	}
	// A closed connection gives its place back.
	first.Close()
	eventually(t, "a free place", func() bool { return h.gw.Open() == 1 })
	if _, err := u.Write([]byte("hi")); err != nil {
		t.Fatal(err)
	}
	_ = pc.SetReadDeadline(time.Now().Add(patience))
	if _, _, err := pc.ReadFrom(make([]byte, 16)); err != nil {
		t.Fatalf("the evicted flow does not start again: %v", err)
	}
}
