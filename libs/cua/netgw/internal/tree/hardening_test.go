// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package tree

import (
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/netip"
	"path/filepath"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"
)

// pipes is a listener of in-memory connections; fail makes the next accept
// fail once.
type pipes struct {
	conns chan net.Conn
	fail  chan error
}

func (p *pipes) Accept() (net.Conn, error) {
	select {
	case err := <-p.fail:
		return nil, err
	default:
	}
	if c, ok := <-p.conns; ok {
		return c, nil
	}
	return nil, net.ErrClosed
}
func (p *pipes) Close() error   { return nil }
func (p *pipes) Addr() net.Addr { return &net.UnixAddr{Name: "pipes"} }

const bothPeers = `{"version":1,"self":"198.19.0.9","ingress":true,"peers":{"198.19.0.1":"/s/a","198.19.0.2":"/s/b"}}`

// ingress serves a VM whose guest echoes; ask connects as a member and
// returns the answer.
type ingress struct {
	t     *testing.T
	ln    *pipes
	path  string
	peers *Peers
	guest GuestDialer
}

func newIngress(t *testing.T) *ingress {
	i := &ingress{t: t, ln: &pipes{conns: make(chan net.Conn), fail: make(chan error, 1)}, path: filepath.Join(t.TempDir(), "tree.json")}
	i.guest = func(context.Context, uint16) (net.Conn, error) {
		near, far := net.Pipe()
		go func() { _, _ = io.Copy(far, far); far.Close() }()
		return near, nil
	}
	writePeers(t, i.path, bothPeers)
	i.peers = Open(i.path)
	t.Cleanup(func() { close(i.ln.conns) })
	return i
}

func (i *ingress) serve() {
	go Serve(i.ln, i.peers, func(ctx context.Context, port uint16) (net.Conn, error) { return i.guest(ctx, port) }, 20*time.Second)
}

func (i *ingress) ask(from string) (net.Conn, string) {
	i.t.Helper()
	near, far := net.Pipe()
	i.t.Cleanup(func() { far.Close() })
	select {
	case i.ln.conns <- near:
	case <-time.After(5 * time.Second):
		i.t.Fatal("no longer accepting")
	}
	_ = far.SetDeadline(time.Now().Add(20 * time.Second))
	fmt.Fprintf(far, "CUATREE 1 %s 80\n", from)
	line, err := readLine(far)
	if err != nil {
		return far, err.Error()
	}
	return far, line
}

func (i *ingress) reload(body string) {
	i.t.Helper()
	writePeers(i.t, i.path, body)
	if changed, err := i.peers.Reload(); !changed || err != nil {
		i.t.Fatalf("reload: %v %v", changed, err)
	}
}

func isClosed(c net.Conn) bool {
	_ = c.SetReadDeadline(time.Now().Add(5 * time.Second))
	_, err := c.Read(make([]byte, 1))
	var ne net.Error
	return err != nil && !(errors.As(err, &ne) && ne.Timeout())
}

func echoes(t *testing.T, c net.Conn) {
	t.Helper()
	_ = c.SetDeadline(time.Now().Add(20 * time.Second))
	b := []byte("hi")
	if _, err := c.Write(b); err != nil {
		t.Fatal(err)
	}
	if _, err := io.ReadFull(c, b); err != nil {
		t.Fatal(err)
	}
}

func TestAMemberThatLeftIsCutOff(t *testing.T) {
	i := newIngress(t)
	i.serve()
	a, got := i.ask("198.19.0.1")
	b, got2 := i.ask("198.19.0.2")
	if got != "OK" || got2 != "OK" {
		t.Fatalf("answers: %q %q", got, got2)
	}
	i.reload(`{"version":1,"self":"198.19.0.9","ingress":true,"peers":{"198.19.0.2":"/s/b"}}`)
	if !isClosed(a) {
		t.Error("the connection of a member that left stayed open")
	}
	echoes(t, b)
	i.reload(`{"version":1,"self":"198.19.0.9","ingress":false,"peers":{"198.19.0.2":"/s/b"}}`)
	if !isClosed(b) {
		t.Error("a connection stayed open though the VM takes none")
	}
}

