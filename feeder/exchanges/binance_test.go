package exchanges

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/AlephTX/aleph-tx/feeder/shm"
	"github.com/coder/websocket"
)

func TestBuildBinanceStreamURLUsesPublicCombinedStream(t *testing.T) {
	url, err := buildBinanceStreamURL("wss://fstream.binance.com/", map[string]string{
		"ETH": "ETHUSDT",
		"BTC": "BTCUSDT",
	})
	if err != nil {
		t.Fatal(err)
	}
	want := "wss://fstream.binance.com/public/stream?streams=btcusdt@bookTicker/ethusdt@bookTicker"
	if url != want {
		t.Fatalf("url = %q, want %q", url, want)
	}

	urlPub, err := buildBinanceStreamURL("wss://fstream.binance.com/public", map[string]string{"ETH": "ETHUSDT"})
	if err != nil {
		t.Fatal(err)
	}
	if urlPub != "wss://fstream.binance.com/public/stream?streams=ethusdt@bookTicker" {
		t.Fatalf("urlPub = %q", urlPub)
	}

	explicit := "wss://fstream.binance.com/public/ws/ethusdt@bookTicker"
	gotExplicit, err := buildBinanceStreamURL(explicit, map[string]string{"ETH": "ETHUSDT"})
	if err != nil || gotExplicit != explicit {
		t.Fatalf("explicit URL altered: %q, err=%v", gotExplicit, err)
	}

	if _, err := buildBinanceStreamURL("", map[string]string{"ETH": "ETHUSDT"}); err == nil {
		t.Fatal("accepted empty URL")
	}
	if _, err := buildBinanceStreamURL("wss://fstream.binance.com", nil); err == nil {
		t.Fatal("accepted empty symbol map")
	}
}

func TestBinanceProcessMessageValidatesSequenceStatusAndSourceClock(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("binance-unit")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	SetSymbolRegistry(config.DefaultSymbols())
	bn := NewBinance(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://fstream.binance.com",
		Symbols: map[string]string{"ETH": "ETHUSDT", "BTC": "BTCUSDT"},
	}, matrix)

	states := make(map[uint16]binanceSymbolState)
	nowMs := int64(1_794_712_726_900)

	// 1. Valid combined-stream bookTicker publishes pure source time T * 1e6.
	validFrame := []byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":100,"s":"ETHUSDT","b":"1825.44","B":"21.5","a":"1825.45","A":"18.0","T":1794712726856,"E":1794712726857,"st":1}}`)
	if err := bn.processMessage(validFrame, nowMs, states); err != nil {
		t.Fatal(err)
	}
	snap, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP)
	if !ok || snap.BidPrice != 1825.44 || snap.AskPrice != 1825.45 || snap.TimestampNs != 1_794_712_726_856_000_000 {
		t.Fatalf("unexpected BBO snapshot: ok=%v snap=%+v", ok, snap)
	}

	// 2. Duplicate/regressed updateId, missing T, T > E, crossed BBO, NaN/zero must NOT overwrite.
	for _, ignored := range [][]byte{
		[]byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":100,"s":"ETHUSDT","b":"1830.00","B":"1.0","a":"1830.10","A":"1.0","T":1794712726860,"E":1794712726860,"st":1}}`),
		[]byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":99,"s":"ETHUSDT","b":"1830.00","B":"1.0","a":"1830.10","A":"1.0","T":1794712726860,"E":1794712726860,"st":1}}`),
		[]byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":101,"s":"ETHUSDT","b":"1830.00","B":"1.0","a":"1830.10","A":"1.0","E":1794712726860,"st":1}}`),
		[]byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":102,"s":"ETHUSDT","b":"1830.00","B":"1.0","a":"1830.10","A":"1.0","T":1794712726870,"E":1794712726860,"st":1}}`),
		[]byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":103,"s":"ETHUSDT","b":"1830.10","B":"1.0","a":"1830.10","A":"1.0","T":1794712726860,"E":1794712726860,"st":1}}`),
		[]byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":104,"s":"ETHUSDT","b":"NaN","B":"1.0","a":"1830.10","A":"1.0","T":1794712726860,"E":1794712726860,"st":1}}`),
		[]byte(`{"stream":"btcusdt@bookTicker","data":{"e":"bookTicker","u":105,"s":"ETHUSDT","b":"1830.00","B":"1.0","a":"1830.10","A":"1.0","T":1794712726860,"E":1794712726860,"st":1}}`),
	} {
		if err := bn.processMessage(ignored, nowMs, states); err != nil {
			t.Fatalf("unexpected fatal error on malformed frame: %v", err)
		}
		after, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP)
		if !ok || after.BidPrice != 1825.44 || after.TimestampNs != 1_794_712_726_856_000_000 {
			t.Fatalf("corrupt frame mutated SHM: %+v", after)
		}
	}

	// 3. Future timestamp > 1s triggers reconnect error.
	future := []byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":110,"s":"ETHUSDT","b":"1826.00","B":"1.0","a":"1826.10","A":"1.0","T":1794712729000,"E":1794712729000,"st":1}}`)
	if err := bn.processMessage(future, nowMs, states); err == nil {
		t.Fatal("future bookTicker timestamp did not return reconnect error")
	}

	// 4. Non-trading status st != 1 immediately invalidates SHM BBO.
	halted := []byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":111,"s":"ETHUSDT","b":"1826.00","B":"1.0","a":"1826.10","A":"1.0","T":1794712726880,"E":1794712726880,"st":0}}`)
	if err := bn.processMessage(halted, nowMs, states); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP); ok {
		t.Fatal("st != 1 failed to invalidate SHM BBO")
	}
}

