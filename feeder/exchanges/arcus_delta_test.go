package exchanges

import (
	"context"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/AlephTX/aleph-tx/feeder/shm"
	"github.com/coder/websocket"
	"github.com/coder/websocket/wsjson"
)

func newTestArcusDelta(t *testing.T) (*Arcus, *shm.Matrix, *shm.DepthWriter) {
	t.Helper()
	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("arcus-delta-test")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = matrix.Close() })

	depth, err := shm.NewDepthWriter(filepath.Join(tmp, "aleph-depth"), shm.NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = depth.Close() })

	withTestSymbolRegistry(t, map[string]uint16{"NVDA": 1003})
	arc := NewArcus(config.ExchangeConfig{
		Enabled:         true,
		WSURL:           "wss://api.arcus.xyz/v1/ws",
		Symbols:         map[string]string{"NVDA": "NVDA-USD"},
		ArcusDeltaDepth: true,
	}, matrix, depth)
	return arc, matrix, depth
}

func TestArcusDeltaSeedApplyDeleteAndTouchAlignment(t *testing.T) {
	arc, matrix, depth := newTestArcusDelta(t)
	states := make(map[uint16]arcusSymbolState)
	now := time.UnixMilli(1_798_500_000_000)

	// 1. Subscribed snapshot seeds 6 levels per side and publishes aligned BBO + top-5 depth.
	sub := []byte(`{"type":"subscribed","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999000000,"lastSequenceId":100,"globalSequenceId":500,"bids":[["145.10","10"],["145.09","20"],["145.08","30"],["145.07","40"],["145.06","50"],["145.05","60"]],"asks":[["145.11","11"],["145.12","21"],["145.13","31"],["145.14","41"],["145.15","51"],["145.16","61"]]}}`)
	if err := arc.handleMessage(sub, now, states); err != nil {
		t.Fatal(err)
	}
	bbo, okB := matrix.ReadBBO(ExchangeArcus, 1003)
	d, okD := depth.ReadDepth(1003, ExchangeArcus)
	if !okB || !okD || bbo.BidPrice != 145.10 || bbo.BidSize != 10 || d.Bids[0].Price != 145.10 || d.Bids[0].Size != 10 || d.TimestampNs != bbo.TimestampNs {
		t.Fatalf("seed mismatch: bbo=%+v(%v) depth=%+v(%v)", bbo, okB, d, okD)
	}

	// 2. Sequential delta (seq 101): delete best bid (size 0), insert new best ask (145.105).
	d1 := []byte(`{"type":"channel_data","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999100000,"lastSequenceId":101,"globalSequenceId":501,"bids":[["145.10","0"]],"asks":[["145.105","7.5"]]}}`)
	if err := arc.handleMessage(d1, now, states); err != nil {
		t.Fatal(err)
	}
	bbo, okB = matrix.ReadBBO(ExchangeArcus, 1003)
	d, okD = depth.ReadDepth(1003, ExchangeArcus)
	if !okB || !okD || bbo.BidPrice != 145.09 || bbo.AskPrice != 145.105 || bbo.AskSize != 7.5 ||
		d.Bids[0].Price != 145.09 || d.Bids[4].Price != 145.05 || d.Asks[0].Price != 145.105 || d.Asks[0].Size != 7.5 ||
		d.TimestampNs != bbo.TimestampNs {
		t.Fatalf("delta seq 101 mismatch: bbo=%+v depth=%+v", bbo, d)
	}
	if arc.DeltaPublished() != 2 {
		t.Fatalf("DeltaPublished=%d, want 2", arc.DeltaPublished())
	}

	// 3. bbo arrives BEFORE l2OrderbookUpdates for gseq 502: delta still updates Depth to realign touch!
	bboFirst := []byte(`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"timestamp":1798499999200000,"lastSequenceId":102,"globalSequenceId":502,"bestBid":{"price":"145.09","size":"18.5"},"bestAsk":{"price":"145.105","size":"7.5"}}}`)
	if err := arc.handleMessage(bboFirst, now, states); err != nil {
		t.Fatal(err)
	}
	d2 := []byte(`{"type":"channel_data","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999200000,"lastSequenceId":102,"globalSequenceId":502,"bids":[["145.09","18.5"]],"asks":[]}}`)
	if err := arc.handleMessage(d2, now, states); err != nil {
		t.Fatal(err)
	}
	bbo, _ = matrix.ReadBBO(ExchangeArcus, 1003)
	d, _ = depth.ReadDepth(1003, ExchangeArcus)
	if bbo.BidSize != 18.5 || d.Bids[0].Size != 18.5 || d.TimestampNs != bbo.TimestampNs {
		t.Fatalf("bbo-first realign failed: bbo=%+v depth=%+v", bbo, d)
	}
}

