package main

import (
	"bufio"
	"encoding/csv"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"

	"github.com/tidwall/gjson"
)

// premium1mHeader defines the exact 17-column schema for the lightweight
// 1-minute cross-venue premium and bidirectional executable-edge logger.
var premium1mHeader = []string{
	"minute_utc_ms",
	"symbol",
	"venue_a",
	"venue_b",
	"a_bid_px",
	"a_bid_sz",
	"a_ask_px",
	"a_ask_sz",
	"b_bid_px",
	"b_bid_sz",
	"b_ask_px",
	"b_ask_sz",
	"mid_premium_bps",
	"exec_edge_ab_buy_bps",
	"exec_edge_ab_sell_bps",
	"max_exec_edge_bps",
	"sample_count",
}

type venueQuote struct {
	bidPx       float64
	bidSz       float64
	askPx       float64
	askSz       float64
	minuteUtcMs int64
}

func (q venueQuote) valid() bool {
	return q.bidPx > 0 && q.askPx > q.bidPx && q.bidSz > 0 && q.askSz > 0 &&
		!math.IsNaN(q.bidPx) && !math.IsNaN(q.askPx) && !math.IsInf(q.bidPx, 0) && !math.IsInf(q.askPx, 0)
}

func (q venueQuote) mid() float64 {
	return 0.5 * (q.bidPx + q.askPx)
}

type pairMinuteAgg struct {
	lastA       venueQuote
	lastB       venueQuote
	sampleCount int64
}

type premium1mLogger struct {
	finalPath     string
	partialPath   string
	file          *os.File
	bw            *bufio.Writer
	cw            *csv.Writer
	closed        bool
	closeOnce     sync.Once
	currentMinute int64
	quotes        map[string]map[string]venueQuote // symbol -> venue -> latest quote
	lighterSyms   map[string]string                // "source:market_id" -> canonical symbol
	minutePairs   map[string]*pairMinuteAgg        // "symbol\x00venueA\x00venueB" -> agg
}

// premiumLogPath derives `<stem>.premium_1m.csv` from a capture `-output` path.
func premiumLogPath(outputPath string) string {
	stem := strings.TrimSuffix(outputPath, ".partial")
	for _, ext := range []string{".ndjson.gz", ".ndjson.zst", ".ndjson", ".gz", ".zst"} {
		if strings.HasSuffix(stem, ext) {
			stem = strings.TrimSuffix(stem, ext)
			break
		}
	}
	return stem + ".premium_1m.csv"
}

func openPremium1mLogger(outputPath string) (*premium1mLogger, error) {
	finalPath := premiumLogPath(outputPath)
	partialPath := finalPath + ".partial"
	f, err := os.OpenFile(partialPath, os.O_CREATE|os.O_WRONLY|os.O_TRUNC, 0600)
	if err != nil {
		return nil, err
	}
	bw := bufio.NewWriterSize(f, 64*1024)
	cw := csv.NewWriter(bw)
	if err := cw.Write(premium1mHeader); err != nil {
		_ = f.Close()
		return nil, err
	}
	cw.Flush()
	if err := cw.Error(); err != nil {
		_ = f.Close()
		return nil, err
	}
	if err := bw.Flush(); err != nil {
		_ = f.Close()
		return nil, err
	}
	return &premium1mLogger{
		finalPath:     finalPath,
		partialPath:   partialPath,
		file:          f,
		bw:            bw,
		cw:            cw,
		currentMinute: -1,
		quotes:        make(map[string]map[string]venueQuote),
		lighterSyms:   make(map[string]string),
		minutePairs:   make(map[string]*pairMinuteAgg),
	}, nil
}

