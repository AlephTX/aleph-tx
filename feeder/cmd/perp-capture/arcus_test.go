package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/coder/websocket"
)

func TestArcusTradeSubscriptionsRequireMarketsAndDeduplicate(t *testing.T) {
	if _, err := arcusTradeSubscriptions("", "", true); err == nil {
		t.Fatal("expected error when -arcus-trades has no Arcus markets")
	}
	subs, err := arcusTradeSubscriptions("NVDA-USD,SNDK-USD", "NVDA-USD,BTC-USD", true)
	if err != nil {
		t.Fatal(err)
	}
	if len(subs) != 1 || subs[0].market != "" || strings.Join(subs[0].coins, ",") != "NVDA-USD,SNDK-USD,BTC-USD" || len(subs[0].requests) != 3 {
		t.Fatalf("unexpected deduplicated multiplexed subscription: %+v", subs)
	}
}

func TestArcusPublicTradesRedactParticipantAddressesAndOrderIDs(t *testing.T) {
	source := subscription{source: "arcus_trades", market: "NVDA-USD", coins: []string{"NVDA-USD"}}
	acknowledged := make(map[string]bool)

	// Unacknowledged channel_data must fail closed.
	rawTrade := []byte(`{"type":"channel_data","channel":"trades","id":"NVDA-USD","contents":[{"marketDisplayName":"NVDA-USD","marketId":28,"side":"BUY","price":"160.26","size":"0.0464516","tradeId":"32780688","timestamp":1794728086203046,"makerOrderId":"synthetic-maker-order","takerOrderId":"synthetic-taker-order","makerAddress":"synthetic-maker-address","takerAddress":"synthetic-taker-address","sequenceNumber":11976995605}]}`)
	if _, err := arcusTradePublication(source, rawTrade, acknowledged); err == nil {
		t.Fatal("accepted Arcus trade batch before subscription acknowledgment")
	}

	// Greeting frame is ignored.
	greeting, err := arcusTradePublication(source, []byte(`{"type":"connected","connection_id":"123"}`), acknowledged)
	if err != nil || greeting.Event != "" {
		t.Fatalf("unexpected greeting handling: %+v, err=%v", greeting, err)
	}

	// Subscription acknowledgment marks market online.
	ack, err := arcusTradePublication(source, []byte(`{"type":"subscribed","channel":"trades","id":"NVDA-USD","contents":{}}`), acknowledged)
	if err != nil {
		t.Fatal(err)
	}
	if ack.Event != "subscribed" || ack.Market != "NVDA-USD" || string(ack.Payload) != `{"channel":"trades","id":"NVDA-USD"}` {
		t.Fatalf("unexpected ack record: %+v", ack)
	}

	// Live trade batch preserves microsecond timestamp, decimals, sequenceNumber, and strips addresses/order IDs.
	msg, err := arcusTradePublication(source, rawTrade, acknowledged)
	if err != nil {
		t.Fatal(err)
	}
	want := `{"channel":"trades","id":"NVDA-USD","contents":[{"marketDisplayName":"NVDA-USD","marketId":28,"side":"BUY","price":"160.26","size":"0.0464516","tradeId":"32780688","timestamp":1794728086203046,"sequenceNumber":11976995605}]}`
	if msg.Event != "message" || msg.Market != "NVDA-USD" || string(msg.Payload) != want {
		t.Fatalf("unexpected sanitized trade payload:\ngot:  %s\nwant: %s", string(msg.Payload), want)
	}
	if strings.Contains(string(msg.Payload), "Address") || strings.Contains(string(msg.Payload), "OrderId") {
		t.Fatal("participant addresses or order IDs leaked into public capture")
	}
}

