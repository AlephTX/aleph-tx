// perp-capture records public WebSocket publications and REST snapshots with their receipt times.
package main

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"log"
	"net/http"
	"net/url"
	"os"
	"os/signal"
	"slices"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/internal/wsutil"
	"github.com/coder/websocket"
	"github.com/coder/websocket/wsjson"
	"github.com/tidwall/gjson"
)

type record struct {
	arcusPublication arcusFundingPublication
	Timing           *captureTiming `json:"capture_timing,omitempty"`
	received         time.Time
	epoch            uint64
	Source           string          `json:"source"`
	Event            string          `json:"event"`
	ReceivedAt       int64           `json:"received_at_ms"`
	AvailableAt      int64           `json:"available_at_ms"`
	RequestSentAt    int64           `json:"request_sent_at_ms,omitempty"`
	Market           string          `json:"market,omitempty"`
	Payload          json.RawMessage `json:"payload,omitempty"`
}

type lighterSubscription struct {
	Type    string `json:"type"`
	Channel string `json:"channel"`
}

type subscription struct {
	source, url       string
	market            string
	requests          []any
	coins             []string
	interval          time.Duration
	fundingSchedule   *fundingSchedule
	clockRefresh      time.Duration
	firstClockRefresh time.Time
	clockProbe        bool
	readTimeout       time.Duration
	healthyUptime     time.Duration
	snapshotURL       string
}

const (
	maxMarketsPerSource          = 32
	wsWriteTimeout               = 5 * time.Second
	defaultHealthyReconnectAfter = 30 * time.Second
	initialReconnectBackoff      = 250 * time.Millisecond
	maxReconnectBackoff          = 15 * time.Second
)

var (
	errClockRefresh       = errors.New("refresh Lighter subscription clock evidence")
	errCaptureInterrupted = errors.New("capture interrupted by signal")
)

func signalContext(parent context.Context, sigs ...os.Signal) (context.Context, func()) {
	ctx, cancel := context.WithCancelCause(parent)
	sigCh := make(chan os.Signal, 1)
	signal.Notify(sigCh, sigs...)
	done := make(chan struct{})
	var once sync.Once
	go func() {
		select {
		case sig := <-sigCh:
			cancel(fmt.Errorf("%w: %s", errCaptureInterrupted, sig))
		case <-done:
		case <-ctx.Done():
		}
	}()
	stop := func() {
		once.Do(func() {
			signal.Stop(sigCh)
			close(done)
			cancel(nil)
		})
	}
	return ctx, stop
}

func symbols(raw string) ([]string, error) {
	if raw == "" {
		return nil, nil
	}
	items := strings.Split(raw, ",")
	if len(items) > maxMarketsPerSource {
		return nil, fmt.Errorf("at most %d markets per source", maxMarketsPerSource)
	}
	seen := make(map[string]bool)
	for _, item := range items {
		if len(item) == 0 || len(item) > 40 || strings.ContainsAny(item, " \t\n") || seen[item] {
			return nil, fmt.Errorf("invalid or duplicate market %q", item)
		}
		seen[item] = true
	}
	return items, nil
}

func perpetualSymbols(raw string) ([]string, error) {
	coins, err := symbols(raw)
	if err != nil {
		return nil, err
	}
	for _, coin := range coins {
		if strings.IndexFunc(coin, func(r rune) bool {
			return !('A' <= r && r <= 'Z' || 'a' <= r && r <= 'z' ||
				'0' <= r && r <= '9' || r == '-' || r == '_')
		}) >= 0 {
			return nil, fmt.Errorf("invalid perpetual market %q", coin)
		}
	}
	return coins, nil
}

