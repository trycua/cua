// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package gateway

import (
	"bytes"
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"net/netip"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/miekg/dns"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/adapters/gonet"
	"gvisor.dev/gvisor/pkg/tcpip/network/ipv4"
	"gvisor.dev/gvisor/pkg/tcpip/transport/tcp"
	"gvisor.dev/gvisor/pkg/waiter"

	"github.com/trycua/cua/libs/cua/netgw/internal/config"
	"github.com/trycua/cua/libs/cua/netgw/internal/events"
	"github.com/trycua/cua/libs/cua/netgw/internal/policy"
	"github.com/trycua/cua/libs/cua/netgw/internal/tree"
)

// arpRequest asks who has the gateway's address.
func arpRequest() []byte {
	mac := []byte{0x5a, 0x94, 0xef, 0xe4, 0x0c, 0xee}
	f := bytes.Repeat([]byte{0xff}, 6)
	f = append(f, mac...)
	f = append(f, 8, 6, 0, 1, 8, 0, 6, 4, 0, 1)
	f = append(f, mac...)
	f = append(f, 172, 16, 0, 2, 0, 0, 0, 0, 0, 0, 172, 16, 0, 1)
	return f
}

func onStream(frame []byte) []byte {
	return append(binary.BigEndian.AppendUint32(nil, uint32(len(frame))), frame...)
}

// rawGuest is a VM's network device without a network stack.
func rawGuest(t *testing.T) (*Gateway, net.Conn) {
	h := newHarness(t, openRules)
	cfg := *h.gw.cfg
	gw, err := New(&cfg, h.store, nil)
	if err != nil {
		t.Fatal(err)
	}
	gwSide, guest := net.Pipe()
	done := make(chan struct{})
	go func() { defer close(done); _ = gw.AcceptQemu(context.Background(), gwSide) }()
	t.Cleanup(func() {
		guest.Close()
		select {
		case <-done:
		case <-time.After(5 * time.Second):
			t.Error("the gateway did not notice the VM's end")
		}
		gw.Close()
	})
	_ = guest.SetDeadline(time.Now().Add(patience))
	return gw, guest
}

// answersARP sends an ARP request and reads the reply.
func answersARP(t *testing.T, guest net.Conn) {
	t.Helper()
	if _, err := guest.Write(onStream(arpRequest())); err != nil {
		t.Fatal(err)
	}
	var n [4]byte
	if _, err := io.ReadFull(guest, n[:]); err != nil {
		t.Fatal(err)
	}
	reply := make([]byte, binary.BigEndian.Uint32(n[:]))
	if _, err := io.ReadFull(guest, reply); err != nil {
		t.Fatal(err)
	}
	if len(reply) < 42 || reply[12] != 8 || reply[13] != 6 || reply[21] != 2 {
		t.Fatalf("not an ARP reply: %x", reply)
	}
}

func TestAFrameWithoutAHeaderIsDropped(t *testing.T) {
	_, guest := rawGuest(t)
	for n := range 14 {
		if _, err := guest.Write(onStream(make([]byte, n))); err != nil {
			t.Fatal(err)
		}
	}
	answersARP(t, guest)
}

func TestSourceAddressesTakeNoMemory(t *testing.T) {
	_, guest := rawGuest(t)
	answersARP(t, guest)
	heap := func() int64 {
		var m runtime.MemStats
		runtime.GC()
		runtime.GC()
		runtime.ReadMemStats(&m)
		return int64(m.HeapAlloc)
	}
	before := heap()
	var batch []byte
	for i := range uint32(60_000) {
		f := make([]byte, 14)
		f[0], f[6] = 6, 2
		binary.BigEndian.PutUint32(f[8:], i)
		if batch = append(batch, onStream(f)...); len(batch) > 60_000 {
			if _, err := guest.Write(batch); err != nil {
				t.Fatal(err)
			}
			batch = batch[:0]
		}
	}
	answersARP(t, guest)
	if grown := heap() - before; grown > 1<<20 {
		t.Fatalf("%d bytes kept for the addresses seen", grown)
	}
}

