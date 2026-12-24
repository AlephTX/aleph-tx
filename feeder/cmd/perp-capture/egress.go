//go:build linux || darwin

package main

import (
	"encoding/binary"
	"net/http"
	"net/http/httptrace"
	"os"
	"path/filepath"
	"sync"
	"sync/atomic"

	"golang.org/x/sys/unix"
)

// See scripts/pair_basis_egress.py. Never pass query strings, bodies or
// addresses through the wire. Unpriced attempts are distinct from a zero cost.
type egressMeter struct {
	fd   int
	addr unix.SockaddrUnix
	mu   sync.Mutex
	seq  uint64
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
	next := m.seq + 1
	// Always advance sequence so dropped/pre-bind AE41 frames surface as missing_prefix
	// or sequence_gap_or_reordering, while returning 0 suppresses orphan AE42 receipts.
	m.seq = next
	if !m.sendLocked("AE41", next, kind, value) {
		return 0
	}
	return next
}

func (m *egressMeter) emitReceipt(seq uint64, kind byte, value uint32) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.sendLocked("AE42", seq, kind, value)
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
	var written atomic.Uint64
	var complete func(int)
	const ambiguous = ^uint64(0)
	if kind == 8 || kind == 10 {
		complete = func(rows int) {
			seq := written.Swap(ambiguous)
			if seq != 0 && seq != ambiguous && rows >= 0 && rows <= 1000 {
				m.emitReceipt(seq, kind, uint32(rows))
			}
		}
	}
	trace := &httptrace.ClientTrace{WroteRequest: func(info httptrace.WroteRequestInfo) {
		seq := m.emitAttempt(kind, weight)
		if info.Err != nil || seq == 0 || !written.CompareAndSwap(0, seq) {
			written.Store(ambiguous)
		}
	}}
	return req.WithContext(httptrace.WithClientTrace(req.Context(), trace)), complete
}
