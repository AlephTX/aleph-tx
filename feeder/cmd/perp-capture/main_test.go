package main

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/coder/websocket"
	"github.com/coder/websocket/wsjson"
)

func decodeCaptureRows(t *testing.T, path string) []record {
	t.Helper()
	f, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	dec := json.NewDecoder(f)
	var rows []record
	for dec.More() {
		var row record
		if err := dec.Decode(&row); err != nil {
			t.Fatal(err)
		}
		rows = append(rows, row)
	}
	return rows
}

func startMockLighterServer(
	t *testing.T,
	onPrimary func(conn *websocket.Conn),
	onProbe func(ctx context.Context, conn *websocket.Conn, channel string, probeAttempt int64),
) (*httptest.Server, *atomic.Int64, *atomic.Int64) {
	t.Helper()
	var primaryConns atomic.Int64
	var probeConns atomic.Int64
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer conn.CloseNow()

		_, firstRaw, err := conn.Read(r.Context())
		if err != nil {
			return
		}
		var firstSub lighterSubscription
		if err := json.Unmarshal(firstRaw, &firstSub); err != nil {
			t.Errorf("decode subscribe: %v", err)
			return
		}
		if strings.HasPrefix(firstSub.Channel, "order_book/") {
			primaryConns.Add(1)
			// Read the matching market_stats subscription sent by connect().
			if _, _, err := conn.Read(r.Context()); err != nil {
				return
			}
			mkt := strings.TrimPrefix(firstSub.Channel, "order_book/")
			now := time.Now().UnixMilli()
			if err := wsjson.Write(r.Context(), conn, map[string]any{
				"type":      "subscribed/order_book",
				"channel":   "order_book:" + mkt,
				"timestamp": now,
				"order_book": map[string]any{
					"nonce":           10,
					"begin_nonce":     0,
					"last_updated_at": now * 1000,
					"bids":            []map[string]string{{"price": "2000.0", "size": "1.0"}},
					"asks":            []map[string]string{{"price": "2000.1", "size": "1.0"}},
				},
			}); err != nil {
				return
			}
			if err := wsjson.Write(r.Context(), conn, map[string]any{
				"type":      "subscribed/market_stats",
				"channel":   "market_stats:" + mkt,
				"timestamp": now,
				"market_stats": map[string]any{
					"market_id":   0,
					"symbol":      "ETH",
					"index_price": "2000.05",
				},
			}); err != nil {
				return
			}
			if onPrimary != nil {
				onPrimary(conn)
			}
			for {
				if _, _, err := conn.Read(r.Context()); err != nil {
					return
				}
			}
		}

		attempt := probeConns.Add(1)
		if onProbe != nil {
			onProbe(r.Context(), conn, firstSub.Channel, attempt)
		}
		for {
			if _, _, err := conn.Read(r.Context()); err != nil {
				return
			}
		}
	}))
	return srv, &primaryConns, &probeConns
}

