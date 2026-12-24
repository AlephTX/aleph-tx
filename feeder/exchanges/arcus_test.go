package exchanges

import (
	"context"
	"encoding/json"
	"errors"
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

func withTestSymbolRegistry(tb testing.TB, symbols map[string]uint16) {
	tb.Helper()
	prev := SymbolNameToID
	SetSymbolRegistry(symbols)
	tb.Cleanup(func() {
		SymbolNameToID = prev
	})
}

func buildArcusBenchmarkPayload(levels int, tsUs int64) []byte {
	var b strings.Builder
	fmt.Fprintf(&b, `{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":%d,"bids":[`, tsUs)
	for i := 0; i < levels; i++ {
		if i > 0 {
			b.WriteByte(',')
		}
		fmt.Fprintf(&b, `["%.2f","%.2f"]`, 145.10-float64(i)*0.05, 10.0+float64(i))
	}
	b.WriteString(`],"asks":[`)
	for i := 0; i < levels; i++ {
		if i > 0 {
			b.WriteByte(',')
		}
		fmt.Fprintf(&b, `["%.2f","%.2f"]`, 145.15+float64(i)*0.05, 12.0+float64(i))
	}
	b.WriteString(`]}}`)
	return []byte(b.String())
}

func TestArcusPooledDecoderNoStaleLeakageAndEdgeCases(t *testing.T) {
	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("arcus-pool-edge")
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
	arc := NewArcus(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://api.arcus.xyz/v1/ws",
		Symbols: map[string]string{"NVDA": "NVDA-USD"},
	}, matrix, depth)

	lastPub := make(map[uint16]arcusSymbolState)
	now := time.UnixMilli(1_794_712_727_000)

	// 1. 20-level message populates all 5 SHM depth levels.
	f1 := buildArcusBenchmarkPayload(20, 1_794_712_726_000_000)
	if err := arc.handleMessage(f1, now, lastPub); err != nil {
		t.Fatal(err)
	}
	d1, ok := depth.ReadDepth(1003, ExchangeArcus)
	if !ok || d1.Bids[4].Price == 0 || d1.Asks[4].Price == 0 {
		t.Fatalf("expected 5 levels populated, got ok=%v %+v", ok, d1)
	}

	// 2. Subsequent 1-level message must zero out levels 2..5 (no pooled stale leakage).
	f2 := []byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA\u002dUSD","contents":{"timestamp":1794712726100000,"bids":[["145.12","0"],["145.11","3.5"]],"asks":[["145.16","4.5"]]}}`)
	if err := arc.handleMessage(f2, now, lastPub); err != nil {
		t.Fatal(err)
	}
	d2, ok := depth.ReadDepth(1003, ExchangeArcus)
	if !ok || d2.Bids[0].Price != 145.11 || d2.Bids[1].Price != 0 || d2.Asks[0].Price != 145.16 || d2.Asks[1].Price != 0 {
		t.Fatalf("stale levels leaked into SHM depth: ok=%v %+v", ok, d2)
	}

	// 3. Wrong JSON types are ignored cleanly without mutating valid BBO.
	badTypes := [][]byte{
		[]byte(`{invalid`),
		[]byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1794712726200000,"bids":123,"asks":[["145.16","4.5"]]}}`),
		[]byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1794712726200000,"bids":[{"px":"145.11"}],"asks":[["145.16","4.5"]]}}`),
	}
	for _, raw := range badTypes {
		if err := arc.handleMessage(raw, now, lastPub); err != nil {
			t.Fatalf("expected malformed JSON/type ignored cleanly, got %v", err)
		}
	}
	if bbo, ok := matrix.ReadBBO(ExchangeArcus, 1003); !ok || bbo.BidPrice != 145.11 {
		t.Fatalf("wrong JSON type disturbed valid BBO: ok=%v %+v", ok, bbo)
	}

	// 4. Empty side invalidates without error; non-monotonic ladder errors & invalidates.
	emptyBids := []byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1794712726300000,"bids":[],"asks":[["145.16","4.5"]]}}`)
	if err := arc.handleMessage(emptyBids, now, lastPub); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(ExchangeArcus, 1003); ok {
		t.Fatal("empty bids did not invalidate BBO")
	}

	// Restore, then feed non-monotonic bids.
	if err := arc.handleMessage([]byte(`{"type":"subscribed","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1794712726400000,"bids":[["145.10","2.0"]],"asks":[["145.20","2.0"]]}}`), now, lastPub); err != nil {
		t.Fatal(err)
	}
	nonMono := []byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1794712726500000,"bids":[["145.10","2.0"],["145.11","1.0"]],"asks":[["145.20","2.0"]]}}`)
	if err := arc.handleMessage(nonMono, now, lastPub); err == nil {
		t.Fatal("expected non-monotonic bid ladder error")
	}
	if _, ok := matrix.ReadBBO(ExchangeArcus, 1003); ok {
		t.Fatal("non-monotonic bid ladder left BBO readable")
	}
}

func TestArcusConcurrentPoolSafety(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("arcus-conc")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	withTestSymbolRegistry(t, map[string]uint16{"NVDA": 1003})
	arc := NewArcus(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://api.arcus.xyz/v1/ws",
		Symbols: map[string]string{"NVDA": "NVDA-USD"},
	}, matrix, nil)

	now := time.UnixMilli(1_794_712_727_000)
	payload := buildArcusBenchmarkPayload(20, 1_794_712_726_000_000)

	var wg sync.WaitGroup
	for g := 0; g < 8; g++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			localPub := make(map[uint16]arcusSymbolState)
			for i := 0; i < 100; i++ {
				localPub[1003] = arcusSymbolState{}
				if err := arc.handleMessage(payload, now, localPub); err != nil {
					t.Errorf("concurrent handleMessage error: %v", err)
					return
				}
			}
		}()
	}
	wg.Wait()
}

func TestArcusWebSocketReaderLoopEndToEnd(t *testing.T) {
	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("arcus-ws-e2e")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	depth, err := shm.NewDepthWriter(filepath.Join(tmp, "aleph-depth"), shm.NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	defer depth.Close()

	tsUs := time.Now().UnixMicro()
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		var sub map[string]any
		if wsjson.Read(r.Context(), c, &sub) != nil {
			return
		}
		_ = c.Write(r.Context(), websocket.MessageText, buildArcusBenchmarkPayload(10, tsUs))
		_ = c.Write(r.Context(), websocket.MessageText, []byte(fmt.Sprintf(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":%d,"bids":[["146.00","5.0"]],"asks":[["146.10","6.0"]]}}`, tsUs+100)))
		<-r.Context().Done()
	}))
	defer srv.Close()

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	withTestSymbolRegistry(t, map[string]uint16{"NVDA": 1003})
	arc := NewArcus(config.ExchangeConfig{
		Enabled: true,
		WSURL:   wsURL,
		Symbols: map[string]string{"NVDA": "NVDA-USD"},
	}, matrix, depth)

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() {
		done <- arc.connect(ctx, make(map[uint16]arcusSymbolState))
	}()

	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if snap, ok := matrix.ReadBBO(ExchangeArcus, 1003); ok && snap.BidPrice == 146.00 {
			d, dok := depth.ReadDepth(1003, ExchangeArcus)
			if !dok || d.Bids[1].Price != 0 || d.Asks[0].Price != 146.10 {
				t.Fatalf("unexpected end-to-end depth: dok=%v %+v", dok, d)
			}
			cancel()
			<-done
			if _, live := matrix.ReadBBO(ExchangeArcus, 1003); live {
				t.Fatal("expected BBO invalidated on disconnect")
			}
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("timed out waiting for Arcus WS BBO")
}

