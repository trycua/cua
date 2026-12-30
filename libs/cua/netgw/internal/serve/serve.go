// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

// Package serve accepts connections for as long as a listener is open.
package serve

import (
	"errors"
	"net"
	"time"

	log "github.com/sirupsen/logrus"
)

// The wait after an accept that failed, doubled while it keeps failing.
const (
	minRetry = 5 * time.Millisecond
	maxRetry = time.Second
)

// Accept passes each connection of ln to handle until ln is closed. Any
// other error (no file descriptor left, a connection aborted before it was
// accepted) passes with time, so it is retried: one bad moment must not end
// a service for the rest of the VM's life.
func Accept(ln net.Listener, handle func(net.Conn)) {
	retry := minRetry
	for {
		c, err := ln.Accept()
		if err == nil {
			retry = minRetry
			handle(c)
			continue
		}
		if errors.Is(err, net.ErrClosed) {
			return
		}
		log.Warnf("accept on %s (trying again): %v", ln.Addr(), err)
		time.Sleep(retry)
		retry = min(2*retry, maxRetry)
	}
}
