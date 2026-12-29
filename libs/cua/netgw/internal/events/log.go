// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package events

import (
	"fmt"
	"io"
	"sync"
	"time"
)

const (
	// A log may hold logBurst lines at once, then one more per logEvery.
	logBurst = 200
	logEvery = time.Minute
	// maxLogLine is the longest line kept, in bytes.
	maxLogLine = 1024
)

// LogWriter writes log lines (one per Write) to w, at a limited rate. What
// the gateway logs is often the guest's doing (a datagram the host cannot
// send, a DHCP message it does not know) and goes to a file on the host, so
// a guest must not be able to fill the disk with it.
type LogWriter struct {
	mu      sync.Mutex
	w       io.Writer
	left    int
	at      time.Time // when the last line was earned
	dropped int
	now     func() time.Time
}

// NewLogWriter limits what is written to w.
func NewLogWriter(w io.Writer) *LogWriter {
	return &LogWriter{w: w, left: logBurst, at: time.Now(), now: time.Now}
}

// Write writes one line, or drops it; the next line kept says how many were.
func (l *LogWriter) Write(p []byte) (int, error) {
	l.mu.Lock()
	defer l.mu.Unlock()
	if earned := int64(l.now().Sub(l.at) / logEvery); earned > 0 {
		l.left = int(min(int64(l.left)+earned, logBurst))
		l.at = l.at.Add(time.Duration(earned) * logEvery)
	}
	if l.left == 0 {
		l.dropped++
		return len(p), nil
	}
	l.left--
	line := p
	if len(line) > maxLogLine {
		line = append(append([]byte{}, p[:maxLogLine]...), " ...\n"...)
	}
	if l.dropped > 0 {
		line = append(fmt.Appendf(nil, "(%d log lines dropped)\n", l.dropped), line...)
		l.dropped = 0
	}
	if _, err := l.w.Write(line); err != nil {
		return 0, err
	}
	return len(p), nil
}
