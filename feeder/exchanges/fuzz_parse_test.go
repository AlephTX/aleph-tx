package exchanges

import (
	"testing"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/tidwall/gjson"
)

type splitMix64 struct {
	state uint64
}

func (r *splitMix64) next() uint64 {
	r.state += 0x9e3779b97f4a7c15
	z := r.state
	z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9
	z = (z ^ (z >> 27)) * 0x94d049bb133111eb
	return z ^ (z >> 31)
}

func (r *splitMix64) mutate(seed []byte) []byte {
	buf := make([]byte, len(seed))
	copy(buf, seed)
	if len(buf) == 0 {
		return []byte("{")
	}
	ops := 1 + int(r.next()%5)
	const tokens = "{}[]:,\"\\019-nulltruefalse \n\x00"
	for i := 0; i < ops; i++ {
		switch r.next() % 4 {
		case 0:
			cut := int(r.next() % uint64(len(buf)+1))
			buf = buf[:cut]
		case 1:
			if len(buf) > 0 {
				idx := int(r.next() % uint64(len(buf)))
				buf[idx] ^= byte(r.next())
			}
		case 2:
			pos := int(r.next() % uint64(len(buf)+1))
			ch := tokens[int(r.next()%uint64(len(tokens)))]
			buf = append(buf, 0)
			copy(buf[pos+1:], buf[pos:])
			buf[pos] = ch
		default:
			if len(buf) > 2 {
				a := int(r.next() % uint64(len(buf)))
				b := a + int(r.next()%uint64(min(len(buf)-a, 12)+1))
				if b > a && b <= len(buf) {
					buf = append(buf[:a], buf[b:]...)
				}
			}
		}
		if len(buf) > 4096 {
			buf = buf[:4096]
		}
	}
	return buf
}

var arcusFuzzSeeds = [][]byte{
	[]byte(`{"type":"channel_data","channel":"bbo","id":"BTC-USD","contents":{"timestamp":1794712726000000,"globalSequenceId":1,"bestBid":{"price":"95000.5","size":"1.2"},"bestAsk":{"price":"95001.0","size":"0.8"}}}`),
	[]byte(`{"type":"subscribed","channel":"l2Orderbook","id":"BTC-USD","contents":{"timestamp":1794712726000000,"globalSequenceId":2,"bids":[["95000","1.0"],["94999","2.0"]],"asks":[["95001","1.0"],["95002","2.0"]]}}`),
	[]byte(`{"type":"channel_data","channel":"l2Orderbook","id":"BTC-USD","contents":{"timestamp":1794712726000000,"bids":[],"asks":[]}}`),
	[]byte(`{"type":"degraded","channel":"bbo","id":"BTC-USD"}`),
	[]byte(`{}`),
}

var hyperliquidFuzzSeeds = [][]byte{
	[]byte(`{"channel":"bbo","data":{"coin":"BTC","time":1794712726000,"bbo":[{"px":"95000.0","sz":"1.5"},{"px":"95001.0","sz":"2.0"}]}}`),
	[]byte(`{"channel":"l2Book","data":{"coin":"BTC","time":1794712726000,"levels":[[{"px":"95000.0","sz":"1.5","n":1}],[{"px":"95001.0","sz":"2.0","n":1}]]}}`),
	[]byte(`{"channel":"error","data":"rate limit"}`),
	[]byte(`{"channel":"pong"}`),
	[]byte(`{}`),
}

var binanceFuzzSeeds = [][]byte{
	[]byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":100,"s":"ETHUSDT","b":"1825.44","B":"21.5","a":"1825.45","A":"18.0","T":1794712726856,"E":1794712726857,"st":1}}`),
	[]byte(`{"e":"bookTicker","u":101,"s":"BTCUSDT","b":"95000.0","B":"1.0","a":"95001.0","A":"1.5","T":1794712726856,"E":1794712726857}`),
	[]byte(`{"stream":"ethusdt@depth5","data":{}}`),
	[]byte(`{}`),
}

