package main

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/coder/websocket"
)

func TestRobinhoodDomainHasIndependentSources(t *testing.T) {
	sources, err := robinhoodSubscriptions("1,0", true, 4*time.Minute)
	if err != nil {
		t.Fatal(err)
	}
	if len(sources) != 2 {
		t.Fatalf("sources=%d", len(sources))
	}
	if sources[0].source != "lighter_robinhood" || sources[0].url != "wss://api.rh.lighter.xyz/stream" || sources[0].clockRefresh != 4*time.Minute {
		t.Fatal("wrong independent domain")
	}
	if sources[1].source != "lighter_robinhood_trades" || len(sources[1].requests) != 2 {
		t.Fatal("missing public trade channels")
	}
	if _, err := robinhoodSubscriptions("1,1", false, 0); err == nil {
		t.Fatal("duplicate market accepted")
	}
	core, err := subscriptions("1", "", "", "", "", "", "", 0, 0, false)
	if err != nil || core[0].source != "lighter" || core[0].url != "wss://mainnet.zklighter.elliot.ai/stream" {
		t.Fatal("core compatibility changed")
	}
}

func TestStaggerLighterBookRefreshAfterReconnect(t *testing.T) {
	start := time.Now()
	const period = 4 * time.Minute
	sources := []subscription{
		{source: "lighter", clockRefresh: period},
		{source: "lighter_robinhood", clockRefresh: period},
		{source: "lighter_trades"},
		{source: "lighter_robinhood_trades"},
		{source: "hyperliquid"},
	}
	if got := (subscription{source: "lighter", firstClockRefresh: start}).nextClockRefresh(start.Add(time.Second)); !got.IsZero() {
		t.Fatalf("non-positive clockRefresh must not panic or return a deadline, got %v", got)
	}
	if got := sources[0].nextClockRefresh(start.Add(time.Minute)); !got.Equal(start.Add(5 * time.Minute)) {
		t.Fatal("default refresh must be relative to each connection")
	}
	staggerLighterClockRefresh(sources, start)
	for _, s := range sources[2:] {
		if !s.firstClockRefresh.IsZero() {
			t.Fatalf("scheduled refresh on %s", s.source)
		}
	}
	for _, tc := range []struct{ elapsed, core, rh time.Duration }{
		{0, 4 * time.Minute, 2 * time.Minute},
		{2*time.Minute - time.Nanosecond, 4 * time.Minute, 2 * time.Minute},
		{2 * time.Minute, 4 * time.Minute, 6 * time.Minute},
		{4*time.Minute + time.Nanosecond, 8 * time.Minute, 6 * time.Minute},
		{15 * time.Minute, 16 * time.Minute, 18 * time.Minute},
	} {
		for i, want := range []time.Duration{tc.core, tc.rh} {
			got := sources[i].nextClockRefresh(start.Add(tc.elapsed)).Sub(start)
			if got != want || got <= tc.elapsed || got-tc.elapsed > period {
				t.Fatalf("%s at %v: got %v, want %v", sources[i].source, tc.elapsed, got, want)
			}
		}
	}
}

func TestRunSourceUsesScheduledClockDeadline(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer conn.CloseNow()
		if err := conn.Write(r.Context(), websocket.MessageText, []byte(`{"type":"subscribed/market_stats","channel":"market_stats:0"}`)); err == nil {
			conn.Read(r.Context())
		}
	}))
	defer server.Close()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	source := subscription{source: "lighter_robinhood", url: "ws" + strings.TrimPrefix(server.URL, "http"),
		clockRefresh: time.Hour, firstClockRefresh: time.Now().Add(time.Second)}
	var received bool
	err := runSource(ctx, source, func(r record) error {
		received = r.Source == source.source && r.Event == "message"
		return nil
	})
	if !received || !errors.Is(err, errClockRefresh) || ctx.Err() != nil {
		t.Fatalf("received=%v scheduled refresh=%v parent error=%v", received, err, ctx.Err())
	}
}