func canonicalPremiumSymbol(raw string) string {
	s := strings.TrimSpace(raw)
	if s == "" {
		return ""
	}
	if _, after, ok := strings.Cut(s, ":"); ok {
		s = after
	}
	for _, suf := range []string{"-USD", "USDT", "-PERP", "_USDC_PERP"} {
		if strings.HasSuffix(s, suf) {
			s = strings.TrimSuffix(s, suf)
			break
		}
	}
	return strings.ToUpper(s)
}

func classifyPremiumVenue(rawSource, rawMarket string) string {
	switch rawSource {
	case "hyperliquid", "hyperliquid_snapshot":
		if strings.HasPrefix(rawMarket, "io:") {
			return "entropy"
		}
		if strings.HasPrefix(rawMarket, "xyz:") {
			return "trade_xyz"
		}
		return "hyperliquid"
	default:
		return rawSource
	}
}

func (l *premium1mLogger) observe(row record) error {
	if l == nil || l.closed || row.Event != "message" || len(row.Payload) == 0 || row.AvailableAt <= 0 {
		return nil
	}
	symbol, venue, quote, ok := l.extractQuote(row)
	if !ok {
		return nil
	}
	minuteMs := (row.AvailableAt / 60_000) * 60_000
	if l.currentMinute >= 0 && minuteMs > l.currentMinute {
		if err := l.flushMinute(l.currentMinute); err != nil {
			return err
		}
	}
	if minuteMs > l.currentMinute {
		l.currentMinute = minuteMs
	}
	quote.minuteUtcMs = minuteMs
	byVenue := l.quotes[symbol]
	if byVenue == nil {
		byVenue = make(map[string]venueQuote)
		l.quotes[symbol] = byVenue
	}
	byVenue[venue] = quote

	for otherVenue, otherQuote := range byVenue {
		if otherVenue == venue || otherQuote.minuteUtcMs != minuteMs || !otherQuote.valid() {
			continue
		}
		va, qa := venue, quote
		vb, qb := otherVenue, otherQuote
		if va > vb {
			va, qa, vb, qb = vb, qb, va, qa
		}
		key := symbol + "\x00" + va + "\x00" + vb
		agg := l.minutePairs[key]
		if agg == nil {
			agg = &pairMinuteAgg{}
			l.minutePairs[key] = agg
		}
		agg.lastA = qa
		agg.lastB = qb
		agg.sampleCount++
	}
	return nil
}