func subscriptions(lighter, hl, coinbase, arcus, bulk, arcusWS, bulkWS string, snapshotInterval, clockRefresh time.Duration, hlFastBook bool) ([]subscription, error) {
	sources := []subscription{
		{source: "lighter", url: "wss://mainnet.zklighter.elliot.ai/stream", clockRefresh: clockRefresh},
		{source: "hyperliquid", url: "wss://api.hyperliquid.xyz/ws"},
		{source: "coinbase", url: "wss://ws-feed.exchange.coinbase.com"},
	}
	for i, raw := range []string{lighter, hl, coinbase} {
		items, err := symbols(raw)
		if err != nil {
			return nil, err
		}
		if len(items) == 0 {
			continue
		}
		source := &sources[i]
		source.coins = items
		for _, item := range items {
			switch source.source {
			case "lighter":
				id, err := strconv.ParseUint(item, 10, 16)
				if err != nil {
					return nil, fmt.Errorf("lighter market ID %q: %w", item, err)
				}
				for _, channel := range []string{"order_book", "market_stats"} {
					source.requests = append(source.requests, lighterSubscription{
						Type: "subscribe", Channel: fmt.Sprintf("%s/%d", channel, id),
					})
				}
			case "hyperliquid":
				for _, channel := range []string{"l2Book", "bbo", "activeAssetCtx"} {
					request := map[string]any{"type": channel, "coin": item}
					if channel == "l2Book" && hlFastBook {
						request["fast"] = true
					}
					source.requests = append(source.requests, map[string]any{
						"method": "subscribe", "subscription": request,
					})
				}
			case "coinbase":
				source.requests = []any{map[string]any{
					"type": "subscribe", "product_ids": items, "channels": []string{"ticker"},
				}}
			}
		}
	}
	var enabled []subscription
	for _, source := range sources {
		if len(source.requests) != 0 {
			enabled = append(enabled, source)
		}
	}
	if snapshotInterval != 0 {
		coins, err := symbols(hl)
		if err != nil {
			return nil, err
		}
		if len(coins) == 0 || len(coins) > 4 || snapshotInterval < time.Second {
			return nil, errors.New("Hyperliquid snapshots need one to four coins and at least a 1s interval")
		}
		enabled = append(enabled, subscription{
			source: "hyperliquid_snapshot", url: "https://api.hyperliquid.xyz/info",
			coins: coins, interval: snapshotInterval,
		})
	}
	for _, rest := range []struct{ markets, source, url string }{
		{arcus, "arcus_snapshot", "https://api.arcus.xyz/v1/l2OrderBook"},
		{bulk, "bulk_snapshot", "https://mainnet-api1.bulk.trade/api/v1/l2book"},
	} {
		coins, err := perpetualSymbols(rest.markets)
		if err != nil {
			return nil, err
		}
		if len(coins) > 4 {
			return nil, fmt.Errorf("%s supports at most four markets", rest.source)
		}
		if len(coins) > 0 {
			enabled = append(enabled, subscription{
				source: rest.source, url: rest.url, coins: coins, interval: time.Second,
			})
		}
	}
	for _, ws := range []struct{ markets, name, url string }{
		{arcusWS, "arcus", "wss://api.arcus.xyz/v1/ws"},
		{bulkWS, "bulk", "wss://mainnet-ws1.bulk.trade"},
	} {
		coins, err := perpetualSymbols(ws.markets)
		if err != nil {
			return nil, err
		}
		if len(coins) == 0 {
			continue
		}
		source := subscription{source: ws.name, url: ws.url, coins: coins}
		if ws.name == "arcus" {
			source.requests = arcusBookRequests(coins)
		} else {
			books := make([]map[string]any, 0, len(coins))
			for _, coin := range coins {
				books = append(books, map[string]any{
					"type": "l2Snapshot", "symbol": coin, "nlevels": 20,
				})
			}
			source.requests = []any{map[string]any{"method": "subscribe", "subscription": books}}
		}
		enabled = append(enabled, source)
	}
	return enabled, nil
}

func pollSnapshots(ctx context.Context, source subscription, emit func(record) error) error {
	client := &http.Client{
		Timeout:       5 * time.Second,
		CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
	}
	defer client.CloseIdleConnections()
	if source.fundingSchedule != nil {
		return pollSpacedFunding(ctx, source, client, emit)
	}
	if source.source == "arcus_funding" && source.interval > 0 {
		return pollArcusFundingAndCtx(ctx, source, client, emit)
	}
	ctx, cancel := context.WithCancelCause(ctx)
	defer cancel(nil)
	var workers sync.WaitGroup
	for idx, coin := range source.coins {
		workers.Go(func() {
			if idx > 0 && source.source == "hyperliquid_funding" {
				timer := time.NewTimer(time.Duration(idx) * 80 * time.Millisecond)
				select {
				case <-ctx.Done():
					timer.Stop()
					cancel(ctx.Err())
					return
				case <-timer.C:
				}
			}
			cancel(pollSnapshotCoin(ctx, source, coin, client, emit))
		})
	}
	workers.Wait()
	return context.Cause(ctx)
}

func snapshotRequest(ctx context.Context, source subscription, coin string, sent int64) (*http.Request, error) {
	switch source.source {
	case "hyperliquid_funding":
		return hyperliquidFundingRequest(ctx, source.url, coin, sent)
	case "hyperliquid_snapshot":
		query, err := json.Marshal(map[string]string{"type": "l2Book", "coin": coin})
		if err != nil {
			return nil, err
		}
		req, err := http.NewRequestWithContext(ctx, http.MethodPost, source.url, bytes.NewReader(query))
		if err == nil {
			req.Header.Set("Content-Type", "application/json")
		}
		return req, err
	case "arcus_snapshot":
		endpoint := source.url + "/" + url.PathEscape(coin) + "?nLevels=20"
		return http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	case "bulk_snapshot":
		query := url.Values{"type": {"l2book"}, "coin": {coin}, "nlevels": {"20"}}
		return http.NewRequestWithContext(ctx, http.MethodGet, source.url+"?"+query.Encode(), nil)
	default:
		return nil, fmt.Errorf("unsupported snapshot source %q", source.source)
	}
}

type snapshotPayload struct {
	Channel string          `json:"channel,omitempty"`
	Market  string          `json:"market,omitempty"`
	Data    json.RawMessage `json:"data"`
}

