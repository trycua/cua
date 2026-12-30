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
// pkg/virtualnetwork/virtualnetwork.go and pkg/virtualnetwork/services.go.
// Changes by Cua: the stack's TCP and UDP handlers are the policy-checked
// forwarders of this package (no NAT table, no ICMP forwarder, no HTTP
// API; port forwards come from the configuration only), its DNS service is
// this package's filtering resolver, DHCP is optional, and one VM's port
// (port.go) takes the place of the switch.

// Package gateway is the Cua network gateway: a user-mode network (gVisor's
// netstack, through gvisor-tap-vsock's link and DHCP) for one VM,
// where every connection the guest opens is checked against the rules
// (policy package) before the gateway dials it from the host.
package gateway

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/netip"
	"os"
	"slices"
	"sync"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/tap"
	"github.com/containers/gvisor-tap-vsock/pkg/types"
	log "github.com/sirupsen/logrus"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/network/arp"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
	"gvisor.dev/gvisor/pkg/tcpip/transport/tcp"
	"gvisor.dev/gvisor/pkg/tcpip/transport/udp"

	"github.com/trycua/cua/libs/cua/netgw/internal/config"
	"github.com/trycua/cua/libs/cua/netgw/internal/events"
	"github.com/trycua/cua/libs/cua/netgw/internal/policy"
	"github.com/trycua/cua/libs/cua/netgw/internal/tree"
)

// Gateway is one VM's network.
type Gateway struct {
	cfg     *config.Config
	stack   *stack.Stack
	port    *port
	rules   *policy.Store
	events  *events.Sink
	network policy.Network
	conns   *registry
	dns     *resolver
	// The names the resolver answered for each address ([bindings]).
	bound *bindings
	// The listeners of the published ports.
	forwards []net.Listener
	pool     *tap.IPPool
	// The VM's tree (nil: none): its running members, by tree address.
	tree *tree.Peers
	// closed is closed by Close.
	closed    chan struct{}
	closeOnce sync.Once

	// HostLoopback is where a connection to the host address goes when a
	// rule allows it (127.0.0.1; tests change it).
	HostLoopback netip.Addr

	dialTimeout time.Duration
	// dial opens the outbound side of a connection or flow (tests change
	// it).
	dial func(ctx context.Context, network, addr string) (net.Conn, error)
}