func (l *premium1mLogger) extractQuote(row record) (string, string, venueQuote, bool) {
	switch row.Source {
	case "arcus":
		ch := gjson.GetBytes(row.Payload, "channel").String()
		mkt := gjson.GetBytes(row.Payload, "id").String()
		sym := canonicalPremiumSymbol(mkt)
		if sym == "" {
			return "", "", venueQuote{}, false
		}
		switch ch {
		case "bbo":
			bp, ok1 := parsePosFloat(gjson.GetBytes(row.Payload, "contents.bestBid.price").String())
			bs, ok2 := parsePosFloat(gjson.GetBytes(row.Payload, "contents.bestBid.size").String())
			ap, ok3 := parsePosFloat(gjson.GetBytes(row.Payload, "contents.bestAsk.price").String())
			as, ok4 := parsePosFloat(gjson.GetBytes(row.Payload, "contents.bestAsk.size").String())
			q := venueQuote{bidPx: bp, bidSz: bs, askPx: ap, askSz: as}
			return sym, "arcus", q, ok1 && ok2 && ok3 && ok4 && q.valid()
		case "l2Orderbook":
			bp, ok1 := parsePosFloat(gjson.GetBytes(row.Payload, "contents.bids.0.0").String())
			bs, ok2 := parsePosFloat(gjson.GetBytes(row.Payload, "contents.bids.0.1").String())
			ap, ok3 := parsePosFloat(gjson.GetBytes(row.Payload, "contents.asks.0.0").String())
			as, ok4 := parsePosFloat(gjson.GetBytes(row.Payload, "contents.asks.0.1").String())
			q := venueQuote{bidPx: bp, bidSz: bs, askPx: ap, askSz: as}
			return sym, "arcus", q, ok1 && ok2 && ok3 && ok4 && q.valid()
		}
	case "hyperliquid":
		ch := gjson.GetBytes(row.Payload, "channel").String()
		coin := gjson.GetBytes(row.Payload, "data.coin").String()
		if coin == "" {
			coin = row.Market
		}
		sym := canonicalPremiumSymbol(coin)
		if sym == "" {
			return "", "", venueQuote{}, false
		}
		venue := classifyPremiumVenue(row.Source, coin)
		switch ch {
		case "bbo":
			bp, ok1 := parsePosFloat(gjson.GetBytes(row.Payload, "data.bbo.0.px").String())
			bs, ok2 := parsePosFloat(gjson.GetBytes(row.Payload, "data.bbo.0.sz").String())
			ap, ok3 := parsePosFloat(gjson.GetBytes(row.Payload, "data.bbo.1.px").String())
			as, ok4 := parsePosFloat(gjson.GetBytes(row.Payload, "data.bbo.1.sz").String())
			q := venueQuote{bidPx: bp, bidSz: bs, askPx: ap, askSz: as}
			return sym, venue, q, ok1 && ok2 && ok3 && ok4 && q.valid()
		case "l2Book":
			bp, ok1 := parsePosFloat(gjson.GetBytes(row.Payload, "data.levels.0.0.px").String())
			bs, ok2 := parsePosFloat(gjson.GetBytes(row.Payload, "data.levels.0.0.sz").String())
			ap, ok3 := parsePosFloat(gjson.GetBytes(row.Payload, "data.levels.1.0.px").String())
			as, ok4 := parsePosFloat(gjson.GetBytes(row.Payload, "data.levels.1.0.sz").String())
			q := venueQuote{bidPx: bp, bidSz: bs, askPx: ap, askSz: as}
			return sym, venue, q, ok1 && ok2 && ok3 && ok4 && q.valid()
		}
	case "binance":
		sym := canonicalPremiumSymbol(gjson.GetBytes(row.Payload, "s").String())
		bp, ok1 := parsePosFloat(gjson.GetBytes(row.Payload, "b").String())
		bs, ok2 := parsePosFloat(gjson.GetBytes(row.Payload, "B").String())
		ap, ok3 := parsePosFloat(gjson.GetBytes(row.Payload, "a").String())
		as, ok4 := parsePosFloat(gjson.GetBytes(row.Payload, "A").String())
		q := venueQuote{bidPx: bp, bidSz: bs, askPx: ap, askSz: as}
		return sym, "binance", q, sym != "" && ok1 && ok2 && ok3 && ok4 && q.valid()
	case "lighter", "lighter_robinhood":
		msgType := gjson.GetBytes(row.Payload, "type").String()
		ch := strings.ReplaceAll(gjson.GetBytes(row.Payload, "channel").String(), "/", ":")
		_, mktID, ok := strings.Cut(ch, ":")
		if !ok || mktID == "" {
			return "", "", venueQuote{}, false
		}
		mapKey := row.Source + ":" + mktID
		if msgType == "subscribed/market_stats" || msgType == "update/market_stats" {
			if sym := canonicalPremiumSymbol(gjson.GetBytes(row.Payload, "market_stats.symbol").String()); sym != "" {
				l.lighterSyms[mapKey] = sym
			}
			return "", "", venueQuote{}, false
		}
		if msgType == "subscribed/order_book" {
			sym := l.lighterSyms[mapKey]
			if sym == "" {
				return "", "", venueQuote{}, false
			}
			bp, ok1 := parsePosFloat(gjson.GetBytes(row.Payload, "order_book.bids.0.price").String())
			bs, ok2 := parsePosFloat(gjson.GetBytes(row.Payload, "order_book.bids.0.size").String())
			ap, ok3 := parsePosFloat(gjson.GetBytes(row.Payload, "order_book.asks.0.price").String())
			as, ok4 := parsePosFloat(gjson.GetBytes(row.Payload, "order_book.asks.0.size").String())
			q := venueQuote{bidPx: bp, bidSz: bs, askPx: ap, askSz: as}
			return sym, row.Source, q, ok1 && ok2 && ok3 && ok4 && q.valid()
		}
	case "extended":
		if gjson.GetBytes(row.Payload, "type").String() != "SNAPSHOT" {
			return "", "", venueQuote{}, false
		}
		sym := canonicalPremiumSymbol(gjson.GetBytes(row.Payload, "data.m").String())
		bp, ok1 := parsePosFloat(gjson.GetBytes(row.Payload, "data.b.0.p").String())
		bs, ok2 := parsePosFloat(gjson.GetBytes(row.Payload, "data.b.0.q").String())
		ap, ok3 := parsePosFloat(gjson.GetBytes(row.Payload, "data.a.0.p").String())
		as, ok4 := parsePosFloat(gjson.GetBytes(row.Payload, "data.a.0.q").String())
		q := venueQuote{bidPx: bp, bidSz: bs, askPx: ap, askSz: as}
		return sym, "extended", q, sym != "" && ok1 && ok2 && ok3 && ok4 && q.valid()
	case "bulk":
		sym := canonicalPremiumSymbol(gjson.GetBytes(row.Payload, "data.book.symbol").String())
		bp, ok1 := parsePosFloat(gjson.GetBytes(row.Payload, "data.book.levels.0.0.px").String())
		bs, ok2 := parsePosFloat(gjson.GetBytes(row.Payload, "data.book.levels.0.0.sz").String())
		ap, ok3 := parsePosFloat(gjson.GetBytes(row.Payload, "data.book.levels.1.0.px").String())
		as, ok4 := parsePosFloat(gjson.GetBytes(row.Payload, "data.book.levels.1.0.sz").String())
		q := venueQuote{bidPx: bp, bidSz: bs, askPx: ap, askSz: as}
		return sym, "bulk", q, sym != "" && ok1 && ok2 && ok3 && ok4 && q.valid()
	case "coinbase":
		var ticker struct {
			Type        string `json:"type"`
			ProductID   string `json:"product_id"`
			BestBid     string `json:"best_bid"`
			BestBidSize string `json:"best_bid_size"`
			BestAsk     string `json:"best_ask"`
			BestAskSize string `json:"best_ask_size"`
		}
		if json.Unmarshal(row.Payload, &ticker) != nil || ticker.Type != "ticker" {
			return "", "", venueQuote{}, false
		}
		sym := canonicalPremiumSymbol(ticker.ProductID)
		bp, ok1 := parsePosFloat(ticker.BestBid)
		bs, ok2 := parsePosFloat(ticker.BestBidSize)
		ap, ok3 := parsePosFloat(ticker.BestAsk)
		as, ok4 := parsePosFloat(ticker.BestAskSize)
		q := venueQuote{bidPx: bp, bidSz: bs, askPx: ap, askSz: as}
		return sym, "coinbase", q, sym != "" && ok1 && ok2 && ok3 && ok4 && q.valid()
	}
	return "", "", venueQuote{}, false
}