func TestArcusTradeWebSocketEndToEndCaptureLifecycle(t *testing.T) {
	subs, err := arcusTradeSubscriptions("NVDA-USD", "", true)
	if err != nil || len(subs) != 1 {
		t.Fatalf("arcusTradeSubscriptions failed: %v", err)
	}
	source := subs[0]
	stop := errors.New("done")

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			t.Error(err)
			return
		}
		defer conn.CloseNow()
		ctx, cancel := context.WithTimeout(r.Context(), 2*time.Second)
		defer cancel()
		_, reqBytes, err := conn.Read(ctx)
		if err != nil {
			t.Error(err)
			return
		}
		var req arcusTradeSubscribe
		if json.Unmarshal(reqBytes, &req) != nil || req.Type != "subscribe" || req.Channel != "trades" || req.ID != "NVDA-USD" {
			t.Errorf("unexpected subscribe request: %s", string(reqBytes))
			return
		}
		frames := []string{
			`{"type":"connected","connection_id":"999"}`,
			`{"type":"subscribed","channel":"trades","id":"NVDA-USD","contents":{}}`,
			`{"type":"channel_data","channel":"trades","id":"NVDA-USD","contents":[{"marketDisplayName":"NVDA-USD","marketId":28,"side":"SELL","price":"160.10","size":"1.25","tradeId":"77","timestamp":1794728086999000}]}`,
		}
		for _, f := range frames {
			if err := conn.Write(ctx, websocket.MessageText, []byte(f)); err != nil {
				t.Error(err)
				return
			}
		}
	}))
	defer server.Close()

	source.url = "ws" + strings.TrimPrefix(server.URL, "http")
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()

	var events []string
	err = connect(ctx, source, func(r record) error {
		events = append(events, r.Event+":"+r.Market)
		if r.Event == "message" {
			return stop
		}
		return nil
	})
	if !errors.Is(err, stop) {
		t.Fatalf("expected stop after trade message, got %v (events=%v)", err, events)
	}
	wantEvents := []string{"connected:NVDA-USD", "subscribed:NVDA-USD", "message:NVDA-USD"}
	if strings.Join(events, ",") != strings.Join(wantEvents, ",") {
		t.Fatalf("unexpected lifecycle events: got %v, want %v", events, wantEvents)
	}
}

func TestArcusBookSubscriptionsIncludeL2AndBBO(t *testing.T) {
	sources, err := subscriptions("", "", "", "", "", "BTC-USD,ETH-USD", "", 0, 0, false)
	if err != nil {
		t.Fatal(err)
	}
	if len(sources) != 1 || sources[0].source != "arcus" {
		t.Fatalf("unexpected sources: %+v", sources)
	}
	var got []string
	for _, request := range sources[0].requests {
		b, err := json.Marshal(request)
		if err != nil {
			t.Fatal(err)
		}
		got = append(got, string(b))
	}
	want := []string{
		`{"channel":"l2Orderbook","id":"BTC-USD","nLevels":20,"type":"subscribe"}`,
		`{"channel":"bbo","id":"BTC-USD","type":"subscribe"}`,
		`{"channel":"l2Orderbook","id":"ETH-USD","nLevels":20,"type":"subscribe"}`,
		`{"channel":"bbo","id":"ETH-USD","type":"subscribe"}`,
	}
	if strings.Join(got, "\n") != strings.Join(want, "\n") {
		t.Fatalf("unexpected Arcus requests:\ngot:  %v\nwant: %v", got, want)
	}
}

