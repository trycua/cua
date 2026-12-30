// Copyright The gvisor-tap-vsock Authors.
// Copyright Cua AI, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may
// not use this file except in compliance with the License. You may obtain a
// copy of the License at http://www.apache.org/licenses/LICENSE-2.0 (also in
// libs/cua/netgw/LICENSES/Apache-2.0-gvisor-tap-vsock.txt).
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//
// MODIFIED: adapted from gvisor-tap-vsock v0.9.0,
// pkg/services/forwarder/tcp.go, udp.go and udp_proxy.go.
// Changes by Cua: every new TCP connection and UDP flow is checked against
// the rules before the gateway dials it (a refused TCP connection is
// reset, a refused UDP flow dropped, and both reported); the host address
// leads to the host's loopback only when the rules allow it (no NAT
// table); connections and flows are tracked from before they are dialled
// (flows.go), so a change of rules can cancel or close them and one VM's
// number of them is limited; a connection one side has left does not wait
// for the other forever (tree.Splice); the outbound connection is closed when the
// guest's endpoint cannot be made.

package gateway

import (
	"context"
	"errors"
	"io"
	"net"
	"net/netip"
	"strconv"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/services/forwarder"
	log "github.com/sirupsen/logrus"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/header"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/transport/tcp"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"
	"gvisor.dev/gvisor/pkg/waiter"

	"github.com/trycua/cua/libs/cua/netgw/internal/policy"
	"github.com/trycua/cua/libs/cua/netgw/internal/serve"
	"github.com/trycua/cua/libs/cua/netgw/internal/tree"
)

// Most TCP connections being dialled at once.
const tcpMaxInFlight = 128

func (g *Gateway) target(v policy.Verdict, dst netip.Addr, port uint16) string {
	if v.ToHostLoopback {
		dst = g.HostLoopback
	}
	return net.JoinHostPort(dst.String(), strconv.Itoa(int(port)))
}

func (g *Gateway) tcpForwarder() *tcp.Forwarder {
	return tcp.NewForwarder(g.stack, 0, tcpMaxInFlight, func(r *tcp.ForwarderRequest) {
		id := r.ID()
		dst, port := toAddr(id.LocalAddress), id.LocalPort
		fl := g.newFlow(policy.TCP, dst, port)
		v := g.decide(fl)
		if !v.Accept {
			r.Complete(true)
			return
		}
		addr := g.target(v, dst, port)
		dial := func(ctx context.Context) (net.Conn, error) { return g.dial(ctx, "tcp", addr) }
		if tree.Range.Contains(dst) {
			dial = func(ctx context.Context) (net.Conn, error) {
				sock, ok := g.treeSocket(dst)
				if !ok {
					return nil, errors.New("not a running member of the tree")
				}
				return tree.Dial(ctx, sock, g.tree.Self(), port)
			}
		}
		if !g.admit(fl) {
			r.Complete(true)
			return
		}
		defer fl.end()
		ctx, cancel := context.WithTimeout(fl.ctx, g.dialTimeout)
		outbound, err := dial(ctx)
		cancel()
		if err != nil {
			log.Tracef("dial %s: %v", addr, err)
			r.Complete(true)
			return
		}
		// The connection goes on only if fl still holds, by the rules in
		// force now that the dial is over.
		if !fl.attach(outbound) || !g.decide(fl).Accept {
			r.Complete(true)
			return
		}
		var wq waiter.Queue
		ep, tcpErr := r.CreateEndpoint(&wq)
		r.Complete(false)
		if tcpErr != nil {
			if _, ok := tcpErr.(*tcpip.ErrConnectionRefused); ok {
				log.Debugf("guest endpoint: %v", tcpErr)
			} else {
				log.Errorf("guest endpoint: %v", tcpErr)
			}
			return
		}
		guest := gonet.NewTCPConn(&wq, ep)
		if !fl.attach(guest) {
			return
		}
		tree.Splice(guest, outbound)
	})
}

// publishDialTimeout bounds the connection to a published guest port.
const publishDialTimeout = 10 * time.Second

