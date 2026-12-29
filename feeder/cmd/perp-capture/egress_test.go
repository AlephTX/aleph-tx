//go:build linux || darwin

package main

import (
	"encoding/binary"
	"errors"
	"net"
	"net/http"
	"net/http/httptest"
	"net/http/httptrace"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"golang.org/x/sys/unix"
)

func TestEgressTraceAttempts(t *testing.T) {
	path := filepath.Join(t.TempDir(), "e4")
	receiver, err := net.ListenUnixgram("unixgram", &net.UnixAddr{Name: path, Net: "unixgram"})
	if err != nil {
		t.Fatal(err)
	}
	defer receiver.Close()
	meter := newEgressMeter(path)
	if meter == nil {
		t.Fatal("no meter")
	}
	defer unix.Close(meter.fd)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) { w.WriteHeader(429) }))
	defer server.Close()
	req, err := http.NewRequest("GET", server.URL+"/v1/markets?secret=synthetic", nil)
	if err != nil {
		t.Fatal(err)
	}
	off, offReport := newEgressMeter("").trace(req, "hyperliquid_funding")
	bulk, bulkReport := meter.trace(req, "bulk_snapshot")
	if off != req || bulk != req || offReport != nil || bulkReport != nil {
		t.Fatal("unintended hook")
	}
	markets, report := meter.trace(req, "arcus_public")
	if report != nil {
		t.Fatal("unexpected history receipt")
	}
	res, err := server.Client().Do(markets)
	if err != nil {
		t.Fatal(err)
	}
	res.Body.Close()
	history, complete := meter.trace(req, "hyperliquid_funding")
	trace := httptrace.ContextClientTrace(history.Context())
	trace.WroteRequest(httptrace.WroteRequestInfo{Err: errors.New("synthetic write failure")})
	trace.WroteRequest(httptrace.WroteRequestInfo{})
	complete(3)
	// Multiple writes above must leave both unresolved. A subsequent
	// single response references its original sequence without advancing it.
	for _, source := range []string{"hyperliquid_funding", "arcus_public"} {
		request, _ := http.NewRequest("GET", server.URL+"/v1/fundingRates", nil)
		traced, finish := meter.trace(request, source)
		httptrace.ContextClientTrace(traced.Context()).WroteRequest(httptrace.WroteRequestInfo{})
		if source == "hyperliquid_funding" {
			finish(3)
		} else {
			finish(24)
		}
		finish(999)
	}
	for _, suffix := range []string{"?nLevels=20", "?nLevels=20&nLevels=100"} {
		request, _ := http.NewRequest("GET", server.URL+"/v1/l2OrderBook/synth"+suffix, nil)
		book, _ := meter.trace(request, "arcus_snapshot")
		httptrace.ContextClientTrace(book.Context()).WroteRequest(httptrace.WroteRequestInfo{})
	}
	if err = receiver.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	for i, k := range []byte{4, 8, 8, 8, 8, 10, 10, 4, 9} {
		var buf [26]byte
		n, err := receiver.Read(buf[:])
		magic := "AE41"
		if i == 4 || i == 6 {
			magic = "AE42"
		}
		if err != nil || n != 25 || string(buf[:4]) != magic || binary.BigEndian.Uint64(buf[4:12]) != []uint64{1, 2, 3, 4, 4, 5, 5, 6, 7}[i] || binary.BigEndian.Uint64(buf[12:20]) == 0 || buf[20] != k || binary.BigEndian.Uint32(buf[21:25]) != []uint32{20, 0, 0, 0, 3, 0, 24, 3, 0}[i] {
			t.Fatalf("frame %d: size=%d err=%v", i, n, err)
		}
	}
}

func TestValidatedFundingRowCounts(t *testing.T) {
	reports := []int{}
	finish := func(n int) { reports = append(reports, n) }
	emit := func(record) error { return nil }
	row := `{"time":1,"fundingRate":"0.1","market":"X"}`
	raw := []byte(`{"fundingRates":[` + strings.Repeat(row+",", 23) + row + `]}`)
	if err := emitArcusFundingRates("X", 1, 2, time.Now(), raw, finish, emit); err != nil {
		t.Fatal(err)
	}
	if err := emitArcusFundingRates("Y", 1, 2, time.Now(), raw, finish, emit); err == nil {
		t.Fatal("mismatched response")
	}
	if err := emitHyperliquidFunding(subscription{}, "X", 1, 2, []byte("[]"), finish, emit); err != nil {
		t.Fatal(err)
	}
	if err := emitHyperliquidFunding(subscription{}, "X", 1, 2, []byte("null"), finish, emit); err == nil {
		t.Fatal("null response")
	}
	if len(reports) != 2 || reports[0] != 24 || reports[1] != 0 {
		t.Fatal("unexpected row counts")
	}
}