func TestArcusDeltaSeqGapFailClosedAndL2Reanchor(t *testing.T) {
	arc, matrix, depth := newTestArcusDelta(t)
	states := make(map[uint16]arcusSymbolState)
	now := time.UnixMilli(1_798_500_000_000)

	sub := []byte(`{"type":"subscribed","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999000000,"lastSequenceId":100,"globalSequenceId":500,"bids":[["145.10","10"],["145.09","20"]],"asks":[["145.11","11"],["145.12","21"]]}}`)
	if err := arc.handleMessage(sub, now, states); err != nil {
		t.Fatal(err)
	}

	// Sequence gap 100 -> 105: MUST NOT publish unverified delta; marks inSync=false.
	gap := []byte(`{"type":"channel_data","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999100000,"lastSequenceId":105,"globalSequenceId":505,"bids":[["145.10","999"]],"asks":[]}}`)
	if err := arc.handleMessage(gap, now, states); err != nil {
		t.Fatal(err)
	}
	if arc.DeltaSeqGaps() != 1 {
		t.Fatalf("DeltaSeqGaps=%d, want 1", arc.DeltaSeqGaps())
	}
	if d, _ := depth.ReadDepth(1003, ExchangeArcus); d.Bids[0].Size != 10 {
		t.Fatalf("unverified gapped delta mutated SHM depth: %+v", d)
	}

	// Older l2Orderbook snapshot (seq 99 < 100) must NOT re-anchor.
	oldSnap := []byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1798499999050000,"lastSequenceId":99,"globalSequenceId":499,"bids":[["145.10","15"],["145.09","20"]],"asks":[["145.11","11"],["145.12","21"]]}}`)
	if err := arc.handleMessage(oldSnap, now, states); err != nil {
		t.Fatal(err)
	}
	if arc.DeltaReanchors() != 0 {
		t.Fatalf("reanchored from older snapshot: %d", arc.DeltaReanchors())
	}

	// Snapshot at seq 104 bridges buffered pending delta seq 105 seamlessly!
	bridgeSnap := []byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1798499999090000,"lastSequenceId":104,"globalSequenceId":504,"bids":[["145.10","25"],["145.09","20"]],"asks":[["145.11","11"],["145.12","21"]]}}`)
	if err := arc.handleMessage(bridgeSnap, now, states); err != nil {
		t.Fatal(err)
	}
	if arc.DeltaReanchors() != 1 || !states[1003].deltaBook.inSync || states[1003].deltaBook.lastSeq != 105 {
		t.Fatalf("buffered delta bridge failed: reanchors=%d inSync=%v lastSeq=%d", arc.DeltaReanchors(), states[1003].deltaBook.inSync, states[1003].deltaBook.lastSeq)
	}

	// Next sequential delta (seq 106) resumes aligned publishing directly from seq 105!
	nextDelta := []byte(`{"type":"channel_data","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999300000,"lastSequenceId":106,"globalSequenceId":506,"bids":[["145.10","33"]],"asks":[]}}`)
	if err := arc.handleMessage(nextDelta, now, states); err != nil {
		t.Fatal(err)
	}
	bbo, _ := matrix.ReadBBO(ExchangeArcus, 1003)
	d, _ := depth.ReadDepth(1003, ExchangeArcus)
	if bbo.BidSize != 33 || d.Bids[0].Size != 33 {
		t.Fatalf("post-reanchor delta failed: bbo=%+v depth=%+v", bbo, d)
	}
}

