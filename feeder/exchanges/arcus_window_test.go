package exchanges

import (
	"encoding/json"
	"math/rand"
	"strconv"
	"testing"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/shm"
)

const windowStartUs = int64(1798499999000000)

type arcusRows [][2]string

func windowImage(bid bool, size int) arcusRows {
	rows := make(arcusRows, size)
	for i := range rows {
		p := 101 + i
		if bid {
			p = 100 - i
		}
		rows[i] = [2]string{strconv.Itoa(p), "1"}
	}
	return rows
}

func windowFrame(t *testing.T, channel string, seq, gseq uint64, us int64, bids, asks arcusRows) []byte {
	t.Helper()
	if bids == nil {
		bids = arcusRows{}
	}
	if asks == nil {
		asks = arcusRows{}
	}
	raw, err := json.Marshal(map[string]any{
		"type": "channel_data", "channel": channel, "id": "NVDA-USD",
		"contents": map[string]any{"lastSequenceId": seq, "globalSequenceId": gseq, "timestamp": us, "bids": bids, "asks": asks},
	})
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

// Starting from 20 visible levels, remove 16 of the best. A single quote
// far outside the seed says nothing about the missing levels in between.
func TestArcusUnknownTailCannotSupplyFifthLevel(t *testing.T) {
	for _, tc := range []struct {
		name        string
		bid, buffer bool
	}{
		{"bids", true, false}, {"asks", false, false}, {"buffered-bids", true, true}, {"buffered-asks", false, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			a, matrix, depth := newTestArcusDelta(t)
			states := make(map[uint16]arcusSymbolState)
			now := time.UnixMicro(windowStartUs + 10000)
			send := func(frame []byte) {
				t.Helper()
				if err := a.handleMessage(frame, now, states); err != nil {
					t.Fatal(err)
				}
			}
			bids, asks := windowImage(true, 20), windowImage(false, 20)
			seed := windowFrame(t, "l2Orderbook", 10, 110, windowStartUs, bids, asks)
			del := windowImage(tc.bid, 16)
			for i := range del {
				del[i][1] = "0"
			}
			var db, da arcusRows
			if tc.bid {
				db = append(del, [2]string{"40", "2"})
			} else {
				da = append(del, [2]string{"170", "2"})
			}
			delta := windowFrame(t, "l2OrderbookUpdates", 11, 111, windowStartUs+1, db, da)
			if tc.buffer {
				send(delta)
				send(seed)
			} else {
				send(seed)
				send(delta)
			}
			if states[1003].deltaBook.inSync || a.DeltaPublished() != 0 {
				t.Fatal("unproven depth was considered continuous")
			}
			if _, ok := depth.ReadDepth(1003, ExchangeArcus); ok {
				t.Fatal("known depleted depth remained available")
			}
			if _, ok := matrix.ReadBBO(ExchangeArcus, 1003); ok {
				t.Fatal("disproved top of book remained available")
			}
			if tc.bid {
				bids = append(bids[16:], [2]string{"80", "3"})
			} else {
				asks = append(asks[16:], [2]string{"121", "3"})
			}
			// A periodic image at the exact depleted event must also restore SHM.
			send(windowFrame(t, "l2Orderbook", 11, 111, windowStartUs+1, bids, asks))
			if _, ok := matrix.ReadBBO(ExchangeArcus, 1003); !ok {
				t.Fatal("depleted BBO did not recover")
			}
			if !states[1003].deltaBook.inSync {
				t.Fatal("authoritative image failed to recover")
			}
			d, ok := depth.ReadDepth(1003, ExchangeArcus)
			if !ok || d.Bids[4].Price != mustWindowPrice(t, bids[4][0]) || d.Asks[4].Price != mustWindowPrice(t, asks[4][0]) {
				t.Fatal("wrong fifth level after recovery")
			}
		})
	}
}

func mustWindowPrice(t *testing.T, s string) float64 {
	t.Helper()
	p, err := strconv.ParseFloat(s, 64)
	if err != nil {
		t.Fatal(err)
	}
	return p
}

func TestArcusRegressingDeltaCannotContaminateTheNextUpdate(t *testing.T) {
	for _, tc := range []struct {
		name   string
		global uint64
		offset int64
	}{
		{"global-sequence", 109, 1}, {"time", 111, -1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			a, _, depth := newTestArcusDelta(t)
			st := make(map[uint16]arcusSymbolState)
			for _, frame := range [][]byte{
				windowFrame(t, "l2Orderbook", 10, 110, windowStartUs, windowImage(true, 20), windowImage(false, 20)),
				windowFrame(t, "l2OrderbookUpdates", 11, tc.global, windowStartUs+tc.offset, arcusRows{{"99", "77"}}, nil),
				windowFrame(t, "l2OrderbookUpdates", 12, 112, windowStartUs+2, nil, arcusRows{{"101", "2"}}),
			} {
				if err := a.handleMessage(frame, time.UnixMicro(windowStartUs+1000), st); err != nil {
					t.Fatal(err)
				}
			}
			d, ok := depth.ReadDepth(1003, ExchangeArcus)
			if !ok || d.Bids[1].Size != 1 || st[1003].deltaBook.inSync {
				t.Fatal("a later update published a rejected predecessor")
			}
		})
	}
}