func BenchmarkArcusHandleMessage20Levels(b *testing.B) {
	tmp := b.TempDir()
	b.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("arcus-bench")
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
	arc := NewArcus(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://api.arcus.xyz/v1/ws",
		Symbols: map[string]string{"NVDA": "NVDA-USD"},
	}, matrix, depth)

	const tsUs = int64(1_794_712_726_850_123)
	payload := buildArcusBenchmarkPayload(20, tsUs)
	lastPub := map[uint16]arcusSymbolState{}
	now := time.UnixMilli(1_794_712_727_000)

	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		lastPub[1003] = arcusSymbolState{}
		if err := arc.handleMessage(payload, now, lastPub); err != nil {
			b.Fatal(err)
		}
	}
}

func newArcusBBOTestFeed(t *testing.T, name string) (*Arcus, *shm.Matrix, *shm.DepthWriter) {
	t.Helper()
	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix(name)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { matrix.Close() })
	depth, err := shm.NewDepthWriter(filepath.Join(tmp, "aleph-depth"), shm.NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { depth.Close() })
	withTestSymbolRegistry(t, map[string]uint16{"BTC": 1})
	arc := NewArcus(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://api.arcus.xyz/v1/ws",
		Symbols: map[string]string{"BTC": "BTC-USD"},
	}, matrix, depth)
	return arc, matrix, depth
}

func arcusBBOFrame(kind string, tsUs int64, seq uint64, bid, ask string) []byte {
	return []byte(fmt.Sprintf(`{"type":%q,"channel":"bbo","id":"BTC-USD","contents":{"bestBid":{"price":%q,"size":"0.08408347"},"bestAsk":{"price":%q,"size":"0.01058685"},"timestamp":%d,"lastSequenceId":980274961,"globalSequenceId":%d}}`, kind, bid, ask, tsUs, seq))
}

func arcusL2Frame(tsUs int64, seq uint64, bid, ask string) []byte {
	return []byte(fmt.Sprintf(`{"type":"channel_data","channel":"l2Orderbook","id":"BTC-USD","contents":{"timestamp":%d,"lastSequenceId":980274900,"globalSequenceId":%d,"bids":[[%q,"1.5"],["60000.0","2"]],"asks":[[%q,"1.25"],["61000.0","3"]]}}`, tsUs, seq, bid, ask))
}

func TestArcusParsesBBOChannel(t *testing.T) {
	arc, matrix, depth := newArcusBBOTestFeed(t, "arcus-bbo-parse")
	states := make(map[uint16]arcusSymbolState)
	now := time.UnixMicro(1_795_691_150_500_000)

	// Real public message shape from wss://api.arcus.xyz/v1/ws.
	raw := []byte(`{"type":"channel_data","channel":"bbo","id":"BTC-USD","contents":{"bestBid":{"price":"60415.1","size":"0.08408347"},"bestAsk":{"price":"60415.2","size":"0.01058685"},"timestamp":1795691150080124,"lastSequenceId":980274961,"globalSequenceId":16893834613}}`)
	if err := arc.handleMessage(raw, now, states); err != nil {
		t.Fatal(err)
	}
	bbo, ok := matrix.ReadBBO(ExchangeArcus, 1)
	if !ok || bbo.BidPrice != 60415.1 || bbo.BidSize != 0.08408347 || bbo.AskPrice != 60415.2 ||
		bbo.AskSize != 0.01058685 || bbo.TimestampNs != 1795691150080124*1_000 {
		t.Fatalf("unexpected bbo publication: ok=%v %+v", ok, bbo)
	}
	if st := states[1]; st.bboSeq != 16893834613 || st.bboTsUs != 1795691150080124 || st.depthSeq != 0 {
		t.Fatalf("unexpected watermark after bbo: %+v", st)
	}
	if _, ok := depth.ReadDepth(1, ExchangeArcus); ok {
		t.Fatal("bbo must not publish depth")
	}

	// A subscribed snapshot of the bbo channel is accepted too.
	if err := arc.handleMessage(arcusBBOFrame("subscribed", 1795691150090000, 16893834620, "60415.0", "60415.3"), now, states); err != nil {
		t.Fatal(err)
	}
	if bbo, ok := matrix.ReadBBO(ExchangeArcus, 1); !ok || bbo.BidPrice != 60415.0 {
		t.Fatalf("subscribed bbo snapshot not published: ok=%v %+v", ok, bbo)
	}

	// Unknown key order and extra fields decode identically; a decoding
	// allocation regression would show up in the benchmark.
	reordered := []byte(`{"contents":{"globalSequenceId":16893834630,"timestamp":1795691150095000,"bestAsk":{"size":"2","price":"60415.4","extra":[1,{"a":"b"}]},"bestBid":{"size":"1","price":"60415.1"}},"id":"BTC-USD","channel":"bbo","type":"channel_data"}`)
	if err := arc.handleMessage(reordered, now, states); err != nil {
		t.Fatal(err)
	}
	if bbo, ok := matrix.ReadBBO(ExchangeArcus, 1); !ok || bbo.BidPrice != 60415.1 || bbo.AskPrice != 60415.4 || bbo.AskSize != 2 {
		t.Fatalf("reordered bbo not published: ok=%v %+v", ok, bbo)
	}

	// Empty side invalidates without error and advances the watermark.
	empty := []byte(`{"type":"channel_data","channel":"bbo","id":"BTC-USD","contents":{"bestBid":null,"bestAsk":{"price":"60415.4","size":"1"},"timestamp":1795691150096000,"globalSequenceId":16893834640}}`)
	if err := arc.handleMessage(empty, now, states); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(ExchangeArcus, 1); ok {
		t.Fatal("empty bbo side did not invalidate the quote")
	}
	// An older l2 snapshot cannot resurrect the invalidated quote.
	if err := arc.handleMessage(arcusL2Frame(1795691150070000, 16893834500, "60415.0", "60415.5"), now, states); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(ExchangeArcus, 1); ok {
		t.Fatal("stale l2 snapshot resurrected an invalidated bbo")
	}
}