var lighterBookFuzzSeeds = [][]byte{
	// Valid production snapshot + contiguous delta frames exercising full book updates.
	[]byte(`{"type":"subscribed/order_book","channel":"order_book:0","timestamp":1794712726856,"order_book":{"begin_nonce":0,"nonce":10,"offset":10,"last_updated_at":1794712726856000,"bids":[{"price":"95000","size":"1.5"}],"asks":[{"price":"95001","size":"2.0"}]}}`),
	[]byte(`{"type":"update/order_book","channel":"order_book:0","timestamp":1794712726900,"order_book":{"begin_nonce":10,"nonce":11,"offset":11,"last_updated_at":1794712726900000,"bids":[{"price":"95000","size":"0"},{"price":"94999","size":"3.0"}],"asks":[{"price":"95002","size":"1.0"}]}}`),
	// Negative frame-type seeds preserved alongside standalone book objects.
	[]byte(`{"type":"subscribed/order_book:0","channel":"order_book:0","timestamp":1794712726856,"order_book":{"offset":10,"nonce":10,"last_updated_at":1794712726856000,"bids":[{"price":"95000","size":"1.5"}],"asks":[{"price":"95001","size":"2.0"}]}}`),
	[]byte(`{"type":"update/order_book:0","channel":"order_book:0","timestamp":1794712726900,"order_book":{"begin_nonce":10,"nonce":11,"offset":11,"bids":[{"price":"95000","size":"0"}],"asks":[{"price":"95002","size":"1.0"}]}}`),
	[]byte(`{"type":"ping"}`),
	[]byte(`{"nonce":5,"bids":[{"price":"100","size":"1"}],"asks":[{"price":"101","size":"1"}]}`),
	[]byte(`{}`),
}

var lighterPrivateFuzzSeeds = [][]byte{
	[]byte(`{"trade_id":1,"market_id":0,"price":"100.5","size":"2.0","is_maker_ask":true,"ask_id":10,"bid_id":11,"ask_account_id":99,"bid_account_id":42,"bid_client_id":123,"maker_fee":10,"taker_fee":200}`),
	[]byte(`{"market_index":0,"order_index":11,"client_order_index":123,"status":"open","price":"100.5","initial_base_amount":"2.0","remaining_base_amount":"1.5","is_ask":false}`),
	[]byte(`{"market_index":0,"order_index":11,"client_order_index":123,"status":"canceled-post-only","price":"100.5","initial_base_amount":"2.0","remaining_base_amount":"1.5","is_ask":false}`),
	[]byte(`{"sign":-1,"position":"1.25","symbol":"ETH"}`),
	[]byte(`{}`),
}

func newFuzzArcus() *Arcus {
	return NewArcus(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://api.arcus.xyz/v1/ws",
		Symbols: map[string]string{"BTC": "BTC-USD", "ETH": "ETH-USD"},
	}, nil, nil)
}

func newFuzzHyperliquid() *Hyperliquid {
	return NewHyperliquid(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://api.hyperliquid.xyz/ws",
		Symbols: map[string]string{"BTC": "BTC", "ETH": "ETH"},
	}, nil)
}

func newFuzzBinance() *Binance {
	return NewBinance(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://fstream.binance.com",
		Symbols: map[string]string{"BTC": "BTCUSDT", "ETH": "ETHUSDT"},
	}, nil)
}

func newFuzzLighter() *Lighter {
	return NewLighter(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://mainnet.zklighter.elliot.ai/stream",
		Symbols: map[string]string{"BTC": "1", "ETH": "0"},
	}, nil, nil, nil)
}

func FuzzArcusHandleMessage(f *testing.F) {
	for _, s := range arcusFuzzSeeds {
		f.Add(s)
	}
	now := time.UnixMilli(1_794_712_727_000)
	f.Fuzz(func(t *testing.T, data []byte) {
		arc := newFuzzArcus()
		states := make(map[uint16]arcusSymbolState)
		_ = arc.handleMessage(data, now, states)
	})
}

func FuzzHyperliquidHandleMessage(f *testing.F) {
	for _, s := range hyperliquidFuzzSeeds {
		f.Add(s)
	}
	now := time.UnixMilli(1_794_712_727_000)
	f.Fuzz(func(t *testing.T, data []byte) {
		hl := newFuzzHyperliquid()
		lastBbo := make(map[hlTarget]int64)
		lastDepth := make(map[hlTarget]int64)
		_ = hl.handleMessageWithDepth(data, now, lastBbo, lastDepth)
	})
}

func FuzzBinanceProcessMessage(f *testing.F) {
	for _, s := range binanceFuzzSeeds {
		f.Add(s)
	}
	nowMs := int64(1_794_712_727_000)
	f.Fuzz(func(t *testing.T, data []byte) {
		bn := newFuzzBinance()
		lastID := make(map[uint16]binanceSymbolState)
		_ = bn.processMessage(data, nowMs, lastID)
	})
}