func TestArcusOldSnapshotRepairCannotRollBackFresherBBO(t *testing.T) {
	a, matrix, depth := newTestArcusDelta(t)
	st := make(map[uint16]arcusSymbolState)
	bids, asks := windowImage(true, 20), windowImage(false, 20)
	initial := windowFrame(t, "l2Orderbook", 10, 110, windowStartUs, bids, asks)
	bbo := []byte(`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"lastSequenceId":11,"globalSequenceId":111,"timestamp":1798499999000001,"bestBid":{"price":"100","size":"10"},"bestAsk":{"price":"101","size":"1"}}}`)
	bids[1][1] = "3"
	for _, frame := range [][]byte{initial, bbo, windowFrame(t, "l2Orderbook", 10, 110, windowStartUs, bids, asks)} {
		if err := a.handleMessage(frame, time.UnixMicro(windowStartUs+10), st); err != nil {
			t.Fatal(err)
		}
	}
	top, ok := matrix.ReadBBO(ExchangeArcus, 1003)
	if !ok || top.BidSize != 10 || st[1003].bboSeq != 111 {
		t.Fatal("repair of depth rewound a newer BBO")
	}
	d, ok := depth.ReadDepth(1003, ExchangeArcus)
	if !ok || d.Bids[1].Size != 3 {
		t.Fatal("same-watermark depth did not repair")
	}
}

func TestArcusLowerMarketSequenceCannotUseANewerGlobalSequence(t *testing.T) {
	a, m, d := newTestArcusDelta(t)
	st := make(map[uint16]arcusSymbolState)
	bids, asks := windowImage(true, 20), windowImage(false, 20)
	initial := windowFrame(t, "l2Orderbook", 10, 110, windowStartUs, bids, asks)
	bids[0][1] = "88"
	for _, f := range [][]byte{initial, windowFrame(t, "l2Orderbook", 9, 111, windowStartUs+1, bids, asks)} {
		if err := a.handleMessage(f, time.UnixMicro(windowStartUs+100), st); err != nil {
			t.Fatal(err)
		}
	}
	bbo, ok := m.ReadBBO(ExchangeArcus, 1003)
	depth, okD := d.ReadDepth(1003, ExchangeArcus)
	if !ok || !okD || bbo.BidSize != 1 || depth.Bids[0].Size != 1 || st[1003].deltaBook.lastSeq != 10 {
		t.Fatal("regressing seed changed a published view")
	}
}

func TestArcusRefreshCorrectsLevelSixBeforeItSurfaces(t *testing.T) {
	a, _, d := newTestArcusDelta(t)
	st := make(map[uint16]arcusSymbolState)
	bids, asks := windowImage(true, 20), windowImage(false, 20)
	initial := windowFrame(t, "l2Orderbook", 10, 110, windowStartUs, bids, asks)
	bids[5][1] = "42"
	for _, f := range [][]byte{initial, windowFrame(t, "l2Orderbook", 10, 110, windowStartUs, bids, asks), windowFrame(t, "l2OrderbookUpdates", 11, 111, windowStartUs+1, arcusRows{{"100", "0"}}, nil)} {
		if err := a.handleMessage(f, time.UnixMicro(windowStartUs+100), st); err != nil {
			t.Fatal(err)
		}
	}
	depth, ok := d.ReadDepth(1003, ExchangeArcus)
	if !ok || depth.Bids[4].Size != 42 {
		t.Fatal("stale sixth level promoted into view")
	}
}

func TestArcusMultipleMarketUpdatesPerEvent(t *testing.T) {
	a, matrix, depth := newTestArcusDelta(t)
	states := make(map[uint16]arcusSymbolState)
	bids, asks := windowImage(true, 20), windowImage(false, 20)
	send := func(f []byte) {
		t.Helper()
		if err := a.handleMessage(f, time.UnixMicro(windowStartUs+100), states); err != nil {
			t.Fatal(err)
		}
	}
	send(windowFrame(t, "l2Orderbook", 10, 110, windowStartUs, bids, asks))
	send(windowFrame(t, "l2OrderbookUpdates", 11, 111, windowStartUs+1, arcusRows{{"100", "2"}}, nil))
	send(windowFrame(t, "l2OrderbookUpdates", 12, 111, windowStartUs+1, arcusRows{{"100", "0"}}, nil))
	top, live := matrix.ReadBBO(ExchangeArcus, 1003)
	book, ok := depth.ReadDepth(1003, ExchangeArcus)
	if !ok || !live || top.BidPrice != 99 || book.Bids[0].Price != 99 {
		t.Fatal("second change in the same global event was lost")
	}
	del := windowImage(true, 16)[1:]
	for i := range del {
		del[i][1] = "0"
	}
	send(windowFrame(t, "l2OrderbookUpdates", 13, 111, windowStartUs+1, del, nil))
	_, live = matrix.ReadBBO(ExchangeArcus, 1003)
	_, ok = depth.ReadDepth(1003, ExchangeArcus)
	if live || ok || states[1003].deltaBook.inSync {
		t.Fatal("depleted view still visible after a same-event deletion")
	}
}

