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
