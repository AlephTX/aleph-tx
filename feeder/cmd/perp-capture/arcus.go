package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net/http"
	"net/url"
	"slices"
	"strconv"
	"strings"
	"time"
)

type arcusTradeSubscribe struct {
	Type    string `json:"type"`
	Channel string `json:"channel"`
	ID      string `json:"id"`
}

// arcusBookRequests subscribes each market to the ~200 ms `l2Orderbook`
// snapshot (depth) and the event-driven `bbo` channel (top of book). Both are
// archived under the "arcus" source; the raw payload's "channel" field keeps
// them distinguishable, and existing book consumers select l2Orderbook only.
func arcusBookRequests(coins []string) []any {
	requests := make([]any, 0, 2*len(coins))
	for _, coin := range coins {
		requests = append(requests,
			map[string]any{"type": "subscribe", "channel": "l2Orderbook", "id": coin, "nLevels": 20},
			map[string]any{"type": "subscribe", "channel": "bbo", "id": coin},
		)
	}
	return requests
}

func isArcusBookChannel(channel string) bool {
	return channel == "l2Orderbook" || channel == "bbo"
}

type arcusSubscribedAck struct {
	Channel string `json:"channel"`
	ID      string `json:"id"`
}

// Keep exact public market fields without maker/taker wallet addresses or order IDs.
type arcusPublicTrade struct {
	MarketDisplayName string  `json:"marketDisplayName"`
	MarketID          uint16  `json:"marketId"`
	Side              string  `json:"side"`
	Price             string  `json:"price"`
	Size              string  `json:"size"`
	TradeID           string  `json:"tradeId"`
	Timestamp         uint64  `json:"timestamp"`
	SequenceNumber    *uint64 `json:"sequenceNumber,omitempty"`
	TradeIndex        *uint64 `json:"tradeIndex,omitempty"`
}

const (
	arcusMarketsURL      = "https://api.arcus.xyz/v1/markets"
	arcusFundingRatesURL = "https://api.arcus.xyz/v1/fundingRates"
)

func arcusFundingSubscriptions(arcusWS, arcusREST string, interval time.Duration) ([]subscription, error) {
	if interval == 0 {
		return nil, nil
	}
	if interval < time.Minute {
		return nil, errors.New("Arcus funding polling interval must be at least 1m")
	}
	wsCoins, err := perpetualSymbols(arcusWS)
	if err != nil {
		return nil, err
	}
	restCoins, err := perpetualSymbols(arcusREST)
	if err != nil {
		return nil, err
	}
	seen := make(map[string]bool)
	var coins []string
	for _, coin := range append(wsCoins, restCoins...) {
		if !seen[coin] {
			seen[coin] = true
			coins = append(coins, coin)
		}
	}
	if len(coins) == 0 {
		return nil, errors.New("Arcus funding requires -arcus-ws or -arcus markets")
	}
	if len(coins) > maxMarketsPerSource {
		return nil, errors.New("too many Arcus funding markets per source")
	}
	return []subscription{{
		source:      "arcus_funding",
		url:         arcusMarketsURL,
		snapshotURL: arcusFundingRatesURL,
		coins:       coins,
		interval:    interval,
	}}, nil
}

type arcusFundingPublication uint8

const (
	arcusMarketContext arcusFundingPublication = 1 << iota
	arcusFundingHistory
)

// Context and history fields are decimal strings. Keep the wire precision and
// allow signed rates and scientific notation, but reject Go-only numeric syntax.
func validArcusContextNumber(raw string, positive bool) bool {
	v, err := strconv.ParseFloat(raw, 64)
	return err == nil && json.Valid([]byte(raw)) && !math.IsNaN(v) && !math.IsInf(v, 0) && (!positive || v > 0)
}

