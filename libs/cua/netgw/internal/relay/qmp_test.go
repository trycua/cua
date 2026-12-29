// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package relay

import (
	"bufio"
	"context"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

// monitor is QEMU's: it keeps the forwards it is asked for.
type monitor struct {
	mu   sync.Mutex
	open map[string]string // host address -> guest port
	most int
}

func (m *monitor) run(line string) string {
	m.mu.Lock()
	defer m.mu.Unlock()
	f := strings.Fields(line)
	switch f[0] {
	case "hostfwd_add":
		host, guest, _ := strings.Cut(f[2], "-:")
		m.open[host] = guest
		m.most = max(m.most, len(m.open))
		return ""
	case "hostfwd_remove":
		if _, ok := m.open[f[2]]; !ok {
			return "host forwarding rule for " + f[2] + " not found\r\n"
		}
		delete(m.open, f[2])
		return "host forwarding rule for " + f[2] + " removed\r\n"
	}
	return "unknown command"
}

func (m *monitor) serve(ln net.Listener) {
	c, err := ln.Accept()
	if err != nil {
		return
	}
	defer c.Close()
	fmt.Fprintln(c, `{"QMP":{}}`)
	r := bufio.NewReader(c)
	for {
		line, err := r.ReadBytes('\n')
		if err != nil {
			return
		}
		var cmd struct {
			Execute   string
			Arguments struct {
				Line string `json:"command-line"`
			}
		}
		_ = json.Unmarshal(line, &cmd)
		if cmd.Execute == "qmp_capabilities" {
			fmt.Fprintln(c, `{"return":{}}`)
			continue
		}
		b, _ := json.Marshal(m.run(cmd.Arguments.Line))
		fmt.Fprintf(c, "{\"event\":\"X\"}\n{\"return\":%s}\n", b)
	}
}

// A member that tries every port does not leave QEMU listening on them all.
func TestPublishedPortsAreLimited(t *testing.T) {
	// A short folder: a Unix socket path has a small limit.
	dir, err := os.MkdirTemp("/tmp", "cuarelay")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	ln, err := net.Listen("unix", filepath.Join(dir, "q.sock"))
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	m := &monitor{open: map[string]string{}}
	go m.serve(ln)
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	p := newPublisher(filepath.Join(dir, "q.sock"))
	first, err := p.publish(ctx, 1)
	if err != nil {
		t.Fatal(err)
	}
	for port := uint16(2); port <= 300; port++ {
		if _, err := p.publish(ctx, port); err != nil {
			t.Fatal(err)
		}
		// In use all along: it stays.
		if again, err := p.publish(ctx, 1); err != nil || again != first {
			t.Fatalf("port 1 moved from %d to %d: %v", first, again, err)
		}
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.most > 128 {
		t.Fatalf("%d ports published at once", m.most)
	}
	if len(m.open) != len(p.ports) || m.open[fmt.Sprintf("tcp:127.0.0.1:%d", first)] != "1" {
		t.Fatalf("qemu has %d ports, the relay %d", len(m.open), len(p.ports))
	}
}
