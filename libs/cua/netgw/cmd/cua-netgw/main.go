// cua-netgw is the Cua network gateway: the user-mode network of one VM
// (a macOS microVM, a QEMU VM on macOS or Windows, a macOS VM), where every
// connection the guest opens is checked against the Space's network rules.
//
//	cua-netgw -config gateway.json
//	cua-netgw -tree-relay tree-relay.json
//
// The second form is the tree relay of a Linux VM, run inside the VM's
// network namespace: it carries the guest's TCP to its tree's other running
// VMs and theirs to it (relay package).
//
// The configuration and the rules file are written by cua (crates/cua-vmm,
// netgw.rs). The rules file is reloaded when it changes (and on SIGHUP),
// and a change closes the open connections the new rules refuse.
//
// Built on gvisor-tap-vsock (Apache-2.0); see NOTICE.
package main

import (
	"context"
	"errors"
	"flag"
	"fmt"
	stdlog "log"
	"net"
	"net/url"
	"os"
	"os/signal"
	"strconv"
	"syscall"
	"time"

	"github.com/containers/gvisor-tap-vsock/pkg/transport"
	log "github.com/sirupsen/logrus"
	"golang.org/x/sync/errgroup"
	netlog "gvisor.dev/gvisor/pkg/log"

	"github.com/trycua/cua/libs/cua/netgw/internal/config"
	"github.com/trycua/cua/libs/cua/netgw/internal/events"
	"github.com/trycua/cua/libs/cua/netgw/internal/gateway"
	"github.com/trycua/cua/libs/cua/netgw/internal/policy"
	"github.com/trycua/cua/libs/cua/netgw/internal/relay"
)

// version is set at build time (-ldflags "-X main.version=...").
var version = "dev"

func main() {
	if err := run(); err != nil {
		fmt.Fprintf(os.Stderr, "cua-netgw: %v\n", err)
		os.Exit(1)
	}
}