func TestArcusWebSocketCapturesBBOAndL2Publications(t *testing.T) {
	sources, err := subscriptions("", "", "", "", "", "BTC-USD", "", 0, 0, false)
	if err != nil || len(sources) != 1 {
		t.Fatalf("subscriptions failed: %v", err)
	}
	source := sources[0]
	l2 := `{"type":"channel_data","channel":"l2Orderbook","id":"BTC-USD","contents":{"timestamp":1795691150000000,"globalSequenceId":16893834600,"bids":[["60415.0","1"]],"asks":[["60415.5","1"]]}}`
	bbo := `{"type":"channel_data","channel":"bbo","id":"BTC-USD","contents":{"bestBid":{"price":"60415.1","size":"0.08408347"},"bestAsk":{"price":"60415.2","size":"0.01058685"},"timestamp":1795691150080124,"lastSequenceId":980274961,"globalSequenceId":16893834613}}`
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		conn, err := websocket.Accept(w, r, nil)
		if err != nil {
			t.Error(err)
			return
		}
		defer conn.CloseNow()
		ctx, cancel := context.WithTimeout(r.Context(), 2*time.Second)
		defer cancel()
		var channels []string
		for range 2 {
			_, reqBytes, err := conn.Read(ctx)
			var req struct{ Type, Channel, ID string }
			if err != nil || json.Unmarshal(reqBytes, &req) != nil || req.Type != "subscribe" || req.ID != "BTC-USD" {
				t.Errorf("unexpected subscribe request: %s", reqBytes)
				return
			}
			channels = append(channels, req.Channel)
		}
		if strings.Join(channels, ",") != "l2Orderbook,bbo" {
			t.Errorf("unexpected Arcus channels: %v", channels)
			return
		}
		frames := []string{
			`{"type":"connected"}`,
			`{"type":"channel_data","channel":"bbo","id":"ETH-USD","contents":{}}`,
			`{"type":"channel_data","channel":"trades","id":"BTC-USD","contents":[]}`,
			l2,
			bbo,
		}
		for _, f := range frames {
			if err := conn.Write(ctx, websocket.MessageText, []byte(f)); err != nil {
				t.Error(err)
				return
			}
		}
		<-ctx.Done()
	}))
	defer server.Close()
	source.url = "ws" + strings.TrimPrefix(server.URL, "http")
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	stop := errors.New("done")
	var payloads []string
	err = connect(ctx, source, func(r record) error {
		if r.Source != "arcus" || r.Event != "message" || r.ReceivedAt <= 0 {
			t.Errorf("unexpected record: %+v", r)
		}
		payloads = append(payloads, string(r.Payload))
		if len(payloads) == 2 {
			return stop
		}
		return nil
	})
	if !errors.Is(err, stop) {
		t.Fatalf("expected stop after two publications, got %v (payloads=%v)", err, payloads)
	}
	if len(payloads) != 2 || payloads[0] != l2 || payloads[1] != bbo {
		t.Fatalf("raw Arcus publications not preserved:\n%v", payloads)
	}
}

func TestArcusFundingAndCtxSubscriptionsAndPolling(t *testing.T) {
	if _, err := arcusFundingSubscriptions("", "", time.Minute); err == nil {
		t.Fatal("expected error when Arcus funding has no markets")
	}
	if _, err := arcusFundingSubscriptions("NVDA-USD", "", 30*time.Second); err == nil {
		t.Fatal("expected error for Arcus funding interval < 1m")
	}
	subs, err := arcusFundingSubscriptions("NVDA-USD,SNDK-USD", "NVDA-USD", 5*time.Minute)
	if err != nil {
		t.Fatal(err)
	}
	if len(subs) != 1 || subs[0].source != "arcus_funding" || subs[0].interval != 5*time.Minute || len(subs[0].coins) != 2 {
		t.Fatalf("unexpected Arcus funding subscription: %+v", subs)
	}

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/v1/markets":
			_, _ = w.Write([]byte(`{"markets":[{"marketDisplayName":"NVDA-USD","oraclePrice":"150.10","markPrice":"150.20","fundingRate":"0.00015","nextFundingRate":"0.00018","nextFundingAt":1800003600000000},{"marketDisplayName":"SNDK-USD","oraclePrice":"42.50","markPrice":"42.55","fundingRate":"-0.00005"}]}`))
		case "/v1/fundingRates":
			mkt := r.URL.Query().Get("market")
			_, _ = fmt.Fprintf(w, `{"fundingRates":[{"market":%q,"time":1800000000000000,"fundingRate":"0.00012"}]}`, mkt)
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	sub := subs[0]
	sub.url = srv.URL + "/v1/markets"
	sub.snapshotURL = srv.URL + "/v1/fundingRates"
	sub.interval = 50 * time.Millisecond

	ctx, cancel := context.WithCancel(context.Background())
	var emitted []record
	done := make(chan error, 1)
	go func() {
		done <- pollSnapshots(ctx, sub, func(r record) error {
			emitted = append(emitted, r)
			if len(emitted) == 4 {
				cancel()
			}
			return nil
		})
	}()
	<-done
	if len(emitted) != 4 {
		t.Fatalf("expected 4 Arcus funding_and_ctx records (2 market_ctx + 2 fundingRates), got %d", len(emitted))
	}
	for _, r := range emitted {
		if r.Source != "arcus_funding" || r.Event != "message" || (r.Market != "NVDA-USD" && r.Market != "SNDK-USD") {
			t.Fatalf("unexpected record identity: %+v", r)
		}
		if !strings.Contains(string(r.Payload), `"channel":"funding_and_ctx"`) {
			t.Fatalf("missing funding_and_ctx channel in %s", string(r.Payload))
		}
		var envelope struct {
			Contents struct {
				CtxKind       string `json:"ctxKind"`
				AvailableAtMs int64  `json:"available_at_ms"`
			} `json:"contents"`
		}
		if err := json.Unmarshal(r.Payload, &envelope); err != nil {
			t.Fatalf("unmarshal funding_and_ctx payload: %v", err)
		}
		if envelope.Contents.AvailableAtMs <= 0 || envelope.Contents.AvailableAtMs < r.RequestSentAt || envelope.Contents.AvailableAtMs != r.ReceivedAt {
			t.Fatalf("invalid available_at_ms on %s: got=%d sent=%d recv=%d", envelope.Contents.CtxKind, envelope.Contents.AvailableAtMs, r.RequestSentAt, r.ReceivedAt)
		}
	}
}