// The peers change while the guest is being dialled.
func TestAMemberThatLeavesDuringTheDialIsNotConnected(t *testing.T) {
	i := newIngress(t)
	echo := i.guest
	i.guest = func(ctx context.Context, port uint16) (net.Conn, error) {
		i.reload(`{"version":1,"self":"198.19.0.9","ingress":false,"peers":{}}`)
		return echo(ctx, port)
	}
	i.serve()
	if _, got := i.ask("198.19.0.1"); got == "OK" {
		t.Fatal("connected")
	}
}

func TestAMemberCannotTakeEveryPlace(t *testing.T) {
	i := newIngress(t)
	i.serve()
	refused := false
	for range 600 {
		if _, got := i.ask("198.19.0.1"); got != "OK" {
			refused = strings.HasPrefix(got, "NO too many")
			break
		}
	}
	if !refused {
		t.Fatal("600 connections of one member")
	}
	c, got := i.ask("198.19.0.2")
	if got != "OK" {
		t.Fatalf("another member: %q", got)
	}
	echoes(t, c)
}

func TestIngressOutlivesAFailedAccept(t *testing.T) {
	i := newIngress(t)
	i.ln.fail <- &net.OpError{Op: "accept", Err: syscall.EMFILE}
	i.serve()
	if _, got := i.ask("198.19.0.1"); got != "OK" {
		t.Fatalf("answer: %q", got)
	}
}

func tcpPair(t *testing.T) (*net.TCPConn, *net.TCPConn) {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	a, err := net.Dial("tcp", ln.Addr().String())
	if err != nil {
		t.Fatal(err)
	}
	b, err := ln.Accept()
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { a.Close(); b.Close() })
	return a.(*net.TCPConn), b.(*net.TCPConn)
}

// spliced is a client and a server with splice between them.
func spliced(t *testing.T, idle time.Duration) (client, server *net.TCPConn, done chan struct{}) {
	client, a := tcpPair(t)
	b, server := tcpPair(t)
	done = make(chan struct{})
	go func() { splice(a, b, idle); close(done) }()
	return client, server, done
}

func within(t *testing.T, done chan struct{}, d time.Duration, what string) {
	t.Helper()
	select {
	case <-done:
	case <-time.After(d):
		t.Fatal(what)
	}
}

func TestSpliceEndsAfterAReset(t *testing.T) {
	client, _, done := spliced(t, halfClosedIdle)
	_ = client.SetLinger(0)
	client.Close()
	within(t, done, 15*time.Second, "the other side is held open")
}

// One side finished sending: the other may still answer for as long as it
// likes, but not hold the connection in silence.
func TestAHalfClosedConnectionEndsWhenIdle(t *testing.T) {
	client, server, done := spliced(t, 400*time.Millisecond)
	_ = client.CloseWrite()
	_ = server.SetReadDeadline(time.Now().Add(5 * time.Second))
	if _, err := server.Read(make([]byte, 1)); err != io.EOF {
		t.Fatalf("the end of the client's stream: %v", err)
	}
	var got atomic.Int64
	go func() { n, _ := io.Copy(io.Discard, client); got.Store(n) }()
	for range 12 { // three times the limit, never idle for as long
		time.Sleep(100 * time.Millisecond)
		if _, err := server.Write([]byte("x")); err != nil {
			t.Fatal(err)
		}
	}
	within(t, done, 5*time.Second, "held open in silence")
	for range 100 {
		if got.Load() == 12 {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("%d bytes of the answer arrived, want 12", got.Load())
}

func TestLinksEndOnce(t *testing.T) {
	l := NewLinks(2, 1)
	a, b := netip.MustParseAddr("198.19.0.1"), netip.MustParseAddr("198.19.0.2")
	k, ok := l.Add(a)
	if _, again := l.Add(a); !ok || again {
		t.Fatal("one for each member")
	}
	k.End()
	k.End()
	if _, ok := l.Add(a); !ok {
		t.Fatal("the place was not given back")
	}
	if _, ok := l.Add(b); !ok {
		t.Fatal("the second place")
	}
	if _, ok := l.Add(netip.MustParseAddr("198.19.0.3")); ok {
		t.Fatal("over the limit")
	}
	near, far := net.Pipe()
	defer far.Close()
	if k.Attach(near) {
		t.Fatal("attached to an ended connection")
	}
	if _, err := near.Write([]byte("x")); err == nil {
		t.Fatal("not closed")
	}
}