func fetchSnapshotCoin(ctx context.Context, source subscription, coin string, client *http.Client, emit func(record) error) error {
	sent := consistentNow().UnixMilli()
	request, err := snapshotRequest(ctx, source, coin, sent)
	if err != nil {
		return err
	}
	traced, reportRows := traceEgress(request, source.source)
	if reportRows != nil {
		defer reportRows(-1) // Close an unanswered history on every error path.
	}
	response, err := client.Do(traced)
	if err != nil {
		return fmt.Errorf("snapshot %s: %w", coin, err)
	}
	body, readErr := io.ReadAll(io.LimitReader(response.Body, (1<<20)+1))
	receivedTime := consistentNow()
	received := receivedTime.UnixMilli()
	closeErr := response.Body.Close()
	if err := errors.Join(readErr, closeErr); err != nil {
		return err
	}
	if response.StatusCode != http.StatusOK || len(body) > 1<<20 {
		return fmt.Errorf("invalid %s for %s: HTTP %d", source.source, coin, response.StatusCode)
	}
	if source.source == "hyperliquid_funding" {
		if err := emitHyperliquidFunding(source, coin, sent, received, body, reportRows, func(row record) error { row.received = receivedTime; return emit(row) }); err != nil {
			return err
		}
	} else {
		snapshot := snapshotPayload{Data: body}
		if source.source == "hyperliquid_snapshot" {
			snapshot.Channel = "l2Book"
		} else {
			// Arcus snapshots do not echo the symbol. Archive the requested market.
			snapshot.Market = coin
		}
		payload, err := json.Marshal(snapshot)
		if err != nil {
			return err
		}
		if err := emit(record{Source: source.source, Event: "message", ReceivedAt: received, received: receivedTime, Payload: payload}); err != nil {
			return err
		}
	}
	return nil
}

func pollSnapshotCoin(ctx context.Context, source subscription, coin string, client *http.Client, emit func(record) error) error {
	ticker := time.NewTicker(source.interval)
	defer ticker.Stop()
	for {
		if err := fetchSnapshotCoin(ctx, source, coin, client, emit); err != nil {
			return err
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-ticker.C:
		}
	}
}

func writeJSONWithTimeout(ctx context.Context, conn *websocket.Conn, payload any) error {
	writeCtx, cancel := context.WithTimeout(ctx, wsWriteTimeout)
	defer cancel()
	return wsjson.Write(writeCtx, conn, payload)
}