func TestEgressConcurrentSendersPreserveMonotonicOrder(t *testing.T) {
	dir, err := os.MkdirTemp("/tmp", "e4-*")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(dir) })
	path := filepath.Join(dir, "s")
	receiver, err := net.ListenUnixgram("unixgram", &net.UnixAddr{Name: path, Net: "unixgram"})
	if err != nil {
		t.Fatal(err)
	}
	defer receiver.Close()
	meter := newEgressMeter(path)
	if meter == nil {
		t.Fatal("no meter")
	}
	defer unix.Close(meter.fd)
	var wg sync.WaitGroup
	for g := 0; g < 8; g++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for i := 0; i < 16; i++ {
				meter.emitAttempt(1, 2)
			}
		}()
	}
	wg.Wait()
	if err = receiver.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	var lastSeq, lastNS uint64
	received := 0
	for {
		var buf [26]byte
		n, err := receiver.Read(buf[:])
		if err != nil {
			break
		}
		if n != 25 || string(buf[:4]) != "AE41" {
			t.Fatalf("unexpected frame: n=%d magic=%q", n, string(buf[:4]))
		}
		seq := binary.BigEndian.Uint64(buf[4:12])
		ns := binary.BigEndian.Uint64(buf[12:20])
		if seq <= lastSeq {
			t.Fatalf("out-of-order seq %d <= %d", seq, lastSeq)
		}
		if ns < lastNS {
			t.Fatalf("timestamp regression %d < %d", ns, lastNS)
		}
		lastSeq, lastNS = seq, ns
		received++
		if received == 128 {
			break
		}
	}
	if received == 0 {
		t.Fatal("expected at least one datagram")
	}
}

func TestEgressSuppressesOrphanAE42WhenPreBindAE41Failed(t *testing.T) {
	dir, err := os.MkdirTemp("/tmp", "e4-prebind-*")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(dir) })
	path := filepath.Join(dir, "s")
	meter := newEgressMeter(path)
	if meter == nil {
		t.Fatal("no meter")
	}
	defer unix.Close(meter.fd)

	// Pre-bind attempt fails Sendto (ENOENT), still advancing seq to 1.
	req, _ := http.NewRequest("GET", "https://example.invalid/v1/fundingRates", nil)
	traced, complete := meter.trace(req, "arcus_public")
	httptrace.ContextClientTrace(traced.Context()).WroteRequest(httptrace.WroteRequestInfo{})

	// Now bind receiver; completing the pre-bind request must NOT emit an orphan AE42.
	receiver, err := net.ListenUnixgram("unixgram", &net.UnixAddr{Name: path, Net: "unixgram"})
	if err != nil {
		t.Fatal(err)
	}
	defer receiver.Close()
	complete(24)

	// Next attempt after bind must arrive as AE41 with seq == 2 (exposing missing_prefix=1).
	req2, _ := http.NewRequest("GET", "https://example.invalid/v1/fundingRates", nil)
	traced2, complete2 := meter.trace(req2, "arcus_public")
	httptrace.ContextClientTrace(traced2.Context()).WroteRequest(httptrace.WroteRequestInfo{})
	complete2(24)

	if err = receiver.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	var buf [26]byte
	n, err := receiver.Read(buf[:])
	if err != nil || n != 25 || string(buf[:4]) != "AE41" || binary.BigEndian.Uint64(buf[4:12]) != 2 {
		t.Fatalf("expected first delivered frame AE41 seq=2, got n=%d magic=%q seq=%d err=%v",
			n, string(buf[:4]), binary.BigEndian.Uint64(buf[4:12]), err)
	}
	n, err = receiver.Read(buf[:])
	if err != nil || n != 25 || string(buf[:4]) != "AE42" || binary.BigEndian.Uint64(buf[4:12]) != 2 {
		t.Fatalf("expected matching AE42 seq=2, got n=%d magic=%q seq=%d err=%v",
			n, string(buf[:4]), binary.BigEndian.Uint64(buf[4:12]), err)
	}
	checkEgressCounters(t, meter, 2, 1, 0)
}

func checkEgressCounters(t *testing.T, m *egressMeter, seq, failures, pending uint64) {
	t.Helper()
	m.checkpoint(func(s, f, p uint64) {
		if s != seq || f != failures || p != pending {
			t.Fatalf("got seq/failures/pending %d/%d/%d, want %d/%d/%d", s, f, p, seq, failures, pending)
		}
	})
}

func syntheticEgress(t *testing.T) (*egressMeter, *net.UnixConn, string) {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "e4-boundary-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(dir) })
	path := filepath.Join(dir, "s")
	t.Setenv("ALEPH_E4_SOCKET", path)
	t.Setenv("ALEPH_E4_BOUNDARY_SOCKET", filepath.Join(dir, "b"))
	receiver, err := net.ListenUnixgram("unixgram", &net.UnixAddr{Name: path, Net: "unixgram"})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { receiver.Close() })
	m := newEgressMeter(path)
	if m == nil {
		t.Fatal("no meter")
	}
	prev := publicEgress
	publicEgress = m
	t.Cleanup(func() { publicEgress = prev; unix.Close(m.fd) })
	return m, receiver, filepath.Join(dir, "b")
}

