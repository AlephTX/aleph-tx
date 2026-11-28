package shm

import (
	"encoding/binary"
	"math"
	"os"
	"path/filepath"
	"sync"
	"sync/atomic"
	"testing"
	"time"
	"unsafe"
)

func TestDepthMappingLayoutAndLastSlot(t *testing.T) {
	path := filepath.Join(t.TempDir(), "depth")
	w, err := NewDepthWriter(path, NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	defer w.Close()
	info, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	if want := int64(NumSymbols*8 + NumSymbols*NumExchanges*DepthSlotSize); info.Size() != want {
		t.Fatalf("mapping size %d, want %d", info.Size(), want)
	}
	if offset := unsafe.Offsetof(w.data.DepthMatrix); offset != NumSymbols*8 {
		t.Fatalf("depth header=%d", offset)
	}
	if unsafe.Offsetof(ShmDepthSnapshot{}.TimestampNs) != 16 || unsafe.Offsetof(ShmDepthSnapshot{}.Bids) != 24 {
		t.Fatal("cross-language depth field ABI changed")
	}
	bids, asks := [DepthLevels]PriceLevel{{Price: 100, Size: 2}}, [DepthLevels]PriceLevel{{Price: 101, Size: 3}}
	w.WriteDepth(NumSymbols-1, NumExchanges-1, 42, bids, asks)
	slot := w.data.DepthMatrix[NumSymbols-1][NumExchanges-1]
	if slot.TimestampNs != 42 || slot.Bids[0] != bids[0] || slot.Seqlock != 2 {
		t.Fatalf("bad final slot: %+v", slot)
	}
	w.WriteDepth(NumSymbols, 0, 42, bids, asks)
	w.WriteDepth(0, NumExchanges, 42, bids, asks)
	// Stale, crossed, NaN, and empty-top depth updates are rejected without bumping version.
	verBefore := w.GetVersion(NumSymbols - 1)
	w.WriteDepth(NumSymbols-1, NumExchanges-1, 41, bids, asks)
	w.WriteDepth(NumSymbols-1, NumExchanges-1, 43, asks, bids)
	w.WriteDepth(NumSymbols-1, NumExchanges-1, 43, [DepthLevels]PriceLevel{{Price: math.NaN(), Size: 1}}, asks)
	w.WriteDepth(NumSymbols-1, NumExchanges-1, 43, [DepthLevels]PriceLevel{}, asks)
	if got := w.GetVersion(NumSymbols - 1); got != verBefore {
		t.Fatalf("invalid or stale depth published: version=%d, want %d", got, verBefore)
	}
	w.InvalidateDepth(NumSymbols-1, NumExchanges-1)
	slot = w.data.DepthMatrix[NumSymbols-1][NumExchanges-1]
	if slot.TimestampNs != 0 || slot.Bids[0].Size != 0 || slot.Asks[0].Size != 0 || w.GetVersion(NumSymbols-1) != verBefore+1 {
		t.Fatalf("depth slot not invalidated: %+v", slot)
	}
	if _, err := NewDepthWriter(filepath.Join(t.TempDir(), "bad"), 1); err == nil {
		t.Fatal("accepted incompatible symbol count")
	}
}

func TestMatrixRejectsInvalidAndReorderedQuotes(t *testing.T) {
	m := &Matrix{shm: new(ShmMarketState)}
	m.WriteBBO(2, 1002, 100, 10, 1, 11, 2)
	for _, tc := range []struct {
		ts             uint64
		bid, size, ask float64
	}{
		{99, 10, 1, 11}, {0, 10, 1, 11}, {101, math.NaN(), 1, 11},
		{101, 10, math.Inf(1), 11}, {101, 11, 1, 10}, {101, 10, 0, 11},
	} {
		m.WriteBBO(2, 1002, tc.ts, tc.bid, tc.size, tc.ask, 2)
	}
	if got := m.GetVersion(1002); got != 1 {
		t.Fatalf("invalid quote published: version=%d", got)
	}
	m.InvalidateBBO(2, 1002)
	if m.shm.BboMatrix[1002][2].TimestampNs != 0 || m.shm.BboMatrix[1002][2].FeederReceiptNs != 0 || m.GetVersion(1002) != 2 {
		t.Fatal("book not invalidated")
	}
}

func TestBboLayoutMatchesRust(t *testing.T) {
	var b ShmBboMessage
	offsets := []struct {
		name string
		got  uintptr
		want uintptr
	}{
		{"Seqlock", unsafe.Offsetof(b.Seqlock), 0},
		{"MsgType", unsafe.Offsetof(b.MsgType), 4},
		{"ExchangeID", unsafe.Offsetof(b.ExchangeID), 5},
		{"SymbolID", unsafe.Offsetof(b.SymbolID), 6},
		{"TimestampNs", unsafe.Offsetof(b.TimestampNs), 8},
		{"BidPrice", unsafe.Offsetof(b.BidPrice), 16},
		{"BidSize", unsafe.Offsetof(b.BidSize), 24},
		{"AskPrice", unsafe.Offsetof(b.AskPrice), 32},
		{"AskSize", unsafe.Offsetof(b.AskSize), 40},
		{"FeederReceiptNs", unsafe.Offsetof(b.FeederReceiptNs), 48},
		{"_Reserved", unsafe.Offsetof(b._Reserved), 56},
	}
	for _, o := range offsets {
		if o.got != o.want {
			t.Errorf("%s at %d, want %d", o.name, o.got, o.want)
		}
	}
	if unsafe.Sizeof(b) != SlotSize {
		t.Fatalf("size %d, want %d", unsafe.Sizeof(b), SlotSize)
	}
}

func TestMatrixWriteBBOPropagatesAndClearsFeederReceiptNs(t *testing.T) {
	m := &Matrix{shm: new(ShmMarketState)}
	const rxNs = uint64(1_794_712_730_123_456_789)
	m.WriteBBOWithReceipt(2, 1002, 1_794_712_730_000_000_000, rxNs, 2000.0, 1.5, 2000.5, 2.0)
	snap, ok := m.ReadBBO(2, 1002)
	if !ok || snap.FeederReceiptNs != rxNs {
		t.Fatalf("expected FeederReceiptNs=%d, got ok=%v %+v", rxNs, ok, snap)
	}

	before := uint64(time.Now().UnixNano())
	m.WriteBBO(2, 1002, 1_794_712_730_001_000_000, 2001.0, 1.5, 2001.5, 2.0)
	after := uint64(time.Now().UnixNano())
	snap2, ok := m.ReadBBO(2, 1002)
	if !ok || snap2.FeederReceiptNs < before || snap2.FeederReceiptNs > after {
		t.Fatalf("expected WriteBBO FeederReceiptNs in [%d,%d], got ok=%v %+v", before, after, ok, snap2)
	}

	m.InvalidateBBO(2, 1002)
	if _, ok := m.ReadBBO(2, 1002); ok || m.shm.BboMatrix[1002][2].FeederReceiptNs != 0 {
		t.Fatalf("expected FeederReceiptNs cleared on InvalidateBBO, got %+v", m.shm.BboMatrix[1002][2])
	}
}

func TestAccountStatsConcurrentWritersPreservePositionAndFreshness(t *testing.T) {
	w := &AccountStatsWriter{stats: new(ShmAccountStats)}
	w.WriteStats(100, 100, 1, 90, .1, 200, 1)
	var wg sync.WaitGroup
	wg.Add(2)
	go func() {
		defer wg.Done()
		for i := 0; i < 1000; i++ {
			w.WriteStats(100, 100, 1, 90, .1, 200, 2)
		}
	}()
	go func() {
		defer wg.Done()
		for i := 0; i < 1000; i++ {
			w.WritePosition(3, 99)
		}
	}()
	wg.Wait()
	if w.stats.Position != 3 || w.stats.UpdatedAt != 2 || w.stats.PositionUpdatedAt != 99 || w.GetVersion() != 4002 {
		t.Fatalf("bad final stats: %+v", w.stats)
	}
	w.WriteStats(math.NaN(), 0, 0, 0, 0, 0, 3)
	w.WritePosition(math.Inf(1), 100)
	if w.stats.Position != 3 || w.stats.Collateral != 100 {
		t.Fatal("nonfinite account data published")
	}
	w.WritePosition(4, 98)
	if w.stats.Position != 3 {
		t.Fatal("stale position accepted")
	}
	w.InvalidatePosition()
	if w.stats.Position != 3 || w.stats.PositionUpdatedAt != 0 {
		t.Fatal("disconnect flattened position or retained freshness")
	}
	if unsafe.Offsetof(ShmAccountStats{}.PositionUpdatedAt) != 72 {
		t.Fatal("position freshness ABI changed")
	}
}

// The V2 ABI shared with Rust's ShmPrivateEventV2: every offset is fixed.
// FeeSource occupies the first byte of the formerly reserved tail.
func TestEventV2LayoutMatchesRust(t *testing.T) {
	var e ShmPrivateEventV2
	offsets := []struct {
		name string
		got  uintptr
		want uintptr
	}{
		{"Sequence", unsafe.Offsetof(e.Sequence), 0},
		{"ExchangeID", unsafe.Offsetof(e.ExchangeID), 8},
		{"EventType", unsafe.Offsetof(e.EventType), 9},
		{"SymbolID", unsafe.Offsetof(e.SymbolID), 10},
		{"ExchangeOrderID", unsafe.Offsetof(e.ExchangeOrderID), 16},
		{"FillPrice", unsafe.Offsetof(e.FillPrice), 24},
		{"FillSize", unsafe.Offsetof(e.FillSize), 32},
		{"RemainingSize", unsafe.Offsetof(e.RemainingSize), 40},
		{"FeePaid", unsafe.Offsetof(e.FeePaid), 48},
		{"IsAsk", unsafe.Offsetof(e.IsAsk), 56},
		{"ClientOrderID", unsafe.Offsetof(e.ClientOrderID), 64},
		{"OrderIndex", unsafe.Offsetof(e.OrderIndex), 72},
		{"OriginalSize", unsafe.Offsetof(e.OriginalSize), 80},
		{"OrderPrice", unsafe.Offsetof(e.OrderPrice), 88},
		{"TimestampNs", unsafe.Offsetof(e.TimestampNs), 96},
		{"TradeID", unsafe.Offsetof(e.TradeID), 104},
		{"FeeSource", unsafe.Offsetof(e.FeeSource), 112},
	}
	for _, o := range offsets {
		if o.got != o.want {
			t.Errorf("%s at %d, want %d", o.name, o.got, o.want)
		}
	}
	if unsafe.Sizeof(e) != 128 {
		t.Fatalf("size %d", unsafe.Sizeof(e))
	}
}

func TestEventRingGenerationProtectsWrap(t *testing.T) {
	var index, generation uint64
	rb := &EventRingBufferV2{writeIdx: &index, generation: &generation, slots: make([]ShmPrivateEventV2, V2RingBufferSlots)}
	for i := 0; i < V2RingBufferSlots+3; i++ {
		rb.Push(ShmPrivateEventV2{ExchangeOrderID: uint64(i + 10)})
		if atomic.LoadUint64(&generation) != uint64((i+1)*2) {
			t.Fatal("publication generation did not advance")
		}
	}
	if index != V2RingBufferSlots+3 || rb.slots[0].Sequence != V2RingBufferSlots || rb.slots[0].ExchangeOrderID != V2RingBufferSlots+10 {
		t.Fatal("wrapped ring corrupted")
	}
}

func BenchmarkMatrixPublish(b *testing.B) {
	m := &Matrix{shm: new(ShmMarketState)}
	b.ReportAllocs()
	for i := 0; i < b.N; i++ {
		m.WriteBBO(2, 1002, uint64(i+1), 100, 1, 101, 2)
	}
}

func TestShmReopenInvalidatesWithoutTruncatingAndRecoversOddSeqlocks(t *testing.T) {
	shmDir := t.TempDir()
	t.Setenv("ALEPH_SHM_DIR", shmDir)

	// 1. Matrix: populate slot + simulate crashed odd seqlock, then reopen while mapped.
	m1, err := NewMatrix("aleph-matrix")
	if err != nil {
		t.Fatal(err)
	}
	defer m1.Close()
	m1.WriteBBO(2, 1002, 500, 2000, 1.5, 2001, 2.0)
	atomic.StoreUint32(&m1.shm.BboMatrix[7][6].Seqlock, 3) // simulated crashed writer
	m1.shm.BboMatrix[7][6].TimestampNs = 999

	m2, err := NewMatrix("aleph-matrix")
	if err != nil {
		t.Fatal(err)
	}
	defer m2.Close()

	// Live mapping m1 remains valid (no O_TRUNC SIGBUS), stale BBO is cleared,
	// odd seqlock recovered to even, and MagicV12 stays stamped.
	if _, ok := m1.ReadBBO(2, 1002); ok {
		t.Fatal("stale BBO survived matrix reopen")
	}
	if seq := atomic.LoadUint32(&m1.shm.BboMatrix[7][6].Seqlock); seq&1 != 0 || seq != 6 {
		t.Fatalf("crashed odd seqlock not recovered cleanly: seq=%d", seq)
	}
	var gotMagic [16]byte
	binary.LittleEndian.PutUint64(gotMagic[0:8], m2.shm.BboMatrix[0][0].FeederReceiptNs)
	copy(gotMagic[8:16], m2.shm.BboMatrix[0][0]._Reserved[:])
	if gotMagic != MagicV12 {
		t.Fatal("MagicV12 missing after reopen")
	}
	if m2.GetVersion(1002) != 2 {
		t.Fatalf("symbol version not bumped on reopen: got %d", m2.GetVersion(1002))
	}

	// 2. Depth: populate + simulate crashed odd seqlock, then reopen while mapped.
	depthPath := filepath.Join(shmDir, "aleph-depth")
	d1, err := NewDepthWriter(depthPath, NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	defer d1.Close()
	bids := [DepthLevels]PriceLevel{{Price: 100, Size: 1}}
	asks := [DepthLevels]PriceLevel{{Price: 101, Size: 1}}
	d1.WriteDepth(5, 2, 777, bids, asks)
	atomic.StoreUint32(&d1.data.DepthMatrix[9][1].Seqlock, 5)
	d1.data.DepthMatrix[9][1].TimestampNs = 888

	d2, err := NewDepthWriter(depthPath, NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	defer d2.Close()
	if d1.data.DepthMatrix[5][2].TimestampNs != 0 || d2.GetVersion(5) != 2 {
		t.Fatal("stale depth survived reopen")
	}
	if seq := atomic.LoadUint32(&d1.data.DepthMatrix[9][1].Seqlock); seq&1 != 0 || seq != 8 {
		t.Fatalf("crashed depth odd seqlock not recovered: seq=%d", seq)
	}
	var gotDepthMagic [16]byte
	copy(gotDepthMagic[:], d2.data.DepthMatrix[0][0]._Reserved[:16])
	if gotDepthMagic != DepthMagicV12 {
		t.Fatal("DepthMagicV12 missing after reopen")
	}

	// 3. AccountStats: preserve Position across reopen while clearing freshness & recovering odd Version.
	a1, err := NewAccountStatsWriter("aleph-account-stats")
	if err != nil {
		t.Fatal(err)
	}
	defer a1.Close()
	a1.WriteStatsWithPosition(500, 500, 1, 450, 0.1, 900, -0.25, 1234)
	atomic.StoreUint64(&a1.stats.Version, 7) // simulated crashed odd version

	a2, err := NewAccountStatsWriter("aleph-account-stats")
	if err != nil {
		t.Fatal(err)
	}
	defer a2.Close()
	if ver := a2.GetVersion(); ver&1 != 0 || ver != 10 {
		t.Fatalf("crashed odd account version not recovered: %d", ver)
	}
	if a1.stats.Position != -0.25 || a1.stats.UpdatedAt != 0 || a1.stats.PositionUpdatedAt != 0 {
		t.Fatalf("account reopen corrupted position or retained stale freshness: %+v", a1.stats)
	}
}

func TestMatrixConcurrentWriterAndAtomicReadersNoTornSnapshots(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	m, err := NewMatrix("aleph-matrix-race")
	if err != nil {
		t.Fatal(err)
	}
	defer m.Close()

	const (
		exch       uint8  = 2
		sym        uint16 = 1002
		iterations        = 25_000
		numReaders        = 4
	)

	start := make(chan struct{})
	var done atomic.Bool
	var wg sync.WaitGroup

	// Readers: half use Matrix.ReadBBO, half perform raw Rust-equivalent per-word atomic loads.
	for r := range numReaders {
		wg.Add(1)
		go func(readerID int) {
			defer wg.Done()
			<-start
			slot := &m.shm.BboMatrix[sym][exch]
			checkSnap := func(snap ShmBboMessage) {
				if snap.TimestampNs == 0 {
					return
				}
				step := snap.TimestampNs / 10
				wantBid := float64(1000 + (step % 500))
				if snap.MsgType != 1 || snap.ExchangeID != exch || snap.SymbolID != sym {
					t.Errorf("torn BBO header: %+v", snap)
					return
				}
				if snap.BidPrice != wantBid ||
					snap.BidSize != wantBid*2.0 ||
					snap.AskPrice != wantBid+1.0 ||
					snap.AskSize != wantBid*3.0 {
					t.Errorf("torn BBO payload: %+v (wantBid=%v)", snap, wantBid)
				}
			}

			for !done.Load() {
				if readerID%2 == 0 {
					if snap, ok := m.ReadBBO(exch, sym); ok {
						checkSnap(snap)
					}
					continue
				}
				seq1 := atomic.LoadUint32(&slot.Seqlock)
				if seq1&1 != 0 {
					continue
				}
				hdr := atomic.LoadUint32((*uint32)(unsafe.Pointer(&slot.MsgType)))
				snap := ShmBboMessage{
					Seqlock:     seq1,
					MsgType:     uint8(hdr),
					ExchangeID:  uint8(hdr >> 8),
					SymbolID:    uint16(hdr >> 16),
					TimestampNs: atomic.LoadUint64(&slot.TimestampNs),
					BidPrice:    math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&slot.BidPrice)))),
					BidSize:     math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&slot.BidSize)))),
					AskPrice:    math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&slot.AskPrice)))),
					AskSize:     math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&slot.AskSize)))),
				}
				seq2 := atomic.LoadUint32(&slot.Seqlock)
				if seq1 == seq2 && snap.TimestampNs != 0 {
					checkSnap(snap)
				}
			}
		}(r)
	}

	wg.Add(1)
	go func() {
		defer wg.Done()
		<-start
		for i := uint64(1); i <= iterations; i++ {
			if i%2500 == 0 {
				m.InvalidateBBO(exch, sym)
				continue
			}
			bid := float64(1000 + (i % 500))
			m.WriteBBO(exch, sym, i*10, bid, bid*2.0, bid+1.0, bid*3.0)
		}
		// Ensure final state is valid and published
		finalBid := float64(1000 + ((iterations + 1) % 500))
		m.WriteBBO(exch, sym, (iterations+1)*10, finalBid, finalBid*2.0, finalBid+1.0, finalBid*3.0)
		done.Store(true)
	}()

	close(start)
	wg.Wait()

	snap, ok := m.ReadBBO(exch, sym)
	if !ok || snap.TimestampNs != (iterations+1)*10 {
		t.Fatalf("unexpected final BBO snapshot: ok=%v snap=%+v", ok, snap)
	}
}

