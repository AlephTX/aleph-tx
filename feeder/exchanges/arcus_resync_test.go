package exchanges

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/AlephTX/aleph-tx/feeder/shm"
	"github.com/coder/websocket"
)

func newTwoSymArcus(t *testing.T, wsURL string) (*Arcus, *shm.Matrix, *shm.DepthWriter) {
	t.Helper()
	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("arcus-resync-test")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = matrix.Close() })
	depth, err := shm.NewDepthWriter(filepath.Join(tmp, "aleph-depth"), shm.NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = depth.Close() })

	withTestSymbolRegistry(t, map[string]uint16{"NVDA": 1003, "MU": 1006})
	arc := NewArcus(config.ExchangeConfig{
		Enabled:         true,
		WSURL:           wsURL,
		Symbols:         map[string]string{"NVDA": "NVDA-USD", "MU": "MU-USD"},
		ArcusDeltaDepth: true,
	}, matrix, depth)
	return arc, matrix, depth
}

func waitUntil(t *testing.T, timeout time.Duration, pred func() bool, msg string) {
	t.Helper()
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if pred() {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatalf("timed out waiting for %s", msg)
}

func TestArcusCrossedBBOIsolatesSingleSymbolWithoutDisconnectingSiblings(t *testing.T) {
	var connCount atomic.Int32
	var step atomic.Int32

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		connCount.Add(1)
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		ctx := r.Context()
		// Drain initial 6 subscribe frames (2 symbols * 3 channels).
		for range 6 {
			if _, _, err := c.Read(ctx); err != nil {
				return
			}
		}
		nowUs := time.Now().UnixMicro()
		write := func(payload string) error {
			return c.Write(ctx, websocket.MessageText, []byte(payload))
		}
		// Seed both NVDA-USD and MU-USD healthy.
		_ = write(fmt.Sprintf(`{"type":"subscribed","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":%d,"lastSequenceId":10,"globalSequenceId":100,"bids":[["100.00","5"]],"asks":[["100.10","5"]]}}`, nowUs))
		_ = write(fmt.Sprintf(`{"type":"subscribed","channel":"l2OrderbookUpdates","id":"MU-USD","contents":{"timestamp":%d,"lastSequenceId":10,"globalSequenceId":101,"bids":[["200.00","5"]],"asks":[["200.10","5"]]}}`, nowUs+100))
		// Crossed BBO on NVDA-USD only.
		_ = write(fmt.Sprintf(`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"timestamp":%d,"globalSequenceId":102,"bestBid":{"price":"100.20","size":"1"},"bestAsk":{"price":"100.10","size":"1"}}}`, nowUs+200))
		// Sibling MU-USD continues streaming normally on the same socket.
		_ = write(fmt.Sprintf(`{"type":"channel_data","channel":"bbo","id":"MU-USD","contents":{"timestamp":%d,"globalSequenceId":103,"bestBid":{"price":"200.05","size":"9"},"bestAsk":{"price":"200.15","size":"9"}}}`, nowUs+300))

		// Wait until test confirms NVDA is invalidated and MU is live, then send valid NVDA recovery.
		for step.Load() == 0 && ctx.Err() == nil {
			time.Sleep(10 * time.Millisecond)
		}
		_ = write(fmt.Sprintf(`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"timestamp":%d,"globalSequenceId":104,"bestBid":{"price":"100.02","size":"7"},"bestAsk":{"price":"100.08","size":"7"}}}`, nowUs+400))
		<-ctx.Done()
	}))
	defer srv.Close()

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	arc, matrix, depth := newTwoSymArcus(t, wsURL)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() { done <- arc.Run(ctx) }()

	waitUntil(t, 3*time.Second, func() bool {
		b, ok := matrix.ReadBBO(ExchangeArcus, 1006)
		return ok && b.BidPrice == 200.05 && arc.BadFrames() == 1
	}, "sibling MU update + NVDA BadFrames=1")

	if _, ok := matrix.ReadBBO(ExchangeArcus, 1003); ok {
		t.Fatal("expected crossed NVDA-USD to be invalidated in SHM")
	}
	if connCount.Load() != 1 || arc.MetricsSnapshot().Reconnects != 0 {
		t.Fatalf("crossed BBO tore down socket: conns=%d reconnects=%d", connCount.Load(), arc.MetricsSnapshot().Reconnects)
	}
	if arc.MetricsSnapshot().BadFrames != 1 {
		t.Fatalf("MetricsSnapshot().BadFrames=%d, want 1", arc.MetricsSnapshot().BadFrames)
	}

	step.Store(1)
	waitUntil(t, 3*time.Second, func() bool {
		b, ok := matrix.ReadBBO(ExchangeArcus, 1003)
		_, okD := depth.ReadDepth(1003, ExchangeArcus)
		return ok && okD && b.BidPrice == 100.02
	}, "NVDA BBO + L2 depth recovery on same socket")
	if connCount.Load() != 1 {
		t.Fatalf("expected zero reconnects during recovery, conns=%d", connCount.Load())
	}
	cancel()
	<-done
}

