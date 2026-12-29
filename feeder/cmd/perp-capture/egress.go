//go:build linux || darwin

package main

import (
	"encoding/binary"
	"net/http"
	"net/http/httptrace"
	"os"
	"path/filepath"
	"sync"

	"github.com/AlephTX/aleph-tx/feeder/internal/e4boundary"
	"golang.org/x/sys/unix"
)

// See scripts/pair_basis_egress.py. Never pass query strings, bodies or
// addresses through the wire. Unpriced attempts are distinct from a zero cost.
type egressMeter struct {
	fd       int
	addr     unix.SockaddrUnix
	mu       sync.Mutex
	seq      uint64
	failures uint64
	pending  uint64
}

func newEgressMeter(path string) *egressMeter {
	if !filepath.IsAbs(path) {
		return nil
	}
	fd, err := unix.Socket(unix.AF_UNIX, unix.SOCK_DGRAM, 0)
	if err != nil {
		return nil
	}
	unix.CloseOnExec(fd)
	if unix.SetNonblock(fd, true) != nil {
		unix.Close(fd)
		return nil
	}
	return &egressMeter{fd: fd, addr: unix.SockaddrUnix{Name: path}}
}

var publicEgress = newEgressMeter(os.Getenv("ALEPH_E4_SOCKET"))

func startEgressBoundary() func(bool) {
	if publicEgress == nil {
		// Do not claim zero requests if the AE41 meter itself is disabled.
		return func(bool) {}
	}
	return e4boundary.Start(publicEgress.checkpoint)
}

func (m *egressMeter) checkpoint(send func(uint64, uint64, uint64)) {
	m.mu.Lock()
	defer m.mu.Unlock()
	send(m.seq, m.failures, m.pending)
}

func (m *egressMeter) sendLocked(magic string, seq uint64, kind byte, value uint32) bool {
	var ts unix.Timespec
	if unix.ClockGettime(unix.CLOCK_MONOTONIC, &ts) != nil {
		return false
	}
	var frame [25]byte
	copy(frame[:4], magic)
	binary.BigEndian.PutUint64(frame[4:12], seq)
	binary.BigEndian.PutUint64(frame[12:20], uint64(ts.Nano()))
	frame[20] = kind
	binary.BigEndian.PutUint32(frame[21:], value)
	return unix.Sendto(m.fd, frame[:], unix.MSG_DONTWAIT, &m.addr) == nil
}

func (m *egressMeter) emitAttempt(kind byte, value uint32) uint64 {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.attemptLocked(kind, value)
}

func (m *egressMeter) attemptLocked(kind byte, value uint32) uint64 {
	next := m.seq + 1
	// Always advance sequence so dropped/pre-bind AE41 frames surface as missing_prefix
	// or sequence_gap_or_reordering, while returning 0 suppresses orphan AE42 receipts.
	m.seq = next
	if !m.sendLocked("AE41", next, kind, value) {
		m.failures++
		return 0
	}
	return next
}

func traceEgress(req *http.Request, source string) (*http.Request, func(int)) {
	return publicEgress.trace(req, source)
}

func (m *egressMeter) trace(req *http.Request, source string) (*http.Request, func(int)) {
	if m == nil {
		return req, nil
	}
	var kind byte
	var weight uint32
	switch source {
	case "hyperliquid_snapshot":
		kind, weight = 1, 2
	case "hyperliquid_funding":
		kind = 8 // fundingHistory has an additional response-row charge.
	case "arcus_snapshot":
		kind = 9
		if levels := req.URL.Query()["nLevels"]; len(levels) == 1 && levels[0] == "20" {
			kind, weight = 4, 3 // 2 + floor(requested depth / 20).
		}
	case "arcus_public":
		switch req.URL.Path {
		case "/v1/markets":
			kind, weight = 4, 20
		case "/v1/fundingRates":
			kind = 10
		default:
			kind = 7
		}
	default:
		return req, nil // unrelated quota, e.g. BULK
	}
	// Never assign one response to multiple writes on a retry or redirect.
	// Only an unambiguous, successful write can receive a row-count receipt.
	// HTTP trace callbacks may race with request cancellation. Keep each
	// request's state, the sequence and the boundary counters under one lock.
	var written uint64
	var closed bool
	var complete func(int)
	if kind == 8 || kind == 10 {
		complete = func(rows int) {
			m.mu.Lock()
			defer m.mu.Unlock()
			if closed {
				return
			}
			closed = true
			if written != 0 {
				m.pending--
				if rows < 0 || rows > 1000 || !m.sendLocked("AE42", written, kind, uint32(rows)) {
					m.failures++
				}
			}
		}
	}
	trace := &httptrace.ClientTrace{WroteRequest: func(info httptrace.WroteRequestInfo) {
		m.mu.Lock()
		defer m.mu.Unlock()
		seq := m.attemptLocked(kind, weight)
		if complete == nil {
			return
		}
		if closed || written != 0 || info.Err != nil || seq == 0 {
			if !closed && written != 0 {
				m.pending--
				m.failures++ // Prior write lost its unique response binding.
			}
			if seq != 0 {
				m.failures++ // Failed AE41 sends are already counted.
			}
			closed = true
			return
		}
		written = seq
		m.pending++
	}}
	return req.WithContext(httptrace.WithClientTrace(req.Context(), trace)), complete
}
