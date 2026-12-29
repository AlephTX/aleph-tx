package main

import (
	"encoding/csv"
	"encoding/json"
	"math"
	"os"
	"path/filepath"
	"strconv"
	"testing"
)

func TestPremium1mLoggerWrites17ColumnsAndBidirectionalEdge(t *testing.T) {
	if len(premium1mHeader) != 17 {
		t.Fatalf("expected 17 columns, got %d", len(premium1mHeader))
	}
	outPath := filepath.Join(t.TempDir(), "tokyo-rwa-20261128T000000Z-w31.ndjson.gz.partial")
	logger, err := openPremium1mLogger(outPath)
	if err != nil {
		t.Fatal(err)
	}

	min0 := int64(1_800_000_000_000) / 60_000 * 60_000
	arcusPayload := json.RawMessage(`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"bestBid":{"price":"150.10","size":"10"},"bestAsk":{"price":"150.20","size":"12"},"timestamp":1800000000000000}}`)
	hlPayload := json.RawMessage(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":1800000005000,"bbo":[{"px":"150.35","sz":"8","n":1},{"px":"150.45","sz":"9","n":1}]}}`)
	// Next minute triggers flush of min0 and starts min1 pair.
	arcusNextMin := json.RawMessage(`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"bestBid":{"price":"150.00","size":"5"},"bestAsk":{"price":"150.10","size":"5"},"timestamp":1800060000000000}}`)
	hlNextMin := json.RawMessage(`{"channel":"bbo","data":{"coin":"xyz:NVDA","time":1800060002000,"bbo":[{"px":"150.25","sz":"4","n":1},{"px":"150.35","sz":"4","n":1}]}}`)

	for _, row := range []record{
		{Source: "arcus", Event: "message", AvailableAt: min0 + 1000, Market: "NVDA-USD", Payload: arcusPayload},
		{Source: "hyperliquid", Event: "message", AvailableAt: min0 + 2000, Market: "xyz:NVDA", Payload: hlPayload},
		{Source: "arcus", Event: "message", AvailableAt: min0 + 60_500, Market: "NVDA-USD", Payload: arcusNextMin},
		{Source: "hyperliquid", Event: "message", AvailableAt: min0 + 61_000, Market: "xyz:NVDA", Payload: hlNextMin},
	} {
		if err := logger.observe(row); err != nil {
			t.Fatal(err)
		}
	}
	if err := logger.Close(); err != nil {
		t.Fatal(err)
	}

	csvPath := premiumLogPath(outPath)
	if filepath.Base(csvPath) != "tokyo-rwa-20261128T000000Z-w31.premium_1m.csv" {
		t.Fatalf("unexpected premium log path: %s", csvPath)
	}
	f, err := os.Open(csvPath)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()

	rows, err := csv.NewReader(f).ReadAll()
	if err != nil {
		t.Fatal(err)
	}
	if len(rows) != 3 {
		t.Fatalf("expected header + 2 minute rows, got %d rows: %+v", len(rows), rows)
	}
	if len(rows[0]) != 17 || len(rows[1]) != 17 || len(rows[2]) != 17 {
		t.Fatalf("expected 17 columns in all rows, got %d / %d / %d", len(rows[0]), len(rows[1]), len(rows[2]))
	}
	// Row 1: arcus (150.10/150.20) vs trade_xyz (150.35/150.45):
	// buy A sell B: (150.35 - 150.20) / 150.20 * 10000 = +9.986684 bps
	// sell A buy B: (150.10 - 150.45) / 150.45 * 10000 = -23.263543 bps
	r1 := rows[1]
	if r1[1] != "NVDA" || r1[2] != "arcus" || r1[3] != "trade_xyz" || r1[16] != "1" {
		t.Fatalf("unexpected row metadata: %+v", r1)
	}
	buyEdge, err := strconv.ParseFloat(r1[13], 64)
	if err != nil {
		t.Fatal(err)
	}
	wantBuyEdge := ((150.35 - 150.20) / 150.20) * 10_000.0
	if math.Abs(buyEdge-wantBuyEdge) > 1e-4 {
		t.Fatalf("buy edge=%v want=%v", buyEdge, wantBuyEdge)
	}
	maxEdge, err := strconv.ParseFloat(r1[15], 64)
	if err != nil {
		t.Fatal(err)
	}
	if math.Abs(maxEdge-wantBuyEdge) > 1e-4 {
		t.Fatalf("max edge=%v want=%v", maxEdge, wantBuyEdge)
	}
}

func TestPremium1mLoggerLighterDeltasAndExtendedDisconnectResync(t *testing.T) {
	outPath := filepath.Join(t.TempDir(), "lighter-delta-test.ndjson.gz.partial")
	logger, err := openPremium1mLogger(outPath)
	if err != nil {
		t.Fatal(err)
	}

	min0 := int64(1_800_000_000_000) / 60_000 * 60_000
	rowsIn := []record{
		// Pre-seeded Lighter Core NVDA (market 110) receives subscribed/order_book BEFORE market_stats.
		{Source: "lighter", Event: "message", AvailableAt: min0 + 1000, Payload: json.RawMessage(`{"type":"subscribed/order_book","channel":"order_book:110","order_book":{"bids":[{"price":"150.00","size":"10"},{"price":"149.90","size":"20"}],"asks":[{"price":"150.20","size":"8"}]}}`)},
		// Extended NVDA snapshot + delta tightening ask from 150.40 to 150.30.
		{Source: "extended", Event: "message", AvailableAt: min0 + 1500, Payload: json.RawMessage(`{"type":"SNAPSHOT","data":{"m":"NVDA-USD","b":[{"p":"150.25","q":"5"}],"a":[{"p":"150.40","q":"5"}]}}`)},
		// Lighter delta removes top bid 150.00 (size=0) -> new best bid is 149.90; adds better ask 150.15.
		{Source: "lighter", Event: "message", AvailableAt: min0 + 2000, Payload: json.RawMessage(`{"type":"update/order_book","channel":"order_book:110","order_book":{"bids":[{"price":"150.00","size":"0"}],"asks":[{"price":"150.15","size":"6"}]}}`)},
		{Source: "extended", Event: "message", AvailableAt: min0 + 2500, Payload: json.RawMessage(`{"type":"DELTA","data":{"m":"NVDA-USD","b":[],"a":[{"p":"150.30","q":"4"}]}}`)},
		// Disconnect clears Extended book so subsequent DELTA is ignored until SNAPSHOT.
		{Source: "extended", Event: "disconnect", AvailableAt: min0 + 3000},
		{Source: "extended", Event: "message", AvailableAt: min0 + 3500, Payload: json.RawMessage(`{"type":"DELTA","data":{"m":"NVDA-USD","b":[{"p":"160.00","q":"9"}],"a":[{"p":"160.10","q":"9"}]}}`)},
		// Unseeded custom Lighter market 999 gets subscribed/order_book BEFORE market_stats, then resolves on market_stats.
		{Source: "lighter", Event: "message", AvailableAt: min0 + 4000, Payload: json.RawMessage(`{"type":"subscribed/order_book","channel":"order_book:999","order_book":{"bids":[{"price":"200.00","size":"3"}],"asks":[{"price":"200.10","size":"3"}]}}`)},
		{Source: "lighter", Event: "message", AvailableAt: min0 + 4200, Payload: json.RawMessage(`{"type":"subscribed/market_stats","channel":"market_stats:999","market_stats":{"symbol":"SNDK"}}`)},
		{Source: "arcus", Event: "message", AvailableAt: min0 + 4500, Payload: json.RawMessage(`{"type":"channel_data","channel":"bbo","id":"SNDK-USD","contents":{"bestBid":{"price":"200.05","size":"4"},"bestAsk":{"price":"200.15","size":"4"}}}`)},
	}
	for _, row := range rowsIn {
		if err := logger.observe(row); err != nil {
			t.Fatal(err)
		}
	}
	if err := logger.Close(); err != nil {
		t.Fatal(err)
	}

	f, err := os.Open(premiumLogPath(outPath))
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	rows, err := csv.NewReader(f).ReadAll()
	if err != nil {
		t.Fatal(err)
	}
	if len(rows) != 3 {
		t.Fatalf("expected header + 2 pairs (NVDA, SNDK), got %d rows: %+v", len(rows), rows)
	}
	// NVDA pair: extended vs lighter (sorted: extended < lighter).
	nvda := rows[1]
	if nvda[1] != "NVDA" || nvda[2] != "extended" || nvda[3] != "lighter" {
		t.Fatalf("unexpected NVDA row: %+v", nvda)
	}
	// Extended post-DELTA before disconnect: bid=150.25 ask=150.30 (NOT 160.00 from post-disconnect delta).
	if nvda[4] != "150.25" || nvda[6] != "150.3" {
		t.Fatalf("unexpected extended BBO: bid=%s ask=%s", nvda[4], nvda[6])
	}
	// Lighter post-DELTA: bid=149.90 ask=150.15.
	if nvda[8] != "149.9" || nvda[10] != "150.15" {
		t.Fatalf("unexpected lighter BBO: bid=%s ask=%s", nvda[8], nvda[10])
	}
	// SNDK pair: arcus vs lighter (unseeded market 999 resolved via deferred market_stats).
	sndk := rows[2]
	if sndk[1] != "SNDK" || sndk[2] != "arcus" || sndk[3] != "lighter" || sndk[8] != "200" || sndk[10] != "200.1" {
		t.Fatalf("unexpected SNDK row: %+v", sndk)
	}
}