func TestDepthConcurrentWriterAndAtomicReadersNoTornSnapshots(t *testing.T) {
	depthPath := filepath.Join(t.TempDir(), "aleph-depth-race")
	w, err := NewDepthWriter(depthPath, NumSymbols)
	if err != nil {
		t.Fatal(err)
	}
	defer w.Close()

	const (
		exch       uint8  = 2
		sym        uint16 = 513
		iterations        = 20_000
		numReaders        = 4
	)

	start := make(chan struct{})
	var done atomic.Bool
	var wg sync.WaitGroup

	for r := range numReaders {
		wg.Add(1)
		go func(readerID int) {
			defer wg.Done()
			<-start
			slot := &w.data.DepthMatrix[sym][exch]
			verify := func(snap ShmDepthSnapshot) {
				if snap.TimestampNs == 0 {
					return
				}
				step := snap.TimestampNs / 10
				active := int(step%DepthLevels) + 1
				base := float64(2000 + (step % 500))
				if snap.ExchangeID != exch || snap.SymbolID != sym {
					t.Errorf("torn depth header: %+v", snap)
					return
				}
				for lvl := range DepthLevels {
					var wantBid, wantAsk PriceLevel
					if lvl < active {
						wantBid = PriceLevel{
							Price: base - float64(lvl),
							Size:  base*2.0 + float64(lvl+1),
						}
						wantAsk = PriceLevel{
							Price: base + 1.0 + float64(lvl),
							Size:  base*3.0 + float64(lvl+1),
						}
					}
					if snap.Bids[lvl] != wantBid || snap.Asks[lvl] != wantAsk {
						t.Errorf("torn depth level %d at step %d: got bid=%+v ask=%+v want bid=%+v ask=%+v",
							lvl, step, snap.Bids[lvl], snap.Asks[lvl], wantBid, wantAsk)
						return
					}
				}
			}

			for !done.Load() {
				if readerID%2 == 0 {
					if snap, ok := w.ReadDepth(sym, exch); ok {
						verify(snap)
					}
					continue
				}
				seq1 := atomic.LoadUint32(&slot.Seqlock)
				if seq1&1 != 0 {
					continue
				}
				hdr := atomic.LoadUint32((*uint32)(unsafe.Pointer(&slot.ExchangeID)))
				snap := ShmDepthSnapshot{
					Seqlock:     seq1,
					ExchangeID:  uint8(hdr),
					SymbolID:    uint16(hdr >> 16),
					TimestampNs: atomic.LoadUint64(&slot.TimestampNs),
				}
				for i := range DepthLevels {
					snap.Bids[i] = PriceLevel{
						Price: math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&slot.Bids[i].Price)))),
						Size:  math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&slot.Bids[i].Size)))),
					}
					snap.Asks[i] = PriceLevel{
						Price: math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&slot.Asks[i].Price)))),
						Size:  math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&slot.Asks[i].Size)))),
					}
				}
				seq2 := atomic.LoadUint32(&slot.Seqlock)
				if seq1 == seq2 && snap.TimestampNs != 0 {
					verify(snap)
				}
			}
		}(r)
	}

	wg.Add(1)
	go func() {
		defer wg.Done()
		<-start
		buildSides := func(step uint64) ([DepthLevels]PriceLevel, [DepthLevels]PriceLevel) {
			var bids, asks [DepthLevels]PriceLevel
			active := int(step%DepthLevels) + 1
			base := float64(2000 + (step % 500))
			for lvl := 0; lvl < active; lvl++ {
				bids[lvl] = PriceLevel{
					Price: base - float64(lvl),
					Size:  base*2.0 + float64(lvl+1),
				}
				asks[lvl] = PriceLevel{
					Price: base + 1.0 + float64(lvl),
					Size:  base*3.0 + float64(lvl+1),
				}
			}
			return bids, asks
		}

		for i := uint64(1); i <= iterations; i++ {
			if i%2000 == 0 {
				w.InvalidateDepth(sym, exch)
				continue
			}
			bids, asks := buildSides(i)
			w.WriteDepth(sym, exch, i*10, bids, asks)
		}
		bids, asks := buildSides(iterations + 1)
		w.WriteDepth(sym, exch, (iterations+1)*10, bids, asks)
		done.Store(true)
	}()

	close(start)
	wg.Wait()

	snap, ok := w.ReadDepth(sym, exch)
	if !ok || snap.TimestampNs != (iterations+1)*10 {
		t.Fatalf("unexpected final depth snapshot: ok=%v snap=%+v", ok, snap)
	}
}