func TestEgressBoundaryPendingAndFailures(t *testing.T) {
	m, receiver, path := syntheticEgress(t)
	b, err := net.ListenUnixgram("unixgram", &net.UnixAddr{Name: path, Net: "unixgram"})
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	write := func() (func(httptrace.WroteRequestInfo), func(int)) {
		req, _ := http.NewRequest("GET", "https://example.invalid/v1/fundingRates", nil)
		traced, finish := m.trace(req, "arcus_public")
		return httptrace.ContextClientTrace(traced.Context()).WroteRequest, finish
	}
	valid := httptrace.WroteRequestInfo{}
	onWrite, finish := write()
	onWrite(valid)
	checkEgressCounters(t, m, 1, 0, 1)
	stop := startEgressBoundary()
	defer stop(false)
	finish(0)
	finish(-1)
	checkEgressCounters(t, m, 1, 0, 0)
	onWrite, finish = write()
	onWrite(valid)
	onWrite(valid)
	finish(1)
	checkEgressCounters(t, m, 3, 2, 0)
	onWrite, finish = write()
	onWrite(httptrace.WroteRequestInfo{Err: errors.New("synthetic")})
	finish(1)
	checkEgressCounters(t, m, 4, 3, 0)
	onWrite, finish = write()
	onWrite(valid)
	finish(1001)
	checkEgressCounters(t, m, 5, 4, 0)
	onWrite, finish = write()
	onWrite(valid)
	checkEgressCounters(t, m, 6, 4, 1)
	receiver.Close() // Drop AE42 only.
	finish(24)
	stop(true)
	checkEgressCounters(t, m, 6, 5, 0)
	if err := b.SetReadDeadline(time.Now().Add(time.Second)); err != nil {
		t.Fatal(err)
	}
	for _, want := range [][4]uint64{{1, 1, 0, 1}, {2, 6, 5, 0}} {
		var frame [38]byte
		n, err := b.Read(frame[:])
		got := [4]uint64{uint64(frame[4]), binary.BigEndian.Uint64(frame[13:21]), binary.BigEndian.Uint64(frame[21:29]), binary.BigEndian.Uint64(frame[29:37])}
		if err != nil || n != 37 || string(frame[:4]) != "AE45" || got != want {
			t.Fatalf("boundary %v, want %v: size=%d err=%v", got, want, n, err)
		}
	}
}

func TestEgressHistoryFailureClosesPending(t *testing.T) {
	m, _, _ := syntheticEgress(t)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodPost {
			w.WriteHeader(http.StatusTooManyRequests)
		} else {
			_, _ = w.Write([]byte("null"))
		}
	}))
	defer srv.Close()
	emit := func(record) error { t.Fatal("published invalid response"); return nil }
	if err := fetchSnapshotCoin(t.Context(), subscription{source: "hyperliquid_funding", url: srv.URL}, "X", srv.Client(), emit); err == nil {
		t.Fatal("expected HTTP error")
	}
	checkEgressCounters(t, m, 1, 1, 0)
	if _, err := pollArcusHistory(t.Context(), subscription{snapshotURL: srv.URL + "/v1/fundingRates"}, "X", srv.Client(), emit); err == nil {
		t.Fatal("expected parse error")
	}
	checkEgressCounters(t, m, 2, 2, 0)
}

func TestEgressBoundaryConcurrentCancellation(t *testing.T) {
	m, _, _ := syntheticEgress(t)
	var wg sync.WaitGroup
	for range 64 {
		req, _ := http.NewRequest("POST", "https://example.invalid/info", nil)
		traced, complete := m.trace(req, "hyperliquid_funding")
		// The transport may still report a write after cancellation.
		wg.Go(func() { httptrace.ContextClientTrace(traced.Context()).WroteRequest(httptrace.WroteRequestInfo{}) })
		wg.Go(func() { complete(-1) })
		m.checkpoint(func(seq, failed, pending uint64) {
			if seq != failed+pending {
				t.Fatal("a history attempt was neither failed nor pending at the boundary")
			}
		})
	}
	wg.Wait()
	checkEgressCounters(t, m, 64, 64, 0)
}

func TestPremium1mLoggerAbortDoesNotPromotePartialCSV(t *testing.T) {
	dir := t.TempDir()
	outPath := filepath.Join(dir, "sample.ndjson.gz")
	pLog, err := openPremium1mLogger(outPath)
	if err != nil {
		t.Fatal(err)
	}
	if err := pLog.Abort(); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(pLog.finalPath); !os.IsNotExist(err) {
		t.Fatalf("Abort() must not rename partial CSV to finalPath %s", pLog.finalPath)
	}
	if _, err := os.Stat(pLog.partialPath); err != nil {
		t.Fatalf("expected partial CSV to remain for quarantine/diagnosis: %v", err)
	}
}