func TestBinanceHaltAndResumeWatermarks(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("binance-halt")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()
	withTestSymbolRegistry(t, config.DefaultSymbols())
	bn := NewBinance(config.ExchangeConfig{Symbols: map[string]string{"ETH": "ETHUSDT", "BTC": "BTCUSDT"}}, matrix)
	states := make(map[uint16]binanceSymbolState)
	send := func(symbol string, id int, clocks, status string) error {
		frame := fmt.Sprintf(`{"e":"bookTicker","u":%d,"s":"%s","b":"10","B":"1","a":"11","A":"1",%s%s}`, id, symbol, clocks, status)
		return bn.processMessage([]byte(frame), 1000, states)
	}
	const trading = `,"st":1`
	const halt = `,"st":0`
	for _, step := range []struct {
		name, symbol string
		id           int
		clocks, st   string
		wantTime     uint64 // zero means the slot must be invalid
	}{
		{"first quote", "ETHUSDT", 90, `"T":100,"E":101`, trading, 100},
		{"old halt", "ETHUSDT", 95, `"T":95,"E":96`, halt, 100},
		{"halt tied with latest quote", "ETHUSDT", 88, `"T":100,"E":101`, halt, 0},
		{"delayed before halt", "ETHUSDT", 99, `"T":99,"E":100`, trading, 0},
		{"trade-time tie", "ETHUSDT", 1, `"T":100,"E":102`, trading, 0},
		{"event-time tie", "ETHUSDT", 1, `"T":101,"E":101`, trading, 0},
		{"missing explicit resume", "ETHUSDT", 1, `"T":102,"E":103`, "", 0},
		{"independent symbol", "BTCUSDT", 1, `"T":95,"E":96`, "", 95},
		{"resume with reset sequence", "ETHUSDT", 1, `"T":102,"E":103`, trading, 102},
		{"delayed halt after resume", "ETHUSDT", 91, `"T":100,"E":101`, halt, 102},
		{"delayed quote with previous epoch ID", "ETHUSDT", 99, `"T":101,"E":103`, trading, 102},
		{"advance resumed sequence", "ETHUSDT", 2, `"T":104,"E":104`, "", 104},
	} {
		if err := send(step.symbol, step.id, step.clocks, step.st); err != nil {
			t.Fatalf("%s: %v", step.name, err)
		}
		quote, ok := matrix.ReadBBO(ExchangeBinance, bn.symMap[step.symbol])
		if ok != (step.wantTime > 0) || quote.TimestampNs != step.wantTime*1_000_000 {
			t.Fatalf("%s: valid=%v, source ns=%d", step.name, ok, quote.TimestampNs)
		}
	}
	for _, clocks := range []string{
		`"T":105`, `"E":105`, `"T":106,"E":105`, `"T":3000,"E":3000`,
		`"T":"bad","E":105`, `"T":{},"E":105`, `"T":105,"E":null`,
	} {
		if err := send("ETHUSDT", 3, clocks, halt); err == nil {
			t.Fatalf("expected connection reset for halt with %s", clocks)
		}
	}
}