func TestTheEndOfTheContextEndsTheVMsConnection(t *testing.T) {
	h := newHarness(t, openRules)
	cfg := *h.gw.cfg
	gw, err := New(&cfg, h.store, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer gw.Close()
	gwSide, guest := net.Pipe()
	defer guest.Close()
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan struct{})
	go func() { defer close(done); _ = gw.AcceptQemu(ctx, gwSide) }()
	answersARP(t, guest)
	time.Sleep(200 * time.Millisecond) // it waits for the next frame
	cancel()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("still waiting for the VM's next frame")
	}
}

// fullConn is a datagram socket whose buffer has no room.
type fullConn struct {
	net.Conn
	full  atomic.Bool
	tries atomic.Int64
}

func (c *fullConn) Write(b []byte) (int, error) {
	if c.full.Load() {
		c.tries.Add(1)
		return 0, &net.OpError{Op: "write", Err: os.NewSyscallError("sendto", syscall.ENOBUFS)}
	}
	return c.Conn.Write(b)
}

func TestAFullSocketBufferIsNotSpunOn(t *testing.T) {
	h := newHarness(t, openRules)
	cfg := *h.gw.cfg
	gw, err := New(&cfg, h.store, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer gw.Close()
	near, guest := net.Pipe()
	defer guest.Close()
	c := &fullConn{Conn: near}
	c.full.Store(true)
	go func() { _ = gw.AcceptVfkit(context.Background(), c) }()
	if _, err := guest.Write(arpRequest()); err != nil {
		t.Fatal(err)
	}
	eventually(t, "a first try", func() bool { return c.tries.Load() > 0 })
	time.Sleep(300 * time.Millisecond)
	tries := c.tries.Load()
	// Once there is room the frame goes out: none is lost.
	c.full.Store(false)
	_ = guest.SetReadDeadline(time.Now().Add(patience))
	if n, err := guest.Read(make([]byte, 1500)); err != nil || n < 42 {
		t.Fatalf("the reply: %d bytes, %v", n, err)
	}
	if tries > 1000 {
		t.Fatalf("%d tries in 300 ms", tries)
	}
}

// silentServer accepts, never sends, and does not mind the client's end.
func silentServer(t *testing.T) string {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	var mu sync.Mutex
	var conns []net.Conn
	t.Cleanup(func() {
		ln.Close()
		mu.Lock()
		defer mu.Unlock()
		for _, c := range conns {
			c.Close()
		}
	})
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			mu.Lock()
			conns = append(conns, c)
			mu.Unlock()
		}
	}()
	return ln.Addr().String()
}

func TestAConnectionTheGuestResetGivesItsPlaceBack(t *testing.T) {
	h := newHarness(t, openRules)
	h.dialsTo(silentServer(t))
	var wq waiter.Queue
	ep, terr := h.guest.NewEndpoint(tcp.ProtocolNumber, ipv4.ProtocolNumber, &wq)
	if terr != nil {
		t.Fatal(terr)
	}
	entry, connected := waiter.NewChannelEntry(waiter.WritableEvents)
	wq.EventRegister(&entry)
	ep.Connect(tcpip.FullAddress{NIC: 1, Addr: tcpip.AddrFrom4(netip.MustParseAddr(remoteIP).As4()), Port: 443})
	select {
	case <-connected:
	case <-time.After(patience):
		t.Fatal("not connected")
	}
	eventually(t, "the connection", func() bool { return h.gw.Open() == 1 })
	// Let the two directions start.
	time.Sleep(100 * time.Millisecond)
	ep.Abort()
	eventually(t, "a free place", func() bool { return h.gw.Open() == 0 })
}

