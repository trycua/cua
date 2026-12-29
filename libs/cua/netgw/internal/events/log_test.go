// Copyright 2026 Cua AI, Inc.
// SPDX-License-Identifier: MIT

package events

import (
	"bytes"
	"strings"
	"testing"
	"time"
)

func TestLogWriterLimitsLinesAndTheirLength(t *testing.T) {
	var out bytes.Buffer
	l := NewLogWriter(&out)
	now := l.at
	l.now = func() time.Time { return now }
	for range 3 * logBurst {
		if n, err := l.Write([]byte("line\n")); n != 5 || err != nil {
			t.Fatal(n, err)
		}
	}
	if n := strings.Count(out.String(), "\n"); n != logBurst {
		t.Fatalf("%d lines", n)
	}
	out.Reset()
	now = now.Add(logEvery + time.Second)
	long := strings.Repeat("x", 10*maxLogLine)
	for range 2 {
		if _, err := l.Write([]byte(long)); err != nil {
			t.Fatal(err)
		}
	}
	got := out.String()
	if !strings.HasPrefix(got, "(400 log lines dropped)\nxxx") || strings.Count(got, "\n") != 2 || len(got) > maxLogLine+64 {
		t.Fatalf("%d bytes: %.60q", len(got), got)
	}
}