func TestArcusFundingAndWsHaveDisjointWorkerKeys(t *testing.T) {
	subs, err := subscriptions("", "", "", "", "", "BTC-USD,ETH-USD", "", 0, 0, false)
	if err != nil {
		t.Fatal(err)
	}
	fundingSubs, err := arcusFundingSubscriptions("BTC-USD,ETH-USD", "", 5*time.Minute)
	if err != nil {
		t.Fatal(err)
	}
	combined := append(subs, fundingSubs...)
	if err := validateUniqueWorkerKeys(combined); err != nil {
		t.Fatalf("expected disjoint worker keys, got: %v", err)
	}
	dup := append(subs, subscription{source: "arcus", url: "https://api.arcus.xyz/v1/markets"})
	if err := validateUniqueWorkerKeys(dup); err == nil {
		t.Fatal("expected duplicate worker identity to fail validateUniqueWorkerKeys")
	}
}

func TestArcusMarketContextsIsolateRows(t *testing.T) {
	const good = `{"marketDisplayName":"GOOD-USD","indexPrice":"10.50","fundingRate":"-0.001"}`
	const bad = `{"marketDisplayName":"BAD-USD","markPrice":"1","nextFundingAt":"bad"}`
	const dup = `{"marketDisplayName":"DUP-USD","markPrice":"42"}`
	const dupInvalid = `{"marketDisplayName":"DUP-USD","markPrice":false}`
	coins := []string{"BAD-USD", "GOOD-USD", "DUP-USD", "MISSING-USD"}
	raw := []byte(`{"markets":[` + bad + `,` + dupInvalid + `,` + good + `,` + dup + `]}`)
	var rows []record
	err := emitArcusMarketContexts(coins, 100, 105, time.UnixMilli(105), raw, func(r record) error {
		rows = append(rows, r)
		return nil
	})
	if len(rows) != 1 || rows[0].Market != "GOOD-USD" || rows[0].arcusPublication != arcusMarketContext ||
		!strings.Contains(string(rows[0].Payload), `"oraclePrice":"10.50"`) {
		t.Fatalf("expected only the healthy context with index fallback, got %v", rows)
	}
	for _, coin := range []string{"BAD-USD", "DUP-USD", "MISSING-USD"} {
		if err == nil || !strings.Contains(err.Error(), coin) {
			t.Fatalf("missing failure for %s in %v", coin, err)
		}
	}
}