func parsePosFloat(s string) (float64, bool) {
	if s == "" {
		return 0, false
	}
	v, err := strconv.ParseFloat(s, 64)
	if err != nil || math.IsNaN(v) || math.IsInf(v, 0) || v <= 0 {
		return 0, false
	}
	return v, true
}

func computeBidirectionalEdge(a, b venueQuote) (midPremiumBps, execBuyABps, execSellABps, maxExecBps float64) {
	aMid := a.mid()
	bMid := b.mid()
	avgMid := 0.5 * (aMid + bMid)
	if avgMid > 0 {
		midPremiumBps = ((aMid - bMid) / avgMid) * 10_000.0
	}
	// Buy A at a.askPx, sell B at b.bidPx:
	execBuyABps = ((b.bidPx - a.askPx) / a.askPx) * 10_000.0
	// Sell A at a.bidPx, buy B at b.askPx:
	execSellABps = ((a.bidPx - b.askPx) / b.askPx) * 10_000.0
	maxExecBps = math.Max(execBuyABps, execSellABps)
	return midPremiumBps, execBuyABps, execSellABps, maxExecBps
}

func (l *premium1mLogger) flushMinute(minuteMs int64) error {
	if len(l.minutePairs) == 0 {
		return nil
	}
	keys := make([]string, 0, len(l.minutePairs))
	for k := range l.minutePairs {
		keys = append(keys, k)
	}
	slices.Sort(keys)
	for _, k := range keys {
		agg := l.minutePairs[k]
		parts := strings.Split(k, "\x00")
		if len(parts) != 3 || !agg.lastA.valid() || !agg.lastB.valid() {
			continue
		}
		midPrem, buyEdge, sellEdge, maxEdge := computeBidirectionalEdge(agg.lastA, agg.lastB)
		rec := []string{
			strconv.FormatInt(minuteMs, 10),
			parts[0],
			parts[1],
			parts[2],
			strconv.FormatFloat(agg.lastA.bidPx, 'f', -1, 64),
			strconv.FormatFloat(agg.lastA.bidSz, 'f', -1, 64),
			strconv.FormatFloat(agg.lastA.askPx, 'f', -1, 64),
			strconv.FormatFloat(agg.lastA.askSz, 'f', -1, 64),
			strconv.FormatFloat(agg.lastB.bidPx, 'f', -1, 64),
			strconv.FormatFloat(agg.lastB.bidSz, 'f', -1, 64),
			strconv.FormatFloat(agg.lastB.askPx, 'f', -1, 64),
			strconv.FormatFloat(agg.lastB.askSz, 'f', -1, 64),
			fmt.Sprintf("%.6f", midPrem),
			fmt.Sprintf("%.6f", buyEdge),
			fmt.Sprintf("%.6f", sellEdge),
			fmt.Sprintf("%.6f", maxEdge),
			strconv.FormatInt(agg.sampleCount, 10),
		}
		if err := l.cw.Write(rec); err != nil {
			return err
		}
	}
	clear(l.minutePairs)
	l.cw.Flush()
	if err := l.cw.Error(); err != nil {
		return err
	}
	return l.bw.Flush()
}