func TestLighterClockProbeFlagValidationAndSourceBuilding(t *testing.T) {
	if err := validateLighterClockOptions("0", "", 0, false, true); err == nil {
		t.Fatal("expected error for -lighter-clock-probe without -lighter-clock-refresh")
	}
	if err := validateLighterClockOptions("", "", 4*time.Minute, false, true); err == nil {
		t.Fatal("expected error for -lighter-clock-probe without Lighter markets")
	}
	if err := validateLighterClockOptions("0", "", 4*time.Minute, false, true); err != nil {
		t.Fatalf("unexpected error for core clock probe: %v", err)
	}
	if err := validateLighterClockOptions("", "1", 4*time.Minute, false, true); err != nil {
		t.Fatalf("unexpected error for robinhood clock probe: %v", err)
	}
	if err := validateLighterClockOptions("0", "1", 4*time.Minute, true, true); err != nil {
		t.Fatalf("unexpected error for staggered core+rh clock probe: %v", err)
	}

	// Legacy mode remains untouched when -lighter-clock-probe is false.
	legacy, err := subscriptions("0,1", "", "", "", "", "", "", 0, 4*time.Minute, false)
	if err != nil {
		t.Fatal(err)
	}
	rhLegacy, err := robinhoodSubscriptions("2,3", false, 4*time.Minute)
	if err != nil {
		t.Fatal(err)
	}
	legacy = append(legacy, rhLegacy...)
	if len(legacy) != 2 || legacy[0].clockRefresh != 4*time.Minute || legacy[1].clockRefresh != 4*time.Minute {
		t.Fatalf("unexpected legacy subscriptions: %+v", legacy)
	}

	// Probe mode clears primary clockRefresh and appends one market_stats/<first_id> probe per domain.
	withProbes, err := enableLighterClockProbes(legacy, 4*time.Minute)
	if err != nil {
		t.Fatal(err)
	}
	if len(withProbes) != 4 {
		t.Fatalf("expected 4 subscriptions (2 primary + 2 probes), got %d", len(withProbes))
	}
	start := time.Now()
	staggerLighterClockRefresh(withProbes, start)
	for i := range 2 {
		if withProbes[i].clockProbe || withProbes[i].clockRefresh != 0 || !withProbes[i].firstClockRefresh.IsZero() {
			t.Fatalf("primary subscription %d should not disconnect on clock refresh: %+v", i, withProbes[i])
		}
	}
	coreProbe := withProbes[2]
	rhProbe := withProbes[3]
	if !coreProbe.clockProbe || coreProbe.source != "lighter" || coreProbe.clockRefresh != 4*time.Minute {
		t.Fatalf("unexpected core probe: %+v", coreProbe)
	}
	if !coreProbe.firstClockRefresh.Equal(start.Add(4 * time.Minute)) {
		t.Fatalf("unexpected core staggered firstClockRefresh: %v", coreProbe.firstClockRefresh)
	}
	if sub := coreProbe.requests[0].(lighterSubscription); sub.Channel != "market_stats/0" {
		t.Fatalf("expected first core market_stats/0, got %+v", sub)
	}
	if !rhProbe.clockProbe || rhProbe.source != "lighter_robinhood" || rhProbe.clockRefresh != 4*time.Minute {
		t.Fatalf("unexpected rh probe: %+v", rhProbe)
	}
	if !rhProbe.firstClockRefresh.Equal(start.Add(2 * time.Minute)) {
		t.Fatalf("unexpected rh staggered firstClockRefresh: %v", rhProbe.firstClockRefresh)
	}
	if sub := rhProbe.requests[0].(lighterSubscription); sub.Channel != "market_stats/2" {
		t.Fatalf("expected first rh market_stats/2, got %+v", sub)
	}
}

func TestLighterClockProbeEmitsWithoutDisconnectingPrimaryStream(t *testing.T) {
	srv, primaryConns, probeConns := startMockLighterServer(
		t,
		nil,
		func(ctx context.Context, conn *websocket.Conn, channel string, attempt int64) {
			if attempt == 1 {
				if err := wsjson.Write(ctx, conn, map[string]string{"type": "ping"}); err != nil {
					return
				}
				if _, _, err := conn.Read(ctx); err != nil {
					return
				}
			}
			mkt := strings.TrimPrefix(channel, "market_stats/")
			_ = wsjson.Write(ctx, conn, map[string]any{
				"type":      "subscribed/market_stats",
				"channel":   "market_stats:" + mkt,
				"timestamp": time.Now().UnixMilli(),
				"market_stats": map[string]any{
					"market_id":   0,
					"symbol":      "ETH",
					"index_price": "2000.05",
				},
			})
		},
	)
	defer srv.Close()

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	sources, err := subscriptions("0,1", "", "", "", "", "", "", 0, 4*time.Minute, false)
	if err != nil {
		t.Fatal(err)
	}
	sources[0].url = wsURL
	sources, err = enableLighterClockProbes(sources, 80*time.Millisecond)
	if err != nil {
		t.Fatal(err)
	}

	outPath := filepath.Join(t.TempDir(), "probe.ndjson")
	out, err := openCaptureOutput(outPath, false)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 320*time.Millisecond)
	defer cancel()
	if err := captureWithTiming(ctx, sources, out, true); err != nil {
		t.Fatalf("captureWithTiming failed: %v", err)
	}
	if err := out.Close(); err != nil {
		t.Fatal(err)
	}

	if got := primaryConns.Load(); got != 1 {
		t.Fatalf("expected exactly 1 primary connection (no reconnects), got %d", got)
	}
	if got := probeConns.Load(); got < 2 {
		t.Fatalf("expected >= 2 probe connections, got %d", got)
	}

	rows := decodeCaptureRows(t, outPath)
	var probes, primaryMsgs int
	var prevSeq uint64
	for _, row := range rows {
		if row.Timing == nil {
			t.Fatalf("missing capture_timing on row %+v", row)
		}
		if row.Timing.Sequence != prevSeq+1 {
			t.Fatalf("sequence gap: got %d, want %d", row.Timing.Sequence, prevSeq+1)
		}
		prevSeq = row.Timing.Sequence
		switch row.Event {
		case "clock_refresh", "disconnect":
			t.Fatalf("unexpected %s event in clock-probe mode: %+v", row.Event, row)
		case "clock_probe":
			probes++
			if row.Source != "lighter" || row.RequestSentAt <= 0 || row.ReceivedAt < row.RequestSentAt || row.AvailableAt < row.ReceivedAt {
				t.Fatalf("invalid clock_probe timing/source: %+v", row)
			}
			var payload map[string]any
			if err := json.Unmarshal(row.Payload, &payload); err != nil {
				t.Fatalf("decode clock_probe payload: %v", err)
			}
			if payload["type"] != "subscribed/market_stats" || payload["channel"] != "market_stats:0" {
				t.Fatalf("unexpected clock_probe payload: %v", payload)
			}
		case "message":
			primaryMsgs++
		}
	}
	if probes < 2 || primaryMsgs < 2 {
		t.Fatalf("expected >=2 probes and >=2 primary messages, got probes=%d primaryMsgs=%d", probes, primaryMsgs)
	}
}