func TestArcusMalformedL2ResubscribesSingleSymbolAndTripsBreakerAtFive(t *testing.T) {
	var connCount atomic.Int32
	var mu sync.Mutex
	var unsubCoins []string
	var resubCoins []string

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		n := connCount.Add(1)
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		ctx := r.Context()
		for range 6 {
			if _, _, err := c.Read(ctx); err != nil {
				return
			}
		}
		if n > 1 {
			<-ctx.Done()
			return
		}
		// Read any unsubscribe/resubscribe frames asynchronously.
		go func() {
			for {
				_, raw, err := c.Read(ctx)
				if err != nil {
					return
				}
				var req struct {
					Type string `json:"type"`
					ID   string `json:"id"`
				}
				if json.Unmarshal(raw, &req) == nil {
					mu.Lock()
					if req.Type == "unsubscribe" {
						unsubCoins = append(unsubCoins, req.ID)
					} else if req.Type == "subscribe" {
						resubCoins = append(resubCoins, req.ID)
					}
					mu.Unlock()
				}
			}
		}()

		nowUs := time.Now().UnixMicro()
		write := func(payload string) error {
			return c.Write(ctx, websocket.MessageText, []byte(payload))
		}
		// Healthy MU-USD, then 5 consecutive crossed L2 snapshots on NVDA-USD to trip breaker.
		_ = write(fmt.Sprintf(`{"type":"channel_data","channel":"bbo","id":"MU-USD","contents":{"timestamp":%d,"globalSequenceId":100,"bestBid":{"price":"200.00","size":"5"},"bestAsk":{"price":"200.10","size":"5"}}}`, nowUs))
		for i := 1; i <= 5; i++ {
			_ = write(fmt.Sprintf(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":%d,"lastSequenceId":%d,"globalSequenceId":%d,"bids":[["100.50","5"]],"asks":[["100.10","5"]]}}`, nowUs+int64(i*100), i, 100+i))
		}
		<-ctx.Done()
	}))
	defer srv.Close()

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	arc, _, _ := newTwoSymArcus(t, wsURL)
	arc.symResyncCooldown = 10 * time.Millisecond
	arc.resyncGrace = time.Nanosecond
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() { done <- arc.Run(ctx) }()

	waitUntil(t, 4*time.Second, func() bool {
		return connCount.Load() >= 2 && arc.BadFrames() >= 5
	}, "5-bad-frame circuit breaker reconnect")

	mu.Lock()
	defer mu.Unlock()
	if len(unsubCoins) == 0 || len(resubCoins) == 0 {
		t.Fatalf("expected single-symbol unsubscribe+resubscribe before breaker, unsub=%v resub=%v", unsubCoins, resubCoins)
	}
	for _, id := range append(unsubCoins, resubCoins...) {
		if id != "NVDA-USD" {
			t.Fatalf("unexpected resync for healthy sibling %q", id)
		}
	}
	cancel()
	<-done
}

