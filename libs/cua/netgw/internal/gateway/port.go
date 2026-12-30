// Copyright The gvisor-tap-vsock Authors.
// Copyright Cua AI, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may
// not use this file except in compliance with the License. You may obtain a
// copy of the License at http://www.apache.org/licenses/LICENSE-2.0 (also in
// libs/cua/netgw/LICENSES/Apache-2.0-gvisor-tap-vsock.txt).
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//
// MODIFIED: adapted from gvisor-tap-vsock v0.9.0, pkg/tap/switch.go.
// Changes by Cua: one VM on one port instead of a switch of many, so there
// is no table of the MAC addresses seen (a guest could grow it without
// bound); a frame too short to hold an Ethernet header is dropped (it
// crashed the switch); the end of the context ends the connection, also
// while a read waits; a full socket buffer is waited for, not spun on.

package gateway

import (
	"bufio"
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/tap"
	log "github.com/sirupsen/logrus"
	"gvisor.dev/gvisor/pkg/buffer"
	"gvisor.dev/gvisor/pkg/tcpip"
	"gvisor.dev/gvisor/pkg/tcpip/header"
	"gvisor.dev/gvisor/pkg/tcpip/stack"
)

// maxFrame is the largest frame a guest may send.
const maxFrame = 128 << 10

// The waits for room in a full socket buffer (the guest reads slowly, or
// is paused).
const (
	minBufferWait = 50 * time.Microsecond
	maxBufferWait = 5 * time.Millisecond
)

// port joins the VM's network device to the gateway's link.
type port struct {
	link  *tap.LinkEndpoint
	guest atomic.Pointer[guestConn] // nil: no VM connected
}

// guestConn is the connection of the VM's network device.
type guestConn struct {
	net.Conn
	// stream: each frame follows its length (32 bits, big endian);
	// otherwise a frame is a datagram.
	stream bool

	mu  sync.Mutex // one frame at a time
	buf []byte
}

// serve carries conn's frames until it closes or ctx ends.
func (p *port) serve(ctx context.Context, conn net.Conn, stream bool) error {
	defer conn.Close()
	c := &guestConn{Conn: conn, stream: stream}
	if !p.guest.CompareAndSwap(nil, c) {
		return errors.New("a VM is connected already")
	}
	defer p.guest.Store(nil)
	defer context.AfterFunc(ctx, func() { conn.Close() })()
	err := p.receive(c)
	if ctx.Err() != nil {
		return nil
	}
	return err
}

func (p *port) receive(c *guestConn) error {
	buf := make([]byte, maxFrame)
	if !c.stream {
		for {
			n, err := c.Read(buf)
			if err != nil {
				return fmt.Errorf("read a frame: %w", err)
			}
			p.deliver(buf[:n])
		}
	}
	r := bufio.NewReaderSize(c, 64<<10)
	var length [4]byte
	for {
		if _, err := io.ReadFull(r, length[:]); err != nil {
			return fmt.Errorf("read a frame's length: %w", err)
		}
		n := binary.BigEndian.Uint32(length[:])
		if n > maxFrame {
			return fmt.Errorf("a frame of %d bytes, at most %d", n, maxFrame)
		}
		if _, err := io.ReadFull(r, buf[:n]); err != nil {
			return fmt.Errorf("read a frame: %w", err)
		}
		p.deliver(buf[:n])
	}
}

// deliver gives the stack a frame of the guest that is for the gateway or
// for everyone.
func (p *port) deliver(frame []byte) {
	if len(frame) < header.EthernetMinimumSize {
		return
	}
	eth := header.Ethernet(frame)
	if dst := eth.DestinationAddress(); dst != p.link.LinkAddress() && dst != header.EthernetBroadcastAddress {
		return
	}
	pkt := stack.NewPacketBuffer(stack.PacketBufferOptions{
		Payload: buffer.MakeWithData(frame[header.EthernetMinimumSize:]),
	})
	defer pkt.DecRef()
	p.link.DeliverNetworkPacket(eth.Type(), pkt)
}

// DeliverNetworkPacket sends the guest a frame of the gateway's
// (tap.NetworkSwitch).
func (p *port) DeliverNetworkPacket(_ tcpip.NetworkProtocolNumber, pkt *stack.PacketBuffer) {
	c := p.guest.Load()
	if c == nil {
		return
	}
	v := pkt.ToView()
	defer v.Release()
	if err := c.send(v.AsSlice()); err != nil {
		log.Debugf("send a frame to the guest: %v", err)
		// Part of a frame may be out: the connection is of no more use.
		c.Close()
	}
}

func (c *guestConn) send(frame []byte) error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.stream {
		c.buf = binary.BigEndian.AppendUint32(c.buf[:0], uint32(len(frame)))
		c.buf = append(c.buf, frame...)
		frame = c.buf
	}
	for wait := minBufferWait; ; wait = min(2*wait, maxBufferWait) {
		_, err := c.Write(frame)
		if !errors.Is(err, syscall.ENOBUFS) {
			return err
		}
		time.Sleep(wait)
	}
}