func TestArcusEmptyBBOAdvancesDepthWatermarkAgainstStaleL2(t *testing.T) {
	arc, matrix, depth := newArcusBBOTestFeed(t, "arcus-empty-bbo-depth-wm")
	states := make(map[uint16]arcusSymbolState)
	now := time.UnixMicro(1_795_691_151_000_000)

	if err := arc.handleMessage(arcusL2Frame(1795691150100000, 100, "60415.0", "60415.5"), now, states); err != nil {
		t.Fatal(err)
	}
	if _, ok := depth.ReadDepth(1, ExchangeArcus); !ok {
		t.Fatal("expected initial l2 depth publication")
	}

	empty := []byte(`{"type":"channel_data","channel":"bbo","id":"BTC-USD","contents":{"bestBid":null,"bestAsk":{"price":"60415.5","size":"1"},"timestamp":1795691150200000,"globalSequenceId":200}}`)
	if err := arc.handleMessage(empty, now, states); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(ExchangeArcus, 1); ok {
		t.Fatal("empty bbo side did not invalidate bbo")
	}
	if _, ok := depth.ReadDepth(1, ExchangeArcus); ok {
		t.Fatal("empty bbo side did not invalidate depth")
	}
	if st := states[1]; st.bboSeq != 200 || st.depthSeq != 200 || st.depthTsUs != 1795691150200000 {
		t.Fatalf("empty bbo did not advance depth watermark: %+v", st)
	}

	// An older delayed l2 frame (seq 150 between 100 and 200) must not resurrect either BBO or depth.
	if err := arc.handleMessage(arcusL2Frame(1795691150150000, 150, "60414.0", "60416.0"), now, states); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(ExchangeArcus, 1); ok {
		t.Fatal("stale l2 resurrected invalidated bbo")
	}
	if _, ok := depth.ReadDepth(1, ExchangeArcus); ok {
		t.Fatal("stale l2 resurrected invalidated depth after empty bbo")
	}

	// A strictly newer l2 frame restores both BBO and depth cleanly.
	if err := arc.handleMessage(arcusL2Frame(1795691150250000, 250, "60416.0", "60416.5"), now, states); err != nil {
		t.Fatal(err)
	}
	if bbo, ok := matrix.ReadBBO(ExchangeArcus, 1); !ok || bbo.BidPrice != 60416.0 {
		t.Fatalf("newer l2 did not restore bbo: ok=%v %+v", ok, bbo)
	}
	if d, ok := depth.ReadDepth(1, ExchangeArcus); !ok || d.Bids[0].Price != 60416.0 {
		t.Fatalf("newer l2 did not restore depth: ok=%v %+v", ok, d)
	}
}

func TestArcusSequenceGuardKeepsFresherBBO(t *testing.T) {
	arc, matrix, depth := newArcusBBOTestFeed(t, "arcus-bbo-seq")
	states := make(map[uint16]arcusSymbolState)
	now := time.UnixMicro(1_795_691_151_000_000)

	if err := arc.handleMessage(arcusBBOFrame("channel_data", 1795691150080124, 16893834613, "60415.1", "60415.2"), now, states); err != nil {
		t.Fatal(err)
	}
	// The l2 snapshot is older by sequence, even with a later timestamp
	// (snapshot emission time). Its top of book must not overwrite the bbo,
	// but its depth is still published.
	if err := arc.handleMessage(arcusL2Frame(1795691150100000, 16893834600, "60410.0", "60420.0"), now, states); err != nil {
		t.Fatal(err)
	}
	bbo, ok := matrix.ReadBBO(ExchangeArcus, 1)
	if !ok || bbo.BidPrice != 60415.1 || bbo.AskPrice != 60415.2 {
		t.Fatalf("stale l2 snapshot overwrote fresher bbo: ok=%v %+v", ok, bbo)
	}
	d, ok := depth.ReadDepth(1, ExchangeArcus)
	if !ok || d.Bids[0].Price != 60410.0 || d.Asks[1].Price != 61000.0 {
		t.Fatalf("l2 depth not published alongside guarded bbo: ok=%v %+v", ok, d)
	}

	// Equal sequence is not strictly newer.
	if err := arc.handleMessage(arcusL2Frame(1795691150110000, 16893834613, "60411.0", "60421.0"), now, states); err != nil {
		t.Fatal(err)
	}
	if bbo, _ := matrix.ReadBBO(ExchangeArcus, 1); bbo.BidPrice != 60415.1 {
		t.Fatalf("equal-sequence l2 overwrote bbo: %+v", bbo)
	}

	// A replayed older bbo is ignored.
	if err := arc.handleMessage(arcusBBOFrame("channel_data", 1795691150070000, 16893834500, "60400.0", "60401.0"), now, states); err != nil {
		t.Fatal(err)
	}
	if bbo, _ := matrix.ReadBBO(ExchangeArcus, 1); bbo.BidPrice != 60415.1 {
		t.Fatalf("older bbo overwrote newer bbo: %+v", bbo)
	}

	// A newer l2 snapshot publishes both top of book and depth.
	if err := arc.handleMessage(arcusL2Frame(1795691150200000, 16893834700, "60412.0", "60412.5"), now, states); err != nil {
		t.Fatal(err)
	}
	if bbo, ok := matrix.ReadBBO(ExchangeArcus, 1); !ok || bbo.BidPrice != 60412.0 || bbo.AskPrice != 60412.5 || bbo.BidSize != 1.5 {
		t.Fatalf("newer l2 snapshot did not publish top of book: ok=%v %+v", ok, bbo)
	}
	if d, _ := depth.ReadDepth(1, ExchangeArcus); d.Bids[0].Price != 60412.0 {
		t.Fatalf("newer l2 snapshot did not publish depth: %+v", d)
	}
	if st := states[1]; st.bboSeq != 16893834700 || st.depthSeq != 16893834700 {
		t.Fatalf("unexpected watermarks: %+v", st)
	}
}

func TestArcusRejectsCrossedAndMalformedBBO(t *testing.T) {
	cases := map[string][]byte{
		"crossed": arcusBBOFrame("channel_data", 1795691150090000, 16893834620, "60415.3", "60415.2"),
		"locked":  arcusBBOFrame("channel_data", 1795691150090000, 16893834620, "60415.2", "60415.2"),
		"bad_px":  arcusBBOFrame("channel_data", 1795691150090000, 16893834620, "abc", "60415.2"),
		"neg_sz":  []byte(`{"type":"channel_data","channel":"bbo","id":"BTC-USD","contents":{"bestBid":{"price":"60415.1","size":"-1"},"bestAsk":{"price":"60415.2","size":"1"},"timestamp":1795691150090000,"globalSequenceId":16893834620}}`),
	}
	for name, raw := range cases {
		t.Run(name, func(t *testing.T) {
			arc, matrix, _ := newArcusBBOTestFeed(t, "arcus-bbo-bad-"+name)
			states := make(map[uint16]arcusSymbolState)
			now := time.UnixMicro(1_795_691_151_000_000)
			if err := arc.handleMessage(arcusBBOFrame("channel_data", 1795691150080124, 16893834613, "60415.1", "60415.2"), now, states); err != nil {
				t.Fatal(err)
			}
			if err := arc.handleMessage(raw, now, states); err == nil {
				t.Fatal("expected invalid bbo to be rejected with an error")
			}
			if _, ok := matrix.ReadBBO(ExchangeArcus, 1); ok {
				t.Fatal("invalid bbo left the previous quote readable")
			}
		})
	}
}