func TestArcusSilentFaultedSymbolTripsUnsyncedTimeoutBreaker(t *testing.T) {
	var connCount atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		n := connCount.Add(1)
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		ctx := r.Context()
		for range 6 {
			if _, _, err := c.Read(ctx); err != nil {
				return
			}
		}
		if n == 1 {
			nowUs := time.Now().UnixMicro()
			_ = c.Write(ctx, websocket.MessageText, []byte(fmt.Sprintf(
				`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"timestamp":%d,"globalSequenceId":10,"bestBid":{"price":"100.50","size":"1"},"bestAsk":{"price":"100.10","size":"1"}}}`, nowUs)))
		}
		<-ctx.Done()
	}))
	defer srv.Close()

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	arc, _, _ := newTwoSymArcus(t, wsURL)
	arc.maxSymUnsynced = 150 * time.Millisecond
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() { done <- arc.Run(ctx) }()

	waitUntil(t, 4*time.Second, func() bool {
		return connCount.Load() >= 2
	}, "unsynced timeout reconnect for silent faulted symbol")
	cancel()
	<-done
}

func TestArcusFutureTimestampIsolatesSingleSymbolAndResyncGraceAbsorbsInFlightBurst(t *testing.T) {
	var connCount atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		connCount.Add(1)
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		ctx := r.Context()
		for range 6 {
			if _, _, err := c.Read(ctx); err != nil {
				return
			}
		}
		go func() {
			for {
				if _, _, err := c.Read(ctx); err != nil {
					return
				}
			}
		}()
		nowUs := time.Now().UnixMicro()
		write := func(payload string) {
			_ = c.Write(ctx, websocket.MessageText, []byte(payload))
		}
		// 1. Future timestamp (+10s) on NVDA-USD only -> isolated without disconnecting MU-USD!
		write(fmt.Sprintf(`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"timestamp":%d,"globalSequenceId":10,"bestBid":{"price":"100.00","size":"1"},"bestAsk":{"price":"100.10","size":"1"}}}`, nowUs+10_000_000))
		// 2. Burst of 6 crossed L2 frames on NVDA-USD within the 750ms in-flight resync grace window,
		//    followed by a healthy recovery frame -> must survive with zero WS reconnects!
		for i := 1; i <= 6; i++ {
			write(fmt.Sprintf(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":%d,"lastSequenceId":%d,"globalSequenceId":%d,"bids":[["100.50","5"]],"asks":[["100.10","5"]]}}`, nowUs+int64(i*100), i, 10+i))
		}
		write(fmt.Sprintf(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":%d,"lastSequenceId":20,"globalSequenceId":30,"bids":[["100.01","5"]],"asks":[["100.09","5"]]}}`, nowUs+1000))
		write(fmt.Sprintf(`{"type":"channel_data","channel":"bbo","id":"MU-USD","contents":{"timestamp":%d,"globalSequenceId":31,"bestBid":{"price":"200.01","size":"5"},"bestAsk":{"price":"200.09","size":"5"}}}`, nowUs+1100))
		<-ctx.Done()
	}))
	defer srv.Close()

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	arc, matrix, _ := newTwoSymArcus(t, wsURL)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() { done <- arc.Run(ctx) }()

	waitUntil(t, 3*time.Second, func() bool {
		bN, okN := matrix.ReadBBO(ExchangeArcus, 1003)
		bM, okM := matrix.ReadBBO(ExchangeArcus, 1006)
		return okN && okM && bN.BidPrice == 100.01 && bM.BidPrice == 200.01
	}, "NVDA recovery after future-ts + in-flight burst while MU stays live")
	if connCount.Load() != 1 {
		t.Fatalf("expected 0 reconnects during future-ts + in-flight resync grace, conns=%d", connCount.Load())
	}
	if arc.BadFrames() != 7 {
		t.Fatalf("expected 7 isolated bad frames (1 future-ts + 6 crossed L2), got %d", arc.BadFrames())
	}
	cancel()
	<-done
}