// publish carries connections to host, on the host's loopback, to the
// guest's port until Close.
func (g *Gateway) publish(host string, guest netip.AddrPort) error {
	ln, err := net.Listen("tcp", host)
	if err != nil {
		return err
	}
	g.forwards = append(g.forwards, ln)
	to := tcpip.FullAddress{NIC: 1, Addr: tcpip.AddrFrom4(guest.Addr().As4()), Port: guest.Port()}
	go serve.Accept(ln, func(c net.Conn) {
		go func() {
			ctx, cancel := context.WithTimeout(context.Background(), publishDialTimeout)
			in, err := gonet.DialContextTCP(ctx, g.stack, to, ipv4.ProtocolNumber)
			cancel()
			if err != nil {
				log.Debugf("published port %s: %v", host, err)
				c.Close()
				return
			}
			tree.Splice(c, in)
		}()
	})
	return nil
}

func (g *Gateway) udpForwarder() *udp.Forwarder {
	return udp.NewForwarder(g.stack, func(r *udp.ForwarderRequest) bool {
		id := r.ID()
		if id.LocalAddress == header.IPv4Broadcast {
			return true
		}
		dst, port := toAddr(id.LocalAddress), id.LocalPort
		fl := g.newFlow(policy.UDP, dst, port)
		v := g.decide(fl)
		if !v.Accept {
			return true
		}
		if !g.admit(fl) {
			return true
		}
		var wq waiter.Queue
		ep, tcpErr := r.CreateEndpoint(&wq)
		if tcpErr != nil {
			fl.end()
			if _, ok := tcpErr.(*tcpip.ErrConnectionRefused); ok {
				log.Debugf("guest endpoint: %v", tcpErr)
			} else {
				log.Errorf("guest endpoint: %v", tcpErr)
			}
			return false
		}
		target := g.target(v, dst, port)
		p, _ := forwarder.NewUDPProxy(&idleListener{underlying: gonet.NewUDPConn(&wq, ep), flow: fl}, func(net.Addr) (net.Conn, error) {
			return g.dialUDP(fl, target)
		})
		if !fl.attach(p) {
			return true
		}
		go func() {
			p.Run()
			// Datagrams of this flow that arrive from here on start a new
			// request (and a new check).
			fl.end()
		}()
		return true
	})
}

// dialUDP opens the outbound socket of fl, if fl still holds by the rules
// in force. The proxy calls it with its table locked, and closing the proxy
// takes that lock: never call fl.end here.
func (g *Gateway) dialUDP(fl *flow, target string) (net.Conn, error) {
	c, err := g.dial(fl.ctx, "udp", target)
	if err != nil {
		return nil, err
	}
	out := &flowConn{Conn: c, flow: fl}
	if !fl.attach(out) {
		return nil, net.ErrClosed
	}
	if !g.decide(fl).Accept {
		out.Close()
		go fl.end()
		return nil, net.ErrClosed
	}
	return out, nil
}

// flowConn is a part of a flow that may close before the flow does.
type flowConn struct {
	net.Conn
	flow *flow
}

func (c *flowConn) Close() error {
	c.flow.detach(c)
	return c.Conn.Close()
}

// idleListener ends a UDP flow after forwarder.UDPConnTrackTimeout without
// traffic (gvisor-tap-vsock's autoStoppingListener).
type idleListener struct {
	underlying interface {
		ReadFrom(b []byte) (int, net.Addr, error)
		WriteTo(b []byte, addr net.Addr) (int, error)
		SetReadDeadline(t time.Time) error
		io.Closer
	}
	flow *flow
}

func (l *idleListener) ReadFrom(b []byte) (int, net.Addr, error) {
	_ = l.underlying.SetReadDeadline(time.Now().Add(forwarder.UDPConnTrackTimeout))
	n, from, err := l.underlying.ReadFrom(b)
	if err == nil {
		l.flow.touch()
	}
	return n, from, err
}

func (l *idleListener) WriteTo(b []byte, addr net.Addr) (int, error) {
	_ = l.underlying.SetReadDeadline(time.Now().Add(forwarder.UDPConnTrackTimeout))
	l.flow.touch()
	return l.underlying.WriteTo(b, addr)
}

func (l *idleListener) SetReadDeadline(t time.Time) error {
	return l.underlying.SetReadDeadline(t)
}

func (l *idleListener) Close() error {
	return l.underlying.Close()
}