func TestArcusSubscribeRequestsIncludeBBOAndL2(t *testing.T) {
	got := arcusSubscribeRequests([]string{"BTC-USD", "ETH-USD"})
	want := []string{
		`{"type":"subscribe","channel":"l2Orderbook","id":"BTC-USD","nLevels":20}`,
		`{"type":"subscribe","channel":"bbo","id":"BTC-USD"}`,
		`{"type":"subscribe","channel":"l2Orderbook","id":"ETH-USD","nLevels":20}`,
		`{"type":"subscribe","channel":"bbo","id":"ETH-USD"}`,
	}
	if len(got) != len(want) {
		t.Fatalf("got %d requests, want %d", len(got), len(want))
	}
	for i := range want {
		b, err := json.Marshal(got[i])
		if err != nil {
			t.Fatal(err)
		}
		if string(b) != want[i] {
			t.Fatalf("request %d: got %s want %s", i, b, want[i])
		}
	}
}

func TestArcusWebSocketSubscribesAndPublishesBBO(t *testing.T) {
	arc, matrix, _ := newArcusBBOTestFeed(t, "arcus-bbo-ws")
	tsUs := time.Now().UnixMicro()
	subs := make(chan []string, 1)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		var channels []string
		for range 2 {
			var sub map[string]any
			if wsjson.Read(r.Context(), c, &sub) != nil {
				return
			}
			channels = append(channels, fmt.Sprint(sub["channel"], ":", sub["id"]))
		}
		subs <- channels
		_ = c.Write(r.Context(), websocket.MessageText, arcusL2Frame(tsUs, 100, "60410.0", "60420.0"))
		_ = c.Write(r.Context(), websocket.MessageText, arcusBBOFrame("channel_data", tsUs+50, 102, "60415.1", "60415.2"))
		// Newer depth (seq 101 > 100) but older top of book (101 < 102).
		_ = c.Write(r.Context(), websocket.MessageText, arcusL2Frame(tsUs+100, 101, "60409.0", "60421.0"))
		<-r.Context().Done()
	}))
	defer srv.Close()
	arc.cfg.WSURL = "ws" + strings.TrimPrefix(srv.URL, "http")

	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() { done <- arc.connect(ctx, make(map[uint16]arcusSymbolState)) }()
	// Stop the reader before the SHM mappings are closed by earlier cleanups.
	var stopOnce sync.Once
	stop := func() { stopOnce.Do(func() { cancel(); <-done }) }
	t.Cleanup(stop)

	select {
	case channels := <-subs:
		if strings.Join(channels, ",") != "l2Orderbook:BTC-USD,bbo:BTC-USD" {
			t.Fatalf("unexpected subscriptions: %v", channels)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for subscriptions")
	}
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if d, ok := arc.depthWriter.ReadDepth(1, ExchangeArcus); ok && d.Bids[0].Price == 60409.0 {
			bbo, ok := matrix.ReadBBO(ExchangeArcus, 1)
			if !ok || bbo.BidPrice != 60415.1 {
				t.Fatalf("stale l2 overwrote bbo over the wire: ok=%v %+v", ok, bbo)
			}
			stop()
			if _, live := matrix.ReadBBO(ExchangeArcus, 1); live {
				t.Fatal("expected BBO invalidated on disconnect")
			}
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	t.Fatal("timed out waiting for Arcus WS publications")
}

func BenchmarkArcusHandleMessageBBO(b *testing.B) {
	tmp := b.TempDir()
	b.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("arcus-bbo-bench")
	if err != nil {
		b.Fatal(err)
	}
	defer matrix.Close()
	withTestSymbolRegistry(b, map[string]uint16{"BTC": 1})
	arc := NewArcus(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://api.arcus.xyz/v1/ws",
		Symbols: map[string]string{"BTC": "BTC-USD"},
	}, matrix, nil)
	payload := arcusBBOFrame("channel_data", 1795691150080124, 16893834613, "60415.1", "60415.2")
	states := map[uint16]arcusSymbolState{}
	now := time.UnixMicro(1_795_691_151_000_000)
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		states[1] = arcusSymbolState{}
		if err := arc.handleMessage(payload, now, states); err != nil {
			b.Fatal(err)
		}
	}
}

func TestArcusHardenedValidationTableDriven(t *testing.T) {
	const (
		baseTs  int64  = 1_795_691_150_080_124
		baseSeq uint64 = 16_893_834_613
	)
	now := time.UnixMicro(baseTs + 500_000)

	type tc struct {
		name         string
		payload      []byte
		wantErr      bool
		wantBBOValid bool
	}

	cases := []tc{
		{
			name:         "malformed_json_ignored_preserves_valid_bbo",
			payload:      []byte(`{"type":"channel_data","channel":"bbo","id":"BTC-USD","contents":`),
			wantErr:      false,
			wantBBOValid: true,
		},
		{
			name:         "nan_bid_price_invalidates_and_errors",
			payload:      arcusBBOFrame("channel_data", baseTs+1000, baseSeq+1, "NaN", "60415.2"),
			wantErr:      true,
			wantBBOValid: false,
		},
		{
			name:         "inf_ask_price_invalidates_and_errors",
			payload:      arcusBBOFrame("channel_data", baseTs+1000, baseSeq+1, "60415.1", "Inf"),
			wantErr:      true,
			wantBBOValid: false,
		},
		{
			name:         "underscore_float_rejected_and_errors",
			payload:      arcusBBOFrame("channel_data", baseTs+1000, baseSeq+1, "60_415.1", "60415.2"),
			wantErr:      true,
			wantBBOValid: false,
		},
		{
			name:         "hex_float_rejected_and_errors",
			payload:      arcusBBOFrame("channel_data", baseTs+1000, baseSeq+1, "0x1p15", "60415.2"),
			wantErr:      true,
			wantBBOValid: false,
		},
		{
			name:         "zero_bid_price_invalidates_and_errors",
			payload:      arcusBBOFrame("channel_data", baseTs+1000, baseSeq+1, "0", "60415.2"),
			wantErr:      true,
			wantBBOValid: false,
		},
		{
			name:         "negative_bid_price_invalidates_and_errors",
			payload:      arcusBBOFrame("channel_data", baseTs+1000, baseSeq+1, "-60415.1", "60415.2"),
			wantErr:      true,
			wantBBOValid: false,
		},
		{
			name:         "zero_ask_size_invalidates_cleanly",
			payload:      []byte(fmt.Sprintf(`{"type":"channel_data","channel":"bbo","id":"BTC-USD","contents":{"bestBid":{"price":"60415.1","size":"1.0"},"bestAsk":{"price":"60415.2","size":"0"},"timestamp":%d,"globalSequenceId":%d}}`, baseTs+1000, baseSeq+1)),
			wantErr:      false,
			wantBBOValid: false,
		},
		{
			name:         "crossed_bbo_invalidates_and_errors",
			payload:      arcusBBOFrame("channel_data", baseTs+1000, baseSeq+1, "60415.3", "60415.2"),
			wantErr:      true,
			wantBBOValid: false,
		},
		{
			name:         "locked_bbo_invalidates_and_errors",
			payload:      arcusBBOFrame("channel_data", baseTs+1000, baseSeq+1, "60415.2", "60415.2"),
			wantErr:      true,
			wantBBOValid: false,
		},
		{
			name:         "regressed_sequence_ignored_preserves_valid_bbo",
			payload:      arcusBBOFrame("channel_data", baseTs+1000, baseSeq-1, "60400.0", "60401.0"),
			wantErr:      false,
			wantBBOValid: true,
		},
		{
			name:         "missing_sequence_cannot_bypass_seq_watermark",
			payload:      []byte(fmt.Sprintf(`{"type":"channel_data","channel":"bbo","id":"BTC-USD","contents":{"bestBid":{"price":"60400.0","size":"1.0"},"bestAsk":{"price":"60401.0","size":"1.0"},"timestamp":%d}}`, baseTs+1000)),
			wantErr:      false,
			wantBBOValid: true,
		},
		{
			name:         "regressed_timestamp_with_newer_seq_ignored",
			payload:      arcusBBOFrame("channel_data", baseTs-1, baseSeq+1, "60400.0", "60401.0"),
			wantErr:      false,
			wantBBOValid: true,
		},
		{
			name:         "millisecond_epoch_rejected_preserves_valid_bbo",
			payload:      arcusBBOFrame("channel_data", 1_795_691_150_080, baseSeq+1, "60400.0", "60401.0"),
			wantErr:      false,
			wantBBOValid: true,
		},
		{
			name:         "future_timestamp_errors",
			payload:      arcusBBOFrame("channel_data", now.Add(5*time.Second).UnixMicro(), baseSeq+1, "60415.1", "60415.2"),
			wantErr:      true,
			wantBBOValid: true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			arc, matrix, _ := newArcusBBOTestFeed(t, "arcus-hard-"+tc.name)
			states := make(map[uint16]arcusSymbolState)
			if err := arc.handleMessage(arcusBBOFrame("channel_data", baseTs, baseSeq, "60415.1", "60415.2"), now, states); err != nil {
				t.Fatal(err)
			}
			err := arc.handleMessage(tc.payload, now, states)
			if (err != nil) != tc.wantErr {
				t.Fatalf("err=%v wantErr=%v", err, tc.wantErr)
			}
			bbo, ok := matrix.ReadBBO(ExchangeArcus, 1)
			if ok != tc.wantBBOValid {
				t.Fatalf("bbo readable=%v want=%v (%+v)", ok, tc.wantBBOValid, bbo)
			}
			if tc.wantBBOValid && bbo.BidPrice != 60415.1 {
				t.Fatalf("valid BBO mutated by rejected frame: %+v", bbo)
			}
		})
	}
}