func (l *premium1mLogger) Close() error {
	return l.closeWithRename(true)
}

// Abort flushes and closes the partial CSV file without promoting it to the
// final output path so aborted/interrupted captures never publish truncated CSVs.
func (l *premium1mLogger) Abort() error {
	return l.closeWithRename(false)
}

func (l *premium1mLogger) closeWithRename(rename bool) error {
	if l == nil {
		return nil
	}
	var closeErr error
	l.closeOnce.Do(func() {
		l.closed = true
		if l.currentMinute >= 0 {
			if err := l.flushMinute(l.currentMinute); err != nil {
				closeErr = err
			}
		}
		l.cw.Flush()
		if err := l.cw.Error(); err != nil && closeErr == nil {
			closeErr = err
		}
		if err := l.bw.Flush(); err != nil && closeErr == nil {
			closeErr = err
		}
		if err := l.file.Sync(); err != nil && closeErr == nil {
			closeErr = err
		}
		if err := l.file.Close(); err != nil && closeErr == nil {
			closeErr = err
		}
		if rename && closeErr == nil {
			if err := os.Rename(l.partialPath, l.finalPath); err != nil {
				closeErr = err
			} else if dir, err := os.Open(filepath.Dir(l.finalPath)); err == nil {
				_ = dir.Sync()
				_ = dir.Close()
			}
		}
	})
	return closeErr
}