func TestBinanceDisconnectInvalidatesSHMBBO(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("binance-ws")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	published := make(chan struct{})
	releaseClose := make(chan struct{})
	var requestedPath string

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requestedPath = r.URL.RequestURI()
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		now := time.Now().UnixMilli()
		msg := `{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":501,"s":"ETHUSDT","b":"2000.10","B":"3.0","a":"2000.20","A":"4.0","T":` +
			itoa64(now) + `,"E":` + itoa64(now) + `,"st":1}}`
		_ = c.Write(r.Context(), websocket.MessageText, []byte(msg))
		close(published)
		<-releaseClose
		_ = c.Close(websocket.StatusNormalClosure, "bye")
	}))
	defer srv.Close()

	SetSymbolRegistry(config.DefaultSymbols())
	wsBase := "ws" + strings.TrimPrefix(srv.URL, "http")
	bn := NewBinance(config.ExchangeConfig{
		Enabled: true,
		WSURL:   wsBase,
		Symbols: map[string]string{"ETH": " ethusdt "},
	}, matrix)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	done := make(chan error, 1)
	go func() {
		done <- bn.connect(ctx)
	}()

	<-published
	deadline := time.Now().Add(time.Second)
	for time.Now().Before(deadline) {
		if snap, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP); ok && snap.BidPrice == 2000.10 {
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	if requestedPath != "/public/stream?streams=ethusdt@bookTicker" {
		t.Fatalf("unexpected WS request URI: %q", requestedPath)
	}
	if _, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP); !ok {
		t.Fatal("expected live BBO before disconnect")
	}

	close(releaseClose)
	<-done
	if _, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP); ok {
		t.Fatal("disconnect left stale Binance BBO in SHM")
	}
}

func TestBinanceUndatedHaltReconnectsWithFreshSequence(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("binance-halt-reconnect")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()
	withTestSymbolRegistry(t, config.DefaultSymbols())
	firstIDs := make(chan int, 2)
	firstIDs <- 501
	firstIDs <- 1
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		quote := fmt.Sprintf(`{"e":"bookTicker","u":%d,"s":"ETHUSDT","b":"10","B":"1","a":"11","A":"1","T":100,"E":101}`, <-firstIDs)
		for _, message := range []string{quote, `{"e":"bookTicker","s":"ETHUSDT","st":0}`} {
			if err := c.Write(r.Context(), websocket.MessageText, []byte(message)); err != nil {
				return
			}
		}
		_, _, _ = c.Read(r.Context())
	}))
	defer srv.Close()
	bn := NewBinance(config.ExchangeConfig{
		WSURL: "ws" + strings.TrimPrefix(srv.URL, "http"), Symbols: map[string]string{"ETH": "ETHUSDT"},
	}, matrix)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	for range 2 {
		reads := 0
		bn.onFrameRead = func(context.Context) {
			reads++
			if reads == 2 {
				if _, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP); !ok {
					t.Error("first trading publication in this connection was rejected")
				}
			}
		}
		err := bn.connect(ctx)
		if err == nil || !strings.Contains(err.Error(), "unsequenced non-trading status") || reads != 2 {
			t.Fatalf("connection read %d frames and returned %v", reads, err)
		}
		if _, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP); ok {
			t.Fatal("unsequenced halt left a visible quote after disconnect")
		}
	}
}