func TestArcusDeltaDriftDetectionDuplicatePriceAndDepletion(t *testing.T) {
	arc, _, depth := newTestArcusDelta(t)
	states := make(map[uint16]arcusSymbolState)
	now := time.UnixMilli(1_798_500_000_000)

	// Seed with 5 bid levels and 5 ask levels.
	sub := []byte(`{"type":"subscribed","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999000000,"lastSequenceId":200,"globalSequenceId":600,"bids":[["145.10","1"],["145.09","1"],["145.08","1"],["145.07","1"],["145.06","1"]],"asks":[["145.11","1"],["145.12","1"],["145.13","1"],["145.14","1"],["145.15","1"]]}}`)
	if err := arc.handleMessage(sub, now, states); err != nil {
		t.Fatal(err)
	}

	// 1. Conflicting bbo at identical globalSequenceId 600 triggers drift flag and pauses delta book.
	badBBO := []byte(`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"timestamp":1798499999000000,"lastSequenceId":200,"globalSequenceId":600,"bestBid":{"price":"145.10","size":"99"},"bestAsk":{"price":"145.11","size":"1"}}}`)
	if err := arc.handleMessage(badBBO, now, states); err != nil {
		t.Fatal(err)
	}
	if arc.DeltaDriftResyncs() != 1 {
		t.Fatalf("DeltaDriftResyncs=%d, want 1", arc.DeltaDriftResyncs())
	}

	// Re-anchor with l2Orderbook at seq 201.
	reanchor := []byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1798499999100000,"lastSequenceId":201,"globalSequenceId":601,"bids":[["145.10","2"],["145.09","2"],["145.08","2"],["145.07","2"],["145.06","2"]],"asks":[["145.11","2"],["145.12","2"],["145.13","2"],["145.14","2"],["145.15","2"]]}}`)
	if err := arc.handleMessage(reanchor, now, states); err != nil {
		t.Fatal(err)
	}

	// 2. Same-frame duplicate price must fail closed and NOT publish.
	dupPx := []byte(`{"type":"channel_data","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999200000,"lastSequenceId":202,"globalSequenceId":602,"bids":[["145.10","5"],["145.10","6"]],"asks":[]}}`)
	if err := arc.handleMessage(dupPx, now, states); err != nil {
		t.Fatal(err)
	}
	if d, _ := depth.ReadDepth(1003, ExchangeArcus); d.Bids[0].Size != 2 {
		t.Fatalf("duplicate price delta published: %+v", d)
	}

	// Re-anchor at seq 203, then deplete bids from 5 -> 4 levels: must fail closed rather than publish truncated depth.
	reanchor2 := []byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1798499999300000,"lastSequenceId":203,"globalSequenceId":603,"bids":[["145.10","3"],["145.09","3"],["145.08","3"],["145.07","3"],["145.06","3"]],"asks":[["145.11","3"],["145.12","3"],["145.13","3"],["145.14","3"],["145.15","3"]]}}`)
	if err := arc.handleMessage(reanchor2, now, states); err != nil {
		t.Fatal(err)
	}
	deplete := []byte(`{"type":"channel_data","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999400000,"lastSequenceId":204,"globalSequenceId":604,"bids":[["145.06","0"]],"asks":[]}}`)
	if err := arc.handleMessage(deplete, now, states); err != nil {
		t.Fatal(err)
	}
	if states[1003].deltaBook.inSync {
		t.Fatal("depleted delta book stayed inSync")
	}
	if d, _ := depth.ReadDepth(1003, ExchangeArcus); d.TimestampNs != 1798499999300000_000 {
		t.Fatalf("depleted delta published truncated depth: %+v", d)
	}

	// 4. L2 drift at identical lastSequenceId immediately overwrites SHM with authoritative snapshot.
	reanchor3 := []byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1798499999500000,"lastSequenceId":205,"globalSequenceId":605,"bids":[["145.10","4"],["145.09","4"]],"asks":[["145.11","4"],["145.12","4"]]}}`)
	if err := arc.handleMessage(reanchor3, now, states); err != nil {
		t.Fatal(err)
	}
	driftedSnap := []byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":1798499999500000,"lastSequenceId":205,"globalSequenceId":605,"bids":[["145.10","77"],["145.09","4"]],"asks":[["145.11","4"],["145.12","4"]]}}`)
	if err := arc.handleMessage(driftedSnap, now, states); err != nil {
		t.Fatal(err)
	}
	if d, _ := depth.ReadDepth(1003, ExchangeArcus); d.Bids[0].Size != 77 {
		t.Fatalf("drifted L2 snapshot did not immediately overwrite SHM depth: %+v", d)
	}

	// 5. Bidirectional drift check: bbo arrives BEFORE conflicting delta for same gseq 606.
	bboAhead := []byte(`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"timestamp":1798499999600000,"lastSequenceId":206,"globalSequenceId":606,"bestBid":{"price":"145.10","size":"88"},"bestAsk":{"price":"145.11","size":"4"}}}`)
	if err := arc.handleMessage(bboAhead, now, states); err != nil {
		t.Fatal(err)
	}
	conflictingDelta := []byte(`{"type":"channel_data","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999600000,"lastSequenceId":206,"globalSequenceId":606,"bids":[["145.10","12"]],"asks":[]}}`)
	if err := arc.handleMessage(conflictingDelta, now, states); err != nil {
		t.Fatal(err)
	}
	if states[1003].deltaBook.inSync {
		t.Fatal("bbo-ahead conflicting delta remained inSync")
	}
	if d, _ := depth.ReadDepth(1003, ExchangeArcus); d.Bids[0].Size == 12 {
		t.Fatalf("bbo-ahead conflicting delta polluted SHM depth: %+v", d)
	}
}