func TestArcusConcurrentBBOAndL2Race(t *testing.T) {
	arc, _, _ := newArcusBBOTestFeed(t, "arcus-bbo-l2-race")
	now := time.UnixMicro(1_795_691_151_000_000)
	bboMsg := arcusBBOFrame("channel_data", 1_795_691_150_080_124, 100, "60415.1", "60415.2")
	l2Msg := arcusL2Frame(1_795_691_150_090_000, 101, "60415.0", "60415.3")

	var wg sync.WaitGroup
	for g := 0; g < 8; g++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			states := make(map[uint16]arcusSymbolState)
			for i := 0; i < 100; i++ {
				states[1] = arcusSymbolState{}
				if err := arc.handleMessage(bboMsg, now, states); err != nil {
					t.Errorf("concurrent BBO error: %v", err)
					return
				}
				if err := arc.handleMessage(l2Msg, now, states); err != nil {
					t.Errorf("concurrent L2 error: %v", err)
					return
				}
			}
		}()
	}
	wg.Wait()
}

func TestArcusSubscribeRequestsWithOptionsAndThrottleMsSerialization(t *testing.T) {
	// Zero throttle preserves default l2Orderbook + bbo and omits throttleMs.
	reqs, err := arcusSubscribeRequestsWithOptions([]string{"BTC-USD"}, 0, false)
	if err != nil {
		t.Fatalf("unexpected error for throttleMs=0: %v", err)
	}
	if len(reqs) != 2 {
		t.Fatalf("got %d requests, want 2", len(reqs))
	}
	for i, req := range reqs {
		b, err := json.Marshal(req)
		if err != nil {
			t.Fatal(err)
		}
		if strings.Contains(string(b), "throttleMs") {
			t.Fatalf("req %d unexpectedly serialized throttleMs when 0: %s", i, b)
		}
	}

	// Discrete valid throttleMs values attach ONLY to bbo, NEVER to l2Orderbook.
	for _, ms := range []int{100, 250, 500, 1000, 2000} {
		reqs, err := arcusSubscribeRequestsWithOptions([]string{"BTC-USD", "ETH-USD"}, ms, false)
		if err != nil {
			t.Fatalf("valid throttleMs=%d failed: %v", ms, err)
		}
		if len(reqs) != 4 {
			t.Fatalf("throttleMs=%d got %d requests, want 4", ms, len(reqs))
		}
		for _, req := range reqs {
			b, err := json.Marshal(req)
			if err != nil {
				t.Fatal(err)
			}
			s := string(b)
			switch req.Channel {
			case "l2Orderbook":
				if strings.Contains(s, "throttleMs") {
					t.Fatalf("l2Orderbook MUST NOT serialize throttleMs: %s", s)
				}
			case "bbo":
				wantField := fmt.Sprintf(`"throttleMs":%d`, ms)
				if !strings.Contains(s, wantField) {
					t.Fatalf("bbo missing %s: %s", wantField, s)
				}
			default:
				t.Fatalf("unexpected channel: %s", s)
			}
		}
	}

	// disableL2Depth=true omits l2Orderbook and keeps bbo throttleMs.
	bboOnly, err := arcusSubscribeRequestsWithOptions([]string{"BTC-USD"}, 500, true)
	if err != nil {
		t.Fatalf("disableL2Depth failed: %v", err)
	}
	if len(bboOnly) != 1 {
		t.Fatalf("got %d requests, want 1", len(bboOnly))
	}
	b, err := json.Marshal(bboOnly[0])
	if err != nil {
		t.Fatal(err)
	}
	if string(b) != `{"type":"subscribe","channel":"bbo","id":"BTC-USD","throttleMs":500}` {
		t.Fatalf("unexpected bbo-only subscription JSON: %s", b)
	}

	// Invalid throttleMs values are rejected cleanly.
	for _, bad := range []int{-1, 50, 150, 300, 750, 1500, 3000} {
		if _, err := arcusSubscribeRequestsWithOptions([]string{"BTC-USD"}, bad, false); err == nil {
			t.Fatalf("expected error for invalid throttleMs=%d", bad)
		}
	}
}