func TestBinanceParserEdgeCasesAndArbitraryKeyOrder(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("binance-edge")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	withTestSymbolRegistry(t, map[string]uint16{"ETH": SymbolETHPERP, "BTC": SymbolBTCPERP})
	bn := NewBinance(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://fstream.binance.com",
		Symbols: map[string]string{"ETH": "ETHUSDT", "BTC": "BTCUSDT"},
	}, matrix)

	states := make(map[uint16]binanceSymbolState)
	nowMs := int64(1_794_712_726_900)

	// 1. Reordered outer keys ("data" before "stream"), reordered inner keys, extra nested field, and "st": null.
	reordered := []byte(`{"data":{"extra":{"nested":[1,{"k":"v"}]},"st":null,"A":"9.5","a":"1825.55","B":"7.5","b":"1825.50","E":1794712726860,"T":1794712726859,"s":"ETHUSDT","u":100,"e":"bookTicker"},"stream":"EthUsdt@bookTicker"}`)
	if err := bn.processMessage(reordered, nowMs, states); err != nil {
		t.Fatal(err)
	}
	snap, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP)
	if !ok || snap.BidPrice != 1825.50 || snap.AskPrice != 1825.55 || snap.TimestampNs != 1_794_712_726_859_000_000 {
		t.Fatalf("reordered combined frame failed: ok=%v snap=%+v", ok, snap)
	}

	// 2. Direct flat bookTicker JSON (no combined envelope) and missing "st".
	flat := []byte(`{"e":"bookTicker","u":101,"s":"ETHUSDT","b":"1825.60","B":"8.0","a":"1825.65","A":"6.0","T":1794712726861,"E":1794712726861}`)
	if err := bn.processMessage(flat, nowMs, states); err != nil {
		t.Fatal(err)
	}
	snap, ok = matrix.ReadBBO(ExchangeBinance, SymbolETHPERP)
	if !ok || snap.BidPrice != 1825.60 {
		t.Fatalf("flat bookTicker failed: ok=%v snap=%+v", ok, snap)
	}

	// 3. Escaped JSON string symbol and stream still match cleanly.
	escaped := []byte(`{"stream":"ethusdt\u0040bookTicker","data":{"e":"bookTicker","u":102,"s":"ETH\u0055SDT","b":"1825.70","B":"5.0","a":"1825.75","A":"5.0","T":1794712726862,"E":1794712726862,"st":1}}`)
	if err := bn.processMessage(escaped, nowMs, states); err != nil {
		t.Fatal(err)
	}
	snap, ok = matrix.ReadBBO(ExchangeBinance, SymbolETHPERP)
	if !ok || snap.BidPrice != 1825.70 {
		t.Fatalf("escaped JSON frame failed: ok=%v snap=%+v", ok, snap)
	}

	// 4. Ignored / malformed / wrong-type frames must not mutate SHM.
	for _, ignored := range [][]byte{
		[]byte(`{invalid`),
		[]byte(`{"stream":"ethusdt@depth","data":{"e":"bookTicker","u":200,"s":"ETHUSDT","b":"1830.00","B":"1.0","a":"1830.10","A":"1.0","T":1794712726863,"E":1794712726863}}`),
		[]byte(`{"stream":"ethusdt@BOOKTICKER","data":{"e":"bookTicker","u":201,"s":"ETHUSDT","b":"1830.00","B":"1.0","a":"1830.10","A":"1.0","T":1794712726863,"E":1794712726863}}`),
		[]byte(`{"stream":"ethusdt@bookTicker","data":null}`),
		[]byte(`{"stream":"ethusdt@bookTicker","data":123}`),
		[]byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":-1,"s":"ETHUSDT","b":"1830.00","B":"1.0","a":"1830.10","A":"1.0","T":1794712726863,"E":1794712726863}}`),
		[]byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":202,"s":"ETHUSDT","b":1830.00,"B":"1.0","a":"1830.10","A":"1.0","T":1794712726863,"E":1794712726863}}`),
		[]byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":203,"s":"ETHUSDT","b":"1830.00","B":"1.0","a":"1830.10","A":"1.0","T":1794712726863,"E":1794712726863,"st":"1"}}`),
	} {
		if err := bn.processMessage(ignored, nowMs, states); err != nil {
			t.Fatalf("unexpected error on ignored frame: %v", err)
		}
		after, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP)
		if !ok || after.BidPrice != 1825.70 {
			t.Fatalf("ignored frame mutated SHM: ok=%v snap=%+v", ok, after)
		}
	}

	// 5. A non-trading status invalidates SHM. A later resume can restart its update ID.
	halted := []byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":103,"s":"ETHUSDT","b":"1825.80","B":"1.0","a":"1825.90","A":"1.0","T":1794712726864,"E":1794712726864,"st":0}}`)
	if err := bn.processMessage(halted, nowMs, states); err != nil {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP); ok {
		t.Fatal("st != 1 failed to invalidate SHM")
	}
	resumed := []byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":1,"s":"ETHUSDT","b":"1825.85","B":"2.0","a":"1825.95","A":"2.0","T":1794712726865,"E":1794712726865,"st":1}}`)
	if err := bn.processMessage(resumed, nowMs, states); err != nil {
		t.Fatal(err)
	}
	if snap, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP); !ok || snap.BidPrice != 1825.85 {
		t.Fatalf("resumed stream after halt failed: ok=%v snap=%+v", ok, snap)
	}
}