func TestArcusRejectsInvalidNumbersWithoutLosingOtherMarkets(t *testing.T) {
	const good = `{"marketDisplayName":"GOOD","markPrice":"1.1","fundingRate":"-1e-8","nextFundingRate":"0"}`
	for _, field := range []string{
		`"markPrice":"NaN"`, `"markPrice":"0"`, `"oraclePrice":"-0.01"`, `"indexPrice":"1e900"`,
		`"oraclePrice":"1","fundingRate":"NaN"`, `"oraclePrice":"1","nextFundingRate":"0x1p2"`,
	} {
		raw := []byte(`{"markets":[{"marketDisplayName":"BAD",` + field + `},` + good + `]}`)
		var markets []string
		err := emitArcusMarketContexts([]string{"BAD", "GOOD"}, 1, 2, time.UnixMilli(2), raw, func(r record) error {
			markets = append(markets, r.Market)
			return nil
		})
		if err == nil || len(markets) != 1 || markets[0] != "GOOD" {
			t.Errorf("field %s did not fail in isolation, got %v and %v", field, markets, err)
		}
	}
	raw := []byte(`{"fundingRates":[{"time":1,"fundingRate":"Infinity"}]}`)
	err := emitArcusFundingRates("BAD", 1, 2, time.UnixMilli(2), raw,
		func(int) { t.Error("reported unverified history rows") },
		func(record) error { t.Error("published invalid history"); return nil },
	)
	if err == nil {
		t.Fatal("missing invalid history error")
	}
}

func TestArcusMarketContextsAbortOnEnvelopeOrSinkFailure(t *testing.T) {
	const good = `{"marketDisplayName":"GOOD-USD","markPrice":"42"}`
	coins := []string{"GOOD-USD", "OTHER-USD"}
	sinkErr := errors.New("sink closed")
	writes := 0
	emit := func(record) error { writes++; return sinkErr }
	for _, raw := range []string{`{"markets":[` + good + `,`, `{"markets":null}`, `{"markets":{}}`} {
		if err := emitArcusMarketContexts(coins, 100, 105, time.UnixMilli(105), []byte(raw), emit); err == nil || writes != 0 {
			t.Fatalf("invalid envelope accepted: writes=%d, err=%v", writes, err)
		}
	}
	raw := []byte(`{"markets":[` + good + `,{"marketDisplayName":"OTHER-USD","markPrice":"11"}]}`)
	if err := emitArcusMarketContexts(coins, 106, 105, time.UnixMilli(105), raw, emit); err == nil || writes != 0 {
		t.Fatalf("reversed request clocks accepted: writes=%d, err=%v", writes, err)
	}
	if err := emitArcusMarketContexts(coins, 100, 105, time.UnixMilli(105), raw, emit); !errors.Is(err, sinkErr) || writes != 1 {
		t.Fatalf("sink failure did not stop the batch: writes=%d, err=%v", writes, err)
	}
}