func TestLighterClockProbeRecoversGracefullyFromProbeFailure(t *testing.T) {
	srv, primaryConns, probeConns := startMockLighterServer(
		t,
		nil,
		func(ctx context.Context, conn *websocket.Conn, channel string, attempt int64) {
			if attempt == 1 {
				_ = wsjson.Write(ctx, conn, map[string]string{"type": "error"})
				return
			}
			mkt := strings.TrimPrefix(channel, "market_stats/")
			_ = wsjson.Write(ctx, conn, map[string]any{
				"type":      "subscribed/market_stats",
				"channel":   "market_stats:" + mkt,
				"timestamp": time.Now().UnixMilli(),
			})
		},
	)
	defer srv.Close()

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	sources, err := subscriptions("0", "", "", "", "", "", "", 0, 4*time.Minute, false)
	if err != nil {
		t.Fatal(err)
	}
	sources[0].url = wsURL
	sources, err = enableLighterClockProbes(sources, 80*time.Millisecond)
	if err != nil {
		t.Fatal(err)
	}

	outPath := filepath.Join(t.TempDir(), "probe_recover.ndjson")
	out, err := openCaptureOutput(outPath, false)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 320*time.Millisecond)
	defer cancel()
	if err := captureWithTiming(ctx, sources, out, false); err != nil {
		t.Fatalf("captureWithTiming failed: %v", err)
	}
	if err := out.Close(); err != nil {
		t.Fatal(err)
	}

	if got := primaryConns.Load(); got != 1 {
		t.Fatalf("primary stream disrupted by probe failure: primaryConns=%d", got)
	}
	if got := probeConns.Load(); got < 2 {
		t.Fatalf("expected probe retry after first failure, got %d attempts", got)
	}

	var probes int
	for _, row := range decodeCaptureRows(t, outPath) {
		if row.Event == "disconnect" || row.Event == "clock_refresh" {
			t.Fatalf("unexpected %s event after probe failure: %+v", row.Event, row)
		}
		if row.Event == "clock_probe" {
			probes++
			if row.RequestSentAt <= 0 {
				t.Fatalf("missing RequestSentAt on recovered clock_probe: %+v", row)
			}
		}
	}
	if probes < 1 {
		t.Fatalf("expected >=1 successful clock_probe after retry, got %d", probes)
	}
}

