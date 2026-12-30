package events

import (
	"bytes"
	"encoding/json"
	"net/netip"
	"os"
	"runtime"
	"strings"
	"testing"
	"time"
)

func TestOneLinePerDestinationPerWindow(t *testing.T) {
	var buf bytes.Buffer
	s := New(&buf, 10*time.Second, 3)
	now := time.Unix(1000, 0)
	s.now = func() time.Time { return now }
	dst := netip.MustParseAddrPort("10.0.0.1:22")
	for range 5 {
		s.Emit(Blocked, "default:lan", "tcp", dst)
	}
	s.Emit(Blocked, "default:lan", "tcp", netip.MustParseAddrPort("10.0.0.2:22"))
	s.Emit(DNSStripped, "default:lan", "", netip.AddrPortFrom(netip.MustParseAddr("10.0.0.3"), 0))
	s.Emit(Blocked, "default:lan", "tcp", netip.MustParseAddrPort("10.0.0.4:22")) // over the burst
	lines := strings.Split(strings.TrimSpace(buf.String()), "\n")
	if len(lines) != 3 {
		t.Fatalf("%d lines: %q", len(lines), lines)
	}
	var e Event
	if err := json.Unmarshal([]byte(lines[2]), &e); err != nil {
		t.Fatal(err)
	}
	if e.Kind != DNSStripped || e.Dst != "10.0.0.3" || e.Proto != "" {
		t.Fatalf("%+v", e)
	}
	now = now.Add(11 * time.Second)
	buf.Reset()
	s.Emit(Blocked, "default:lan", "tcp", dst)
	if err := json.Unmarshal(bytes.TrimSpace(buf.Bytes()), &e); err != nil {
		t.Fatal(err)
	}
	if e.Repeats != 4 || e.Dst != "10.0.0.1:22" || e.Reason != "default:lan" {
		t.Fatalf("%+v", e)
	}
}

func TestNilSinkDropsEverything(t *testing.T) {
	var s *Sink
	s.Emit(Blocked, "x", "tcp", netip.MustParseAddrPort("10.0.0.1:1"))
}

func TestTheFileRotates(t *testing.T) {
	path := t.TempDir() + "/events.jsonl"
	f, err := OpenFile(path, 100)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	line := []byte(strings.Repeat("x", 59) + "\n")
	for range 3 {
		if _, err := f.Write(line); err != nil {
			t.Fatal(err)
		}
	}
	cur, _ := os.ReadFile(path)
	old, _ := os.ReadFile(path + ".1")
	if len(cur) != 60 || len(old) != 60 {
		t.Fatalf("current %d bytes, previous %d", len(cur), len(old))
	}
}

// size is path's length (0: no such file), checked to be the owner's only.
func size(t *testing.T, path string) int64 {
	t.Helper()
	st, err := os.Stat(path)
	if os.IsNotExist(err) {
		return 0
	}
	if err != nil {
		t.Fatal(err)
	}
	if runtime.GOOS != "windows" && st.Mode().IsRegular() && st.Mode().Perm() != 0o600 {
		t.Fatalf("%s has mode %v", path, st.Mode())
	}
	return st.Size()
}

// A guest that is refused as fast as it can never grows the log past its
// bound, and the newest events are the ones kept.
func TestHeavyWritesStayBounded(t *testing.T) {
	const limit = 4096
	path := t.TempDir() + "/events.jsonl"
	f, err := OpenFile(path, limit)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	s := New(f, time.Second, 1<<30)
	last := ""
	for i := range 5000 {
		dst := netip.AddrPortFrom(netip.AddrFrom4([4]byte{10, 0, byte(i >> 8), byte(i)}), 443)
		last = dst.String()
		s.Emit(Blocked, "default:lan", "tcp", dst)
		if cur, old := size(t, path), size(t, path+".1"); cur > limit || old > limit {
			t.Fatalf("after %d events: current %d bytes, previous %d", i+1, cur, old)
		}
	}
	if size(t, path+".1") == 0 {
		t.Fatal("no previous file kept")
	}
	data, _ := os.ReadFile(path)
	lines := strings.Split(strings.TrimSpace(string(data)), "\n")
	for _, l := range lines {
		var e Event
		if err := json.Unmarshal([]byte(l), &e); err != nil {
			t.Fatalf("torn line %q: %v", l, err)
		}
	}
	if !strings.Contains(lines[len(lines)-1], last) {
		t.Fatalf("the newest event is not last: %q", lines[len(lines)-1])
	}
}

// The file is emptied when it cannot move aside.
func TestTheBoundHoldsWhenRotationFails(t *testing.T) {
	path := t.TempDir() + "/events.jsonl"
	// A folder in the way: the rename fails every time.
	if err := os.Mkdir(path+".1", 0o700); err != nil {
		t.Fatal(err)
	}
	f, err := OpenFile(path, 100)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	line := []byte(strings.Repeat("x", 59) + "\n")
	for range 10 {
		if _, err := f.Write(line); err != nil {
			t.Fatal(err)
		}
		if n := size(t, path); n != 60 {
			t.Fatalf("%d bytes", n)
		}
	}
}

func TestALineOverTheBoundIsDropped(t *testing.T) {
	path := t.TempDir() + "/events.jsonl"
	f, err := OpenFile(path, 100)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	if _, err := f.Write(make([]byte, 101)); err == nil {
		t.Fatal("written")
	}
	if n := size(t, path); n != 0 {
		t.Fatalf("%d bytes", n)
	}
	if _, err := f.Write(make([]byte, 100)); err != nil {
		t.Fatal(err)
	}
}

func TestFilesLeftByAnEarlierGatewayAreBounded(t *testing.T) {
	path := t.TempDir() + "/events.jsonl"
	write := func(p string, n int) {
		t.Helper()
		if err := os.WriteFile(p, make([]byte, n), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write(path, 5000)
	write(path+".1", 5000)
	f, err := OpenFile(path, 100)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := f.Write([]byte("new\n")); err != nil {
		t.Fatal(err)
	}
	f.Close()
	if cur, old := size(t, path), size(t, path+".1"); cur != 4 || old != 0 {
		t.Fatalf("current %d bytes, previous %d", cur, old)
	}
	// Within the bound they are kept, for the owner only.
	write(path+".1", 80)
	if err := os.Chmod(path, 0o644); err != nil {
		t.Fatal(err)
	}
	if f, err = OpenFile(path, 100); err != nil {
		t.Fatal(err)
	}
	f.Close()
	if cur, old := size(t, path), size(t, path+".1"); cur != 4 || old != 80 {
		t.Fatalf("current %d bytes, previous %d", cur, old)
	}
	if _, err := f.Write([]byte("late\n")); err == nil {
		t.Fatal("written after Close")
	}
}