func connect(ctx context.Context, source subscription, emit func(record) error) error {
	dialCtx, cancel := context.WithTimeout(ctx, 8*time.Second)
	conn, _, err := websocket.Dial(dialCtx, source.url, &websocket.DialOptions{
		HTTPHeader: http.Header{"User-Agent": {"AlephTX-public-capture/1.0"}},
	})
	cancel()
	if err != nil {
		return fmt.Errorf("dial: %w", err)
	}
	var stopKeepalive func()
	defer func() {
		// Close the socket before joining keepalive so any in-flight ping/write unblocks at once.
		_ = conn.CloseNow()
		if stopKeepalive != nil {
			stopKeepalive()
		}
	}()
	conn.SetReadLimit(1 << 20)
	if source.isHyperliquidWS() || source.source == "binance" || source.source == "arcus_trades" {
		now := consistentNow()
		if err := emit(record{Source: source.source, Market: source.market, Event: "connected", ReceivedAt: now.UnixMilli(), received: now}); err != nil {
			return err
		}
	}
	subscriptionSends := make(map[string]time.Time)
	for _, request := range source.requests {
		if sub, ok := request.(lighterSubscription); ok {
			subscriptionSends[sub.Channel] = consistentNow()
		}
		if err := writeJSONWithTimeout(ctx, conn, request); err != nil {
			return fmt.Errorf("subscribe: %w", err)
		}
	}
	if source.source == "backpack" {
		if err := backpackSnapshot(ctx, source, emit); err != nil {
			return err
		}
	}
	var heartbeat []byte
	if source.isHyperliquidWS() {
		heartbeat = []byte(`{"method":"ping"}`)
	}
	stopKeepalive = wsutil.StartKeepalive(ctx, source.source, conn, 15*time.Second, heartbeat)

	nonces := make(map[string]uint64)
	var extendedSequence, backpackSequence uint64
	acknowledged := make(map[string]bool)
	for {
		readCtx, cancelRead := ctx, func() {}
		isTradeStream := source.source == "extended_trades" || source.source == "hyperliquid_trades" ||
			source.source == "arcus_trades" || source.source == "lighter_trades" || source.source == "lighter_robinhood_trades"
		if !isTradeStream {
			timeout := source.readTimeout
			if timeout == 0 {
				timeout = 30 * time.Second
			}
			if timeout > 0 {
				readCtx, cancelRead = context.WithTimeout(ctx, timeout)
			}
		}
		// An inactive market can have no trades while the transport is healthy.
		// The keepalive closes an unresponsive connection and wakes this read.
		_, raw, err := conn.Read(readCtx)
		received := consistentNow()
		cancelRead()
		if err != nil {
			return fmt.Errorf("read: %w", err)
		}
		var header struct {
			Type    string `json:"type"`
			Channel string `json:"channel"`
			Book    *struct {
				Nonce      uint64 `json:"nonce"`
				BeginNonce uint64 `json:"begin_nonce"`
			} `json:"order_book"`
		}
		if err := json.Unmarshal(raw, &header); err != nil {
			return fmt.Errorf("decode: %w", err)
		}
		if header.Type == "ping" {
			if err := writeJSONWithTimeout(ctx, conn, map[string]string{"type": "pong"}); err != nil {
				return fmt.Errorf("pong: %w", err)
			}
			continue
		}
		if header.Type == "error" || header.Channel == "error" {
			return errors.New("public subscription rejected")
		}
		switch source.source {
		case "binance":
			raw, err = publicBinanceBBO(raw, source.market)
			if err != nil {
				return err
			}
		case "hyperliquid", "hyperliquid_trades":
			publication, err := hyperliquidPublication(source, header.Channel, raw, acknowledged)
			if err != nil {
				return err
			}
			if publication.Event != "" {
				publication.ReceivedAt = received.UnixMilli()
				publication.received = received
				if err := emit(publication); err != nil {
					return err
				}
			}
			continue
		case "extended", "extended_trades", "extended_index":
			next, err := extendedPublication(raw, source, extendedSequence)
			if err != nil {
				return err
			}
			extendedSequence = next
		case "backpack":
			raw, backpackSequence, err = backpackPublication(raw, source, backpackSequence)
			if err != nil {
				return err
			}
		case "lighter_trades", "lighter_robinhood_trades":
			if header.Type != "subscribed/trade" && header.Type != "update/trade" {
				continue
			}
			raw, err = publicLighterTrades(raw)
			if err != nil {
				return err
			}
		case "arcus_trades":
			publication, err := arcusTradePublication(source, raw, acknowledged)
			if err != nil {
				return err
			}
			if publication.Event != "" {
				publication.ReceivedAt = received.UnixMilli()
				publication.received = received
				if err := emit(publication); err != nil {
					return err
				}
			}
			continue
		case "arcus":
			if !isArcusBookChannel(header.Channel) || !slices.Contains(source.coins, gjson.GetBytes(raw, "id").String()) ||
				(header.Type != "subscribed" && header.Type != "channel_data") {
				continue
			}
		case "bulk":
			// The server can append depth parameters to the topic. The
			// snapshot carries the native market identity independently.
			if header.Type != "l2Snapshot" ||
				!slices.Contains(source.coins, gjson.GetBytes(raw, "data.book.symbol").String()) {
				continue
			}
		default:
			switch header.Type {
			case "subscribed/order_book", "update/order_book", "subscribed/market_stats", "update/market_stats", "ticker":
			default:
				if header.Channel != "l2Book" && header.Channel != "bbo" && header.Channel != "activeAssetCtx" {
					continue
				}
			}
		}
		row := record{Source: source.source, Market: source.market, Event: "message", ReceivedAt: received.UnixMilli(), received: received, Payload: raw}
		if isLighterBookSource(source.source) && strings.HasPrefix(header.Type, "subscribed/") {
			channel := strings.Replace(header.Channel, ":", "/", 1)
			if sent, ok := subscriptionSends[channel]; ok {
				delete(subscriptionSends, channel)
				// A clock step between send and receive invalidates the bracket.
				if validClockBracket(sent, received) {
					row.RequestSentAt = sent.UnixMilli()
				}
			}
		}
		if err := emit(row); err != nil {
			return err
		}
		// Record the gap before reconnecting so the compiler invalidates the
		// previous book. A new connection starts with a fresh snapshot.
		if isLighterBookSource(source.source) && (header.Type == "subscribed/order_book" || header.Type == "update/order_book") {
			if header.Book == nil || header.Book.Nonce == 0 {
				return errors.New("missing Lighter book nonce")
			}
			prior := nonces[header.Channel]
			if header.Type == "subscribed/order_book" {
				nonces[header.Channel] = header.Book.Nonce
			} else if header.Book.Nonce > prior {
				if prior == 0 || header.Book.BeginNonce != prior {
					return fmt.Errorf("Lighter book nonce gap on %s", header.Channel)
				}
				nonces[header.Channel] = header.Book.Nonce
			}
		}
	}
}

func runSource(ctx context.Context, source subscription, emit func(record) error) error {
	if source.interval > 0 {
		return pollSnapshots(ctx, source, emit)
	}
	if source.clockRefresh == 0 {
		return connect(ctx, source, emit)
	}
	ctx, cancel := context.WithDeadlineCause(ctx, source.nextClockRefresh(time.Now()), errClockRefresh)
	defer cancel()
	err := connect(ctx, source, emit)
	if errors.Is(context.Cause(ctx), errClockRefresh) {
		return errClockRefresh
	}
	return err
}

func capture(ctx context.Context, sources []subscription, out syncWriter) error {
	return captureWithTiming(ctx, sources, out, false)
}

func captureWithTiming(ctx context.Context, sources []subscription, out syncWriter, precise bool) error {
	return captureWithRotation(ctx, sources, out, nil, precise, 0)
}

func captureWithRotation(ctx context.Context, sources []subscription, out syncWriter, rolling *rollingCaptureOutput, precise bool, segmentDuration time.Duration) error {
	return captureWithOptions(ctx, sources, out, rolling, "", precise, segmentDuration, false)
}

type finalizationKind uint8

const (
	finalizeSingleMarket finalizationKind = iota
	finalizePerCoin
	finalizeArcusFunding
)