func TestLighterClockProbeStaggeredCoreAndRobinhood(t *testing.T) {
	srv, primaryConns, _ := startMockLighterServer(
		t,
		nil,
		func(ctx context.Context, conn *websocket.Conn, channel string, _ int64) {
			mkt := strings.TrimPrefix(channel, "market_stats/")
			_ = wsjson.Write(ctx, conn, map[string]any{
				"type":      "subscribed/market_stats",
				"channel":   "market_stats:" + mkt,
				"timestamp": time.Now().UnixMilli(),
			})
		},
	)
	defer srv.Close()

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	sources, err := subscriptions("0", "", "", "", "", "", "", 0, 4*time.Minute, false)
	if err != nil {
		t.Fatal(err)
	}
	rhSources, err := robinhoodSubscriptions("1", false, 4*time.Minute)
	if err != nil {
		t.Fatal(err)
	}
	sources = append(sources, rhSources...)
	for i := range sources {
		sources[i].url = wsURL
	}
	const period = 240 * time.Millisecond
	sources, err = enableLighterClockProbes(sources, period)
	if err != nil {
		t.Fatal(err)
	}
	staggerLighterClockRefresh(sources, time.Now())

	outPath := filepath.Join(t.TempDir(), "staggered.ndjson")
	out, err := openCaptureOutput(outPath, false)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 400*time.Millisecond)
	defer cancel()
	if err := captureWithTiming(ctx, sources, out, false); err != nil {
		t.Fatalf("captureWithTiming failed: %v", err)
	}
	if err := out.Close(); err != nil {
		t.Fatal(err)
	}

	if got := primaryConns.Load(); got != 2 {
		t.Fatalf("expected 2 continuous primary connections (core + rh), got %d", got)
	}

	var firstCoreAt, firstRHAt int64
	for _, row := range decodeCaptureRows(t, outPath) {
		if row.Event == "disconnect" || row.Event == "clock_refresh" {
			t.Fatalf("unexpected %s event: %+v", row.Event, row)
		}
		if row.Event != "clock_probe" {
			continue
		}
		switch row.Source {
		case "lighter":
			if firstCoreAt == 0 {
				firstCoreAt = row.ReceivedAt
			}
			if !strings.Contains(string(row.Payload), `"market_stats:0"`) {
				t.Fatalf("core probe subscribed to wrong channel: %s", string(row.Payload))
			}
		case "lighter_robinhood":
			if firstRHAt == 0 {
				firstRHAt = row.ReceivedAt
			}
			if !strings.Contains(string(row.Payload), `"market_stats:1"`) {
				t.Fatalf("rh probe subscribed to wrong channel: %s", string(row.Payload))
			}
		default:
			t.Fatalf("unexpected clock_probe source: %s", row.Source)
		}
	}
	if firstCoreAt == 0 || firstRHAt == 0 {
		t.Fatalf("missing clock_probe for core=%d or rh=%d", firstCoreAt, firstRHAt)
	}
	if firstRHAt > firstCoreAt {
		t.Fatalf("expected staggered robinhood probe (%d) before core probe (%d)", firstRHAt, firstCoreAt)
	}
}

func TestCaptureWithOptionsWritesPremium1mCSV(t *testing.T) {
	wsURL := func(srv *httptest.Server) string {
		return "ws" + strings.TrimPrefix(srv.URL, "http")
	}
	binSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer conn.CloseNow()
		_ = wsjson.Write(r.Context(), conn, map[string]any{
			"e": "bookTicker", "s": "ETHUSDT", "b": "3000.0", "B": "2.0", "a": "3000.5", "A": "2.0",
		})
		<-r.Context().Done()
	}))
	defer binSrv.Close()

	hlSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer conn.CloseNow()
		if _, _, err := conn.Read(r.Context()); err != nil {
			return
		}
		_ = wsjson.Write(r.Context(), conn, map[string]any{
			"channel": "bbo",
			"data": map[string]any{
				"coin": "ETH",
				"bbo": []map[string]any{
					{"px": "3001.0", "sz": "1.5", "n": 1},
					{"px": "3001.5", "sz": "1.5", "n": 1},
				},
			},
		})
		<-r.Context().Done()
	}))
	defer hlSrv.Close()

	dir := t.TempDir()
	outPath := filepath.Join(dir, "tokyo-crypto-test.ndjson")
	out, err := openCaptureOutput(outPath, false)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 350*time.Millisecond)
	defer cancel()
	subs := []subscription{
		{source: "binance", url: wsURL(binSrv), market: "ETHUSDT", readTimeout: 2 * time.Second},
		{source: "hyperliquid", url: wsURL(hlSrv), market: "ETH", requests: []any{map[string]any{"method": "subscribe"}}, coins: []string{"ETH"}, readTimeout: 2 * time.Second},
	}
	if err := errorsJoinClose(captureWithOptions(ctx, subs, out, nil, outPath, true, 0, true), out.Close()); err != nil {
		t.Fatal(err)
	}
	csvBytes, err := os.ReadFile(premiumLogPath(outPath))
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.Split(strings.TrimSpace(string(csvBytes)), "\n")
	if len(lines) != 2 {
		t.Fatalf("expected 17-col header + 1 flushed pair row, got %d lines:\n%s", len(lines), string(csvBytes))
	}
	if cols := strings.Split(lines[0], ","); len(cols) != 17 {
		t.Fatalf("expected 17 header columns, got %d (%v)", len(cols), cols)
	}
	if !strings.Contains(lines[1], ",ETH,binance,hyperliquid,") {
		t.Fatalf("unexpected premium row: %s", lines[1])
	}
}