func TestEventRingBufferV2ConcurrentAndRestart(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	rb, err := NewEventRingBufferV2()
	if err != nil {
		t.Fatalf("NewEventRingBufferV2() error = %v", err)
	}

	const total = 2000
	var done atomic.Bool
	start := make(chan struct{})
	var wg sync.WaitGroup

	wg.Add(1)
	go func() {
		defer wg.Done()
		<-start
		var localIdx uint64
		genPtr := (*uint64)(unsafe.Pointer(&rb.mmap[8]))
		writeIdxPtr := (*uint64)(unsafe.Pointer(&rb.mmap[0]))
		for !done.Load() {
			gen1 := atomic.LoadUint64(genPtr)
			if gen1&1 != 0 {
				continue
			}
			wIdx := atomic.LoadUint64(writeIdxPtr)
			if localIdx == wIdx {
				continue
			}
			readIdx := localIdx
			if wIdx > V2RingBufferSlots && readIdx < wIdx-V2RingBufferSlots {
				readIdx = wIdx - V2RingBufferSlots
			}
			slotOff := V2HeaderSize + int(readIdx%V2RingBufferSlots)*V2EventSize
			var words [16]uint64
			for i := range words {
				words[i] = atomic.LoadUint64((*uint64)(unsafe.Pointer(&rb.mmap[slotOff+i*8])))
			}
			if atomic.LoadUint64(genPtr) != gen1 {
				continue
			}
			ev := *(*ShmPrivateEventV2)(unsafe.Pointer(&words[0]))
			if ev.Sequence != readIdx {
				continue
			}
			if ev.ExchangeOrderID != 1000+readIdx || ev.ClientOrderID != int64(5000+readIdx) || ev.OrderPrice != 2000.0+float64(readIdx) {
				t.Errorf("torn V2 slot at seq=%d: %+v", readIdx, ev)
				return
			}
			localIdx = readIdx + 1
		}
	}()

	wg.Add(1)
	go func() {
		defer wg.Done()
		<-start
		for i := uint64(0); i < total; i++ {
			rb.PushOrderCreatedV2(2, 1, 1000+i, int64(5000+i), 9, 2000.0+float64(i), 0.25, false, 1)
		}
		done.Store(true)
	}()

	close(start)
	wg.Wait()

	// Simulate crash leaving odd generation on a non-empty ring and verify reopen recovery.
	epochBefore := atomic.LoadUint64(rb.producerEpoch)
	if epochBefore != 1 {
		t.Fatalf("expected initial producerEpoch=1, got %d", epochBefore)
	}
	atomic.StoreUint64(rb.generation, 4001)
	if err := rb.Close(); err != nil {
		t.Fatalf("Close() error = %v", err)
	}

	reopened, err := NewEventRingBufferV2()
	if err != nil {
		t.Fatalf("reopen NewEventRingBufferV2() error = %v", err)
	}
	defer reopened.Close()

	if gen := atomic.LoadUint64(reopened.generation); gen&1 != 0 {
		t.Fatalf("expected even generation after reopen recovery, got %d", gen)
	}
	if epoch := atomic.LoadUint64(reopened.producerEpoch); epoch != epochBefore+1 {
		t.Fatalf("expected producerEpoch=%d on reopen, got %d", epochBefore+1, epoch)
	}
	if got := reopened.GetWriteIdxV2(); got != total+1 {
		t.Fatalf("expected writeIdx=%d (including PrivateStreamLost), got %d", total+1, got)
	}
	lastSlotOff := V2HeaderSize + int(total%V2RingBufferSlots)*V2EventSize
	lastEv := *(*ShmPrivateEventV2)(unsafe.Pointer(&reopened.mmap[lastSlotOff]))
	if lastEv.EventType != EventTypePrivateLost || lastEv.Sequence != total {
		t.Fatalf("expected PrivateStreamLost at seq=%d, got %+v", total, lastEv)
	}
}