func TestArcusDeltaCrossedBookInvalidatesAndErrors(t *testing.T) {
	arc, matrix, depth := newTestArcusDelta(t)
	states := make(map[uint16]arcusSymbolState)
	now := time.UnixMilli(1_798_500_000_000)

	sub := []byte(`{"type":"subscribed","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999000000,"lastSequenceId":300,"globalSequenceId":700,"bids":[["145.10","5"]],"asks":[["145.11","5"]]}}`)
	if err := arc.handleMessage(sub, now, states); err != nil {
		t.Fatal(err)
	}
	crossed := []byte(`{"type":"channel_data","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":1798499999100000,"lastSequenceId":301,"globalSequenceId":701,"bids":[["145.12","5"]],"asks":[]}}`)
	if err := arc.handleMessage(crossed, now, states); err == nil {
		t.Fatal("expected crossed delta book error")
	}
	if _, ok := matrix.ReadBBO(ExchangeArcus, 1003); ok {
		t.Fatal("crossed delta left BBO valid")
	}
	if _, ok := depth.ReadDepth(1003, ExchangeArcus); ok {
		t.Fatal("crossed delta left Depth valid")
	}
}

func TestArcusDeltaSubscribeAndMockWSIntegration(t *testing.T) {
	subs, err := arcusSubscribeRequestsWithDelta([]string{"NVDA-USD"}, 0, false, true)
	if err != nil {
		t.Fatal(err)
	}
	if len(subs) != 3 || subs[0].Channel != "l2Orderbook" || subs[1].Channel != "l2OrderbookUpdates" || subs[2].Channel != "bbo" {
		t.Fatalf("unexpected delta subscriptions: %+v", subs)
	}
	if subs[1].NLevels != 0 || subs[0].NLevels != 20 {
		t.Fatalf("unexpected nLevels on delta subscriptions: %+v", subs)
	}

	tmp := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", tmp)
	matrix, err := shm.NewMatrix("arcus-delta-ws")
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
	gotChannels := make(chan string, 4)
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		for i := 0; i < 3; i++ {
			var req arcusSubscribeRequest
			if err := wsjson.Read(r.Context(), c, &req); err != nil {
				return
			}
			gotChannels <- req.Channel
		}
		nowUs := time.Now().UnixMicro()
		_ = c.Write(r.Context(), websocket.MessageText, []byte(
			`{"type":"subscribed","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":`+
				formatInt64(nowUs)+`,"lastSequenceId":10,"globalSequenceId":100,"bids":[["145.10","5"]],"asks":[["145.11","6"]]}}`))
		_ = c.Write(r.Context(), websocket.MessageText, []byte(
			`{"type":"channel_data","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":`+
				formatInt64(nowUs+1000)+`,"lastSequenceId":11,"globalSequenceId":101,"bids":[["145.10","9.5"]],"asks":[]}}`))
		<-r.Context().Done()
	}))
	defer srv.Close()

	wsURL := "ws" + strings.TrimPrefix(srv.URL, "http")
	arc := NewArcus(config.ExchangeConfig{
		Enabled:         true,
		WSURL:           wsURL,
		Symbols:         map[string]string{"NVDA": "NVDA-USD"},
		ArcusDeltaDepth: true,
	}, matrix, depth)

	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	done := make(chan error, 1)
	go func() { done <- arc.connect(ctx, make(map[uint16]arcusSymbolState)) }()

	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		bbo, okB := matrix.ReadBBO(ExchangeArcus, 1003)
		d, okD := depth.ReadDepth(1003, ExchangeArcus)
		if okB && okD && bbo.BidSize == 9.5 && d.Bids[0].Size == 9.5 && bbo.TimestampNs == d.TimestampNs {
			cancel()
			<-done
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	cancel()
	<-done
	t.Fatal("timed out waiting for aligned delta BBO + Depth in SHM")
}