func errorsJoinClose(a, b error) error {
	if a != nil {
		return a
	}
	return b
}

func TestTradeWSImmediateReconnectAfterHealthySessionAndBoundedBackoff(t *testing.T) {
	const ack = `{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"trades","coin":"BTC"}}}`
	const trade1 = `{"channel":"trades","data":[{"coin":"BTC","side":"B","px":"95000.0","sz":"0.1","time":1800000000000,"tid":101}]}`
	const trade2 = `{"channel":"trades","data":[{"coin":"BTC","side":"A","px":"95001.0","sz":"0.2","time":1800000000200,"tid":102}]}`

	var connCount atomic.Int64
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer conn.CloseNow()
		attempt := connCount.Add(1)
		if _, _, err := conn.Read(r.Context()); err != nil {
			return
		}
		if err := conn.Write(r.Context(), websocket.MessageText, []byte(ack)); err != nil {
			return
		}
		if attempt == 1 {
			if err := conn.Write(r.Context(), websocket.MessageText, []byte(trade1)); err != nil {
				return
			}
			// Keep connection healthy past healthyUptime before dropping unexpectedly.
			select {
			case <-r.Context().Done():
			case <-time.After(80 * time.Millisecond):
			}
			return
		}
		_ = conn.Write(r.Context(), websocket.MessageText, []byte(trade2))
		<-r.Context().Done()
	}))
	defer srv.Close()

	sources, err := hyperliquidExtraSources("BTC", true, 0)
	if err != nil {
		t.Fatal(err)
	}
	sources[0].url = "ws" + strings.TrimPrefix(srv.URL, "http")
	sources[0].healthyUptime = 50 * time.Millisecond

	outPath := filepath.Join(t.TempDir(), "trade_reconnect.ndjson")
	out, err := openCaptureOutput(outPath, false)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 400*time.Millisecond)
	defer cancel()
	if err := errorsJoinClose(captureWithTiming(ctx, sources, out, true), out.Close()); err != nil {
		t.Fatalf("captureWithTiming failed: %v", err)
	}

	rows := decodeCaptureRows(t, outPath)
	var disconnectAt, recoveredAt int64
	var sawEpoch2Trade bool
	for _, row := range rows {
		if row.Source != "hyperliquid_trades" {
			continue
		}
		if row.Event == "disconnect" {
			disconnectAt = row.ReceivedAt
		}
		if row.Event == "message" && row.Timing != nil && row.Timing.ConnectionEpoch >= 2 {
			sawEpoch2Trade = true
			if recoveredAt == 0 {
				recoveredAt = row.ReceivedAt
			}
		}
	}
	if disconnectAt == 0 || !sawEpoch2Trade {
		t.Fatalf("expected disconnect and epoch>=2 trade recovery, rows=%+v", rows)
	}
	if gap := recoveredAt - disconnectAt; gap >= 400 {
		t.Fatalf("expected sub-400ms immediate reconnect after healthy session, got %dms", gap)
	}

	// Verify consecutive short failures still back off instead of spinning in a tight loop.
	var failAttempts atomic.Int64
	failSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		failAttempts.Add(1)
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		conn.CloseNow()
	}))
	defer failSrv.Close()

	failSources, err := hyperliquidExtraSources("BTC", true, 0)
	if err != nil {
		t.Fatal(err)
	}
	failSources[0].url = "ws" + strings.TrimPrefix(failSrv.URL, "http")
	failSources[0].healthyUptime = 50 * time.Millisecond
	failOut, err := openCaptureOutput(filepath.Join(t.TempDir(), "fail_backoff.ndjson"), false)
	if err != nil {
		t.Fatal(err)
	}
	failCtx, failCancel := context.WithTimeout(context.Background(), 350*time.Millisecond)
	defer failCancel()
	_ = errorsJoinClose(captureWithTiming(failCtx, failSources, failOut, false), failOut.Close())
	if attempts := failAttempts.Load(); attempts > 3 {
		t.Fatalf("expected bounded backoff on rapid consecutive failures, got %d attempts in 350ms", attempts)
	}
}