func emitArcusMarketContexts(coins []string, sent, received int64, receivedTime time.Time, raw []byte, emit func(record) error) error {
	var doc struct {
		Markets []json.RawMessage `json:"markets"`
	}
	if received < sent || json.Unmarshal(raw, &doc) != nil || doc.Markets == nil {
		return errors.New("invalid Arcus /v1/markets response")
	}
	// Index identities before decoding prices. A malformed field must not
	// discard other markets or hide a second row for the same market.
	byMarket := make(map[string]json.RawMessage, len(coins))
	var rowErr error
	for i, rawRow := range doc.Markets {
		var id struct {
			MarketDisplayName string `json:"marketDisplayName"`
		}
		if json.Unmarshal(rawRow, &id) != nil || id.MarketDisplayName == "" {
			if rowErr == nil {
				rowErr = fmt.Errorf("Arcus /v1/markets invalid market identity at row %d", i)
			}
			continue
		}
		if !slices.Contains(coins, id.MarketDisplayName) {
			continue
		}
		if _, seen := byMarket[id.MarketDisplayName]; seen {
			rawRow = nil // Ambiguous identity, regardless of order or field validity.
		}
		byMarket[id.MarketDisplayName] = rawRow
	}
	for _, coin := range coins {
		row, ok := byMarket[coin]
		if !ok {
			rowErr = errors.Join(rowErr, fmt.Errorf("Arcus /v1/markets missing configured market %s", coin))
			continue
		}
		if row == nil {
			rowErr = errors.Join(rowErr, fmt.Errorf("Arcus /v1/markets duplicate market %s", coin))
			continue
		}
		var m struct {
			OraclePrice     string `json:"oraclePrice"`
			IndexPrice      string `json:"indexPrice"`
			MarkPrice       string `json:"markPrice"`
			FundingRate     string `json:"fundingRate"`
			NextFundingRate string `json:"nextFundingRate"`
			NextFundingAt   *int64 `json:"nextFundingAt,omitempty"`
		}
		if json.Unmarshal(row, &m) != nil ||
			(m.OraclePrice != "" && !validArcusContextNumber(m.OraclePrice, true)) ||
			(m.IndexPrice != "" && !validArcusContextNumber(m.IndexPrice, true)) ||
			(m.MarkPrice != "" && !validArcusContextNumber(m.MarkPrice, true)) ||
			(m.FundingRate != "" && !validArcusContextNumber(m.FundingRate, false)) ||
			(m.NextFundingRate != "" && !validArcusContextNumber(m.NextFundingRate, false)) {
			rowErr = errors.Join(rowErr, fmt.Errorf("Arcus /v1/markets invalid context for %s", coin))
			continue
		}
		oracle := m.OraclePrice
		if oracle == "" {
			oracle = m.IndexPrice
		}
		if oracle == "" && m.MarkPrice == "" {
			rowErr = errors.Join(rowErr, fmt.Errorf("Arcus /v1/markets missing prices for %s", coin))
			continue
		}
		payload, err := json.Marshal(struct {
			Channel  string `json:"channel"`
			Type     string `json:"type"`
			ID       string `json:"id"`
			Contents struct {
				CtxKind           string `json:"ctxKind"`
				MarketDisplayName string `json:"marketDisplayName"`
				OraclePrice       string `json:"oraclePrice,omitempty"`
				IndexPrice        string `json:"indexPrice,omitempty"`
				MarkPrice         string `json:"markPrice,omitempty"`
				FundingRate       string `json:"fundingRate,omitempty"`
				NextFundingRate   string `json:"nextFundingRate,omitempty"`
				NextFundingAt     *int64 `json:"nextFundingAt,omitempty"`
				AvailableAtMs     int64  `json:"available_at_ms"`
			} `json:"contents"`
		}{
			Channel: "funding_and_ctx",
			Type:    "message",
			ID:      coin,
			Contents: struct {
				CtxKind           string `json:"ctxKind"`
				MarketDisplayName string `json:"marketDisplayName"`
				OraclePrice       string `json:"oraclePrice,omitempty"`
				IndexPrice        string `json:"indexPrice,omitempty"`
				MarkPrice         string `json:"markPrice,omitempty"`
				FundingRate       string `json:"fundingRate,omitempty"`
				NextFundingRate   string `json:"nextFundingRate,omitempty"`
				NextFundingAt     *int64 `json:"nextFundingAt,omitempty"`
				AvailableAtMs     int64  `json:"available_at_ms"`
			}{
				CtxKind:           "market_ctx",
				MarketDisplayName: coin,
				OraclePrice:       oracle,
				IndexPrice:        m.IndexPrice,
				MarkPrice:         m.MarkPrice,
				FundingRate:       m.FundingRate,
				NextFundingRate:   m.NextFundingRate,
				NextFundingAt:     m.NextFundingAt,
				AvailableAtMs:     received,
			},
		})
		if err != nil {
			return err
		}
		if err := emit(record{
			arcusPublication: arcusMarketContext,
			Source:           "arcus_funding",
			Market:           coin,
			Event:            "message",
			ReceivedAt:       received,
			received:         receivedTime,
			RequestSentAt:    sent,
			Payload:          payload,
		}); err != nil {
			return err
		}
	}
	return rowErr
}

