package exchanges

import (
	"context"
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
	"github.com/coder/websocket/wsjson"
)

func buildHyperliquidL2BenchmarkPayload(levels int, tsMs int64) []byte {
	var b strings.Builder
	fmt.Fprintf(&b, `{"channel":"l2Book","data":{"coin":"xyz:NVDA","time":%d,"levels":[[`, tsMs)
	for i := 0; i < levels; i++ {
		if i > 0 {
			b.WriteByte(',')
		}
		fmt.Fprintf(&b, `{"px":"%.2f","sz":"%.2f","n":1}`, 145.00-float64(i)*0.05, 5.0+float64(i))
	}
	b.WriteString(`],[`)
	for i := 0; i < levels; i++ {
		if i > 0 {
			b.WriteByte(',')
		}
		fmt.Fprintf(&b, `{"px":"%.2f","sz":"%.2f","n":1}`, 145.10+float64(i)*0.05, 6.0+float64(i))
	}
	b.WriteString(`]]}}`)
	return []byte(b.String())
}

func TestHyperliquidPooledDecodersNoStaleLeakageAndEdgeCases(t *testing.T) {
	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("hl-pool-edge")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	depth, err := shm.NewDepthWriter(filepath.Join(tmp, "aleph-depth"), shm.NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	defer depth.Close()

	withTestSymbolRegistry(t, map[string]uint16{"NVDA": 1003})
	hl := NewHyperliquidWithDepth(config.ExchangeConfig{
		Enabled:    true,
		WSURL:      "wss://api.hyperliquid.xyz/ws",
		Symbols:    map[string]string{"NVDA": "xyz:NVDA"},
		FastBook:   true,
		BBOChannel: true,
	}, matrix, depth)

	lastBbo := make(map[hlTarget]int64)
	lastDepth := make(map[hlTarget]int64)
	now := time.UnixMilli(1_794_712_730_000)

	// 1. 20-level book fills all 5 depth slots.
	f1 := buildHyperliquidL2BenchmarkPayload(20, 1_794_712_726_000)
	if err := hl.handleMessageWithDepth(f1, now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	d1, ok := depth.ReadDepth(1003, ExchangeTradeXYZ)
	if !ok || d1.Bids[4].Price == 0 || d1.Asks[4].Price == 0 {
		t.Fatalf("expected 5 HL depth levels, got ok=%v %+v", ok, d1)
	}

	// 2. 1-level book with reordered fields ("n" before "sz" before "px") and escaped coin clears levels 2..5.
	f2 := []byte(`{"channel":"l2Book","data":{"coin":"xyz\u003aNVDA","time":1794712726100,"levels":[[{"n":2,"sz":"0","px":"145.50"},{"n":1,"sz":"3.0","px":"145.05"}],[{"n":1,"sz":"4.0","px":"145.15"}]]}}`)
	if err := hl.handleMessageWithDepth(f2, now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	d2, ok := depth.ReadDepth(1003, ExchangeTradeXYZ)
	if !ok || d2.Bids[0].Price != 145.05 || d2.Bids[1].Price != 0 || d2.Asks[0].Price != 145.15 || d2.Asks[1].Price != 0 {
		t.Fatalf("stale levels leaked in HL depth: ok=%v %+v", ok, d2)
	}

	// 3. BBO frame followed by BBO frame with missing "sz" fails closed (no pooled field leakage).
	bboValid := []byte(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":1794712726200,"bbo":[{"n":1,"sz":"2.2","px":"145.06"},{"n":2,"sz":"1.8","px":"145.14"}]}}`)
	if err := hl.handleMessageWithDepth(bboValid, now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	if bbo, ok := matrix.ReadBBO(ExchangeTradeXYZ, 1003); !ok || bbo.BidPrice != 145.06 {
		t.Fatalf("expected valid BBO 145.06, got ok=%v %+v", ok, bbo)
	}
	bboMissingSz := []byte(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":1794712726250,"bbo":[{"px":"145.07"},{"px":"145.14","sz":"1.8"}]}}`)
	if err := hl.handleMessageWithDepth(bboMissingSz, now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(ExchangeTradeXYZ, 1003); ok {
		t.Fatal("BBO missing sz leaked pooled field instead of invalidating")
	}

	// 4. Malformed JSON/wrong field types are ignored safely.
	for _, raw := range [][]byte{
		[]byte(`{bad`),
		[]byte(`{"channel":"l2Book","data":{"coin":"xyz:NVDA","time":1794712726300,"levels":123}}`),
		[]byte(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":1794712726300,"bbo":[{"px":145,"sz":"1"},{"px":"146","sz":"1"}]}}`),
	} {
		if err := hl.handleMessageWithDepth(raw, now, lastBbo, lastDepth); err != nil {
			t.Fatalf("unexpected error on malformed frame: %v", err)
		}
	}
}

func TestHyperliquidConcurrentPoolSafety(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("hl-conc")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	withTestSymbolRegistry(t, map[string]uint16{"NVDA": 1003})
	hl := NewHyperliquidWithDepth(config.ExchangeConfig{
		Enabled:    true,
		WSURL:      "wss://api.hyperliquid.xyz/ws",
		Symbols:    map[string]string{"NVDA": "xyz:NVDA"},
		FastBook:   true,
		BBOChannel: true,
	}, matrix, nil)

	target := hlTarget{exchangeID: ExchangeTradeXYZ, symbolID: 1003}
	l2 := buildHyperliquidL2BenchmarkPayload(20, 1_794_712_726_000)
	bbo := []byte(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":1794712726200,"bbo":[{"px":"145.02","sz":"2.2","n":1},{"px":"145.09","sz":"1.8","n":2}]}}`)
	now := time.UnixMilli(1_794_712_730_000)

	var wg sync.WaitGroup
	for g := 0; g < 8; g++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			lb := make(map[hlTarget]int64)
			ld := make(map[hlTarget]int64)
			for i := 0; i < 100; i++ {
				lb[target] = 0
				ld[target] = 0
				if err := hl.handleMessageWithDepth(l2, now, lb, ld); err != nil {
					t.Errorf("concurrent L2 error: %v", err)
					return
				}
				lb[target] = 0
				if err := hl.handleMessageWithDepth(bbo, now, lb, ld); err != nil {
					t.Errorf("concurrent BBO error: %v", err)
					return
				}
			}
		}()
	}
	wg.Wait()
}

func TestHyperliquidWebSocketReaderLoopEndToEnd(t *testing.T) {
	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("hl-ws-e2e")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	depth, err := shm.NewDepthWriter(filepath.Join(tmp, "aleph-depth"), shm.NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	defer depth.Close()

	tsMs := time.Now().UnixMilli()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		for range 2 {
			var sub map[string]any
			if wsjson.Read(r.Context(), c, &sub) != nil {
				return
			}
		}
		_ = c.Write(r.Context(), websocket.MessageText, buildHyperliquidL2BenchmarkPayload(10, tsMs))
		_ = c.Write(r.Context(), websocket.MessageText, []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.03","sz":"3.1","n":1},{"px":"145.08","sz":"2.7","n":1}]}}`, tsMs+50)))
		<-r.Context().Done()
	}))
	defer srv.Close()

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	withTestSymbolRegistry(t, map[string]uint16{"NVDA": 1003})
	hl := NewHyperliquidWithDepth(config.ExchangeConfig{
		Enabled:    true,
		WSURL:      wsURL,
		Symbols:    map[string]string{"NVDA": "xyz:NVDA"},
		FastBook:   true,
		BBOChannel: true,
	}, matrix, depth)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() {
		done <- hl.connect(ctx, make(map[hlTarget]int64), make(map[hlTarget]int64))
	}()

	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if snap, ok := matrix.ReadBBO(ExchangeTradeXYZ, 1003); ok && snap.BidPrice == 145.03 {
			if snap.FeederReceiptNs == 0 {
				t.Fatal("expected non-zero FeederReceiptNs from HL bbo channel")
			}
			if _, dok := depth.ReadDepth(1003, ExchangeTradeXYZ); !dok {
				t.Fatal("expected HL depth populated from WS loop")
			}
			cancel()
			<-done
			if _, live := matrix.ReadBBO(ExchangeTradeXYZ, 1003); live {
				t.Fatal("expected HL BBO invalidated on disconnect")
			}
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("timed out waiting for HL WS BBO")
}

func TestHyperliquidBBOSubscriptionWireRequestAndReceiptTimestamp(t *testing.T) {
	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("hl-bbo-sub")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	var gotL2Sub, gotBBOSub atomic.Bool
	tsMs := time.Now().UnixMilli()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		for range 2 {
			var sub struct {
				Method       string         `json:"method"`
				Subscription map[string]any `json:"subscription"`
			}
			if wsjson.Read(r.Context(), c, &sub) != nil {
				return
			}
			if sub.Method == "subscribe" && sub.Subscription["coin"] == "BTC" {
				switch sub.Subscription["type"] {
				case "l2Book":
					gotL2Sub.Store(true)
				case "bbo":
					gotBBOSub.Store(true)
				}
			}
		}
		_ = c.Write(r.Context(), websocket.MessageText, []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"BTC","time":%d,"bbo":[{"px":"90000.5","sz":"1.2","n":1},{"px":"90001.5","sz":"0.8","n":1}]}}`, tsMs)))
		<-r.Context().Done()
	}))
	defer srv.Close()

	withTestSymbolRegistry(t, map[string]uint16{"BTC": SymbolBTCPERP})
	hl := NewHyperliquidWithDepth(config.ExchangeConfig{
		Enabled:    true,
		WSURL:      "ws" + strings.TrimPrefix(srv.URL, "http"),
		Symbols:    map[string]string{"BTC": "BTC"},
		BBOChannel: true,
	}, matrix, nil)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() {
		done <- hl.connect(ctx, make(map[hlTarget]int64), make(map[hlTarget]int64))
	}()

	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if snap, ok := matrix.ReadBBO(ExchangeHyperliquid, SymbolBTCPERP); ok && snap.BidPrice == 90000.5 {
			if !gotL2Sub.Load() || !gotBBOSub.Load() {
				t.Fatalf("missing expected subscriptions: l2=%v bbo=%v", gotL2Sub.Load(), gotBBOSub.Load())
			}
			if snap.FeederReceiptNs == 0 {
				t.Fatal("expected ABI v2 FeederReceiptNs populated by HL bbo handler")
			}
			cancel()
			<-done
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("timed out waiting for HL bbo subscription update")
}

func BenchmarkHyperliquidL2Book20Levels(b *testing.B) {
	tmp := b.TempDir()
	b.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("hl-l2-bench")
	if err != nil {
		b.Fatal(err)
	}
	defer matrix.Close()

	depth, err := shm.NewDepthWriter(filepath.Join(tmp, "aleph-depth"), shm.NumSymbols)
	if err != nil {
		b.Fatal(err)
	}
	defer depth.Close()

	withTestSymbolRegistry(b, map[string]uint16{"NVDA": 1003})
	hl := NewHyperliquidWithDepth(config.ExchangeConfig{
		Enabled:    true,
		WSURL:      "wss://api.hyperliquid.xyz/ws",
		Symbols:    map[string]string{"NVDA": "xyz:NVDA"},
		FastBook:   true,
		BBOChannel: true,
	}, matrix, depth)

	target := hlTarget{exchangeID: ExchangeTradeXYZ, symbolID: 1003}
	const tsMs = int64(1_794_712_726_000)
	payload := buildHyperliquidL2BenchmarkPayload(20, tsMs)
	lastBbo := map[hlTarget]int64{target: 0}
	lastDepth := map[hlTarget]int64{target: 0}
	now := time.UnixMilli(1_794_712_727_000)

	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		lastBbo[target] = 0
		lastDepth[target] = 0
		if err := hl.handleMessageWithDepth(payload, now, lastBbo, lastDepth); err != nil {
			b.Fatal(err)
		}
	}
}

func BenchmarkHyperliquidBBO(b *testing.B) {
	tmp := b.TempDir()
	b.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("hl-bbo-bench")
	if err != nil {
		b.Fatal(err)
	}
	defer matrix.Close()

	withTestSymbolRegistry(b, map[string]uint16{"NVDA": 1003})
	hl := NewHyperliquidWithDepth(config.ExchangeConfig{
		Enabled:    true,
		WSURL:      "wss://api.hyperliquid.xyz/ws",
		Symbols:    map[string]string{"NVDA": "xyz:NVDA"},
		FastBook:   true,
		BBOChannel: true,
	}, matrix, nil)

	target := hlTarget{exchangeID: ExchangeTradeXYZ, symbolID: 1003}
	payload := []byte(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":1794712726200,"bbo":[{"px":"145.02","sz":"2.2","n":1},{"px":"145.09","sz":"1.8","n":2}]}}`)
	lastBbo := map[hlTarget]int64{target: 0}
	lastDepth := map[hlTarget]int64{target: 0}
	now := time.UnixMilli(1_794_712_727_000)

	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		lastBbo[target] = 0
		if err := hl.handleMessageWithDepth(payload, now, lastBbo, lastDepth); err != nil {
			b.Fatal(err)
		}
	}
}

func TestHyperliquidHardenedValidationTableDriven(t *testing.T) {
	const baseMs int64 = 1_794_712_726_200
	now := time.UnixMilli(baseMs + 500)
	target := hlTarget{exchangeID: ExchangeTradeXYZ, symbolID: 1003}

	type tc struct {
		name           string
		payload        []byte
		wantErr        bool
		wantBBOValid   bool
		wantDepthValid bool
	}

	cases := []tc{
		{
			name:           "malformed_json_ignored_preserves_valid",
			payload:        []byte(`{"channel":"bbo","data":`),
			wantErr:        false,
			wantBBOValid:   true,
			wantDepthValid: true,
		},
		{
			name:           "bbo_nan_price_invalidates_bbo",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"NaN","sz":"1.0"},{"px":"145.09","sz":"1.0"}]}}`, baseMs+10)),
			wantErr:        false,
			wantBBOValid:   false,
			wantDepthValid: false,
		},
		{
			name:           "bbo_inf_size_invalidates_bbo",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.02","sz":"Inf"},{"px":"145.09","sz":"1.0"}]}}`, baseMs+10)),
			wantErr:        false,
			wantBBOValid:   false,
			wantDepthValid: false,
		},
		{
			name:           "bbo_zero_size_invalidates_bbo",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.02","sz":"0"},{"px":"145.09","sz":"1.0"}]}}`, baseMs+10)),
			wantErr:        false,
			wantBBOValid:   false,
			wantDepthValid: false,
		},
		{
			name:           "bbo_negative_price_invalidates_bbo",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"-145.02","sz":"1.0"},{"px":"145.09","sz":"1.0"}]}}`, baseMs+10)),
			wantErr:        false,
			wantBBOValid:   false,
			wantDepthValid: false,
		},
		{
			name:           "bbo_underscore_float_invalidates_bbo",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145_02","sz":"1.0"},{"px":"145.09","sz":"1.0"}]}}`, baseMs+10)),
			wantErr:        false,
			wantBBOValid:   false,
			wantDepthValid: false,
		},
		{
			name:           "bbo_crossed_invalidates_bbo",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.10","sz":"1.0"},{"px":"145.09","sz":"1.0"}]}}`, baseMs+10)),
			wantErr:        false,
			wantBBOValid:   false,
			wantDepthValid: false,
		},
		{
			name:           "bbo_locked_invalidates_bbo",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.09","sz":"1.0"},{"px":"145.09","sz":"1.0"}]}}`, baseMs+10)),
			wantErr:        false,
			wantBBOValid:   false,
			wantDepthValid: false,
		},
		{
			name:           "bbo_regressed_timestamp_ignored_preserves_valid",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"144.00","sz":"1.0"},{"px":"144.10","sz":"1.0"}]}}`, baseMs-1)),
			wantErr:        false,
			wantBBOValid:   true,
			wantDepthValid: true,
		},
		{
			name:           "bbo_seconds_epoch_rejected_preserves_valid",
			payload:        []byte(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":1794712726,"bbo":[{"px":"144.00","sz":"1.0"},{"px":"144.10","sz":"1.0"}]}}`),
			wantErr:        false,
			wantBBOValid:   true,
			wantDepthValid: true,
		},
		{
			name:           "bbo_future_timestamp_errors",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.02","sz":"1.0"},{"px":"145.09","sz":"1.0"}]}}`, now.Add(5*time.Second).UnixMilli())),
			wantErr:        true,
			wantBBOValid:   true,
			wantDepthValid: true,
		},
		{
			name:           "bbo_empty_array_invalidates_fail_closed",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[]}}`, baseMs+10)),
			wantErr:        false,
			wantBBOValid:   false,
			wantDepthValid: false,
		},
		{
			name:           "bbo_single_side_invalidates_fail_closed",
			payload:        []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.02","sz":"1.0"}]}}`, baseMs+10)),
			wantErr:        false,
			wantBBOValid:   false,
			wantDepthValid: false,
		},
		{
			name:           "l2_empty_levels_invalidates_fail_closed",
			payload:        []byte(fmt.Sprintf(`{"channel":"l2Book","data":{"coin":"xyz:NVDA","time":%d,"levels":[]}}`, baseMs+10)),
			wantErr:        false,
			wantBBOValid:   false,
			wantDepthValid: false,
		},
		{
			name:           "l2_seconds_epoch_rejected_preserves_valid",
			payload:        []byte(`{"channel":"l2Book","data":{"coin":"xyz:NVDA","time":1794712726,"levels":[[{"px":"144.00","sz":"1.0"}],[{"px":"144.10","sz":"1.0"}]]}}`),
			wantErr:        false,
			wantBBOValid:   true,
			wantDepthValid: true,
		},
		{
			name:           "l2_regressed_timestamp_ignored_preserves_valid",
			payload:        []byte(fmt.Sprintf(`{"channel":"l2Book","data":{"coin":"xyz:NVDA","time":%d,"levels":[[{"px":"144.00","sz":"1.0"}],[{"px":"144.10","sz":"1.0"}]]}}`, baseMs-10)),
			wantErr:        false,
			wantBBOValid:   true,
			wantDepthValid: true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			tmp := t.TempDir()
			t.Setenv("ALEPH_SHM_DIR", tmp)
			matrix, err := shm.NewMatrix("hl-hard-" + tc.name)
			if err != nil {
				t.Fatal(err)
			}
			defer matrix.Close()
			depth, err := shm.NewDepthWriter(filepath.Join(tmp, "aleph-depth"), shm.NumSymbols)
			if err != nil {
				t.Fatal(err)
			}
			defer depth.Close()

			withTestSymbolRegistry(t, map[string]uint16{"NVDA": 1003})
			hl := NewHyperliquidWithDepth(config.ExchangeConfig{
				Enabled:    true,
				WSURL:      "wss://api.hyperliquid.xyz/ws",
				Symbols:    map[string]string{"NVDA": "xyz:NVDA"},
				FastBook:   true,
				BBOChannel: true,
			}, matrix, depth)

			lastBbo := map[hlTarget]int64{}
			lastDepth := map[hlTarget]int64{}
			seedL2 := buildHyperliquidL2BenchmarkPayload(5, baseMs)
			if err := hl.handleMessageWithDepth(seedL2, now, lastBbo, lastDepth); err != nil {
				t.Fatal(err)
			}
			if lastBbo[target] != baseMs || lastDepth[target] != baseMs {
				t.Fatalf("unexpected seed watermarks: bbo=%d depth=%d", lastBbo[target], lastDepth[target])
			}

			err = hl.handleMessageWithDepth(tc.payload, now, lastBbo, lastDepth)
			if (err != nil) != tc.wantErr {
				t.Fatalf("err=%v wantErr=%v", err, tc.wantErr)
			}
			if _, ok := matrix.ReadBBO(ExchangeTradeXYZ, 1003); ok != tc.wantBBOValid {
				t.Fatalf("bbo valid=%v want=%v", ok, tc.wantBBOValid)
			}
			if _, ok := depth.ReadDepth(1003, ExchangeTradeXYZ); ok != tc.wantDepthValid {
				t.Fatalf("depth valid=%v want=%v", ok, tc.wantDepthValid)
			}
		})
	}
}