// New builds the network of cfg. The rules are checked on every new
// connection; a change of rules also closes the open connections they no
// longer allow.
func New(cfg *config.Config, rules *policy.Store, sink *events.Sink) (*Gateway, error) {
	subnet := netip.MustParsePrefix(cfg.Subnet)
	pool, err := tap.NewIPPool(cfg.Subnet)
	if err != nil {
		return nil, fmt.Errorf("subnet: %w", err)
	}
	if err := pool.Reserve(cfg.GatewayIP, cfg.GatewayMAC); err != nil {
		return nil, fmt.Errorf("gateway address: %w", err)
	}
	for ip, mac := range cfg.StaticLeases {
		if err := pool.Reserve(ip, mac); err != nil {
			return nil, fmt.Errorf("static lease %s: %w", ip, err)
		}
	}
	var virtualIPs []string
	var hostIP netip.Addr
	if cfg.HostIP != "" {
		hostIP = netip.MustParseAddr(cfg.HostIP)
		if cfg.HostIP != cfg.GatewayIP {
			virtualIPs = append(virtualIPs, cfg.HostIP)
			// Never leased: it stands for the host.
			if err := pool.Reserve(cfg.HostIP, "reserved:host"); err != nil {
				return nil, fmt.Errorf("host address: %w", err)
			}
		}
	}
	// More resolver addresses: the stack's own, answered for in ARP, never
	// leased.
	for _, ip := range cfg.DNSIPs {
		virtualIPs = append(virtualIPs, ip)
		if err := pool.Reserve(ip, "reserved:dns"); err != nil {
			return nil, fmt.Errorf("dns address %s: %w", ip, err)
		}
	}
	hostAddrs, err := hostAddrs(net.InterfaceAddrs)
	if err != nil {
		return nil, fmt.Errorf("host addresses: %w", err)
	}
	link, err := tap.NewLinkEndpoint(false, uint32(cfg.MTU), cfg.GatewayMAC, cfg.GatewayIP, virtualIPs)
	if err != nil {
		return nil, fmt.Errorf("link: %w", err)
	}
	device := &port{link: link}
	link.Connect(device)

	s := stack.New(stack.Options{
		NetworkProtocols:   []stack.NetworkProtocolFactory{ipv4.NewProtocol, arp.NewProtocol},
		TransportProtocols: []stack.TransportProtocolFactory{tcp.NewProtocol, udp.NewProtocol},
	})
	if err := s.CreateNIC(1, link); err != nil {
		return nil, errors.New(err.String())
	}
	for _, ip := range append([]string{cfg.GatewayIP}, cfg.DNSIPs...) {
		if err := s.AddProtocolAddress(1, tcpip.ProtocolAddress{
			Protocol:          ipv4.ProtocolNumber,
			AddressWithPrefix: tcpip.AddrFrom4(netip.MustParseAddr(ip).As4()).WithPrefix(),
		}, stack.AddressProperties{}); err != nil {
			return nil, errors.New(err.String())
		}
	}
	// Spoofing and promiscuous mode: the stack answers for every
	// destination, so the forwarders see each connection the guest opens.
	s.SetSpoofing(1, true)
	s.SetPromiscuousMode(1, true)
	sub, err := tcpip.NewSubnet(
		tcpip.AddrFrom4(subnet.Masked().Addr().As4()),
		tcpip.MaskFromBytes(net.CIDRMask(subnet.Bits(), 32)),
	)
	if err != nil {
		return nil, fmt.Errorf("subnet: %w", err)
	}
	s.SetRouteTable([]tcpip.Route{{Destination: sub, NIC: 1}})

	g := &Gateway{
		cfg:    cfg,
		stack:  s,
		port:   device,
		rules:  rules,
		events: sink,
		network: policy.Network{
			Subnet:    subnet.Masked(),
			HostIP:    hostIP,
			HostAddrs: hostAddrs,
		},
		conns:        newRegistry(maxFlows),
		bound:        newBindings(),
		pool:         pool,
		closed:       make(chan struct{}),
		HostLoopback: netip.MustParseAddr("127.0.0.1"),
		dialTimeout:  time.Duration(cfg.TCPConnectTimeoutSecs) * time.Second,
		dial:         (&net.Dialer{}).DialContext,
	}
	if cfg.Tree != nil {
		g.tree = tree.Open(cfg.Tree.Peers)
		// A member that left the tree is no longer reachable.
		g.tree.OnChange(func() { g.recheck(rules.Current()) })
	}
	s.SetTransportProtocolHandler(tcp.ProtocolNumber, g.tcpForwarder().HandlePacket)
	s.SetTransportProtocolHandler(udp.ProtocolNumber, g.udpForwarder().HandlePacket)
	rules.OnChange(g.recheck)

	if g.dns, err = newResolver(g); err != nil {
		return nil, fmt.Errorf("dns: %w", err)
	}
	for _, f := range cfg.Forwards {
		if err := g.publish(f.Host, netip.MustParseAddrPort(f.Guest)); err != nil {
			g.Close()
			return nil, fmt.Errorf("forward %s: %w", f.Host, err)
		}
	}
	if cfg.DHCP {
		srv, err := newDHCPServer(&types.Configuration{
			MTU:               cfg.MTU,
			Subnet:            cfg.Subnet,
			GatewayIP:         cfg.GatewayIP,
			GatewayMacAddress: cfg.GatewayMAC,
			DNSSearchDomains:  cfg.SearchDomains,
			DHCPStaticLeases:  cfg.StaticLeases,
		}, s, pool)
		if err != nil {
			return nil, fmt.Errorf("dhcp: %w", err)
		}
		go func() {
			if err := srv.Serve(); err != nil && !g.isClosed() {
				log.Errorf("dhcp: %v", err)
			}
		}()
	}
	return g, nil
}

// ServeTree takes the tree's connections on the configured ingress socket
// and follows the peers file, until ctx ends. Nothing without a tree.
func (g *Gateway) ServeTree(ctx context.Context) error {
	if g.cfg.Tree == nil || g.tree == nil {
		return nil
	}
	ln, err := tree.Listen(g.cfg.Tree.Ingress)
	if err != nil {
		return fmt.Errorf("tree ingress %s: %w", g.cfg.Tree.Ingress, err)
	}
	guest := netip.MustParseAddr(g.cfg.Tree.GuestIP)
	go func() {
		<-ctx.Done()
		ln.Close()
		os.Remove(g.cfg.Tree.Ingress)
	}()
	go g.tree.Watch(time.Second, ctx.Done(), func(err error) {
		log.Errorf("tree peers not reloaded (the previous ones stay): %v", err)
	})
	go tree.Serve(ln, g.tree, func(ctx context.Context, port uint16) (net.Conn, error) {
		return gonet.DialContextTCP(ctx, g.stack, tcpip.FullAddress{
			NIC:  1,
			Addr: tcpip.AddrFrom4(guest.As4()),
			Port: port,
		}, ipv4.ProtocolNumber)
	}, g.dialTimeout)
	return nil
}

// treeSocket is the ingress of tree member dst, when it is one.
func (g *Gateway) treeSocket(dst netip.Addr) (string, bool) {
	if g.tree == nil {
		return "", false
	}
	return g.tree.Socket(dst)
}