func TestArcusFeederRingIsolatesSlowDownstreamAndValidatesThrottleMs(t *testing.T) {
	t.Run("validates_throttle_ms_and_subscription_wire_format", func(t *testing.T) {
		arcBad, _, _ := newArcusBBOTestFeed(t, "arcus-ring-bad-throttle")
		arcBad.cfg.ArcusThrottleMs = 300
		if err := arcBad.connect(context.Background(), make(map[uint16]arcusSymbolState)); err == nil {
			t.Fatal("expected connect to reject invalid ArcusThrottleMs=300")
		}
		if err := arcBad.Run(context.Background()); err == nil {
			t.Fatal("expected Run to reject invalid ArcusThrottleMs=300")
		}

		// Verify wire subscriptions with ArcusThrottleMs=250 and ArcusDisableL2Depth=false/true.
		for _, disableL2 := range []bool{false, true} {
			arc, _, _ := newArcusBBOTestFeed(t, fmt.Sprintf("arcus-wire-sub-%v", disableL2))
			arc.cfg.ArcusThrottleMs = 250
			arc.cfg.ArcusDisableL2Depth = disableL2

			wantSubs := 2
			if disableL2 {
				wantSubs = 1
			}
			gotSubs := make(chan []map[string]any, 1)
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				c, err := websocket.Accept(w, r, nil)
				if err != nil {
					return
				}
				defer c.CloseNow()
				var received []map[string]any
				for range wantSubs {
					var sub map[string]any
					if wsjson.Read(r.Context(), c, &sub) != nil {
						return
					}
					received = append(received, sub)
				}
				gotSubs <- received
				<-r.Context().Done()
			}))
			defer srv.Close()
			arc.cfg.WSURL = "ws" + strings.TrimPrefix(srv.URL, "http")

			ctx, cancel := context.WithCancel(context.Background())
			done := make(chan error, 1)
			go func() {
				done <- arc.connect(ctx, make(map[uint16]arcusSymbolState))
			}()

			select {
			case subs := <-gotSubs:
				if len(subs) != wantSubs {
					t.Fatalf("disableL2=%v: got %d subs, want %d", disableL2, len(subs), wantSubs)
				}
				for _, sub := range subs {
					ch, _ := sub["channel"].(string)
					_, hasThrottle := sub["throttleMs"]
					if ch == "l2Orderbook" && hasThrottle {
						t.Fatalf("l2Orderbook wire subscription must not include throttleMs: %+v", sub)
					}
					if ch == "bbo" && sub["throttleMs"] != float64(250) {
						t.Fatalf("bbo wire subscription throttleMs=%v, want 250", sub["throttleMs"])
					}
				}
			case <-time.After(2 * time.Second):
				cancel()
				<-done
				t.Fatalf("timed out waiting for wire subscriptions (disableL2=%v)", disableL2)
			}
			cancel()
			<-done
		}
	})

	t.Run("isolates_transient_slow_downstream_within_ring", func(t *testing.T) {
		arc, matrix, _ := newArcusBBOTestFeed(t, "arcus-ring-slow-ok")
		releaseConsumer := make(chan struct{})
		var releaseOnce sync.Once
		release := func() { releaseOnce.Do(func() { close(releaseConsumer) }) }
		consumerEntered := make(chan struct{}, 1)
		arc.onFrameConsume = func(ctx context.Context) {
			select {
			case consumerEntered <- struct{}{}:
			default:
			}
			select {
			case <-releaseConsumer:
			case <-ctx.Done():
			}
		}

		const numFrames = 64
		serverSentAll := make(chan struct{})
		tsBase := time.Now().UnixMicro()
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
			for i := 1; i <= numFrames; i++ {
				bid := fmt.Sprintf("60400.%d", i)
				ask := fmt.Sprintf("60500.%d", i)
				if err := c.Write(r.Context(), websocket.MessageText, arcusBBOFrame("channel_data", tsBase+int64(i), uint64(i), bid, ask)); err != nil {
					return
				}
			}
			close(serverSentAll)
			<-r.Context().Done()
		}))
		defer srv.Close()
		arc.cfg.WSURL = "ws" + strings.TrimPrefix(srv.URL, "http")

		ctx, cancel := context.WithCancel(context.Background())
		done := make(chan error, 1)
		go func() {
			done <- arc.connect(ctx, make(map[uint16]arcusSymbolState))
		}()
		var stopOnce sync.Once
		stop := func() { stopOnce.Do(func() { release(); cancel(); <-done }) }
		t.Cleanup(stop)

		select {
		case <-consumerEntered:
		case <-time.After(2 * time.Second):
			t.Fatal("consumer never received first frame")
		}
		select {
		case <-serverSentAll:
		case <-time.After(2 * time.Second):
			t.Fatal("server stalled while consumer paused (reader not decoupled)")
		}

		// Release downstream consumer and verify all queued frames drain cleanly.
		release()
		deadline := time.Now().Add(2 * time.Second)
		for time.Now().Before(deadline) {
			if bbo, ok := matrix.ReadBBO(ExchangeArcus, 1); ok && bbo.BidPrice == 60400.64 {
				if arc.FramesDropped() != 0 || arc.RingOverflows() != 0 {
					t.Fatalf("unexpected drops during bounded slowdown: dropped=%d overflows=%d", arc.FramesDropped(), arc.RingOverflows())
				}
				if arc.FramesEnqueued() != numFrames {
					t.Fatalf("FramesEnqueued=%d, want %d", arc.FramesEnqueued(), numFrames)
				}
				stop()
				return
			}
			time.Sleep(5 * time.Millisecond)
		}
		t.Fatal("timed out waiting for buffered frames to publish after consumer resumed")
	})

	t.Run("absorbs_rth_open_burst_above_legacy_1024_capacity", func(t *testing.T) {
		arc, matrix, _ := newArcusBBOTestFeed(t, "arcus-ring-rth-burst")
		if got := arc.frameRingCapacity(); got < 8192 {
			t.Fatalf("default frameRingCapacity=%d, want >= 8192", got)
		}
		releaseConsumer := make(chan struct{})
		var releaseOnce sync.Once
		release := func() { releaseOnce.Do(func() { close(releaseConsumer) }) }
		consumerEntered := make(chan struct{}, 1)
		arc.onFrameConsume = func(ctx context.Context) {
			select {
			case consumerEntered <- struct{}{}:
			default:
			}
			select {
			case <-releaseConsumer:
			case <-ctx.Done():
			}
		}

		const burstFrames = 2048
		serverSentAll := make(chan struct{})
		tsBase := time.Now().UnixMicro()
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
			for i := 1; i <= burstFrames; i++ {
				bid := fmt.Sprintf("60400.%04d", i)
				ask := fmt.Sprintf("60500.%04d", i)
				if err := c.Write(r.Context(), websocket.MessageText, arcusBBOFrame("channel_data", tsBase+int64(i), uint64(i), bid, ask)); err != nil {
					return
				}
			}
			close(serverSentAll)
			<-r.Context().Done()
		}))
		defer srv.Close()
		arc.cfg.WSURL = "ws" + strings.TrimPrefix(srv.URL, "http")

		ctx, cancel := context.WithCancel(context.Background())
		done := make(chan error, 1)
		go func() {
			done <- arc.connect(ctx, make(map[uint16]arcusSymbolState))
		}()
		var stopOnce sync.Once
		stop := func() { stopOnce.Do(func() { release(); cancel(); <-done }) }
		t.Cleanup(stop)

		select {
		case <-consumerEntered:
		case <-time.After(2 * time.Second):
			t.Fatal("consumer never received first frame")
		}
		select {
		case <-serverSentAll:
		case <-time.After(5 * time.Second):
			t.Fatal("server stalled during 2048-frame RTH burst")
		}

		release()
		deadline := time.Now().Add(5 * time.Second)
		for time.Now().Before(deadline) {
			if bbo, ok := matrix.ReadBBO(ExchangeArcus, 1); ok && bbo.BidPrice == 60400.2048 {
				if arc.FramesDropped() != 0 || arc.RingOverflows() != 0 {
					t.Fatalf("unexpected drops during 2048-frame burst: dropped=%d overflows=%d", arc.FramesDropped(), arc.RingOverflows())
				}
				if arc.FramesEnqueued() != burstFrames {
					t.Fatalf("FramesEnqueued=%d, want %d", arc.FramesEnqueued(), burstFrames)
				}
				stop()
				return
			}
			time.Sleep(5 * time.Millisecond)
		}
		t.Fatal("timed out waiting for 2048-frame burst to publish")
	})

	t.Run("overflow_drops_records_metrics_and_disconnects_cleanly", func(t *testing.T) {
		arc, matrix, _ := newArcusBBOTestFeed(t, "arcus-ring-overflow")
		const testCap = 64
		arc.ringCapacity = testCap
		// Seed SHM with an initial valid quote to verify overflow invalidates SHM on exit.
		now := time.Now()
		initStates := make(map[uint16]arcusSymbolState)
		if err := arc.handleMessage(arcusBBOFrame("channel_data", now.UnixMicro(), 1, "60415.1", "60415.2"), now, initStates); err != nil {
			t.Fatal(err)
		}

		// Stall the consumer until connCtx is canceled by overflow.
		arc.onFrameConsume = func(ctx context.Context) {
			<-ctx.Done()
		}

		tsBase := now.UnixMicro()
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
			// Send well over testCap+1 frames; reader must overflow and disconnect
			// without blocking TCP.
			for i := 1; i <= testCap+128; i++ {
				if err := c.Write(r.Context(), websocket.MessageText, arcusBBOFrame("channel_data", tsBase+int64(i), uint64(i), "60415.1", "60415.2")); err != nil {
					return
				}
			}
			<-r.Context().Done()
		}))
		defer srv.Close()
		arc.cfg.WSURL = "ws" + strings.TrimPrefix(srv.URL, "http")

		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		err := arc.connect(ctx, make(map[uint16]arcusSymbolState))
		if !errors.Is(err, errArcusFrameRingOverflow) {
			t.Fatalf("expected errArcusFrameRingOverflow, got %v", err)
		}
		if arc.FramesDropped() == 0 || arc.RingOverflows() == 0 {
			t.Fatalf("expected non-zero overflow metrics, got dropped=%d overflows=%d", arc.FramesDropped(), arc.RingOverflows())
		}
		if arc.FramesEnqueued() < testCap || arc.FramesEnqueued() > testCap+1 {
			t.Fatalf("FramesEnqueued=%d, want %d..%d", arc.FramesEnqueued(), testCap, testCap+1)
		}
		if _, live := matrix.ReadBBO(ExchangeArcus, 1); live {
			t.Fatal("expected SHM BBO invalidated after ring overflow disconnect")
		}
	})
}