func TestHyperliquidStampsSocketReceiptNsBeforeDispatch(t *testing.T) {
	if got := receiptNsFromTime(time.Time{}); got != 0 {
		t.Fatalf("receiptNsFromTime(zero) = %d, want 0", got)
	}
	if got := receiptNsFromTime(time.Unix(0, 0)); got != 0 {
		t.Fatalf("receiptNsFromTime(epoch) = %d, want 0", got)
	}

	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("hl-receipt-ns")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	withTestSymbolRegistry(t, map[string]uint16{"NVDA": 1003})
	hl := NewHyperliquidWithDepth(config.ExchangeConfig{
		Enabled:    true,
		WSURL:      "wss://api.hyperliquid.xyz/ws",
		Symbols:    map[string]string{"NVDA": "xyz:NVDA"},
		FastBook:   true,
		BBOChannel: true,
	}, matrix, nil)

	// 1. Direct unit check: both l2Book and bbo paths preserve sub-ms receipt nanoseconds.
	lastBbo := make(map[hlTarget]int64)
	lastDepth := make(map[hlTarget]int64)
	l2Recv := time.Unix(1_794_712_726, 123_456_789)
	l2Frame := buildHyperliquidL2BenchmarkPayload(5, l2Recv.UnixMilli()-500)
	if err := hl.handleMessageWithDepth(l2Frame, l2Recv, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	snap1, ok := matrix.ReadBBO(ExchangeTradeXYZ, 1003)
	if !ok || snap1.FeederReceiptNs != uint64(l2Recv.UnixNano()) {
		t.Fatalf("l2Book FeederReceiptNs=%d want=%d (ok=%v)", snap1.FeederReceiptNs, l2Recv.UnixNano(), ok)
	}

	bboRecv := time.Unix(1_794_712_726, 987_654_321)
	bboFrame := []byte(fmt.Sprintf(
		`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.03","sz":"3.1","n":1},{"px":"145.08","sz":"2.7","n":1}]}}`,
		l2Recv.UnixMilli()-400,
	))
	if err := hl.handleMessageWithDepth(bboFrame, bboRecv, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	snap2, ok := matrix.ReadBBO(ExchangeTradeXYZ, 1003)
	if !ok || snap2.FeederReceiptNs != uint64(bboRecv.UnixNano()) {
		t.Fatalf("bbo FeederReceiptNs=%d want=%d (ok=%v)", snap2.FeederReceiptNs, bboRecv.UnixNano(), ok)
	}
	if snap2.FeederReceiptNs <= snap1.FeederReceiptNs {
		t.Fatalf("expected monotonic FeederReceiptNs: snap2=%d <= snap1=%d", snap2.FeederReceiptNs, snap1.FeederReceiptNs)
	}

	// 2. End-to-end WS check: dispatch stall after socket read must not delay FeederReceiptNs.
	matrixWS, err := shm.NewMatrix("hl-receipt-ws")
	if err != nil {
		t.Fatal(err)
	}
	defer matrixWS.Close()

	var mu sync.Mutex
	var sentNs []int64
	var beforeDispatchNs []int64
	sendSecond := make(chan struct{})

	tsMs := time.Now().UnixMilli()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		for range 2 {
			var sub map[string]any
			if wsjson.Read(r.Context(), c, &sub) != nil {
				return
			}
		}

		mu.Lock()
		sentNs = append(sentNs, time.Now().UnixNano())
		mu.Unlock()
		_ = c.Write(r.Context(), websocket.MessageText, buildHyperliquidL2BenchmarkPayload(5, tsMs))

		select {
		case <-r.Context().Done():
			return
		case <-sendSecond:
		}

		mu.Lock()
		sentNs = append(sentNs, time.Now().UnixNano())
		mu.Unlock()
		_ = c.Write(r.Context(), websocket.MessageText, []byte(fmt.Sprintf(
			`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.03","sz":"3.1","n":1},{"px":"145.08","sz":"2.7","n":1}]}}`,
			tsMs+50,
		)))
		<-r.Context().Done()
	}))
	defer srv.Close()

	hlWS := NewHyperliquidWithDepth(config.ExchangeConfig{
		Enabled:    true,
		WSURL:      "ws" + strings.TrimPrefix(srv.URL, "http"),
		Symbols:    map[string]string{"NVDA": "xyz:NVDA"},
		FastBook:   true,
		BBOChannel: true,
	}, matrixWS, nil)
	hlWS.onFrameRead = func(ctx context.Context) {
		select {
		case <-ctx.Done():
			return
		case <-time.After(40 * time.Millisecond):
		}
		mu.Lock()
		beforeDispatchNs = append(beforeDispatchNs, time.Now().UnixNano())
		mu.Unlock()
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() {
		done <- hlWS.connect(ctx, make(map[hlTarget]int64), make(map[hlTarget]int64))
	}()

	var wsSnap1 shm.ShmBboMessage
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if snap, ok := matrixWS.ReadBBO(ExchangeTradeXYZ, 1003); ok && snap.BidPrice == 145.00 {
			wsSnap1 = snap
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	if wsSnap1.FeederReceiptNs == 0 {
		t.Fatal("timed out waiting for first HL WS BBO with non-zero FeederReceiptNs")
	}

	mu.Lock()
	sent1, dispatch1 := uint64(sentNs[0]), uint64(beforeDispatchNs[0])
	mu.Unlock()
	if wsSnap1.FeederReceiptNs < sent1 || wsSnap1.FeederReceiptNs >= dispatch1 {
		t.Fatalf("frame 1 FeederReceiptNs=%d outside socket-read window [%d, %d)", wsSnap1.FeederReceiptNs, sent1, dispatch1)
	}

	close(sendSecond)
	var wsSnap2 shm.ShmBboMessage
	deadline = time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if snap, ok := matrixWS.ReadBBO(ExchangeTradeXYZ, 1003); ok && snap.BidPrice == 145.03 {
			wsSnap2 = snap
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	if wsSnap2.FeederReceiptNs == 0 {
		t.Fatal("timed out waiting for second HL WS BBO with non-zero FeederReceiptNs")
	}

	mu.Lock()
	sent2, dispatch2 := uint64(sentNs[1]), uint64(beforeDispatchNs[1])
	mu.Unlock()
	if wsSnap2.FeederReceiptNs < sent2 || wsSnap2.FeederReceiptNs >= dispatch2 {
		t.Fatalf("frame 2 FeederReceiptNs=%d outside socket-read window [%d, %d)", wsSnap2.FeederReceiptNs, sent2, dispatch2)
	}
	if wsSnap2.FeederReceiptNs <= wsSnap1.FeederReceiptNs {
		t.Fatalf("expected strictly monotonic WS FeederReceiptNs: frame2=%d <= frame1=%d", wsSnap2.FeederReceiptNs, wsSnap1.FeederReceiptNs)
	}

	cancel()
	<-done
}

func TestHyperliquidReconnectRestoresEqualTimestampSnapshotWithoutResurrectingClearedQuote(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("aleph-matrix")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()
	depth, err := shm.NewDepthWriter(shm.Path("aleph-depth"), 2048)
	if err != nil {
		t.Fatal(err)
	}
	defer depth.Close()

	withTestSymbolRegistry(t, map[string]uint16{"NVDA": 1003})
	hl := NewHyperliquidWithDepth(config.ExchangeConfig{
		Enabled:  true,
		WSURL:    "ws://unused",
		Symbols:  map[string]string{"NVDA": "xyz:NVDA"},
		FastBook: true,
	}, matrix, depth)
	target := hl.symMap["xyz:NVDA"]
	hl.reconnect = newHLReconnectState(1)
	lastBbo := make(map[hlTarget]int64)
	lastDepth := make(map[hlTarget]int64)
	now := time.Now()
	tsMs := now.UnixMilli()

	// 1. Publish valid L2 snapshot at T0.
	if err := hl.handleMessageWithDepth(buildHyperliquidL2BenchmarkPayload(5, tsMs), now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	if snap, ok := matrix.ReadBBO(target.exchangeID, target.symbolID); !ok || snap.BidPrice != 145.00 {
		t.Fatalf("expected live BBO 145.00, got ok=%v snap=%+v", ok, snap)
	}

	// 2. Simulate disconnect invalidation + reconnect snapshot allowance.
	hl.invalidateAll()
	hl.armReconnectSnapshotAllowance()
	if _, ok := matrix.ReadBBO(target.exchangeID, target.symbolID); ok {
		t.Fatal("expected invalidated BBO after disconnect")
	}

	// Quiet HIP-3 market replays exact same timestamp T0 -> MUST restore BBO & depth.
	if err := hl.handleMessageWithDepth(buildHyperliquidL2BenchmarkPayload(5, tsMs), now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	if snap, ok := matrix.ReadBBO(target.exchangeID, target.symbolID); !ok || snap.BidPrice != 145.00 {
		t.Fatalf("reconnect equal-timestamp snapshot must restore BBO, got ok=%v snap=%+v", ok, snap)
	}

	// 3. Explicit crossed/empty BBO invalidation at T1 followed by reconnect must NOT resurrect T1.
	ts1 := tsMs + 10
	emptyBBO := []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[null,null]}}`, ts1))
	if err := hl.handleMessageWithDepth(emptyBBO, now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	hl.invalidateAll()
	hl.armReconnectSnapshotAllowance()
	if err := hl.handleMessageWithDepth(buildHyperliquidL2BenchmarkPayload(5, ts1), now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(target.exchangeID, target.symbolID); ok {
		t.Fatal("reconnect at T1 must NOT resurrect a BBO cleared by empty book at T1")
	}

	// 4. Valid L2 at T2 followed by same-ms crossed L2 at T2 must clear BOTH BBO and depth
	// and prevent depth resurrection across disconnect/reconnect at T2.
	ts2 := ts1 + 10
	if err := hl.handleMessageWithDepth(buildHyperliquidL2BenchmarkPayload(5, ts2), now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	crossedL2 := []byte(fmt.Sprintf(`{"channel":"l2Book","data":{"coin":"xyz:NVDA","time":%d,"levels":[[{"px":"145.10","sz":"5","n":1}],[{"px":"145.00","sz":"5","n":1}]]}}`, ts2))
	if err := hl.handleMessageWithDepth(crossedL2, now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	if _, ok := depth.ReadDepth(target.symbolID, target.exchangeID); ok {
		t.Fatal("same-ms crossed l2Book must invalidate depth")
	}
	hl.invalidateAll()
	hl.armReconnectSnapshotAllowance()
	if err := hl.handleMessageWithDepth(buildHyperliquidL2BenchmarkPayload(5, ts2), now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	if _, ok := depth.ReadDepth(target.symbolID, target.exchangeID); ok {
		t.Fatal("reconnect at T2 must NOT resurrect depth cleared by same-ms crossed l2Book at T2")
	}
}

func TestHyperliquidBBOTouchSyncsDepthAndDropsStaleTail(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("hl-bbo-sync-matrix")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()
	depth, err := shm.NewDepthWriter(shm.Path("hl-bbo-sync-depth"), 2048)
	if err != nil {
		t.Fatal(err)
	}
	defer depth.Close()

	target := hlTarget{exchangeID: ExchangeTradeXYZ, symbolID: 1003}
	hl := &Hyperliquid{
		matrix:      matrix,
		depthWriter: depth,
		symMap:      map[string]hlTarget{"xyz:NVDA": target},
		reconnect:   newHLReconnectState(1),
	}
	lastBbo := make(map[hlTarget]int64)
	lastDepth := make(map[hlTarget]int64)
	now := time.Now().UTC()
	ts0 := now.UnixMilli() - 1000

	// 1. Seed 5-level L2 at T0 (bids 145.00, 144.99, ...; asks 145.02, 145.03, ...).
	l2 := []byte(fmt.Sprintf(`{"channel":"l2Book","data":{"coin":"xyz:NVDA","time":%d,"levels":[[{"px":"145.00","sz":"5","n":1},{"px":"144.95","sz":"7","n":1},{"px":"144.90","sz":"9","n":1}],[{"px":"145.05","sz":"4","n":1},{"px":"145.10","sz":"8","n":1},{"px":"145.15","sz":"10","n":1}]]}}`, ts0))
	if err := hl.handleMessageWithDepth(l2, now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}

	// 2. Fast BBO at T0+50ms moves bid up to 145.01 and ask down to 145.04 -> L0 updates and fresh tail survives monotonically.
	ts1 := ts0 + 50
	bbo1 := []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.01","sz":"2.5","n":1},{"px":"145.04","sz":"3.0","n":1}]}}`, ts1))
	if err := hl.handleMessageWithDepth(bbo1, now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	snap1, ok := depth.ReadDepth(target.symbolID, target.exchangeID)
	if !ok {
		t.Fatal("expected synced depth after fast BBO")
	}
	if snap1.TimestampNs != uint64(ts1)*1_000_000 || snap1.Bids[0].Price != 145.01 || snap1.Bids[0].Size != 2.5 || snap1.Asks[0].Price != 145.04 {
		t.Fatalf("L0 not synced to fast BBO: %+v", snap1)
	}
	if snap1.Bids[1].Price != 145.00 || snap1.Bids[2].Price != 144.95 || snap1.Asks[1].Price != 145.05 || snap1.Asks[2].Price != 145.10 {
		t.Fatalf("expected fresh monotonic L1..L2 tail preserved, got bids=%+v asks=%+v", snap1.Bids, snap1.Asks)
	}
	if hl.MetricsSnapshot("hyperliquid").DepthTouchSyncs != 1 {
		t.Fatalf("expected DepthTouchSyncs=1, got %d", hl.MetricsSnapshot("hyperliquid").DepthTouchSyncs)
	}

	// 3. Fast BBO > 500ms after last depth must drop stale tail levels and emit valid 1-level depth.
	ts2 := ts1 + 600
	bbo2 := []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.02","sz":"1.0","n":1},{"px":"145.03","sz":"1.5","n":1}]}}`, ts2))
	if err := hl.handleMessageWithDepth(bbo2, now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	snap2, ok := depth.ReadDepth(target.symbolID, target.exchangeID)
	if !ok {
		t.Fatal("expected valid 1-level depth after stale-tail BBO")
	}
	if snap2.Bids[0].Price != 145.02 || snap2.Asks[0].Price != 145.03 || snap2.Bids[1].Price != 0 || snap2.Asks[1].Price != 0 {
		t.Fatalf("expected 1-level depth without stale tail, got bids=%+v asks=%+v", snap2.Bids, snap2.Asks)
	}

	// 4. Crossed fast BBO invalidates BOTH Matrix BBO and Depth fail-closed.
	ts3 := ts2 + 10
	crossed := []byte(fmt.Sprintf(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":%d,"bbo":[{"px":"145.10","sz":"1.0","n":1},{"px":"145.05","sz":"1.0","n":1}]}}`, ts3))
	if err := hl.handleMessageWithDepth(crossed, now, lastBbo, lastDepth); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(target.exchangeID, target.symbolID); ok {
		t.Fatal("crossed BBO must invalidate matrix BBO")
	}
	if _, ok := depth.ReadDepth(target.symbolID, target.exchangeID); ok {
		t.Fatal("crossed BBO must also invalidate depth")
	}
}