func emitArcusFundingRates(coin string, sent, received int64, receivedTime time.Time, raw []byte, reportRows func(int), emit func(record) error) error {
	var doc struct {
		FundingRates []struct {
			Market      string `json:"market,omitempty"`
			Time        int64  `json:"time"`
			FundingRate string `json:"fundingRate"`
		} `json:"fundingRates"`
	}
	if received < sent || json.Unmarshal(raw, &doc) != nil || doc.FundingRates == nil {
		return fmt.Errorf("invalid Arcus /v1/fundingRates response for %s", coin)
	}
	for _, r := range doc.FundingRates {
		if r.Time <= 0 || !validArcusContextNumber(r.FundingRate, false) || (r.Market != "" && r.Market != coin) {
			return fmt.Errorf("invalid Arcus funding rate entry for %s", coin)
		}
	}
	if reportRows != nil {
		reportRows(len(doc.FundingRates))
	}
	payload, err := json.Marshal(struct {
		Channel  string `json:"channel"`
		Type     string `json:"type"`
		ID       string `json:"id"`
		Contents struct {
			CtxKind       string          `json:"ctxKind"`
			Market        string          `json:"market"`
			FundingRates  json.RawMessage `json:"fundingRates"`
			AvailableAtMs int64           `json:"available_at_ms"`
		} `json:"contents"`
	}{
		Channel: "funding_and_ctx",
		Type:    "message",
		ID:      coin,
		Contents: struct {
			CtxKind       string          `json:"ctxKind"`
			Market        string          `json:"market"`
			FundingRates  json.RawMessage `json:"fundingRates"`
			AvailableAtMs int64           `json:"available_at_ms"`
		}{
			CtxKind:       "hourly_funding_history",
			Market:        coin,
			FundingRates:  raw,
			AvailableAtMs: received,
		},
	})
	if err != nil {
		return err
	}
	return emit(record{
		arcusPublication: arcusFundingHistory,
		Source:           "arcus_funding",
		Market:           coin,
		Event:            "message",
		ReceivedAt:       received,
		received:         receivedTime,
		RequestSentAt:    sent,
		Payload:          payload,
	})
}

type arcusPollResponse struct {
	sent       int64
	received   time.Time
	body       []byte
	reportRows func(int)
}

func fetchArcusPublic(ctx context.Context, client *http.Client, endpoint string, maxBytes int64) (arcusPollResponse, int, error) {
	var result arcusPollResponse
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return result, 0, err
	}
	req.Header.Set("User-Agent", "AlephTX-public-capture/1.0")
	result.sent = consistentNow().UnixMilli()
	traced, reportRows := traceEgress(req, "arcus_public")
	result.reportRows = reportRows
	resp, err := client.Do(traced)
	if err != nil {
		return result, 0, err
	}
	body, readErr := io.ReadAll(io.LimitReader(resp.Body, maxBytes+1))
	result.received = consistentNow()
	if err := errors.Join(readErr, resp.Body.Close()); err != nil {
		return result, resp.StatusCode, err
	}
	if resp.StatusCode != http.StatusOK || int64(len(body)) > maxBytes {
		return result, resp.StatusCode, fmt.Errorf("invalid HTTP %d response (%d bytes)", resp.StatusCode, len(body))
	}
	result.body = body
	return result, resp.StatusCode, nil
}

func pollArcusContext(ctx context.Context, source subscription, client *http.Client, emit func(record) error) (int, error) {
	markets, status, pollErr := fetchArcusPublic(ctx, client, source.url, 4<<20)
	if pollErr == nil {
		pollErr = emitArcusMarketContexts(source.coins, markets.sent, markets.received.UnixMilli(), markets.received, markets.body, emit)
	}
	return status, pollErr
}

func pollArcusHistory(ctx context.Context, source subscription, coin string, client *http.Client, emit func(record) error) (int, error) {
	query := url.Values{"market": {coin}, "limit": {"24"}}
	rates, status, err := fetchArcusPublic(ctx, client, source.snapshotURL+"?"+query.Encode(), 1<<20)
	if rates.reportRows != nil {
		defer rates.reportRows(-1)
	}
	if err == nil {
		err = emitArcusFundingRates(coin, rates.sent, rates.received.UnixMilli(), rates.received, rates.body, rates.reportRows, emit)
	}
	return status, err
}

func pollArcusFundingAndCtx(ctx context.Context, source subscription, client *http.Client, emit func(record) error) error {
	ticker := time.NewTicker(source.interval)
	defer ticker.Stop()
	for {
		var writeErr error
		publish := func(row record) error { writeErr = emit(row); return writeErr }
		status, pollErr := pollArcusContext(ctx, source, client, publish)
		if writeErr != nil {
			return writeErr
		}
		if status == http.StatusTooManyRequests {
			return pollErr
		}
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if source.snapshotURL != "" {
			for idx, coin := range source.coins {
				if idx > 0 {
					timer := time.NewTimer(50 * time.Millisecond)
					select {
					case <-ctx.Done():
						timer.Stop()
						return ctx.Err()
					case <-timer.C:
					}
				}
				status, err := pollArcusHistory(ctx, source, coin, client, publish)
				if writeErr != nil {
					return writeErr
				}
				if err != nil {
					pollErr = errors.Join(pollErr, fmt.Errorf("Arcus fundingRates %s: %w", coin, err))
				}
				if status == http.StatusTooManyRequests {
					break
				}
				if ctx.Err() != nil {
					return ctx.Err()
				}
			}
		}
		if pollErr != nil {
			return pollErr
		}
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-ticker.C:
		}
	}
}