func TestClockProbeNeverBlocksConcurrentTradeReads(t *testing.T) {
	const ack = `{"channel":"subscriptionResponse","data":{"method":"subscribe","subscription":{"type":"trades","coin":"BTC"}}}`
	const trade = `{"channel":"trades","data":[{"coin":"BTC","side":"B","px":"95000.0","sz":"0.1","time":1800000000000,"tid":201}]}`

	tradeSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer conn.CloseNow()
		if _, _, err := conn.Read(r.Context()); err != nil {
			return
		}
		if err := conn.Write(r.Context(), websocket.MessageText, []byte(ack)); err != nil {
			return
		}
		ticker := time.NewTicker(15 * time.Millisecond)
		defer ticker.Stop()
		for {
			select {
			case <-r.Context().Done():
				return
			case <-ticker.C:
				if err := conn.Write(r.Context(), websocket.MessageText, []byte(trade)); err != nil {
					return
				}
			}
		}
	}))
	defer tradeSrv.Close()

	// Mock Lighter server where the auxiliary probe stalls without responding on attempt 1.
	probeReady := make(chan struct{}, 4)
	lighterSrv, primaryConns, probeConns := startMockLighterServer(
		t,
		nil,
		func(ctx context.Context, conn *websocket.Conn, channel string, attempt int64) {
			if attempt == 1 {
				// Hold open silently without replying until client probe timeout/cancel.
				select {
				case probeReady <- struct{}{}:
				default:
				}
				<-ctx.Done()
				return
			}
			mkt := strings.TrimPrefix(channel, "market_stats/")
			_ = wsjson.Write(ctx, conn, map[string]any{
				"type":      "subscribed/market_stats",
				"channel":   "market_stats:" + mkt,
				"timestamp": time.Now().UnixMilli(),
			})
		},
	)
	defer lighterSrv.Close()

	sources, err := subscriptions("0", "", "", "", "", "", "", 0, 4*time.Minute, false)
	if err != nil {
		t.Fatal(err)
	}
	sources[0].url = "ws" + strings.TrimPrefix(lighterSrv.URL, "http")
	sources, err = enableLighterClockProbes(sources, 40*time.Millisecond)
	if err != nil {
		t.Fatal(err)
	}

	hlTrades, err := hyperliquidExtraSources("BTC", true, 0)
	if err != nil {
		t.Fatal(err)
	}
	hlTrades[0].url = "ws" + strings.TrimPrefix(tradeSrv.URL, "http")
	sources = append(sources, hlTrades...)

	outPath := filepath.Join(t.TempDir(), "nonblocking_probe.ndjson")
	out, err := openCaptureOutput(outPath, false)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 320*time.Millisecond)
	defer cancel()
	if err := errorsJoinClose(captureWithTiming(ctx, sources, out, true), out.Close()); err != nil {
		t.Fatalf("captureWithTiming failed: %v", err)
	}

	if got := primaryConns.Load(); got != 1 {
		t.Fatalf("expected primary Lighter connection uninterrupted (1), got %d", got)
	}
	if got := probeConns.Load(); got < 1 {
		t.Fatalf("expected >=1 probe connection attempt, got %d", got)
	}

	var tradeTimes []int64
	for _, row := range decodeCaptureRows(t, outPath) {
		if row.Source == "hyperliquid_trades" && row.Event == "message" {
			tradeTimes = append(tradeTimes, row.ReceivedAt)
		}
	}
	if len(tradeTimes) < 5 {
		t.Fatalf("expected steady trade stream during stalled probe, got %d messages", len(tradeTimes))
	}
	for i := 1; i < len(tradeTimes); i++ {
		if gap := tradeTimes[i] - tradeTimes[i-1]; gap > 150 {
			t.Fatalf("trade WS stalled for %dms while clock probe hung", gap)
		}
	}
}