func FuzzLighterOrderBookFrame(f *testing.F) {
	for _, s := range lighterBookFuzzSeeds {
		f.Add(s)
	}
	nowMs := int64(1_794_712_727_000)
	f.Fuzz(func(t *testing.T, data []byte) {
		l := newFuzzLighter()
		books := map[int]*lighterBook{0: {}, 1: {}}
		scratch := newLighterFrameScratch()
		_, _ = l.processOrderBookFrame(data, nowMs, nil, books, &scratch)

		// Also fuzz against an already-initialized book so fuzzed deltas reach real book updates.
		initBooks := map[int]*lighterBook{0: {}, 1: {}}
		_, _ = l.processOrderBookFrame(lighterBookFuzzSeeds[0], nowMs, nil, initBooks, &scratch)
		_, _ = l.processOrderBookFrame(data, nowMs, nil, initBooks, &scratch)

		var standalone lighterBook
		standaloneScratch := newLighterFrameScratch()
		if err := parseLighterBookJSON(data, &standaloneScratch); err == nil {
			_, _ = standalone.applyParsed(&standaloneScratch.parsed, true)
			_, _ = standalone.applyParsed(&standaloneScratch.parsed, false)
		}
	})
}

func TestLighterFuzzSeedsExerciseRealBookUpdates(t *testing.T) {
	nowMs := int64(1_794_712_727_000)
	l := newFuzzLighter()
	books := map[int]*lighterBook{0: {}, 1: {}}
	scratch := newLighterFrameScratch()
	if _, err := l.processOrderBookFrame(lighterBookFuzzSeeds[0], nowMs, nil, books, &scratch); err != nil {
		t.Fatalf("valid snapshot seed failed: %v", err)
	}
	if !books[0].initialized || books[0].nonce != 10 {
		t.Fatalf("snapshot seed did not initialize book: initialized=%v nonce=%d", books[0].initialized, books[0].nonce)
	}
	if _, err := l.processOrderBookFrame(lighterBookFuzzSeeds[1], nowMs, nil, books, &scratch); err != nil {
		t.Fatalf("valid delta seed failed: %v", err)
	}
	if books[0].nonce != 11 {
		t.Fatalf("delta seed did not advance nonce: got %d want 11", books[0].nonce)
	}
}

func FuzzLighterPrivateTradeAndOrder(f *testing.F) {
	for _, s := range lighterPrivateFuzzSeeds {
		f.Add(s)
	}
	f.Fuzz(func(t *testing.T, data []byte) {
		lp, _ := privateForTest()
		parsed := gjson.ParseBytes(data)
		lp.processTradeFast(parsed)
		lp.processOrderWithMode(parsed, false)
		lp.processOrderWithMode(parsed, true)
		lp.processPositionFast(parsed)
	})
}

func TestSeededFuzzParsersNoPanics(t *testing.T) {
	rng := splitMix64{state: 0x5eed_f00d_2026_1202}
	now := time.UnixMilli(1_794_712_727_000)
	nowMs := now.UnixMilli()

	arc := newFuzzArcus()
	hl := newFuzzHyperliquid()
	bn := newFuzzBinance()
	lt := newFuzzLighter()

	arcStates := make(map[uint16]arcusSymbolState)
	hlBbo := make(map[hlTarget]int64)
	hlDepth := make(map[hlTarget]int64)
	bnLast := make(map[uint16]binanceSymbolState)
	ltBooks := map[int]*lighterBook{0: {}, 1: {}}
	ltScratch := newLighterFrameScratch()
	lp, _ := privateForTest()

	for i := 0; i < 1_000; i++ {
		_ = arc.handleMessage(rng.mutate(arcusFuzzSeeds[i%len(arcusFuzzSeeds)]), now, arcStates)
		_ = hl.handleMessageWithDepth(rng.mutate(hyperliquidFuzzSeeds[i%len(hyperliquidFuzzSeeds)]), now, hlBbo, hlDepth)
		_ = bn.processMessage(rng.mutate(binanceFuzzSeeds[i%len(binanceFuzzSeeds)]), nowMs, bnLast)
		ltPayload := rng.mutate(lighterBookFuzzSeeds[i%len(lighterBookFuzzSeeds)])
		_, _ = lt.processOrderBookFrame(ltPayload, nowMs, nil, ltBooks, &ltScratch)
		var book lighterBook
		standaloneScratch := newLighterFrameScratch()
		if err := parseLighterBookJSON(ltPayload, &standaloneScratch); err == nil {
			_, _ = book.applyParsed(&standaloneScratch.parsed, i%2 == 0)
		}

		privPayload := gjson.ParseBytes(rng.mutate(lighterPrivateFuzzSeeds[i%len(lighterPrivateFuzzSeeds)]))
		lp.processTradeFast(privPayload)
		lp.processOrderWithMode(privPayload, i%2 == 0)
		lp.processPositionFast(privPayload)
	}
}
