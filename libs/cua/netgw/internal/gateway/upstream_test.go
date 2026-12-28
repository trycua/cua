// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package gateway

import (
	"os"
	"path/filepath"
	"slices"
	"sync/atomic"
	"testing"
	"time"

	"github.com/miekg/dns"
)

func replaceFile(t *testing.T, path, s string) {
	t.Helper()
	if err := os.WriteFile(path+".tmp", []byte(s), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(path+".tmp", path); err != nil {
		t.Fatal(err)
	}
}

func TestTheHostsNameServersAreFollowed(t *testing.T) {
	path := filepath.Join(t.TempDir(), "resolv.conf")
	u := openUpstreams(nil, path) // the host starts offline
	if got := u.current(); len(got) != 0 {
		t.Fatalf("servers: %v", got)
	}
	var reports atomic.Int32
	stop, stopped := make(chan struct{}), make(chan struct{})
	go func() {
		defer close(stopped)
		u.watch(time.Millisecond, stop, func(error) { reports.Add(1) })
	}()
	is := func(want ...string) func() bool {
		return func() bool { return slices.Equal(u.current(), want) }
	}
	eventually(t, "a report", func() bool { return reports.Load() == 1 })

	replaceFile(t, path, "search lan\nnameserver 192.0.2.1\nnameserver 2001:db8::1\nnameserver bogus\n")
	eventually(t, "the first network", is("192.0.2.1:53", "[2001:db8::1]:53"))
	replaceFile(t, path, "nameserver 198.51.100.7\n")
	eventually(t, "the second network", is("198.51.100.7:53"))

	// Unreadable, or without a server: the last ones stay, and each error
	// is reported once however long it lasts.
	seen := reports.Load()
	replaceFile(t, path, "# no network\n")
	eventually(t, "a report", func() bool { return reports.Load() == seen+1 })
	if err := os.Remove(path); err != nil {
		t.Fatal(err)
	}
	eventually(t, "a report", func() bool { return reports.Load() == seen+2 })
	time.Sleep(20 * time.Millisecond)
	if got := reports.Load(); got != seen+2 {
		t.Fatalf("%d reports of two errors", got-seen)
	}
	if !is("198.51.100.7:53")() {
		t.Fatalf("servers: %v", u.current())
	}

	replaceFile(t, path, "nameserver 203.0.113.9\n")
	eventually(t, "the third network", is("203.0.113.9:53"))
	close(stop)
	<-stopped
}

func TestConfiguredNameServersStay(t *testing.T) {
	path := filepath.Join(t.TempDir(), "resolv.conf")
	replaceFile(t, path, "nameserver 192.0.2.1\n")
	u := openUpstreams([]string{"198.51.100.7:5353"}, path)
	u.watch(time.Millisecond, nil, nil) // returns: nothing to follow
	if got := u.current(); !slices.Equal(got, []string{"198.51.100.7:5353"}) {
		t.Fatalf("servers: %v", got)
	}
}

// The next question goes to the name servers in force, without a restart.
func TestQuestionsGoToTheCurrentNameServers(t *testing.T) {
	first, second := newNameserver(t), newNameserver(t)
	r := bareResolver(t, openRules, first)
	ask := func(name string, to *nameserver) {
		t.Helper()
		r.upstreams.servers.Store(&[]string{to.addr})
		if m := r.answer(question(name, dns.TypeMX, dns.ClassINET)); m.Rcode != dns.RcodeSuccess {
			t.Fatalf("%s: %v", name, m)
		}
		if got := to.asked(); !slices.Equal(got, []string{name}) {
			t.Fatalf("asked: %v", got)
		}
	}
	ask("one.example.com.", first)
	ask("two.example.com.", second)
	if got := first.asked(); len(got) != 1 {
		t.Fatalf("the first server was asked again: %v", got)
	}
}