func TestAPublishedPortLetsGoOfAResetConnection(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	host := ln.Addr().String()
	ln.Close()
	h := newHarnessWith(t, openRules, func(c *config.Config) {
		c.Forwards = []config.Forward{{Host: host, Guest: guestIP + ":8080"}}
	})
	gl, err := gonet.ListenTCP(h.guest, tcpip.FullAddress{NIC: 1, Port: 8080}, ipv4.ProtocolNumber)
	if err != nil {
		t.Fatal(err)
	}
	defer gl.Close()
	c, err := net.Dial("tcp", host)
	if err != nil {
		t.Fatal(err)
	}
	in, err := gl.Accept()
	if err != nil {
		t.Fatal(err)
	}
	defer in.Close()
	if _, err := c.Write([]byte("x")); err != nil {
		t.Fatal(err)
	}
	if _, err := io.ReadFull(in, make([]byte, 1)); err != nil {
		t.Fatal(err)
	}
	carried := func() bool {
		buf := make([]byte, 4<<20)
		s := string(buf[:runtime.Stack(buf, true)])
		return strings.Contains(s, "tree.Splice") || strings.Contains(s, "HandleConn")
	}
	if !carried() {
		t.Fatal("not carried")
	}
	_ = c.(*net.TCPConn).SetLinger(0)
	c.Close()
	eventually(t, "the end of the guest's side", func() bool { return !carried() })
}

func TestCloseEndsTheOpenConnections(t *testing.T) {
	port := echo(t, "127.0.0.1:0")
	h := newHarness(t, openRules)
	h.dialsTo("127.0.0.1:" + itoa(port))
	c, err := h.dialTCP(remoteIP, 443)
	if err != nil {
		t.Fatal(err)
	}
	roundTrip(t, c)
	h.gw.Close()
	if n := h.gw.Open(); n != 0 {
		t.Fatalf("%d connections still open", n)
	}
}

type fakeWriter struct {
	dns.ResponseWriter
	got chan *dns.Msg
}

func (w fakeWriter) RemoteAddr() net.Addr { return &net.UDPAddr{} }
func (w fakeWriter) WriteMsg(m *dns.Msg) error {
	w.got <- m
	return nil
}

// blockLookups holds every lookup until the test ends.
func (h *harness) blockLookups() {
	release := make(chan struct{})
	h.gw.dns.lookup = func(context.Context, string, string) ([]netip.Addr, error) {
		<-release
		return nil, errors.New("released")
	}
	h.t.Cleanup(func() { close(release) })
}

func TestQuestionsAnsweredAtOnceAreLimited(t *testing.T) {
	h := newHarness(t, openRules)
	h.blockLookups()
	const questions, most = 600, 256
	w := fakeWriter{got: make(chan *dns.Msg, questions)}
	for i := range questions {
		go h.gw.dns.serve(w, question(fmt.Sprintf("q%d.example.com.", i), dns.TypeA, dns.ClassINET))
	}
	deadline := time.After(10 * time.Second)
	for i := range questions - most {
		select {
		case m := <-w.got:
			if m.Rcode != dns.RcodeServerFailure {
				t.Fatalf("reply: %v", m)
			}
		case <-deadline:
			t.Fatalf("%d questions being answered at once", questions-i)
		}
	}
}

func TestTheResolversConnectionsAreLimited(t *testing.T) {
	h := newHarness(t, openRules)
	h.blockLookups()
	const conns, most = 160, 128
	q := new(dns.Msg)
	q.SetQuestion("held.example.com.", dns.TypeA)
	closed := make(chan struct{}, conns)
	for range conns {
		c, err := h.dialTCP(gwIP, 53)
		if err != nil {
			// Closed as it was made.
			closed <- struct{}{}
			continue
		}
		defer c.Close()
		_ = (&dns.Conn{Conn: c}).WriteMsg(q)
		go func() {
			_ = c.SetReadDeadline(time.Now().Add(patience))
			if _, err := c.Read(make([]byte, 1)); err != nil && !strings.Contains(err.Error(), "timeout") {
				closed <- struct{}{}
			}
		}()
	}
	eventually(t, "the connections over the limit closed", func() bool { return len(closed) >= conns-most })
}