// Close stops the published ports, the open connections and flows, and the
// network itself.
func (g *Gateway) Close() error {
	g.closeOnce.Do(func() { close(g.closed) })
	var errs []error
	for _, ln := range g.forwards {
		if err := ln.Close(); !errors.Is(err, net.ErrClosed) {
			errs = append(errs, err)
		}
	}
	for _, fl := range g.conns.snapshot() {
		fl.end()
	}
	g.stack.Close()
	return errors.Join(errs...)
}

// isClosed reports whether Close was called.
func (g *Gateway) isClosed() bool {
	select {
	case <-g.closed:
		return true
	default:
		return false
	}
}

// AcceptVfkit serves a Virtualization.framework file-handle device.
func (g *Gateway) AcceptVfkit(ctx context.Context, conn net.Conn) error {
	return g.port.serve(ctx, conn, false)
}

// AcceptQemu serves a QEMU -netdev stream connection.
func (g *Gateway) AcceptQemu(ctx context.Context, conn net.Conn) error {
	return g.port.serve(ctx, conn, true)
}

// judge is the answer of rules f for fl: for the names its address was
// bound to when it opened, and for those it is bound to now. What the rules
// allow in the tree's range goes to a running member of this VM's tree
// only, over TCP, never to the host's network.
func (g *Gateway) judge(f *policy.File, fl *flow) policy.Verdict {
	names := append(slices.Clone(fl.names), g.bound.names(fl.dst)...)
	v := f.DecideNamed(&g.network, fl.proto, fl.dst, fl.port, names)
	if v.Accept && tree.Range.Contains(fl.dst) {
		if fl.proto != policy.TCP {
			return policy.Verdict{Reason: tree.ReasonTCPOnly}
		}
		if _, ok := g.treeSocket(fl.dst); !ok {
			return policy.Verdict{Reason: tree.ReasonOtherTree}
		}
	}
	return v
}

// decide is the answer of the rules in force, with an event when they
// refuse.
func (g *Gateway) decide(fl *flow) policy.Verdict {
	v := g.judge(g.rules.Current(), fl)
	if !v.Accept {
		g.refused(fl, v.Reason)
	}
	return v
}

func (g *Gateway) refused(fl *flow, reason string) {
	g.events.Emit(events.Blocked, reason, string(fl.proto), netip.AddrPortFrom(fl.dst, fl.port))
	log.Debugf("refused %s %s: %s", fl.proto, netip.AddrPortFrom(fl.dst, fl.port), reason)
}

// admit registers fl, which the rules just allowed, before anything is
// dialled for it. False: the VM is at its limit, or the rules changed.
//
// From here on no change of rules misses fl. The store puts new rules in
// force first and calls recheck second, so new rules are either the ones a
// later decide reads, or their recheck finds fl registered and closes it
// (cancelling its dial).
func (g *Gateway) admit(fl *flow) bool {
	if !g.conns.add(fl) {
		g.refused(fl, policy.ReasonFlowLimit)
		return false
	}
	if !g.decide(fl).Accept {
		fl.end()
		return false
	}
	return true
}

// recheck closes the connections and flows the new rules refuse, those
// still being dialled included.
func (g *Gateway) recheck(f *policy.File) {
	for _, fl := range g.conns.snapshot() {
		if v := g.judge(f, fl); !v.Accept {
			g.refused(fl, v.Reason)
			fl.end()
		}
	}
}

// hostAddrs lists the host's interface addresses, refreshed at most every
// two seconds (they change when the host changes networks). It fails when
// they cannot be listed at all: without a first list the guest would reach
// the host through them. Later, the last list stands in for one that fails.
func hostAddrs(list func() ([]net.Addr, error)) (func() []netip.Addr, error) {
	read := func() ([]netip.Addr, error) {
		addrs, err := list()
		if err != nil {
			return nil, err
		}
		out := make([]netip.Addr, 0, len(addrs))
		for _, a := range addrs {
			if p, err := netip.ParsePrefix(a.String()); err == nil {
				out = append(out, p.Addr().Unmap().WithZone(""))
			}
		}
		return out, nil
	}
	last, err := read()
	if err != nil {
		return nil, err
	}
	at := time.Now()
	var mu sync.Mutex
	return func() []netip.Addr {
		mu.Lock()
		defer mu.Unlock()
		if time.Since(at) < 2*time.Second {
			return last
		}
		now, err := read()
		if err != nil {
			log.Warnf("host addresses: %v", err)
			return last
		}
		last, at = now, time.Now()
		return last
	}, nil
}

func toAddr(a tcpip.Address) netip.Addr {
	ip, _ := netip.AddrFromSlice(a.AsSlice())
	return ip.Unmap()
}