func TestProbePublicationTimestamp(t *testing.T) {
	for _, tc := range []struct{ name, tail string }{
		{"missing", ""},
		{"null", `,"timestamp":null`},
		{"zero", `,"timestamp":0`},
		{"negative", `,"timestamp":-1`},
		{"string", `,"timestamp":"1700000000000"`},
		{"fraction", `,"timestamp":1700000000000.5`},
		{"signed_overflow", `,"timestamp":9223372036854775808`},
		{"overflow", `,"timestamp":18446744073709551616`},
		{"wrong_case", `,"TIMESTAMP":1700000000000`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			srv, _, _ := startMockLighterServer(t, nil, func(ctx context.Context, c *websocket.Conn, _ string, _ int64) {
				frame := `{"type":"subscribed/market_stats","channel":"market_stats:0"` + tc.tail + "}"
				_ = c.Write(ctx, websocket.MessageText, []byte(frame))
			})
			defer srv.Close()
			s := subscription{source: "lighter_robinhood", url: "ws" + strings.TrimPrefix(srv.URL, "http"),
				requests: []any{lighterSubscription{Type: "subscribe", Channel: "market_stats/0"}}}
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
			defer cancel()
			seen := false
			err := probeLighterClockOnce(ctx, s, 1, func(record) error { seen = true; return nil })
			if err == nil || !strings.Contains(err.Error(), "timestamp") || seen || ctx.Err() != nil {
				t.Fatalf("expected immediate timestamp error without emission, err=%v seen=%v", err, seen)
			}
		})
	}
}

func TestProbePublicationRetryBeforeNextScheduledSlot(t *testing.T) {
	srv, primary, probes := startMockLighterServer(t, nil, func(ctx context.Context, c *websocket.Conn, _ string, attempt int64) {
		if attempt == 1 {
			_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"subscribed/market_stats","channel":"market_stats/0"}`))
			return
		}
		// The compiler looks up exact lowercase keys. Unrelated replies must not satisfy the probe.
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"TYPE":"subscribed/market_stats","channel":"market_stats:0","timestamp":1}`))
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"subscribed/market_stats","CHANNEL":"market_stats:0","timestamp":2}`))
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"update/market_stats","TYPE":"subscribed/market_stats","channel":"market_stats:0","timestamp":3}`))
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"subscribed/market_stats","channel":"market_stats:1","timestamp":false}`))
		_ = c.Write(ctx, websocket.MessageText, []byte(`{"type":"subscribed/market_stats","channel":"market_stats:0","timestamp":1700000000000}`))
	})
	defer srv.Close()
	src, err := subscriptions("0", "", "", "", "", "", "", 0, 4*time.Minute, false)
	if err != nil {
		t.Fatal(err)
	}
	src[0].url = "ws" + strings.TrimPrefix(srv.URL, "http")
	src, err = enableLighterClockProbes(src, 4*time.Minute)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "retry.ndjson")
	out, err := openCaptureOutput(path, false)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 4*time.Second)
	defer cancel()
	src[1].firstClockRefresh = time.Now().Add(500 * time.Millisecond)
	if err := captureWithTiming(ctx, src, out, true); err != nil {
		t.Fatal(err)
	}
	if err := out.Close(); err != nil {
		t.Fatal(err)
	}
	rows := decodeCaptureRows(t, path)
	if primary.Load() != 1 || probes.Load() != 2 || len(rows) != 4 || rows[3].Event != "end" {
		t.Fatalf("primary=%d probe attempts=%d rows=%d", primary.Load(), probes.Load(), len(rows))
	}
	var gotProbe bool
	for i, r := range rows {
		if r.Timing == nil || r.Timing.Sequence != uint64(i+1) {
			t.Fatal("broken capture sequence")
		}
		switch r.Event {
		case "message":
			if r.Timing.ConnectionEpoch != 1 {
				t.Fatal("primary stream reconnected")
			}
		case "clock_probe":
			gotProbe = true
			if r.Timing.ConnectionEpoch != 2 || r.RequestSentAt == 0 || !strings.Contains(string(r.Payload), `"timestamp":1700000000000`) {
				t.Fatal("wrong probe emitted")
			}
		case "end":
		default:
			t.Fatal(r.Event)
		}
	}

	if !gotProbe {
		t.Fatal("retry produced no clock evidence")
	}
}

func TestProbePublicationOptionalRequestTime(t *testing.T) {
	// A clock step can invalidate the send/receipt bracket. No send time may be invented.
	now := time.Now()
	if validClockBracket(now, now.Add(-time.Millisecond)) {
		t.Fatal("backward clock bracket accepted")
	}
	b, err := json.Marshal(record{Source: "lighter", Event: "clock_probe", ReceivedAt: now.UnixMilli()})
	if err != nil || strings.Contains(string(b), "request_sent_at_ms") {
		t.Fatal("missing send time must stay omitted")
	}
}
