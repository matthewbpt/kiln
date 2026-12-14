// The embedded Tailscale node behind kiln-tailnet: Tailscale's tsnet, built as a C archive and
// called from Rust (src/embedded.rs). Modelled on libtailscale
// (https://github.com/tailscale/libtailscale, BSD-3-Clause), with what Kiln needs on top: a TLS
// listener (tsnet fetches and renews the certificate), a blocking accept that hands over the
// caller's ip:port with each connection, and errors returned per call rather than kept per node.
//
// Every function returns 0 on success, or -1 with a malloc'd message in *errOut that the caller
// frees with KilnTsFree.
package main

/*
#include <stdlib.h>
*/
import "C"

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"strconv"
	"sync"
	"syscall"
	"time"
	"unsafe"

	"tailscale.com/hostinfo"
	"tailscale.com/tsnet"
	"tailscale.com/types/logger"
)

func main() {}

type node struct {
	s *tsnet.Server
	// ctx ends when the node is closed, so a KilnTsListen waiting for a login gives up.
	ctx       context.Context
	cancel    context.CancelFunc
	mu        sync.Mutex
	listeners map[C.int]net.Listener
	nextLn    C.int
}

var nodes struct {
	mu   sync.Mutex
	next C.int
	m    map[C.int]*node
}

func getNode(h C.int) *node {
	nodes.mu.Lock()
	defer nodes.mu.Unlock()
	return nodes.m[h]
}

func fail(errOut **C.char, err error) C.int {
	if errOut != nil {
		*errOut = C.CString(err.Error())
	}
	return -1
}

var errNoNode = errors.New("kiln-tailnet: no such node")

//export KilnTsFree
func KilnTsFree(p *C.char) { C.free(unsafe.Pointer(p)) }

// KilnTsNew makes a node; nothing touches the network until KilnTsStart. Empty strings are unset.
// verbose != 0 sends tsnet's logs to standard error; otherwise they are dropped.
//
//export KilnTsNew
func KilnTsNew(dir, hostname, authKey, controlURL *C.char, verbose C.int, out *C.int, errOut **C.char) C.int {
	s := &tsnet.Server{
		Dir:        C.GoString(dir),
		Hostname:   C.GoString(hostname),
		AuthKey:    C.GoString(authKey),
		ControlURL: C.GoString(controlURL),
	}
	if verbose == 0 {
		s.Logf = logger.Discard
		s.UserLogf = logger.Discard
	} else {
		s.UserLogf = func(format string, args ...any) { fmt.Fprintf(os.Stderr, "tailscale: "+format+"\n", args...) }
	}
	nodes.mu.Lock()
	defer nodes.mu.Unlock()
	if nodes.m == nil {
		nodes.m = map[C.int]*node{}
		hostinfo.SetApp("kiln")
	}
	nodes.next++
	ctx, cancel := context.WithCancel(context.Background())
	nodes.m[nodes.next] = &node{s: s, ctx: ctx, cancel: cancel, listeners: map[C.int]net.Listener{}}
	*out = nodes.next
	return 0
}

// KilnTsStart connects the node without waiting for it to be usable: a node that needs a login
// reports the URL in its status meanwhile.
//
//export KilnTsStart
func KilnTsStart(h C.int, errOut **C.char) C.int {
	n := getNode(h)
	if n == nil {
		return fail(errOut, errNoNode)
	}
	if err := n.s.Start(); err != nil {
		return fail(errOut, err)
	}
	return 0
}

