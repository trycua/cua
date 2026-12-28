// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package gateway

import (
	"fmt"
	"net"
	"net/netip"
	"slices"
	"sync/atomic"
	"time"

	"github.com/miekg/dns"
)

// resolvConf lists the host's name servers. The host rewrites it when it
// changes networks (Wi-Fi, a VPN, Tailscale). There is none on Windows.
const resolvConf = "/etc/resolv.conf"

// upstreamInterval is how often resolvConf is read again.
const upstreamInterval = 2 * time.Second

// upstreams are the name servers questions are forwarded to ("ip:port"):
// the configured ones, or the host's, which watch keeps current. (A and
// AAAA go through the host's own resolver, which follows it already.)
//
// Questions only load the current list, so reading the file never holds one
// up.
type upstreams struct {
	path    string // "": the configured ones, which stay
	servers atomic.Pointer[[]string]
}

func openUpstreams(configured []string, path string) *upstreams {
	u := &upstreams{}
	u.servers.Store(&configured)
	if len(configured) == 0 {
		u.path = path
		// watch reports the error if it lasts.
		_ = u.reload()
	}
	return u
}

// current is the list in force; callers do not change it.
func (u *upstreams) current() []string {
	return *u.servers.Load()
}

// reload reads the file. The list in force stays when that fails or the file
// names no server (the host is between networks).
func (u *upstreams) reload() error {
	conf, err := dns.ClientConfigFromFile(u.path)
	if err != nil {
		return err
	}
	var servers []string
	for _, s := range conf.Servers {
		if _, err := netip.ParseAddr(s); err == nil {
			servers = append(servers, net.JoinHostPort(s, conf.Port))
		}
	}
	if len(servers) == 0 {
		return fmt.Errorf("%s: no name server", u.path)
	}
	if !slices.Equal(servers, u.current()) {
		u.servers.Store(&servers)
	}
	return nil
}

// watch reloads every interval until stop closes; report gets each error
// once until it changes or a reload succeeds.
func (u *upstreams) watch(interval time.Duration, stop <-chan struct{}, report func(error)) {
	if u.path == "" {
		return
	}
	t := time.NewTicker(interval)
	defer t.Stop()
	var lastErr string
	for {
		select {
		case <-stop:
			return
		case <-t.C:
		}
		if err := u.reload(); err == nil {
			lastErr = ""
		} else if err.Error() != lastErr {
			lastErr = err.Error()
			report(err)
		}
	}
}