func TestArcusDeltaReanchorWithBufferedDeltasPublishesReplayedState(t *testing.T) {
	arc, matrix, depth := newTestArcusDelta(t)

	states := make(map[uint16]arcusSymbolState)
	now := time.Unix(1_798_500_000, 0)
	baseUs := now.UnixMicro()

	// 1. Seed at seq=10, then trigger gap at seq=12 (buffered as pending while !inSync).
	seedFrame := []byte(`{"type":"subscribed","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":` +
		formatInt64(baseUs) + `,"lastSequenceId":10,"globalSequenceId":100,"bids":[["145.10","5"]],"asks":[["145.11","6"]]}}`)
	if err := arc.handleMessage(seedFrame, now, states); err != nil {
		t.Fatalf("seed failed: %v", err)
	}
	gapDelta := []byte(`{"type":"channel_data","channel":"l2OrderbookUpdates","id":"NVDA-USD","contents":{"timestamp":` +
		formatInt64(baseUs+2000) + `,"lastSequenceId":12,"globalSequenceId":102,"bids":[["145.10","17.5"]],"asks":[]}}`)
	if err := arc.handleMessage(gapDelta, now.Add(2*time.Millisecond), states); err != nil {
		t.Fatalf("gap delta failed: %v", err)
	}
	if states[1003].deltaBook.inSync {
		t.Fatal("expected out-of-sync after sequence gap 10 -> 12")
	}

	// 2. Authoritative l2Orderbook snapshot at seq=11 arrives: must re-anchor at 11,
	// replay buffered seq=12 (bid size 17.5, gseq=102), and publish seq=12 directly to SHM
	// rather than overwriting SHM with the older seq=11 snapshot (bid size 8.0)!
	snap11 := []byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"timestamp":` +
		formatInt64(baseUs+1000) + `,"lastSequenceId":11,"globalSequenceId":101,"bids":[["145.10","8.0"]],"asks":[["145.11","6.0"]]}}`)
	if err := arc.handleMessage(snap11, now.Add(3*time.Millisecond), states); err != nil {
		t.Fatalf("reanchor snapshot failed: %v", err)
	}
	bbo, okB := matrix.ReadBBO(ExchangeArcus, 1003)
	d, okD := depth.ReadDepth(1003, ExchangeArcus)
	if !okB || !okD {
		t.Fatalf("expected valid SHM after reanchor replay: okB=%v okD=%v", okB, okD)
	}
	if bbo.BidSize != 17.5 || d.Bids[0].Size != 17.5 {
		t.Fatalf("reanchor published stale snapshot instead of replayed delta: bbo=%+v depth0=%+v", bbo, d.Bids[0])
	}
	if bbo.TimestampNs != uint64(baseUs+2000)*1000 || d.TimestampNs != bbo.TimestampNs {
		t.Fatalf("expected replayed seq=12 timestamp %d, got bbo=%d depth=%d",
			uint64(baseUs+2000)*1000, bbo.TimestampNs, d.TimestampNs)
	}
}

func formatInt64(v int64) string {
	if v == 0 {
		return "0"
	}
	var buf [24]byte
	i := len(buf)
	neg := v < 0
	if neg {
		v = -v
	}
	for v > 0 {
		i--
		buf[i] = byte('0' + v%10)
		v /= 10
	}
	if neg {
		i--
		buf[i] = '-'
	}
	return string(buf[i:])
}