func TestBinanceProcessMessageZeroAlloc(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("binance-zero-alloc")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	withTestSymbolRegistry(t, map[string]uint16{"ETH": SymbolETHPERP, "BTC": SymbolBTCPERP})
	bn := NewBinance(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://fstream.binance.com",
		Symbols: map[string]string{"ETH": "ETHUSDT", "BTC": "BTCUSDT"},
	}, matrix)

	states := map[uint16]binanceSymbolState{SymbolETHPERP: {}}
	nowMs := int64(1_794_712_726_900)
	frame := []byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":100,"s":"ETHUSDT","b":"1825.44","B":"21.5","a":"1825.45","A":"18.0","T":1794712726856,"E":1794712726857,"st":1}}`)

	if err := bn.processMessage(frame, nowMs, states); err != nil {
		t.Fatal(err)
	}
	allocs := testing.AllocsPerRun(1000, func() {
		states[SymbolETHPERP] = binanceSymbolState{}
		if err := bn.processMessage(frame, nowMs, states); err != nil {
			t.Fatal(err)
		}
	})
	if allocs != 0 {
		t.Fatalf("expected 0 allocations in Binance processMessage, got %v", allocs)
	}
	snap, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP)
	if !ok || snap.BidPrice != 1825.44 || snap.AskPrice != 1825.45 {
		t.Fatalf("unexpected BBO snapshot: ok=%v snap=%+v", ok, snap)
	}
}

func BenchmarkBinanceProcessMessage(b *testing.B) {
	b.Setenv("ALEPH_SHM_DIR", b.TempDir())
	matrix, err := shm.NewMatrix("binance-bench")
	if err != nil {
		b.Fatal(err)
	}
	defer matrix.Close()

	withTestSymbolRegistry(b, map[string]uint16{"ETH": SymbolETHPERP, "BTC": SymbolBTCPERP})
	bn := NewBinance(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://fstream.binance.com",
		Symbols: map[string]string{"ETH": "ETHUSDT", "BTC": "BTCUSDT"},
	}, matrix)

	states := map[uint16]binanceSymbolState{SymbolETHPERP: {}}
	nowMs := int64(1_794_712_726_900)
	frame := []byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":100,"s":"ETHUSDT","b":"1825.44","B":"21.5","a":"1825.45","A":"18.0","T":1794712726856,"E":1794712726857,"st":1}}`)

	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		states[SymbolETHPERP] = binanceSymbolState{}
		if err := bn.processMessage(frame, nowMs, states); err != nil {
			b.Fatal(err)
		}
	}
}

func itoa64(v int64) string {
	var buf [32]byte
	i := len(buf)
	for v > 0 {
		i--
		buf[i] = byte('0' + v%10)
		v /= 10
	}
	return string(buf[i:])
}