func TestAnAddressKeepsTakingNewNames(t *testing.T) {
	b := newBindings()
	now := time.Unix(1000, 0)
	b.now = func() time.Time { return now }
	ip := netip.MustParseAddr("140.82.112.3")
	has := func(name string) bool {
		for _, n := range b.names(ip) {
			if n == name {
				return true
			}
		}
		return false
	}
	for i := range maxNamesPerAddr {
		b.add(ip, fmt.Sprintf("n%d.example.com.", i), time.Minute)
		now = now.Add(time.Millisecond)
	}
	// Full of live names, then full of expired ones.
	b.add(ip, "live.example.com.", time.Minute)
	if !has("live.example.com.") || has("n0.example.com.") || len(b.names(ip)) != maxNamesPerAddr {
		t.Fatalf("names: %v", b.names(ip))
	}
	now = now.Add(time.Hour)
	b.add(ip, "late.example.com.", time.Minute)
	if !has("late.example.com.") {
		t.Fatal("a new name was not bound")
	}
}

func TestAFullTableKeepsTakingNewAddresses(t *testing.T) {
	b := newBindings()
	now := time.Unix(1000, 0)
	b.now = func() time.Time { return now }
	addr := func(i int) netip.Addr { return netip.AddrFrom4([4]byte{93, 1, byte(i >> 8), byte(i)}) }
	for i := range maxBoundAddrs + 1 {
		b.add(addr(i), "api.example.com.", time.Minute)
		now = now.Add(time.Microsecond)
	}
	if len(b.names(addr(maxBoundAddrs))) != 1 {
		t.Fatal("a new address was not bound")
	}
	if len(b.names(addr(0))) != 0 || len(b.names(addr(maxBoundAddrs-1))) != 1 {
		t.Fatal("not the first to expire made room")
	}
	if len(b.m) > maxBoundAddrs {
		t.Fatalf("%d addresses", len(b.m))
	}
}

// Denying a name ends the connections made through it, and the address it
// resolved to is refused too.
func TestANameDeniedAfterItResolvedIsCutOff(t *testing.T) {
	port := echo(t, "127.0.0.1:0")
	h := newHarness(t, openRules)
	h.dialsTo("127.0.0.1:" + itoa(port))
	h.gw.dns.lookup = func(context.Context, string, string) ([]netip.Addr, error) {
		return []netip.Addr{netip.MustParseAddr(remoteIP)}, nil
	}
	if m := h.ask("udp", "api.example.com.", dns.TypeA, 0); len(m.Answer) != 1 {
		t.Fatalf("reply: %v", m)
	}
	c, err := h.dialTCP(remoteIP, 443)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	roundTrip(t, c)
	h.reload(`{"version":1,"default_accept":true,"rules":[],"domains":{"deny":["*.example.com"]}}`)
	if n := h.gw.Open(); n != 0 {
		t.Fatal("the connection stayed open")
	}
	_, err = h.dialTCP(remoteIP, 443)
	refused(t, err)
	h.waitEvent(events.Blocked, policy.ReasonUserDeny, remoteIP+":443")
}

// A connection to a member that left the tree ends.
func TestAMemberThatLeftTheTreeIsCutOff(t *testing.T) {
	// A short folder: a Unix socket path has a small limit.
	dir, err := os.MkdirTemp("/tmp", "cuatree")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	const self, member = "198.19.0.1", "198.19.0.2"
	sock := filepath.Join(dir, "m.sock")
	ln, err := tree.Listen(sock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	port := echo(t, "127.0.0.1:0")
	theirs := filepath.Join(dir, "theirs.json")
	replaceFile(t, theirs, `{"version":1,"self":"`+member+`","ingress":true,"peers":{"`+self+`":"/s/a.sock"}}`)
	go tree.Serve(ln, tree.Open(theirs), func(ctx context.Context, _ uint16) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, "tcp", "127.0.0.1:"+itoa(port))
	}, patience)

	ours := filepath.Join(dir, "ours.json")
	replaceFile(t, ours, `{"version":1,"self":"`+self+`","peers":{"`+member+`":"`+sock+`"}}`)
	h := newHarnessWith(t, openRules, func(c *config.Config) {
		c.Tree = &config.Tree{Peers: ours, Ingress: filepath.Join(dir, "a.sock"), GuestIP: guestIP}
	})
	c, err := h.dialTCP(member, 80)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	roundTrip(t, c)
	replaceFile(t, ours, `{"version":1,"self":"`+self+`","peers":{}}`)
	if changed, err := h.gw.tree.Reload(); !changed || err != nil {
		t.Fatalf("reload: %v %v", changed, err)
	}
	if h.gw.Open() != 0 {
		t.Fatal("the connection stayed open")
	}
	_, err = h.dialTCP(member, 80)
	refused(t, err)
	h.waitEvent(events.Blocked, tree.ReasonOtherTree, member+":80")
}