func TestArcusStampsSocketReceiptNsBeforeRingQueueAndConsumerDelay(t *testing.T) {
	arc, matrix, _ := newArcusBBOTestFeed(t, "arcus-receipt-ns")
	states := make(map[uint16]arcusSymbolState)

	// 1. Direct unit check: both BBO and L2 paths propagate exact nanosecond receipt timestamps.
	bboRecv := time.Unix(1_795_691_151, 123_456_789)
	if err := arc.handleMessage(arcusBBOFrame("channel_data", bboRecv.UnixMicro()-500, 100, "60415.1", "60415.2"), bboRecv, states); err != nil {
		t.Fatal(err)
	}
	bbo, ok := matrix.ReadBBO(ExchangeArcus, 1)
	if !ok || bbo.FeederReceiptNs != uint64(bboRecv.UnixNano()) {
		t.Fatalf("BBO FeederReceiptNs=%d want=%d (ok=%v)", bbo.FeederReceiptNs, bboRecv.UnixNano(), ok)
	}

	l2Recv := time.Unix(1_795_691_151, 987_654_321)
	if err := arc.handleMessage(arcusL2Frame(l2Recv.UnixMicro()-500, 101, "60415.0", "60415.3"), l2Recv, states); err != nil {
		t.Fatal(err)
	}
	bbo, ok = matrix.ReadBBO(ExchangeArcus, 1)
	if !ok || bbo.FeederReceiptNs != uint64(l2Recv.UnixNano()) {
		t.Fatalf("L2 FeederReceiptNs=%d want=%d (ok=%v)", bbo.FeederReceiptNs, l2Recv.UnixNano(), ok)
	}

	// 2. End-to-end WS check: a consumer stall must not delay FeederReceiptNs past socket read.
	arcWS, matrixWS, _ := newArcusBBOTestFeed(t, "arcus-receipt-ws")
	var afterStallNs sync.Mutex
	var consumerResumeNs int64
	arcWS.onFrameConsume = func(ctx context.Context) {
		select {
		case <-ctx.Done():
			return
		case <-time.After(60 * time.Millisecond):
		}
		afterStallNs.Lock()
		if consumerResumeNs == 0 {
			consumerResumeNs = time.Now().UnixNano()
		}
		afterStallNs.Unlock()
	}

	tsUs := time.Now().UnixMicro()
	var sentAtNs int64
	var sentMu sync.Mutex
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
		sentMu.Lock()
		sentAtNs = time.Now().UnixNano()
		sentMu.Unlock()
		_ = c.Write(r.Context(), websocket.MessageText, arcusBBOFrame("channel_data", tsUs, 200, "60500.1", "60500.2"))
		<-r.Context().Done()
	}))
	defer srv.Close()
	arcWS.cfg.WSURL = "ws" + strings.TrimPrefix(srv.URL, "http")

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	done := make(chan error, 1)
	go func() {
		done <- arcWS.connect(ctx, make(map[uint16]arcusSymbolState))
	}()

	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if snap, ok := matrixWS.ReadBBO(ExchangeArcus, 1); ok && snap.BidPrice == 60500.1 {
			sentMu.Lock()
			lo := uint64(sentAtNs)
			sentMu.Unlock()
			afterStallNs.Lock()
			hi := uint64(consumerResumeNs)
			afterStallNs.Unlock()
			if snap.FeederReceiptNs < lo || snap.FeederReceiptNs >= hi {
				t.Fatalf("expected socket-read FeederReceiptNs in [%d, %d), got %d", lo, hi, snap.FeederReceiptNs)
			}
			cancel()
			<-done
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatal("timed out waiting for Arcus WS BBO receipt timestamp")
}