func run() error {
	cfgPath := flag.String("config", "", "the gateway's configuration (JSON)")
	check := flag.String("check-rules", "", "check a rules file and exit")
	relayPath := flag.String("tree-relay", "", "run as the tree relay of a Linux VM's namespace (JSON configuration)")
	showVersion := flag.Bool("version", false, "print the version and exit")
	flag.Parse()
	if *showVersion {
		fmt.Println("cua-netgw", version)
		return nil
	}
	if *check != "" {
		if _, err := policy.Load(*check); err != nil {
			return err
		}
		fmt.Println("ok")
		return nil
	}
	// cua keeps this output in a file: a guest must not be able to fill the
	// disk with it. (Some dependencies use the standard logger.)
	limited := events.NewLogWriter(os.Stderr)
	log.SetOutput(limited)
	stdlog.SetOutput(limited)
	netlog.SetTarget(netlog.GoogleEmitter{Writer: &netlog.Writer{Next: limited}})
	if *relayPath != "" {
		ctx, cancel := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
		defer cancel()
		return relay.Run(ctx, *relayPath)
	}
	if *cfgPath == "" {
		return errors.New("-config is required")
	}
	cfg, err := config.Load(*cfgPath)
	if err != nil {
		return err
	}
	switch cfg.LogLevel {
	case "debug":
		log.SetLevel(log.DebugLevel)
		log.SetOutput(os.Stderr) // all of it, for whoever asked
	case "info":
		log.SetLevel(log.InfoLevel)
	case "error":
		log.SetLevel(log.ErrorLevel)
	default:
		log.SetLevel(log.WarnLevel)
	}
	rules, err := policy.Open(cfg.Rules)
	if err != nil {
		return fmt.Errorf("rules: %w", err)
	}
	var sink *events.Sink
	if cfg.Events != "" {
		f, err := events.OpenFile(cfg.Events, 1<<20)
		if err != nil {
			return fmt.Errorf("events: %w", err)
		}
		defer f.Close()
		sink = events.New(f, 10*time.Second, 50)
	}
	gw, err := gateway.New(cfg, rules, sink)
	if err != nil {
		return err
	}
	defer gw.Close()
	ctx, cancel := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer cancel()
	kick := make(chan struct{}, 1)
	hup := make(chan os.Signal, 1)
	signal.Notify(hup, syscall.SIGHUP)
	go func() {
		for range hup {
			select {
			case kick <- struct{}{}:
			default:
			}
		}
	}()
	go rules.Watch(250*time.Millisecond, kick, ctx.Done(), func(err error) {
		log.Errorf("rules not reloaded (the previous rules stay in force): %v", err)
	})

	g, ctx := errgroup.WithContext(ctx)
	// The VM's tree, when it has one: members' connections in, its own out.
	if err := gw.ServeTree(ctx); err != nil {
		return err
	}
	if cfg.Listen.Vfkit != "" {
		conn, err := transport.ListenUnixgram(cfg.Listen.Vfkit)
		if err != nil {
			return fmt.Errorf("listen %s: %w", cfg.Listen.Vfkit, err)
		}
		g.Go(func() error {
			<-ctx.Done()
			conn.Close()
			if u, err := url.Parse(cfg.Listen.Vfkit); err == nil {
				os.Remove(u.Path)
			}
			return nil
		})
		g.Go(func() error {
			// As for QEMU below: a VM that never comes has no network.
			_ = conn.SetReadDeadline(time.Now().Add(connectTimeout))
			vf, err := transport.AcceptVfkit(conn)
			if err != nil {
				if ctx.Err() != nil {
					return nil
				}
				if errors.Is(err, os.ErrDeadlineExceeded) {
					return fmt.Errorf("the VM did not connect within %s", connectTimeout)
				}
				return fmt.Errorf("vfkit: %w", err)
			}
			_ = conn.SetReadDeadline(time.Time{})
			if err := gw.AcceptVfkit(ctx, vf); err != nil && ctx.Err() == nil {
				log.Warnf("vfkit connection ended: %v", err)
			}
			// The VM is gone: so is its network.
			return errVMGone
		})
	}
	if cfg.Listen.Qemu != "" {
		ln, err := transport.Listen(cfg.Listen.Qemu)
		if err != nil {
			return fmt.Errorf("listen %s: %w", cfg.Listen.Qemu, err)
		}
		g.Go(func() error {
			<-ctx.Done()
			ln.Close()
			if u, err := url.Parse(cfg.Listen.Qemu); err == nil && u.Scheme == "unix" {
				os.Remove(u.Path)
			}
			return nil
		})
		g.Go(func() error {
			// One VM, one connection: QEMU connects once it starts; when it
			// exits (or never comes), so does its network.
			first := time.AfterFunc(connectTimeout, func() { ln.Close() })
			c, err := ln.Accept()
			first.Stop()
			if err != nil {
				if ctx.Err() != nil {
					return nil
				}
				if errors.Is(err, net.ErrClosed) {
					return fmt.Errorf("qemu did not connect within %s", connectTimeout)
				}
				return fmt.Errorf("qemu: %w", err)
			}
			ln.Close()
			if err := gw.AcceptQemu(ctx, c); err != nil && ctx.Err() == nil {
				log.Warnf("qemu connection ended: %v", err)
			}
			return errVMGone
		})
	}
	if cfg.Control != "" {
		ln, err := transport.Listen(cfg.Control)
		if err != nil {
			return fmt.Errorf("listen %s: %w", cfg.Control, err)
		}
		go gw.ServeControl(ln)
		defer func() {
			ln.Close()
			if u, err := url.Parse(cfg.Control); err == nil && u.Scheme == "unix" {
				os.Remove(u.Path)
			}
		}()
	}
	// The pid file says the gateway listens (cua waits for it).
	if cfg.PIDFile != "" {
		tmp := cfg.PIDFile + ".tmp"
		if err := os.WriteFile(tmp, []byte(strconv.Itoa(os.Getpid())), 0o600); err != nil {
			return fmt.Errorf("pid file: %w", err)
		}
		if err := os.Rename(tmp, cfg.PIDFile); err != nil {
			return fmt.Errorf("pid file: %w", err)
		}
		defer os.Remove(cfg.PIDFile)
	}
	if err := g.Wait(); err != nil && !errors.Is(err, errVMGone) {
		return err
	}
	return nil
}

var errVMGone = errors.New("the VM disconnected")

// connectTimeout bounds the wait for the VM's first connection.
var connectTimeout = 2 * time.Minute