// pipes is a listener of in-memory connections; fail makes the next accept
// fail once.
type pipes struct {
	conns    chan net.Conn
	fail     chan error
	accepted atomic.Int32
}

func (p *pipes) Accept() (net.Conn, error) {
	select {
	case err := <-p.fail:
		return nil, err
	default:
	}
	c, ok := <-p.conns
	if !ok {
		return nil, net.ErrClosed
	}
	p.accepted.Add(1)
	return c, nil
}
func (p *pipes) Close() error   { return nil }
func (p *pipes) Addr() net.Addr { return &net.UnixAddr{Name: "pipes"} }

func TestTheControlSocketOutlivesAFailedAccept(t *testing.T) {
	ln := &pipes{conns: make(chan net.Conn), fail: make(chan error, 1)}
	ln.fail <- &net.OpError{Op: "accept", Err: syscall.EMFILE}
	defer close(ln.conns)
	go (&Gateway{}).ServeControl(ln)
	near, far := net.Pipe()
	select {
	case ln.conns <- near:
	case <-time.After(5 * time.Second):
		t.Fatal("no longer accepting")
	}
	_ = far.SetDeadline(time.Now().Add(patience))
	fmt.Fprintln(far, "hello")
	b := make([]byte, 64)
	if n, err := far.Read(b); err != nil || !strings.HasPrefix(string(b[:n]), "no ") {
		t.Fatalf("answer: %q %v", b[:n], err)
	}
}

func TestControlRequestsAreLimited(t *testing.T) {
	ln := &pipes{conns: make(chan net.Conn, 200)}
	var clients []net.Conn
	for range 200 {
		near, far := net.Pipe()
		clients = append(clients, far)
		ln.conns <- near
	}
	close(ln.conns)
	go (&Gateway{}).ServeControl(ln)
	// A request without an end is not read to its end.
	_ = clients[0].SetDeadline(time.Now().Add(patience))
	if n, err := clients[0].Write(make([]byte, 1<<20)); err == nil {
		t.Errorf("%d bytes of one request taken", n)
	}
	time.Sleep(100 * time.Millisecond)
	if n := ln.accepted.Load(); n > 70 {
		t.Errorf("%d requests at once", n)
	}
	for _, c := range clients {
		c.Close()
	}
}

// Without the host's addresses the guest could reach the host through them,
// so the gateway does not start; once it has a list, a later failure keeps it.
func TestHostAddrsFailClosed(t *testing.T) {
	broken := errors.New("no descriptors left")
	if _, err := hostAddrs(func() ([]net.Addr, error) { return nil, broken }); !errors.Is(err, broken) {
		t.Fatalf("started without the host's addresses: %v", err)
	}
	fail := false
	addrs, err := hostAddrs(func() ([]net.Addr, error) {
		if fail {
			return nil, broken
		}
		return []net.Addr{&net.IPNet{IP: net.IPv4(192, 0, 2, 7), Mask: net.CIDRMask(24, 32)}}, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	fail = true
	time.Sleep(2100 * time.Millisecond)
	if got := addrs(); len(got) != 1 || got[0] != netip.MustParseAddr("192.0.2.7") {
		t.Fatalf("%v", got)
	}
}