func TestClockRefreshAnchoredScheduleSurvivesUnexpectedDisconnect(t *testing.T) {
	var conns atomic.Int64
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer conn.CloseNow()
		attempt := conns.Add(1)
		if _, _, err := conn.Read(r.Context()); err != nil {
			return
		}
		if _, _, err := conn.Read(r.Context()); err != nil {
			return
		}
		now := time.Now().UnixMilli()
		_ = wsjson.Write(r.Context(), conn, map[string]any{
			"type": "subscribed/order_book", "channel": "order_book:0", "timestamp": now,
			"order_book": map[string]any{"nonce": 10, "begin_nonce": 0, "bids": []map[string]string{{"price": "100", "size": "1"}}, "asks": []map[string]string{{"price": "101", "size": "1"}}},
		})
		if attempt == 1 {
			time.Sleep(35 * time.Millisecond)
			return
		}
		<-r.Context().Done()
	}))
	defer srv.Close()

	sources, err := subscriptions("0", "", "", "", "", "", "", 0, 120*time.Millisecond, false)
	if err != nil {
		t.Fatal(err)
	}
	sources[0].url = "ws" + strings.TrimPrefix(srv.URL, "http")
	sources[0].healthyUptime = 20 * time.Millisecond

	outPath := filepath.Join(t.TempDir(), "anchored_refresh.ndjson")
	out, err := openCaptureOutput(outPath, false)
	if err != nil {
		t.Fatal(err)
	}
	start := time.Now()
	ctx, cancel := context.WithTimeout(context.Background(), 220*time.Millisecond)
	defer cancel()
	if err := errorsJoinClose(captureWithTiming(ctx, sources, out, true), out.Close()); err != nil {
		t.Fatalf("captureWithTiming failed: %v", err)
	}

	var sawDisconnect, sawRefresh bool
	var refreshOffsetMs int64
	for _, row := range decodeCaptureRows(t, outPath) {
		if row.Source != "lighter" {
			continue
		}
		switch row.Event {
		case "disconnect":
			sawDisconnect = true
		case "clock_refresh":
			sawRefresh = true
			refreshOffsetMs = row.ReceivedAt - start.UnixMilli()
		}
	}
	if !sawDisconnect || !sawRefresh {
		t.Fatalf("expected both disconnect (%v) and anchored clock_refresh (%v)", sawDisconnect, sawRefresh)
	}
	// If schedule had drifted on disconnect at ~35ms, refresh would fire at ~155ms+ instead of ~120ms.
	if refreshOffsetMs > 145 {
		t.Fatalf("expected anchored clock_refresh near 120ms (no disconnect drift), fired at %dms", refreshOffsetMs)
	}
}