func TestArcusIndependentBBOAndOfflineImage(t *testing.T) {
	a, matrix, depth := newTestArcusDelta(t)
	states := make(map[uint16]arcusSymbolState)
	bids, asks := windowImage(true, 20), windowImage(false, 20)
	send := func(f []byte) {
		t.Helper()
		if err := a.handleMessage(f, time.UnixMicro(windowStartUs+100), states); err != nil {
			t.Fatal(err)
		}
	}
	send(windowFrame(t, "l2Orderbook", 10, 110, windowStartUs, bids, asks))
	send([]byte(`{"type":"channel_data","channel":"bbo","id":"NVDA-USD","contents":{"lastSequenceId":12,"globalSequenceId":111,"timestamp":1798499999000001,"bestBid":{"price":"100","size":"5"},"bestAsk":{"price":"101","size":"1"}}}`))
	for _, size := range []string{"2", "3"} {
		bids[0][1] = size
		send(windowFrame(t, "l2Orderbook", 11, 111, windowStartUs+1, bids, asks))
	}
	if top, ok := matrix.ReadBBO(ExchangeArcus, 1003); !ok || top.BidSize != 5 {
		t.Fatal("independent BBO overwritten by same-event image repair")
	}
	send([]byte(`{"type":"channel_data","channel":"l2Orderbook","id":"NVDA-USD","contents":{"globalSequenceId":112,"timestamp":1798499999000002,"bids":[],"asks":[]}}`))
	_, live := matrix.ReadBBO(ExchangeArcus, 1003)
	_, ok := depth.ReadDepth(1003, ExchangeArcus)
	if live || ok || states[1003].deltaBook.inSync {
		t.Fatal("offline snapshot without a market sequence left a live view")
	}
	send(windowFrame(t, "l2Orderbook", 13, 112, windowStartUs+2, bids, asks))
	_, live = matrix.ReadBBO(ExchangeArcus, 1003)
	_, ok = depth.ReadDepth(1003, ExchangeArcus)
	if live || ok {
		t.Fatal("same-event image resurrected an explicitly invalidated view")
	}
}

func TestArcusZeroInAnchorCannotOpenUnknownTail(t *testing.T) {
	a, _, depth := newTestArcusDelta(t)
	states := make(map[uint16]arcusSymbolState)
	bids, asks := windowImage(true, 20), windowImage(false, 20)
	bids[19][1] = "0"
	frame := windowFrame(t, "l2Orderbook", 10, 110, windowStartUs, bids, asks)
	if err := a.handleMessage(frame, time.UnixMicro(windowStartUs+10), states); err == nil {
		t.Fatal("zero-sized level must be a deletion in a delta, never part of an anchor")
	}
	if _, ok := depth.ReadDepth(1003, ExchangeArcus); ok {
		t.Fatal("malformed image became visible")
	}
}

// Compare the bounded side with an independent full ladder. A refresh is
// permitted when evidence runs out, but a wrong published level never is.
func TestArcusPublishedWindowMatchesFullBook(t *testing.T) {
	r := rand.New(rand.NewSource(6721))
	updates, published := 0, 0
	for _, bid := range []bool{true, false} {
		px := func(i int) float64 {
			if bid {
				return float64(1000 - i)
			}
			return float64(1000 + i)
		}
		for n := 0; n < 400; n++ {
			var s arcusKnownSide
			var full [120]int
			image := func() []shm.PriceLevel {
				side := make([]shm.PriceLevel, 0, arcusSnapshotAnchorLevels)
				for i, v := range full {
					if v > 0 {
						side = append(side, shm.PriceLevel{Price: px(i), Size: float64(v)})
						if len(side) == arcusSnapshotAnchorLevels {
							break
						}
					}
				}
				return side
			}
			for i := range full {
				full[i] = r.Intn(2)
			}
			if !s.seed(image(), bid) {
				t.Fatal("cannot seed")
			}
			for round := 0; round < 200; round++ {
				changes := make([]shm.PriceLevel, 0, 8)
				for _, i := range r.Perm(len(full))[:1+r.Intn(24)] {
					q := r.Intn(4)
					if r.Intn(2) == 0 {
						q = 0
					}
					full[i] = q
					changes = append(changes, shm.PriceLevel{Price: px(i), Size: float64(q)})
				}
				updates++
				s.apply(changes, bid)
				actual := image()
				if len(s.levels) >= s.minimum {
					published++
					for i := 0; i < shm.DepthLevels; i++ {
						if i >= len(s.levels) || i >= len(actual) || s.levels[i] != actual[i] {
							t.Fatalf("wrong top5: round %d, bid %t, n %d, i %d", round, bid, n, i)
						}
					}
				} else if !s.seed(actual, bid) {
					t.Fatal("cannot refresh")
				}
			}
		}
	}
	t.Logf("frames=%d, validated live top5=%d", updates, published)
}