func TestArcusReconnectRestoresEqualTimestampSnapshotWithoutResurrectingClearedQuote(t *testing.T) {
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

	withTestSymbolRegistry(t, map[string]uint16{"BTC": 1001})
	arc := NewArcus(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "ws://unused",
		Symbols: map[string]string{"BTC": "BTC-USD"},
	}, matrix, depth)
	symID := arc.symMap["BTC-USD"]

	now := time.Now()
	tsUs := now.UnixMicro()
	states := make(map[uint16]arcusSymbolState)

	// 1. Live snapshot published at T0.
	if err := arc.handleMessage(arcusL2Frame(tsUs, 100, "60410.0", "60420.0"), now, states); err != nil {
		t.Fatal(err)
	}
	if snap, ok := matrix.ReadBBO(ExchangeArcus, symID); !ok || snap.BidPrice != 60410.0 {
		t.Fatalf("expected live BBO 60410.0, got ok=%v snap=%+v", ok, snap)
	}
	// Duplicate T0 while still live (seq <= 100) must be dropped.
	if err := arc.handleMessage(arcusL2Frame(tsUs, 100, "60415.0", "60420.0"), now, states); err != nil {
		t.Fatal(err)
	}
	if snap, _ := matrix.ReadBBO(ExchangeArcus, symID); snap.BidPrice != 60410.0 {
		t.Fatalf("live duplicate T0 must not overwrite BBO, got %v", snap.BidPrice)
	}

	// 2. Simulate disconnect invalidation + reconnect reset.
	arc.invalidateAll()
	for id, st := range states {
		st.bboSeq, st.depthSeq = 0, 0
		if st.bboLive {
			st.bboAllowEqual, st.bboLive = true, false
		}
		if st.depthLive {
			st.depthAllowEqual, st.depthLive = true, false
		}
		states[id] = st
	}
	if _, ok := matrix.ReadBBO(ExchangeArcus, symID); ok {
		t.Fatal("expected invalidated BBO after disconnect")
	}

	// Quiet market replays exact same timestamp T0 on reconnect -> MUST restore SHM!
	if err := arc.handleMessage(arcusL2Frame(tsUs, 1, "60410.0", "60420.0"), now, states); err != nil {
		t.Fatal(err)
	}
	if snap, ok := matrix.ReadBBO(ExchangeArcus, symID); !ok || snap.BidPrice != 60410.0 {
		t.Fatalf("reconnect equal-timestamp snapshot must restore BBO, got ok=%v snap=%+v", ok, snap)
	}

	// 3. Explicit empty side invalidation at T1 followed by reconnect must NOT resurrect T1.
	ts1 := tsUs + 1000
	emptyBBO := []byte(fmt.Sprintf(`{"type":"channel_data","channel":"bbo","id":"BTC-USD","contents":{"timestamp":%d,"globalSequenceId":2,"bestBid":null,"bestAsk":null}}`, ts1))
	if err := arc.handleMessage(emptyBBO, now, states); err != nil {
		t.Fatal(err)
	}
	arc.invalidateAll()
	for id, st := range states {
		st.bboSeq, st.depthSeq = 0, 0
		if st.bboLive {
			st.bboAllowEqual, st.bboLive = true, false
		}
		if st.depthLive {
			st.depthAllowEqual, st.depthLive = true, false
		}
		states[id] = st
	}
	if err := arc.handleMessage(arcusL2Frame(ts1, 1, "60410.0", "60420.0"), now, states); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(ExchangeArcus, symID); ok {
		t.Fatal("reconnect at T1 must NOT resurrect a quote cleared by empty side at T1")
	}
}

func TestArcusRingByteBudgetAndQueueAgeDisconnectAndInvalidateSHM(t *testing.T) {
	t.Run("byte_budget_overflow_disconnects_and_invalidates_shm", func(t *testing.T) {
		arc, matrix, _ := newArcusBBOTestFeed(t, "arcus-byte-budget")
		arc.ringCapacity = 1024
		arc.ringMaxBytes = 512 // Far below frame cap so cumulative byte guard triggers first.
		blockConsumer := make(chan struct{})
		defer close(blockConsumer)
		var blockedOnce atomic.Bool
		arc.onFrameConsume = func(ctx context.Context) {
			if blockedOnce.CompareAndSwap(false, true) {
				select {
				case <-blockConsumer:
				case <-ctx.Done():
				}
			}
		}
		tsUs := time.Now().UnixMicro()
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			c, err := websocket.Accept(w, r, nil)
			if err != nil {
				return
			}
			defer c.CloseNow()
			for i := 0; i < 2; i++ {
				if _, _, err := c.Read(r.Context()); err != nil {
					return
				}
			}
			for seq := uint64(1); seq <= 20; seq++ {
				frame := arcusL2Frame(tsUs+int64(seq), seq, "60410.0", "60420.0")
				if err := c.Write(r.Context(), websocket.MessageText, frame); err != nil {
					return
				}
			}
			<-r.Context().Done()
		}))
		defer srv.Close()
		arc.cfg.WSURL = "ws" + strings.TrimPrefix(srv.URL, "http")

		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		err := arc.connect(ctx, make(map[uint16]arcusSymbolState))
		if !errors.Is(err, errArcusFrameRingByteOverflow) {
			t.Fatalf("expected errArcusFrameRingByteOverflow, got %v", err)
		}
		if arc.RingOverflows() == 0 || arc.FramesDropped() == 0 {
			t.Fatalf("expected byte overflow metrics > 0, got overflows=%d dropped=%d", arc.RingOverflows(), arc.FramesDropped())
		}
		if _, ok := matrix.ReadBBO(ExchangeArcus, 1); ok {
			t.Fatal("SHM must remain invalidated after byte-budget disconnect")
		}
	})

	t.Run("stale_queue_age_disconnects_and_invalidates_shm", func(t *testing.T) {
		arc, matrix, _ := newArcusBBOTestFeed(t, "arcus-queue-age")
		arc.maxQueueAge = 30 * time.Millisecond
		var frameCount atomic.Int32
		arc.onFrameConsume = func(ctx context.Context) {
			if frameCount.Add(1) == 2 {
				select {
				case <-time.After(75 * time.Millisecond):
				case <-ctx.Done():
				}
			}
		}
		tsUs := time.Now().UnixMicro()
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			c, err := websocket.Accept(w, r, nil)
			if err != nil {
				return
			}
			defer c.CloseNow()
			for i := 0; i < 2; i++ {
				if _, _, err := c.Read(r.Context()); err != nil {
					return
				}
			}
			for seq := uint64(1); seq <= 3; seq++ {
				frame := arcusBBOFrame("channel_data", tsUs+int64(seq*1000), seq, "60410.0", "60420.0")
				if err := c.Write(r.Context(), websocket.MessageText, frame); err != nil {
					return
				}
			}
			<-r.Context().Done()
		}))
		defer srv.Close()
		arc.cfg.WSURL = "ws" + strings.TrimPrefix(srv.URL, "http")

		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		err := arc.connect(ctx, make(map[uint16]arcusSymbolState))
		if !errors.Is(err, errArcusFrameQueueStale) {
			t.Fatalf("expected errArcusFrameQueueStale, got %v", err)
		}
		if _, ok := matrix.ReadBBO(ExchangeArcus, 1); ok {
			t.Fatal("stale queue disconnect must invalidate previously published SHM quote")
		}
	})
}