func sourceFinalizationKind(source string) (finalizationKind, bool) {
	switch source {
	case "arcus_funding":
		return finalizeArcusFunding, true
	case "hyperliquid", "hyperliquid_funding", "hyperliquid_trades", "arcus_trades":
		return finalizePerCoin, true
	case "lighter", "lighter_trades", "lighter_robinhood", "lighter_robinhood_trades",
		"coinbase", "arcus", "bulk", "hyperliquid_snapshot", "arcus_snapshot", "bulk_snapshot",
		"extended", "extended_trades", "extended_index", "backpack", "binance":
		return finalizeSingleMarket, true
	default:
		return 0, false
	}
}

func sourceRequiresExplicitMarket(source string) bool {
	switch source {
	case "extended", "extended_trades", "extended_index", "backpack", "binance":
		return true
	default:
		return false
	}
}

func validateUniqueWorkerKeys(sources []subscription) error {
	type workerKey struct {
		source     string
		market     string
		clockProbe bool
	}
	seen := make(map[workerKey]struct{}, len(sources))
	for _, s := range sources {
		key := workerKey{source: s.source, market: s.market, clockProbe: s.clockProbe}
		if _, dup := seen[key]; dup {
			return fmt.Errorf("duplicate capture worker identity (%s, %q, clock_probe=%v)", s.source, s.market, s.clockProbe)
		}
		seen[key] = struct{}{}
	}
	return nil
}

func validateCaptureSources(sources []subscription) error {
	if err := validateUniqueWorkerKeys(sources); err != nil {
		return err
	}
	for _, s := range sources {
		if s.url == "" {
			return fmt.Errorf("capture source %s (%q) missing endpoint URL", s.source, s.market)
		}
		if s.clockProbe {
			if !isLighterBookSource(s.source) {
				return fmt.Errorf("clock probe is only supported for Lighter domains, got %s", s.source)
			}
			continue
		}
		kind, ok := sourceFinalizationKind(s.source)
		if !ok {
			return fmt.Errorf("unsupported capture source %q", s.source)
		}
		switch kind {
		case finalizeArcusFunding:
			if len(s.coins) == 0 || s.interval <= 0 {
				return fmt.Errorf("capture source %s requires non-empty coins and positive interval", s.source)
			}
		case finalizePerCoin:
			if len(s.coins) == 0 {
				return fmt.Errorf("capture source %s requires non-empty coins for per-coin finalization", s.source)
			}
		case finalizeSingleMarket:
			if sourceRequiresExplicitMarket(s.source) && s.market == "" {
				return fmt.Errorf("capture source %s requires non-empty market", s.source)
			}
		}
	}
	return nil
}