func TestAccountStatsWriterConcurrentAndInvalidateEquity(t *testing.T) {
	t.Setenv("ALEPH_SHM_DIR", t.TempDir())
	w, err := NewAccountStatsWriter("account-stats")
	if err != nil {
		t.Fatalf("NewAccountStatsWriter() error = %v", err)
	}
	defer w.Close()

	var done atomic.Bool
	start := make(chan struct{})
	var wg sync.WaitGroup

	wg.Add(1)
	go func() {
		defer wg.Done()
		<-start
		verPtr := (*uint64)(unsafe.Pointer(&w.data[0]))
		for !done.Load() {
			v1 := atomic.LoadUint64(verPtr)
			if v1&1 != 0 {
				continue
			}
			col := math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&w.data[8]))))
			pv := math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&w.data[16]))))
			if atomic.LoadUint64(verPtr) != v1 {
				continue
			}
			if pv != 0 && pv != col*2 {
				t.Errorf("torn account stats snapshot: col=%v pv=%v", col, pv)
				return
			}
		}
	}()

	wg.Add(1)
	go func() {
		defer wg.Done()
		<-start
		for i := uint64(1); i <= 2000; i++ {
			col := float64(1000 + i)
			w.WriteStats(col, col*2, 2.0, col, 0.2, col*5, i*100)
			if i%10 == 0 {
				w.WritePosition(float64(i)*0.1, i*100+1)
			}
		}
		done.Store(true)
	}()

	close(start)
	wg.Wait()

	w.WritePosition(1.5, 9_999_999)
	w.InvalidateEquity()
	if got := atomic.LoadUint64(&w.stats.UpdatedAt); got != 0 {
		t.Fatalf("expected UpdatedAt=0 after InvalidateEquity, got %d", got)
	}
	if got := atomic.LoadUint64(&w.stats.PositionUpdatedAt); got != 9_999_999 {
		t.Fatalf("expected PositionUpdatedAt preserved after InvalidateEquity, got %d", got)
	}
	if got := math.Float64frombits(atomic.LoadUint64((*uint64)(unsafe.Pointer(&w.stats.Position)))); got != 1.5 {
		t.Fatalf("expected Position=1.5 preserved after InvalidateEquity, got %v", got)
	}
}