// KilnTsStatusJSON writes the node's ipnstate.Status (as `tailscale status --json`) to *out.
//
//export KilnTsStatusJSON
func KilnTsStatusJSON(h C.int, out **C.char, errOut **C.char) C.int {
	n := getNode(h)
	if n == nil {
		return fail(errOut, errNoNode)
	}
	lc, err := n.s.LocalClient()
	if err != nil {
		return fail(errOut, err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	st, err := lc.Status(ctx)
	if err != nil {
		return fail(errOut, err)
	}
	b, err := json.Marshal(st)
	if err != nil {
		return fail(errOut, err)
	}
	*out = C.CString(string(b))
	return 0
}

// KilnTsListen listens on the node's tailnet addresses at port, with TLS (tls != 0: the node's
// MagicDNS name and Let's Encrypt certificate, which needs MagicDNS and HTTPS on in the tailnet)
// or without. Blocks until the node is usable, or fails once it is closed.
//
//export KilnTsListen
func KilnTsListen(h C.int, port C.int, tls C.int, out *C.int, errOut **C.char) C.int {
	n := getNode(h)
	if n == nil {
		return fail(errOut, errNoNode)
	}
	addr := ":" + strconv.Itoa(int(port))
	if _, err := n.s.Up(n.ctx); err != nil {
		if n.ctx.Err() != nil {
			err = errors.New("kiln-tailnet: the node was closed")
		}
		return fail(errOut, err)
	}
	var ln net.Listener
	var err error
	if tls != 0 {
		ln, err = n.s.ListenTLS("tcp", addr)
	} else {
		ln, err = n.s.Listen("tcp", addr)
	}
	if err != nil {
		return fail(errOut, err)
	}
	n.mu.Lock()
	n.nextLn++
	id := n.nextLn
	n.listeners[id] = ln
	n.mu.Unlock()
	*out = id
	return 0
}

// KilnTsAccept waits for a connection on listener l. *connOut is one end of a socket pair whose
// other end Go joins to the tailnet connection (the caller owns and closes it); *addrOut is the
// caller's tailnet ip:port. Fails once the listener or the node is closed.
//
//export KilnTsAccept
func KilnTsAccept(h C.int, l C.int, connOut *C.int, addrOut **C.char, errOut **C.char) C.int {
	n := getNode(h)
	if n == nil {
		return fail(errOut, errNoNode)
	}
	n.mu.Lock()
	ln := n.listeners[l]
	n.mu.Unlock()
	if ln == nil {
		return fail(errOut, errors.New("kiln-tailnet: no such listener"))
	}
	for {
		c, err := ln.Accept()
		if err != nil {
			return fail(errOut, err)
		}
		fd, err := join(c)
		if err != nil {
			c.Close()
			continue
		}
		*connOut = C.int(fd)
		*addrOut = C.CString(c.RemoteAddr().String())
		return 0
	}
}

// KilnTsCloseListener stops listener l; a waiting KilnTsAccept fails.
//
//export KilnTsCloseListener
func KilnTsCloseListener(h C.int, l C.int) C.int {
	n := getNode(h)
	if n == nil {
		return 0
	}
	n.mu.Lock()
	ln := n.listeners[l]
	delete(n.listeners, l)
	n.mu.Unlock()
	if ln != nil {
		ln.Close()
	}
	return 0
}

// KilnTsClose takes the node off the tailnet: its listeners and connections close, and a waiting
// KilnTsListen fails.
//
//export KilnTsClose
func KilnTsClose(h C.int) C.int {
	nodes.mu.Lock()
	n := nodes.m[h]
	delete(nodes.m, h)
	nodes.mu.Unlock()
	if n == nil {
		return 0
	}
	n.cancel()
	n.mu.Lock()
	for id, ln := range n.listeners {
		ln.Close()
		delete(n.listeners, id)
	}
	n.mu.Unlock()
	n.s.Close()
	return 0
}

// join returns one end of a new socket pair, after starting to copy between the other end and c
// both ways (as libtailscale's newConn). Both ends are close-on-exec, so spawned processes do not
// inherit them.
func join(c net.Conn) (int, error) {
	syscall.ForkLock.RLock()
	fds, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err == nil {
		syscall.CloseOnExec(fds[0])
		syscall.CloseOnExec(fds[1])
	}
	syscall.ForkLock.RUnlock()
	if err != nil {
		return -1, err
	}
	local := os.NewFile(uintptr(fds[1]), "kiln-tailnet-conn")
	var copies sync.WaitGroup
	copies.Add(2)
	go func() {
		defer copies.Done()
		io.Copy(local, c)
		syscall.Shutdown(fds[1], syscall.SHUT_WR)
	}()
	go func() {
		defer copies.Done()
		io.Copy(c, local)
		if cw, ok := c.(interface{ CloseWrite() error }); ok {
			cw.CloseWrite()
		} else {
			c.Close()
		}
	}()
	go func() {
		copies.Wait()
		local.Close()
		c.Close()
	}()
	return fds[0], nil
}