func captureWithOptions(ctx context.Context, sources []subscription, out syncWriter, rolling *rollingCaptureOutput, outputPath string, precise bool, segmentDuration time.Duration, premiumLog1m bool) error {
	if err := validateCaptureSources(sources); err != nil {
		return err
	}
	if rolling != nil {
		out = rolling
	}
	var pLog *premium1mLogger
	if premiumLog1m && outputPath != "" {
		var err error
		pLog, err = openPremium1mLogger(outputPath)
		if err != nil {
			return err
		}
		defer func() {
			if pLog != nil && !pLog.closed {
				_ = pLog.Abort()
			}
		}()
	}
	clock, err := newCaptureClock()
	if err != nil {
		return err
	}
	var workers sync.WaitGroup
	ctx, cancel := context.WithCancelCause(ctx)
	// LIFO: cancel unblocks workers first, then Wait drains them before returning.
	defer workers.Wait()
	defer cancel(nil)
	queue := make(chan record, 16384)
	emit := func(row record) error {
		select {
		case queue <- row:
			return nil
		case <-ctx.Done():
			return context.Cause(ctx)
		default:
			err := errors.New("capture queue full, recording incomplete")
			cancel(err)
			return err
		}
	}
	for _, source := range sources {
		if source.clockProbe {
			workers.Go(func() {
				runLighterClockProbeLoop(ctx, source, emit)
			})
			continue
		}
		workers.Go(func() {
			if source.clockRefresh > 0 && source.firstClockRefresh.IsZero() {
				// Anchor refresh phase once per worker so transient disconnects never drift cadence.
				source.firstClockRefresh = time.Now().Add(source.clockRefresh)
			}
			healthyThreshold := source.healthyUptime
			if healthyThreshold <= 0 {
				healthyThreshold = defaultHealthyReconnectAfter
			}
			backoff := initialReconnectBackoff
			var epoch uint64
			for ctx.Err() == nil {
				start := consistentNow()
				epoch++
				epochEmit := func(row record) error { row.epoch = epoch; return emit(row) }
				err := runSource(ctx, source, epochEmit)
				if ctx.Err() != nil {
					return
				}
				log.Printf("%s: %v", source.source, err)
				event := "disconnect"
				if errors.Is(err, errClockRefresh) {
					event = "clock_refresh"
				}
				now := consistentNow()
				if epochEmit(record{Source: source.source, Market: source.market, Event: event, ReceivedAt: now.UnixMilli(), received: now}) != nil {
					return
				}
				if event == "clock_refresh" {
					backoff = initialReconnectBackoff
					continue
				}
				if time.Since(start) > healthyThreshold {
					// First reconnect after healthy uptime is immediate to avoid >=1s trade outages.
					backoff = initialReconnectBackoff
					continue
				}
				timer := time.NewTimer(backoff)
				select {
				case <-ctx.Done():
					timer.Stop()
					return
				case <-timer.C:
					backoff = min(maxReconnectBackoff, 2*backoff)
				}
			}
		})
	}
	go func() { workers.Wait(); close(queue) }()

	writer := bufio.NewWriterSize(out, 256*1024)
	encoder := json.NewEncoder(writer)
	var last int64
	counts := make(map[string]int)
	arcusCoverage := make(map[string]arcusFundingPublication)
	writeAt := func(row *record, now time.Time) error {
		row.AvailableAt = now.UnixMilli()
		if precise {
			if err := clock.stamp(row, now); err != nil {
				return err
			}
		}
		if row.AvailableAt < last || row.AvailableAt < row.ReceivedAt {
			return errors.New("wall clock moved backwards during capture")
		}
		last = row.AvailableAt
		return encoder.Encode(row)
	}

	segStarted := consistentNow()
	segIdx := 0
	if rolling != nil && segmentDuration > 0 {
		startPayload, _ := json.Marshal(map[string]any{"segment_index": 0})
		if err := writeAt(&record{
			Source:     "collector",
			Event:      "segment_start",
			ReceivedAt: segStarted.UnixMilli(),
			received:   segStarted,
			Payload:    startPayload,
		}, segStarted); err != nil {
			cancel(err)
			return err
		}
	}

	for row := range queue {
		now := consistentNow()
		if rolling != nil && segmentDuration > 0 && now.Sub(segStarted) >= segmentDuration {
			endPayload, _ := json.Marshal(map[string]any{"segment_index": segIdx, "continued": true})
			if err := writeAt(&record{
				Source:     "collector",
				Event:      "segment_end",
				ReceivedAt: now.UnixMilli(),
				received:   now,
				Payload:    endPayload,
			}, now); err != nil {
				cancel(err)
				return err
			}
			if err := writer.Flush(); err != nil {
				cancel(err)
				return err
			}
			prevBase, nextIdx, err := rolling.Rotate()
			if err != nil {
				cancel(err)
				return err
			}
			segIdx = nextIdx
			writer.Reset(rolling)
			encoder = json.NewEncoder(writer)
			segStarted = consistentNow()
			startPayload, _ := json.Marshal(map[string]any{
				"segment_index": segIdx,
				"prev_segment":  prevBase,
			})
			if err := writeAt(&record{
				Source:     "collector",
				Event:      "segment_start",
				ReceivedAt: segStarted.UnixMilli(),
				received:   segStarted,
				Payload:    startPayload,
			}, segStarted); err != nil {
				cancel(err)
				return err
			}
			log.Printf("sealed rolling segment %s -> opened segment %d", prevBase, segIdx)
			now = consistentNow()
		}
		if err := writeAt(&row, now); err != nil {
			cancel(err)
			return err
		}
		if pLog != nil {
			if err := pLog.observe(row); err != nil {
				cancel(err)
				return err
			}
		}
		if row.Source == "arcus_funding" && row.Event == "message" {
			arcusCoverage[row.Market] |= row.arcusPublication
		}
		if row.Event == "message" || (row.Source == "hyperliquid_trades" || row.Source == "arcus_trades") && row.Event == "subscribed" {
			counts[row.Source+"\x00"+row.Market]++
		}
	}
	// Keep successfully received publications available for diagnosis even when a
	// required source never completed. Only a fully validated capture gets a footer.
	if err := writer.Flush(); err != nil {
		return err
	}
	if err := context.Cause(ctx); err != nil &&
		!errors.Is(err, context.DeadlineExceeded) && !errors.Is(err, context.Canceled) {
		return err
	}
	for _, source := range sources {
		if source.clockProbe {
			continue
		}
		kind, ok := sourceFinalizationKind(source.source)
		if !ok {
			return fmt.Errorf("unsupported capture source %q", source.source)
		}
		switch kind {
		case finalizeArcusFunding:
			for _, coin := range source.coins {
				got := arcusCoverage[coin]
				if got&arcusMarketContext == 0 {
					return fmt.Errorf("no market context from arcus_funding %s", coin)
				}
				if source.snapshotURL != "" && got&arcusFundingHistory == 0 {
					return fmt.Errorf("no funding history from arcus_funding %s", coin)
				}
			}
		case finalizePerCoin:
			for _, coin := range source.coins {
				if counts[source.source+"\x00"+coin] == 0 {
					return fmt.Errorf("no publications from %s %s", source.source, coin)
				}
			}
		case finalizeSingleMarket:
			if counts[source.source+"\x00"+source.market] == 0 {
				return fmt.Errorf("no publications from %s %s", source.source, source.market)
			}
		}
	}
	if rolling != nil && segmentDuration > 0 {
		segEndNow := consistentNow()
		endPayload, _ := json.Marshal(map[string]any{"segment_index": segIdx, "continued": false})
		if err := writeAt(&record{
			Source:     "collector",
			Event:      "segment_end",
			ReceivedAt: segEndNow.UnixMilli(),
			received:   segEndNow,
			Payload:    endPayload,
		}, segEndNow); err != nil {
			return err
		}
	}
	now := consistentNow()
	if err := writeAt(&record{Source: "collector", Event: "end", ReceivedAt: now.UnixMilli(), received: now}, now); err != nil {
		return err
	}
	if err := writer.Flush(); err != nil {
		return err
	}
	if rolling != nil {
		if _, err := rolling.sealCurrent(); err != nil {
			return err
		}
	} else if err := out.Sync(); err != nil {
		return err
	}
	if pLog != nil {
		if err := pLog.Close(); err != nil {
			return err
		}
	}
	log.Printf("recorded publications %v", counts)
	return nil
}