func arcusTradeSubscriptions(arcusWS, arcusREST string, enabled bool) ([]subscription, error) {
	if !enabled {
		return nil, nil
	}
	wsCoins, err := perpetualSymbols(arcusWS)
	if err != nil {
		return nil, err
	}
	restCoins, err := perpetualSymbols(arcusREST)
	if err != nil {
		return nil, err
	}
	seen := make(map[string]bool)
	var coins []string
	for _, coin := range append(wsCoins, restCoins...) {
		if !seen[coin] {
			seen[coin] = true
			coins = append(coins, coin)
		}
	}
	if len(coins) == 0 {
		return nil, errors.New("Arcus trades require -arcus-ws or -arcus markets")
	}
	if len(coins) > maxMarketsPerSource {
		return nil, errors.New("too many Arcus trade markets per source")
	}
	requests := make([]any, 0, len(coins))
	for _, coin := range coins {
		requests = append(requests, arcusTradeSubscribe{Type: "subscribe", Channel: "trades", ID: coin})
	}
	market := ""
	if len(coins) == 1 {
		market = coins[0]
	}
	return []subscription{{
		source:   "arcus_trades",
		url:      "wss://api.arcus.xyz/v1/ws",
		market:   market,
		coins:    coins,
		requests: requests,
	}}, nil
}

func isValidPositiveDecimalString(s string) bool {
	if s == "" || strings.TrimSpace(s) != s || strings.ContainsAny(s, "eE+-") {
		return false
	}
	dotCount := strings.Count(s, ".")
	if dotCount > 1 || strings.HasPrefix(s, ".") || strings.HasSuffix(s, ".") {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c != '.' && (c < '0' || c > '9') {
			return false
		}
	}
	v, err := strconv.ParseFloat(s, 64)
	return err == nil && !math.IsNaN(v) && !math.IsInf(v, 0) && v > 0
}

func arcusTradePublication(source subscription, raw []byte, acknowledged map[string]bool) (record, error) {
	if source.source != "arcus_trades" {
		return record{}, errors.New("unexpected Arcus trade source")
	}
	var message struct {
		Type     string          `json:"type"`
		Channel  string          `json:"channel"`
		ID       string          `json:"id"`
		Contents json.RawMessage `json:"contents"`
	}
	if err := json.Unmarshal(raw, &message); err != nil {
		return record{}, errors.New("invalid Arcus trade publication")
	}
	switch message.Type {
	case "connected":
		return record{}, nil
	case "subscribed":
		if message.Channel != "trades" || !slices.Contains(source.coins, message.ID) ||
			(source.market != "" && message.ID != source.market) {
			return record{}, errors.New("invalid Arcus trade subscription acknowledgment")
		}
		payload, err := json.Marshal(arcusSubscribedAck{
			Channel: "trades",
			ID:      message.ID,
		})
		if err != nil {
			return record{}, err
		}
		acknowledged[message.ID] = true
		return record{
			Source:  source.source,
			Market:  message.ID,
			Event:   "subscribed",
			Payload: payload,
		}, nil
	case "channel_data":
		if message.Channel != "trades" || !slices.Contains(source.coins, message.ID) ||
			(source.market != "" && message.ID != source.market) || !acknowledged[message.ID] {
			return record{}, errors.New("Arcus trades without matching subscription acknowledgment")
		}
		var trades []arcusPublicTrade
		if err := json.Unmarshal(message.Contents, &trades); err != nil || len(trades) == 0 {
			return record{}, errors.New("invalid Arcus trade batch")
		}
		for _, trade := range trades {
			if trade.MarketDisplayName != message.ID ||
				trade.MarketID == 0 ||
				(trade.Side != "BUY" && trade.Side != "SELL") ||
				trade.TradeID == "" ||
				trade.Timestamp == 0 ||
				!isValidPositiveDecimalString(trade.Price) ||
				!isValidPositiveDecimalString(trade.Size) {
				return record{}, errors.New("invalid Arcus trade identity or fields")
			}
		}
		payload, err := json.Marshal(struct {
			Channel  string             `json:"channel"`
			ID       string             `json:"id"`
			Contents []arcusPublicTrade `json:"contents"`
		}{
			Channel:  "trades",
			ID:       message.ID,
			Contents: trades,
		})
		if err != nil {
			return record{}, err
		}
		return record{
			Source:  source.source,
			Market:  message.ID,
			Event:   "message",
			Payload: payload,
		}, nil
	default:
		return record{}, errors.New("unexpected Arcus trade message type")
	}
}
