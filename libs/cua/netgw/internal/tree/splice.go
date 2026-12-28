// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package tree

import (
	"errors"
	"io"
	"net"
	"sync"
	"sync/atomic"
	"time"
)

const (
	// halfClosedIdle is how long a connection whose one side has finished
	// sending may carry nothing the other way. A side that closed for good
	// looks the same as one that only finished sending, so without a limit
	// a peer that never answers the end of the stream holds it forever.
	halfClosedIdle = 5 * time.Minute
	// brokenIdle is the same after an error (a reset): only what is already
	// on its way the other way (a server's early answer) is still wanted.
	brokenIdle = 5 * time.Second
)

// Splice copies both ways until both sides have finished, or one has and
// the other is idle, then closes both.
func Splice(a, b net.Conn) {
	splice(a, b, halfClosedIdle)
}

func splice(a, b net.Conn, halfClosedIdle time.Duration) {
	defer a.Close()
	defer b.Close()
	var idle atomic.Int64 // 0 while both directions are open
	var wg sync.WaitGroup
	cp := func(dst, src net.Conn) {
		defer wg.Done()
		var err error
		for {
			var n int64
			n, err = io.Copy(dst, src)
			var ne net.Error
			if n > 0 && errors.As(err, &ne) && ne.Timeout() {
				// The limit set below passed, but not in silence.
				_ = src.SetReadDeadline(time.Now().Add(time.Duration(idle.Load())))
				continue
			}
			break
		}
		if cw, ok := dst.(interface{ CloseWrite() error }); ok {
			_ = cw.CloseWrite()
		} else {
			dst.Close()
		}
		limit := halfClosedIdle
		if err != nil {
			limit = brokenIdle
		}
		// The other direction reads from dst.
		idle.Store(int64(limit))
		_ = dst.SetReadDeadline(time.Now().Add(limit))
	}
	wg.Add(2)
	go cp(a, b)
	go cp(b, a)
	wg.Wait()
}