func runArgs(args []string, stdout io.Writer) error {
	fs := flag.NewFlagSet("perp-capture", flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	binance := fs.String("binance", "", "comma-separated Binance USD-M USDT symbols; enables precise timing for all sources")
	precise := fs.Bool("precise-times", false, "record process identity, sequence, connection epoch and wall/monotonic nanoseconds")
	lighter := fs.String("lighter", "", "comma-separated Lighter market IDs")
	rh := fs.String("lighter-robinhood", "", "comma-separated Robinhood Chain Lighter market IDs (independent domain)")
	rhTrades := fs.Bool("lighter-robinhood-trades", false, "record Robinhood Chain Lighter public trades")
	lighterTrades := fs.Bool("lighter-trades", false, "record Lighter public trades on a separate connection")
	extended := fs.String("extended", "", "comma-separated active Extended CLOB perpetuals for public depth and trades")
	backpack := fs.String("backpack", "", "comma-separated Backpack USDC perpetuals for public depth, trades and mark prices")
	extendedIndex := fs.Bool("extended-index", false, "record Extended public index prices for the selected markets")
	hl := fs.String("hyperliquid", "", "comma-separated Hyperliquid core or HIP-3 coins")
	hlTrades := fs.Bool("hl-trades", false, "record Hyperliquid public trades and subscription acknowledgments")
	hlFunding := fs.Duration("hl-funding-interval", 0, "poll public Hyperliquid funding history (minimum 1m)")
	coinbase := fs.String("coinbase", "", "comma-separated Coinbase spot products")
	arcus := fs.String("arcus", "", "comma-separated Arcus perpetuals for 1s REST snapshots")
	bulk := fs.String("bulk", "", "comma-separated BULK perpetuals for 1s REST snapshots")
	arcusWS := fs.String("arcus-ws", "", "comma-separated Arcus perpetuals for WebSocket L2 books and event-driven BBO")
	arcusTrades := fs.Bool("arcus-trades", false, "record Arcus public trades and subscription acknowledgments")
	arcusFunding := fs.Duration("arcus-funding-interval", 0, "poll public Arcus /v1/markets context and /v1/fundingRates history (minimum 1m)")
	premiumLog1m := fs.Bool("premium-log-1m", false, "write lightweight 17-column 1-minute cross-venue premium & executable-edge CSV sidecar")
	bulkWS := fs.String("bulk-ws", "", "comma-separated BULK perpetuals for WebSocket L2 snapshots")
	snapshotInterval := fs.Duration("hl-snapshot-interval", 0, "optional Hyperliquid REST L2 interval")
	hlFastBook := fs.Bool("hl-fast-book", false, "request Hyperliquid's fast five-level WebSocket book")
	clockRefresh := fs.Duration("lighter-clock-refresh", 0, "renew the Lighter connection and clock evidence periodically")
	staggerRefresh := fs.Bool("stagger-lighter-clock-refresh", false, "offset Robinhood book refreshes by half the Core interval")
	clockProbe := fs.Bool("lighter-clock-probe", false, "probe Lighter clock evidence on an auxiliary WebSocket without disconnecting the primary stream")
	idleReadTimeout := fs.Duration("idle-read-timeout", 30*time.Second, "per-message WebSocket read timeout for non-trade streams (0 disables app timeout while 15s Ping/Pong keepalive remains active)")
	duration := fs.Duration("duration", time.Minute, "recording duration")
	segmentDuration := fs.Duration("segment-duration", 0, "optional in-process rolling segment duration (e.g. 1h); 0 writes a single file")
	path := fs.String("output", "", "new output NDJSON file (or base stem for rolling segments)")
	compressed := fs.Bool("gzip", false, "stream gzip-compressed NDJSON to the output file")
	checkOnly := fs.Bool("check", false, "validate flags and capture source contracts offline without connecting or writing files")
	if err := fs.Parse(args); err != nil {
		return err
	}
	if fs.NArg() > 0 {
		return fmt.Errorf("unexpected positional arguments: %v", fs.Args())
	}
	if (!*checkOnly && *path == "") || *duration < time.Second || *duration > 24*time.Hour {
		return errors.New("provide -output and a duration from 1s to 24h")
	}
	if *segmentDuration < 0 || (*segmentDuration > 0 && (*segmentDuration < time.Second || *segmentDuration > *duration)) {
		return errors.New("-segment-duration must be 0 or between 1s and -duration")
	}
	if *idleReadTimeout < 0 || *idleReadTimeout > time.Hour {
		return errors.New("-idle-read-timeout must be 0 or up to 1h")
	}
	if err := validateLighterClockOptions(*lighter, *rh, *clockRefresh, *staggerRefresh, *clockProbe); err != nil {
		return err
	}
	if *hlFastBook && *hl == "" {
		return errors.New("fast books need Hyperliquid markets")
	}
	if *extendedIndex && *extended == "" {
		return errors.New("-extended-index requires -extended markets")
	}
	sources, err := subscriptions(*lighter, *hl, *coinbase, *arcus, *bulk, *arcusWS, *bulkWS, *snapshotInterval, *clockRefresh, *hlFastBook)
	if err != nil {
		return err
	}
	hlSources, err := hyperliquidExtraSources(*hl, *hlTrades, *hlFunding)
	if err != nil {
		return err
	}
	sources = append(sources, hlSources...)
	arcusExtra, err := arcusTradeSubscriptions(*arcusWS, *arcus, *arcusTrades)
	if err != nil {
		return err
	}
	sources = append(sources, arcusExtra...)
	arcusFund, err := arcusFundingSubscriptions(*arcusWS, *arcus, *arcusFunding)
	if err != nil {
		return err
	}
	sources = append(sources, arcusFund...)
	rhSources, err := robinhoodSubscriptions(*rh, *rhTrades, *clockRefresh)
	if err != nil {
		return err
	}
	if *rhTrades && *rh == "" {
		return errors.New("Robinhood trades require Robinhood market IDs")
	}
	sources = append(sources, rhSources...)
	if *lighterTrades {
		source := subscription{source: "lighter_trades", url: "wss://mainnet.zklighter.elliot.ai/stream"}
		for _, raw := range strings.Split(*lighter, ",") {
			id, err := strconv.ParseUint(raw, 10, 16)
			if err != nil {
				return errors.New("Lighter trades require Lighter market IDs")
			}
			source.requests = append(source.requests, lighterSubscription{Type: "subscribe", Channel: fmt.Sprintf("trade/%d", id)})
		}
		sources = append(sources, source)
	}
	if *extended != "" {
		var extra []subscription
		var extErr error
		if *checkOnly {
			extra, extErr = extendedOfflineSubscriptions(*extended, *extendedIndex)
		} else {
			ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
			extra, extErr = extendedSubscriptions(ctx, *extended, *extendedIndex)
			cancel()
		}
		if extErr != nil {
			return extErr
		}
		sources = append(sources, extra...)
	}
	extraBackpack, err := backpackSubscriptions(*backpack)
	if err != nil {
		return err
	}
	sources = append(sources, extraBackpack...)
	extraBinance, err := binanceSubscriptions(*binance)
	if err != nil {
		return err
	}
	sources = append(sources, extraBinance...)
	if len(sources) == 0 {
		return errors.New("configure at least one public market")
	}
	if *clockProbe {
		sources, err = enableLighterClockProbes(sources, *clockRefresh)
		if err != nil {
			return err
		}
	}
	resolvedReadTimeout := *idleReadTimeout
	if resolvedReadTimeout == 0 {
		resolvedReadTimeout = -1 // explicitly disable app read timeout while keeping 15s RFC6455 Ping/Pong
	}
	for i := range sources {
		sources[i].readTimeout = resolvedReadTimeout
	}
	if err := configureFundingSchedule(sources, *duration, os.Getenv("ALEPH_SPREAD_FUNDING_HISTORY")); err != nil {
		return err
	}
	if *staggerRefresh {
		staggerLighterClockRefresh(sources, time.Now())
	}
	usePrecise := *precise || *binance != "" || *segmentDuration > 0
	if err := validateCaptureSources(sources); err != nil {
		return err
	}
	if *checkOnly {
		return json.NewEncoder(stdout).Encode(struct {
			Status  string `json:"status"`
			Sources int    `json:"sources"`
			Precise bool   `json:"precise"`
		}{
			Status:  "OK",
			Sources: len(sources),
			Precise: usePrecise,
		})
	}
	ctx, stop := signalContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	ctx, cancel := context.WithTimeout(ctx, *duration)
	defer cancel()
	if *segmentDuration > 0 {
		rolling, err := openRollingCaptureOutput(*path, *compressed)
		if err != nil {
			return err
		}
		if err := captureWithOptions(ctx, sources, nil, rolling, *path, usePrecise, *segmentDuration, *premiumLog1m); err != nil {
			return errors.Join(err, rolling.Abort())
		}
		return nil
	}
	out, err := openCaptureOutput(*path, *compressed)
	if err != nil {
		return err
	}
	return errors.Join(captureWithOptions(ctx, sources, out, nil, *path, usePrecise, 0, *premiumLog1m), out.Close())
}

func run() error {
	return runArgs(os.Args[1:], os.Stdout)
}

func main() {
	finishBoundary := startEgressBoundary()
	err := run()
	finishBoundary(err == nil)
	if err != nil {
		log.Fatal(err)
	}
}