func parseSystemdPerpCaptureArgs(t *testing.T, unitPath string) []string {
	t.Helper()
	raw, err := os.ReadFile(unitPath)
	if err != nil {
		t.Fatalf("read %s: %v", unitPath, err)
	}
	lines := strings.Split(string(raw), "\n")
	var tokens []string
	inExec := false
	for _, line := range lines {
		trimmed := strings.TrimSpace(line)
		if !inExec {
			if strings.HasPrefix(trimmed, "ExecStart=") {
				inExec = true
				trimmed = strings.TrimPrefix(trimmed, "ExecStart=")
			} else {
				continue
			}
		}
		cont := strings.HasSuffix(trimmed, `\`)
		part := strings.TrimSpace(strings.TrimSuffix(trimmed, `\`))
		if part != "" {
			tokens = append(tokens, strings.Fields(part)...)
		}
		if !cont {
			break
		}
	}
	sep := -1
	for i, tok := range tokens {
		if tok == "--" {
			sep = i
			break
		}
	}
	if sep < 0 || sep+1 >= len(tokens) {
		t.Fatalf("missing '--' perp-capture args in %s: %v", unitPath, tokens)
	}
	return tokens[sep+1:]
}

func TestValidateCaptureSourcesContract(t *testing.T) {
	valid := []subscription{
		{source: "arcus_funding", url: "https://api.arcus.xyz/v1/markets", coins: []string{"NVDA-USD"}, interval: time.Minute},
		{source: "hyperliquid", url: "wss://api.hyperliquid.xyz/ws", coins: []string{"BTC"}},
		{source: "binance", market: "BTCUSDT", url: "wss://fstream.binance.com/ws"},
		{source: "lighter", url: "wss://mainnet.zklighter.elliot.ai/stream", clockProbe: true},
	}
	if err := validateCaptureSources(valid); err != nil {
		t.Fatalf("valid contract rejected: %v", err)
	}
	for _, bad := range []struct {
		name string
		sub  subscription
	}{
		{"unknown_source", subscription{source: "mystery", url: "wss://example.com"}},
		{"missing_url", subscription{source: "binance", market: "BTCUSDT"}},
		{"arcus_funding_no_coins", subscription{source: "arcus_funding", url: "https://api.arcus.xyz/v1/markets", interval: time.Minute}},
		{"arcus_funding_zero_interval", subscription{source: "arcus_funding", url: "https://api.arcus.xyz/v1/markets", coins: []string{"NVDA-USD"}}},
		{"per_coin_no_coins", subscription{source: "hyperliquid_trades", url: "wss://api.hyperliquid.xyz/ws"}},
		{"binance_no_market", subscription{source: "binance", url: "wss://fstream.binance.com/ws"}},
		{"probe_non_lighter", subscription{source: "binance", url: "wss://fstream.binance.com/ws", clockProbe: true}},
	} {
		if err := validateCaptureSources([]subscription{bad.sub}); err == nil {
			t.Fatalf("%s unexpectedly accepted", bad.name)
		}
	}
	if err := validateCaptureSources([]subscription{
		{source: "binance", market: "BTCUSDT", url: "wss://fstream.binance.com/ws"},
		{source: "binance", market: "BTCUSDT", url: "wss://fstream.binance.com/ws"},
	}); err == nil {
		t.Fatal("duplicate worker key accepted")
	}
}

func TestCheckModeValidatesProductionSystemdUnits(t *testing.T) {
	for _, unit := range []string{
		"aleph-perp-capture-bulk.service",
		"aleph-perp-capture-crypto.service",
		"aleph-perp-capture-rwa.service",
	} {
		args := parseSystemdPerpCaptureArgs(t, filepath.Join("..", "..", "..", "deploy", "oasis", unit))
		var out strings.Builder
		if err := runArgs(append([]string{"-check"}, args...), &out); err != nil {
			t.Fatalf("%s failed -check: %v", unit, err)
		}
		var payload struct {
			Status  string `json:"status"`
			Sources int    `json:"sources"`
		}
		if err := json.Unmarshal([]byte(out.String()), &payload); err != nil || payload.Status != "OK" || payload.Sources == 0 {
			t.Fatalf("%s unexpected -check output %q (err=%v)", unit, out.String(), err)
		}
	}

	var extOut strings.Builder
	if err := runArgs([]string{"-check", "-extended", "BTC-USD", "-extended-index"}, &extOut); err != nil {
		t.Fatalf("-check with -extended offline failed: %v", err)
	}
	for _, badArgs := range [][]string{
		{"-check"},
		{"-check", "-extended-index"},
		{"-check", "-hl-fast-book"},
		{"-check", "-lighter-trades"},
		{"-check", "-binance", "BTCUSDT,BTCUSDT"},
	} {
		if err := runArgs(badArgs, &extOut); err == nil {
			t.Fatalf("expected invalid flags %v to fail -check", badArgs)
		}
	}
}

func TestCaptureInterruptedBySignalFailsWithoutFooterOrPromotedSidecars(t *testing.T) {
	srv, _, _ := startMockLighterServer(t, nil, nil)
	defer srv.Close()
	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	sources, err := subscriptions("0", "", "", "", "", "", "", 0, 0, false)
	if err != nil {
		t.Fatal(err)
	}
	sources[0].url = wsURL

	dir := t.TempDir()
	base := filepath.Join(dir, "interrupted.ndjson")
	rolling, err := openRollingCaptureOutput(base, false)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancelCause(context.Background())
	go func() {
		time.Sleep(150 * time.Millisecond)
		cancel(errCaptureInterrupted)
	}()

	err = captureWithOptions(ctx, sources, nil, rolling, base, true, time.Hour, true)
	if !errors.Is(err, errCaptureInterrupted) {
		t.Fatalf("expected errCaptureInterrupted, got %v", err)
	}
	if abortErr := rolling.Abort(); abortErr != nil {
		t.Fatalf("rolling.Abort failed: %v", abortErr)
	}
	if _, statErr := os.Stat(base + ".seg0000.ndjson"); !os.IsNotExist(statErr) {
		t.Fatalf("interrupted rolling segment must not be sealed, statErr=%v", statErr)
	}
	if _, statErr := os.Stat(strings.TrimSuffix(base, ".ndjson") + ".premium_1m.csv"); !os.IsNotExist(statErr) {
		t.Fatalf("interrupted capture must not promote premium_1m.csv, statErr=%v", statErr)
	}
}