func TestBinanceStampsSocketReceiptNsBeforeDispatch(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("binance-receipt-ns")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()

	withTestSymbolRegistry(t, map[string]uint16{"ETH": SymbolETHPERP, "BTC": SymbolBTCPERP})
	bn := NewBinance(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "wss://fstream.binance.com",
		Symbols: map[string]string{"ETH": "ETHUSDT", "BTC": "BTCUSDT"},
	}, matrix)

	// 1. Direct unit check: processMessageAt preserves sub-ms receipt nanoseconds monotonically.
	states := make(map[uint16]binanceSymbolState)
	recv1 := time.Unix(1_794_712_726, 123_456_789)
	frame1 := []byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":100,"s":"ETHUSDT","b":"1825.44","B":"21.5","a":"1825.45","A":"18.0","T":1794712726700,"E":1794712726701,"st":1}}`)
	if err := bn.processMessageAt(frame1, recv1, states); err != nil {
		t.Fatal(err)
	}
	snap1, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP)
	if !ok || snap1.FeederReceiptNs != uint64(recv1.UnixNano()) {
		t.Fatalf("frame 1 FeederReceiptNs=%d want=%d (ok=%v)", snap1.FeederReceiptNs, recv1.UnixNano(), ok)
	}

	recv2 := time.Unix(1_794_712_726, 987_654_321)
	frame2 := []byte(`{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":101,"s":"ETHUSDT","b":"1825.54","B":"20.0","a":"1825.55","A":"19.0","T":1794712726900,"E":1794712726901,"st":1}}`)
	if err := bn.processMessageAt(frame2, recv2, states); err != nil {
		t.Fatal(err)
	}
	snap2, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP)
	if !ok || snap2.FeederReceiptNs != uint64(recv2.UnixNano()) {
		t.Fatalf("frame 2 FeederReceiptNs=%d want=%d (ok=%v)", snap2.FeederReceiptNs, recv2.UnixNano(), ok)
	}
	if snap2.FeederReceiptNs <= snap1.FeederReceiptNs {
		t.Fatalf("expected strictly monotonic FeederReceiptNs: snap2=%d <= snap1=%d", snap2.FeederReceiptNs, snap1.FeederReceiptNs)
	}

	// 2. End-to-end WS check: dispatch stall after socket read must not delay FeederReceiptNs.
	matrixWS, err := shm.NewMatrix("binance-receipt-ws")
	if err != nil {
		t.Fatal(err)
	}
	defer matrixWS.Close()

	var mu sync.Mutex
	var sentNs []int64
	var beforeDispatchNs []int64
	sendSecond := make(chan struct{})

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()

		now1 := time.Now().UnixMilli()
		msg1 := `{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":501,"s":"ETHUSDT","b":"2000.10","B":"3.0","a":"2000.20","A":"4.0","T":` +
			itoa64(now1) + `,"E":` + itoa64(now1) + `,"st":1}}`
		mu.Lock()
		sentNs = append(sentNs, time.Now().UnixNano())
		mu.Unlock()
		_ = c.Write(r.Context(), websocket.MessageText, []byte(msg1))

		select {
		case <-r.Context().Done():
			return
		case <-sendSecond:
		}

		now2 := time.Now().UnixMilli()
		msg2 := `{"stream":"ethusdt@bookTicker","data":{"e":"bookTicker","u":502,"s":"ETHUSDT","b":"2001.10","B":"3.0","a":"2001.20","A":"4.0","T":` +
			itoa64(now2) + `,"E":` + itoa64(now2) + `,"st":1}}`
		mu.Lock()
		sentNs = append(sentNs, time.Now().UnixNano())
		mu.Unlock()
		_ = c.Write(r.Context(), websocket.MessageText, []byte(msg2))
		<-r.Context().Done()
	}))
	defer srv.Close()

	bnWS := NewBinance(config.ExchangeConfig{
		Enabled: true,
		WSURL:   "ws" + strings.TrimPrefix(srv.URL, "http"),
		Symbols: map[string]string{"ETH": "ETHUSDT"},
	}, matrixWS)
	bnWS.onFrameRead = func(ctx context.Context) {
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
		done <- bnWS.connect(ctx)
	}()

	var wsSnap1 shm.ShmBboMessage
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if snap, ok := matrixWS.ReadBBO(ExchangeBinance, SymbolETHPERP); ok && snap.BidPrice == 2000.10 {
			wsSnap1 = snap
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	if wsSnap1.FeederReceiptNs == 0 {
		t.Fatal("timed out waiting for first Binance WS BBO with non-zero FeederReceiptNs")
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
		if snap, ok := matrixWS.ReadBBO(ExchangeBinance, SymbolETHPERP); ok && snap.BidPrice == 2001.10 {
			wsSnap2 = snap
			break
		}
		time.Sleep(5 * time.Millisecond)
	}
	if wsSnap2.FeederReceiptNs == 0 {
		t.Fatal("timed out waiting for second Binance WS BBO with non-zero FeederReceiptNs")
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

func TestBinanceRunWithdrawsPreviousBBOBeforeFirstDial(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("binance-start")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()
	withTestSymbolRegistry(t, config.DefaultSymbols())
	bn := NewBinance(config.ExchangeConfig{Symbols: map[string]string{"ETH": "ETHUSDT"}}, matrix)
	matrix.WriteBBOWithReceipt(ExchangeBinance, SymbolETHPERP, 100, 200, 10, 1, 11, 1)
	if _, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP); !ok {
		t.Fatal("missing synthetic previous quote")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel() // the connection loop exits without a successful dial
	if err := bn.Run(ctx); err != context.Canceled {
		t.Fatal(err)
	}
	if _, ok := matrix.ReadBBO(ExchangeBinance, SymbolETHPERP); ok {
		t.Error("previous quote still visible before first connection")
	}
}

func TestBinanceReconnectPreservesTimedHaltAndSourceClocks(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	matrix, err := shm.NewMatrix("binance-clock-reconnect")
	if err != nil {
		t.Fatal(err)
	}
	defer matrix.Close()
	withTestSymbolRegistry(t, config.DefaultSymbols())
	type step struct {
		symbol           string
		id, trade, event int
		status           string
		wantTime         uint64
	}
	const trading = `,"st":1`
	sessions := [][]step{{
		{"ETHUSDT", 90, 100, 101, trading, 100},
		{"ETHUSDT", 91, 101, 102, `,"st":0`, 0},
		{"BTCUSDT", 50, 100, 102, "", 100},
	}, {
		{"ETHUSDT", 1, 100, 101, trading, 0}, // delayed before halt
		{"ETHUSDT", 2, 101, 103, trading, 0}, // trade time tied
		{"ETHUSDT", 3, 102, 102, trading, 0}, // event time tied
		{"ETHUSDT", 4, 103, 104, "", 0},      // no explicit resume
		{"BTCUSDT", 1, 99, 103, "", 0},       // trade time regressed
		{"BTCUSDT", 2, 101, 101, "", 0},      // event time regressed
		{"BTCUSDT", 3, 101, 104, "", 101},    // independent fresh sequence
		{"ETHUSDT", 5, 103, 104, trading, 103},
	}}
	next := make(chan []step, len(sessions))
	for _, session := range sessions {
		next <- session
	}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		c, err := websocket.Accept(w, r, nil)
		if err != nil {
			return
		}
		defer c.CloseNow()
		for _, s := range <-next {
			msg := fmt.Sprintf(`{"e":"bookTicker","u":%d,"s":"%s","b":"10","B":"1","a":"11","A":"1","T":%d,"E":%d%s}`, s.id, s.symbol, s.trade, s.event, s.status)
			if err := c.Write(r.Context(), websocket.MessageText, []byte(msg)); err != nil {
				return
			}
		}
		_ = c.Write(r.Context(), websocket.MessageText, []byte("{}")) // observe the final publication
		_ = c.Close(websocket.StatusNormalClosure, "end of session")
	}))
	defer srv.Close()
	bn := NewBinance(config.ExchangeConfig{
		WSURL: "ws" + strings.TrimPrefix(srv.URL, "http"), Symbols: map[string]string{"ETH": "ETHUSDT", "BTC": "BTCUSDT"},
	}, matrix)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	for i, session := range sessions {
		reads := 0
		bn.onFrameRead = func(context.Context) {
			if reads > 0 {
				s := session[reads-1]
				quote, ok := matrix.ReadBBO(ExchangeBinance, bn.symMap[s.symbol])
				if ok != (s.wantTime != 0) || quote.TimestampNs != s.wantTime*1_000_000 {
					t.Errorf("session %d frame %d: valid=%v timestamp=%d want ms=%d", i, reads, ok, quote.TimestampNs, s.wantTime)
				}
			}
			reads++
		}
		err := bn.connect(ctx)
		if reads != len(session)+1 || websocket.CloseStatus(err) != websocket.StatusNormalClosure {
			t.Fatalf("session %d: read %d frames and returned %v", i, reads, err)
		}
	}
}