func TestArcusFundingCaptureFinalizesRequiredMarkets(t *testing.T) {
	const nvda = `{"marketDisplayName":"NVDA-USD","markPrice":"150.20"}`
	const sndk = `{"marketDisplayName":"SNDK-USD","markPrice":"42.55"}`
	cases := []struct {
		name, markets, wantError    string
		failHistory, recoverHistory bool
	}{
		{name: "complete", markets: nvda + "," + sndk},
		{name: "missing_market", markets: nvda, wantError: "no market context from arcus_funding SNDK-USD"},
		{name: "malformed_market", markets: nvda + `,{"marketDisplayName":"SNDK-USD","markPrice":42}`, wantError: "no market context from arcus_funding SNDK-USD"},
		{name: "duplicate_market", markets: nvda + "," + sndk + "," + sndk, wantError: "no market context from arcus_funding SNDK-USD"},
		{name: "unrelated_market", markets: nvda + "," + sndk + `,{"marketDisplayName":"OTHER-USD","markPrice":42}`},
		{name: "history_missing", markets: nvda + "," + sndk, failHistory: true, wantError: "no funding history from arcus_funding NVDA-USD"},
		{name: "history_recovers", markets: nvda + "," + sndk, failHistory: true, recoverHistory: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			var marketPolls atomic.Int32
			stopAt := int32(2)
			if tc.recoverHistory {
				stopAt = 3
			}
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				switch r.URL.Path {
				case "/v1/markets":
					// A second request starts only after the first poll has finished publishing.
					if marketPolls.Add(1) == stopAt {
						cancel()
						return
					}
					_, _ = fmt.Fprintf(w, `{"markets":[%s]}`, tc.markets)
				case "/v1/fundingRates":
					if tc.failHistory && r.URL.Query().Get("market") == "NVDA-USD" && marketPolls.Load() == 1 {
						http.Error(w, "synthetic timeout", http.StatusServiceUnavailable)
						return
					}
					_, _ = fmt.Fprintf(w, `{"fundingRates":[{"market":%q,"time":1800000000000000,"fundingRate":"0.00012"}]}`, r.URL.Query().Get("market"))
				default:
					http.NotFound(w, r)
				}
			}))
			defer srv.Close()

			sources, err := arcusFundingSubscriptions("NVDA-USD,SNDK-USD", "", time.Minute)
			if err != nil {
				t.Fatal(err)
			}
			sources[0].url = srv.URL + "/v1/markets"
			sources[0].snapshotURL = srv.URL + "/v1/fundingRates"
			sources[0].interval = time.Millisecond
			path := filepath.Join(t.TempDir(), "funding.ndjson")
			out, err := openCaptureOutput(path, false)
			if err != nil {
				t.Fatal(err)
			}
			captureErr := captureWithTiming(ctx, sources, out, true)
			if err := out.Close(); err != nil {
				t.Fatal(err)
			}
			if marketPolls.Load() != stopAt {
				t.Fatal("capture did not complete its first Arcus funding poll")
			}
			rows := decodeCaptureRows(t, path)
			hasEnd := len(rows) > 0 && rows[len(rows)-1].Source == "collector" && rows[len(rows)-1].Event == "end"
			history := make(map[string]map[uint64]bool)
			contexts := make(map[string]int)
			disconnects := 0
			for _, row := range rows {
				if row.Source != "arcus_funding" {
					continue
				}
				if row.Event == "disconnect" {
					disconnects++
					continue
				}
				var payload struct {
					Contents struct {
						Kind string `json:"ctxKind"`
					}
				}
				if err := json.Unmarshal(row.Payload, &payload); err != nil {
					t.Fatal(err)
				}
				if payload.Contents.Kind == "market_ctx" {
					contexts[row.Market]++
				}
				if payload.Contents.Kind == "hourly_funding_history" {
					if history[row.Market] == nil {
						history[row.Market] = make(map[uint64]bool)
					}
					history[row.Market][row.Timing.ConnectionEpoch] = true
				}
			}
			if tc.failHistory && (disconnects != 1 || !history["SNDK-USD"][1] || history["NVDA-USD"][1]) {
				t.Fatalf("partial epoch evidence lost: disconnects=%d, history=%v", disconnects, history)
			}
			if tc.recoverHistory && !history["NVDA-USD"][2] {
				t.Fatalf("missing recovered funding history: %v", history)
			}
			if tc.wantError != "" {
				if !tc.failHistory && (disconnects != 1 || contexts["NVDA-USD"] != 1 || contexts["SNDK-USD"] != 0) {
					t.Fatalf("partial market evidence lost: disconnects=%d, contexts=%v", disconnects, contexts)
				}
				if captureErr == nil || captureErr.Error() != tc.wantError || hasEnd {
					t.Fatalf("expected missing-market rejection without footer, got error %v, footer %t", captureErr, hasEnd)
				}
				return
			}
			if !tc.failHistory && disconnects != 0 {
				t.Fatalf("complete context and history caused %d disconnects", disconnects)
			}
			if captureErr != nil || !hasEnd {
				t.Fatalf("expected successful finalization, got error %v, footer %t", captureErr, hasEnd)
			}
			published := make(map[string]int)
			for _, row := range rows {
				if row.Source == "arcus_funding" && row.Event == "message" {
					published[row.Market]++
				}
			}
			if !tc.recoverHistory && (published["NVDA-USD"] != 2 || published["SNDK-USD"] != 2) {
				t.Fatalf("missing persisted Arcus funding context or history: %v", published)
			}
		})
	}
}
