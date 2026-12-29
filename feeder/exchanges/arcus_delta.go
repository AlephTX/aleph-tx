package exchanges

import (
	"bytes"
	"encoding/json"
	"fmt"
	"math"
	"sort"
	"sync"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/shm"
)

const (
	// Maximum price levels accepted in a single l2OrderbookUpdates frame side.
	maxArcusDeltaFrameLevels = 1024
	// Maximum retained sorted levels per side before forcing a snapshot re-anchor.
	maxArcusDeltaBookLevels = 512
	// Maximum levels captured from l2Orderbook snapshots for delta re-anchoring.
	arcusSnapshotAnchorLevels = 20
	// Bounded pending delta buffer used ONLY while !inSync to bridge snapshot-vs-delta
	// arrival races cleanly (canonical exchange snapshot+delta resync protocol).
	maxArcusPendingDeltas = 64
)

var arcusDeltaChannelQuoted = []byte(`"l2OrderbookUpdates"`)
var arcusDeltaChannelBytes = []byte("l2OrderbookUpdates")

// arcusDeltaSide decodes an l2OrderbookUpdates bids/asks array into a reusable
// slice without enforcing ordering (channel_data deltas can arrive in any order
// and use size == 0 to delete a price level).
type arcusDeltaSide struct {
	levels     []shm.PriceLevel
	valid      bool
	overflowed bool
	scratchPx  []byte
	scratchSz  []byte
}

func (s *arcusDeltaSide) reset() {
	s.levels = s.levels[:0]
	s.valid = true
	s.overflowed = false
	s.scratchPx = s.scratchPx[:0]
	s.scratchSz = s.scratchSz[:0]
}

func (s *arcusDeltaSide) UnmarshalJSON(b []byte) error {
	s.reset()
	b = trimJSONSpace(b)
	if bytes.Equal(b, []byte("null")) {
		return nil
	}
	if len(b) == 0 || b[0] != '[' {
		return errJSONWrongType
	}
	i := skipJSONSpace(b, 1)
	if i < len(b) && b[i] == ']' {
		return nil
	}
	for i < len(b) {
		i = skipJSONSpace(b, i)
		if i >= len(b) || b[i] != '[' {
			return errJSONWrongType
		}
		j := skipJSONSpace(b, i+1)
		var pxBytes, szBytes []byte
		if j < len(b) && b[j] != ']' {
			var ok, wrong bool
			pxBytes, j, ok, wrong = parseJSONStringOrNull(b, j, &s.scratchPx)
			if wrong || !ok {
				return errJSONWrongType
			}
			j = skipJSONSpace(b, j)
			if j < len(b) && b[j] == ',' {
				j = skipJSONSpace(b, j+1)
				szBytes, j, ok, wrong = parseJSONStringOrNull(b, j, &s.scratchSz)
				if wrong || !ok {
					return errJSONWrongType
				}
				j = skipJSONSpace(b, j)
				for j < len(b) && b[j] == ',' {
					j = skipJSONSpace(b, j+1)
					j, ok = skipJSONValue(b, j)
					if !ok {
						return errJSONWrongType
					}
					j = skipJSONSpace(b, j)
				}
			}
		}
		if j >= len(b) || b[j] != ']' {
			return errJSONWrongType
		}
		i = j + 1

		if len(s.levels) >= maxArcusDeltaFrameLevels {
			s.overflowed = true
			s.valid = false
		} else if s.valid {
			px, errPx := parseFloatBytes(pxBytes)
			sz, errSz := parseFloatBytes(szBytes)
			if errPx != nil || errSz != nil || math.IsNaN(px) || math.IsInf(px, 0) ||
				math.IsNaN(sz) || math.IsInf(sz, 0) || px <= 0 || sz < 0 {
				s.valid = false
				s.levels = s.levels[:0]
			} else {
				s.levels = append(s.levels, shm.PriceLevel{Price: px, Size: sz})
			}
		}

		i = skipJSONSpace(b, i)
		if i < len(b) && b[i] == ',' {
			i++
			continue
		}
		if i < len(b) && b[i] == ']' {
			return nil
		}
		return errJSONWrongType
	}
	return errJSONWrongType
}

type arcusDeltaBody struct {
	Timestamp        int64          `json:"timestamp"`
	LastSequenceID   uint64         `json:"lastSequenceId"`
	GlobalSequenceID uint64         `json:"globalSequenceId"`
	Bids             arcusDeltaSide `json:"bids"`
	Asks             arcusDeltaSide `json:"asks"`
}

type arcusDeltaEnvelope struct {
	Type     jsonScratchString `json:"type"`
	Channel  jsonScratchString `json:"channel"`
	ID       jsonScratchString `json:"id"`
	Contents arcusDeltaBody    `json:"contents"`
}

func (e *arcusDeltaEnvelope) reset() {
	e.Type.reset()
	e.Channel.reset()
	e.ID.reset()
	e.Contents.Timestamp = 0
	e.Contents.LastSequenceID = 0
	e.Contents.GlobalSequenceID = 0
	e.Contents.Bids.reset()
	e.Contents.Asks.reset()
}

var arcusDeltaEnvelopePool = sync.Pool{
	New: func() any {
		return &arcusDeltaEnvelope{
			Type:    make([]byte, 0, 24),
			Channel: make([]byte, 0, 24),
			ID:      make([]byte, 0, 24),
			Contents: arcusDeltaBody{
				Bids: arcusDeltaSide{
					levels:    make([]shm.PriceLevel, 0, 32),
					valid:     true,
					scratchPx: make([]byte, 0, 32),
					scratchSz: make([]byte, 0, 32),
				},
				Asks: arcusDeltaSide{
					levels:    make([]shm.PriceLevel, 0, 32),
					valid:     true,
					scratchPx: make([]byte, 0, 32),
					scratchSz: make([]byte, 0, 32),
				},
			},
		}
	},
}

type arcusPendingDelta struct {
	seq  uint64
	gseq uint64
	tsUs int64
	bids []shm.PriceLevel
	asks []shm.PriceLevel
}

// arcusDeltaBook maintains a strictly sequence-verified, fail-closed in-memory
// L2 order book for one symbol. Bids are sorted descending by Price; asks are
// sorted ascending by Price.
type arcusDeltaBook struct {
	inSync       bool
	lastSeq      uint64
	lastGSeq     uint64
	lastTsUs     int64
	minBidAnchor int
	minAskAnchor int
	bids         []shm.PriceLevel
	asks         []shm.PriceLevel
	pending      []arcusPendingDelta
}

func (b *arcusDeltaBook) reset() {
	b.inSync = false
	b.lastSeq = 0
	b.lastGSeq = 0
	b.lastTsUs = 0
	b.minBidAnchor = 0
	b.minAskAnchor = 0
	b.bids = b.bids[:0]
	b.asks = b.asks[:0]
	b.pending = b.pending[:0]
}

func (b *arcusDeltaBook) bufferPending(seq, gseq uint64, tsUs int64, bids, asks []shm.PriceLevel) {
	if len(b.pending) >= maxArcusPendingDeltas {
		copy(b.pending, b.pending[1:])
		b.pending = b.pending[:maxArcusPendingDeltas-1]
	}
	bCopy := append([]shm.PriceLevel(nil), bids...)
	aCopy := append([]shm.PriceLevel(nil), asks...)
	b.pending = append(b.pending, arcusPendingDelta{
		seq:  seq,
		gseq: gseq,
		tsUs: tsUs,
		bids: bCopy,
		asks: aCopy,
	})
}

func (b *arcusDeltaBook) seed(bids, asks []shm.PriceLevel, lastSeq, gseq uint64, tsUs int64) bool {
	b.bids = b.bids[:0]
	b.asks = b.asks[:0]
	for _, lv := range bids {
		if lv.Size <= 0 {
			continue
		}
		if len(b.bids) > 0 && lv.Price >= b.bids[len(b.bids)-1].Price {
			b.reset()
			return false
		}
		b.bids = append(b.bids, lv)
	}
	for _, lv := range asks {
		if lv.Size <= 0 {
			continue
		}
		if len(b.asks) > 0 && lv.Price <= b.asks[len(b.asks)-1].Price {
			b.reset()
			return false
		}
		b.asks = append(b.asks, lv)
	}
	if len(b.bids) == 0 || len(b.asks) == 0 || b.bids[0].Price >= b.asks[0].Price {
		b.reset()
		return false
	}
	b.inSync = true
	b.lastSeq = lastSeq
	b.lastGSeq = gseq
	b.lastTsUs = tsUs
	b.minBidAnchor = min(shm.DepthLevels, len(b.bids))
	b.minAskAnchor = min(shm.DepthLevels, len(b.asks))
	return true
}

func hasDuplicateDeltaPrice(entries []shm.PriceLevel) bool {
	for i := 1; i < len(entries); i++ {
		px := entries[i].Price
		for j := 0; j < i; j++ {
			if entries[j].Price == px {
				return true
			}
		}
	}
	return false
}

func applySideDelta(side []shm.PriceLevel, entries []shm.PriceLevel, descending bool) ([]shm.PriceLevel, bool) {
	if hasDuplicateDeltaPrice(entries) {
		return side, false
	}
	for _, entry := range entries {
		idx := sort.Search(len(side), func(i int) bool {
			if descending {
				return side[i].Price <= entry.Price
			}
			return side[i].Price >= entry.Price
		})
		found := idx < len(side) && side[idx].Price == entry.Price
		if entry.Size == 0 {
			if found {
				copy(side[idx:], side[idx+1:])
				side = side[:len(side)-1]
			}
			continue
		}
		if found {
			side[idx].Size = entry.Size
			continue
		}
		if len(side) >= maxArcusDeltaBookLevels {
			return side, false
		}
		side = append(side, shm.PriceLevel{})
		copy(side[idx+1:], side[idx:])
		side[idx] = entry
	}
	return side, true
}

func (b *arcusDeltaBook) top5() ([shm.DepthLevels]shm.PriceLevel, [shm.DepthLevels]shm.PriceLevel) {
	var bids, asks [shm.DepthLevels]shm.PriceLevel
	copy(bids[:], b.bids)
	copy(asks[:], b.asks)
	return bids, asks
}

func (b *arcusDeltaBook) matchesTop5(bids, asks [shm.DepthLevels]shm.PriceLevel) bool {
	tb, ta := b.top5()
	return tb == bids && ta == asks
}

func (b *arcusDeltaBook) depletedBelowAnchor() bool {
	return len(b.bids) < b.minBidAnchor || len(b.asks) < b.minAskAnchor
}

func (a *Arcus) handleDeltaRaw(raw []byte, now time.Time, states map[uint16]arcusSymbolState) error {
	env := arcusDeltaEnvelopePool.Get().(*arcusDeltaEnvelope)
	env.reset()
	defer func() {
		env.reset()
		arcusDeltaEnvelopePool.Put(env)
	}()

	if json.Unmarshal(raw, env) != nil {
		return nil
	}
	isSub := bytes.Equal(env.Type, arcusTypeSubscribed)
	if !isSub && !bytes.Equal(env.Type, arcusTypeChannelData) {
		return nil
	}
	if !bytes.Equal(env.Channel, arcusDeltaChannelBytes) {
		return nil
	}
	symID, ok := a.symMap[env.ID.asString()]
	if !ok {
		return nil
	}
	tsUs := env.Contents.Timestamp
	if tsUs < minArcusUnixMicro {
		return nil
	}
	if tsUs > now.Add(time.Second).UnixMicro() {
		return fmt.Errorf("market %s: future delta book timestamp %d", string(env.ID), tsUs)
	}

	st := states[symID]
	book := st.deltaBook
	if book == nil {
		book = &arcusDeltaBook{
			bids: make([]shm.PriceLevel, 0, 32),
			asks: make([]shm.PriceLevel, 0, 32),
		}
		st.deltaBook = book
	}

	seq := env.Contents.LastSequenceID
	gseq := env.Contents.GlobalSequenceID
	if seq == 0 || gseq == 0 || !env.Contents.Bids.valid || !env.Contents.Asks.valid {
		book.reset()
		states[symID] = st
		if !env.Contents.Bids.valid && !env.Contents.Bids.overflowed {
			a.invalidateBook(symID)
			st.markBBO(gseq, tsUs, false)
			st.markDepth(gseq, tsUs, false)
			states[symID] = st
			return fmt.Errorf("market %s: malformed delta bid ladder", string(env.ID))
		}
		if !env.Contents.Asks.valid && !env.Contents.Asks.overflowed {
			a.invalidateBook(symID)
			st.markBBO(gseq, tsUs, false)
			st.markDepth(gseq, tsUs, false)
			states[symID] = st
			return fmt.Errorf("market %s: malformed delta ask ladder", string(env.ID))
		}
		return nil
	}

	var receiptNs uint64
	if ns := now.UnixNano(); ns > 0 {
		receiptNs = uint64(ns)
	}

	if isSub {
		if len(env.Contents.Bids.levels) == 0 || len(env.Contents.Asks.levels) == 0 {
			book.reset()
			states[symID] = st
			return nil
		}
		if !book.seed(env.Contents.Bids.levels, env.Contents.Asks.levels, seq, gseq, tsUs) {
			a.invalidateBook(symID)
			st.markBBO(gseq, tsUs, false)
			st.markDepth(gseq, tsUs, false)
			states[symID] = st
			return fmt.Errorf("market %s: invalid delta snapshot", string(env.ID))
		}
		return a.publishDeltaBook(symID, &st, states, gseq, tsUs, receiptNs)
	}

	// Incremental channel_data frame.
	if !book.inSync {
		book.bufferPending(seq, gseq, tsUs, env.Contents.Bids.levels, env.Contents.Asks.levels)
		states[symID] = st
		return nil
	}
	if seq <= book.lastSeq {
		return nil
	}
	if seq != book.lastSeq+1 {
		// Fail closed on any sequence gap: buffer this delta and wait for the next
		// authoritative l2Orderbook snapshot to re-anchor and replay seamlessly.
		a.deltaSeqGaps.Add(1)
		book.inSync = false
		book.pending = book.pending[:0]
		book.bufferPending(seq, gseq, tsUs, env.Contents.Bids.levels, env.Contents.Asks.levels)
		states[symID] = st
		return nil
	}

	nextBids, okB := applySideDelta(book.bids, env.Contents.Bids.levels, true)
	nextAsks, okA := applySideDelta(book.asks, env.Contents.Asks.levels, false)
	if !okB || !okA {
		book.reset()
		states[symID] = st
		return nil
	}
	book.bids = nextBids
	book.asks = nextAsks
	book.lastSeq = seq
	book.lastGSeq = gseq
	book.lastTsUs = tsUs

	if len(book.bids) == 0 || len(book.asks) == 0 {
		book.inSync = false
		bboFresh := arcusFresh(st.bboSeq, st.bboTsUs, st.bboAllowEqual, gseq, tsUs)
		depthFresh := arcusFresh(st.depthSeq, st.depthTsUs, st.depthAllowEqual, gseq, tsUs)
		if bboFresh {
			a.invalidateBBO(symID)
			st.markBBO(gseq, tsUs, false)
		}
		if depthFresh {
			a.invalidateDepth(symID)
			st.markDepth(gseq, tsUs, false)
		}
		states[symID] = st
		return nil
	}
	if book.bids[0].Price >= book.asks[0].Price {
		book.reset()
		a.invalidateBook(symID)
		st.markBBO(gseq, tsUs, false)
		st.markDepth(gseq, tsUs, false)
		states[symID] = st
		return fmt.Errorf("market %s: crossed delta top-of-book", string(env.ID))
	}
	if book.depletedBelowAnchor() {
		// Top-20 seed depleted below top-5; fail closed and wait for the next
		// ~200 ms l2Orderbook snapshot rather than publishing a truncated ladder.
		book.inSync = false
		states[symID] = st
		return nil
	}
	// Bidirectional BBO cross-check when bbo arrived before l2OrderbookUpdates for the same gseq.
	if st.lastBBOGSeq == gseq && gseq > 0 {
		if book.bids[0].Price != st.lastBBOBidPx || book.bids[0].Size != st.lastBBOBidSz ||
			book.asks[0].Price != st.lastBBOAskPx || book.asks[0].Size != st.lastBBOAskSz {
			a.deltaDriftResyncs.Add(1)
			book.inSync = false
			states[symID] = st
			return nil
		}
	}

	return a.publishDeltaBook(symID, &st, states, gseq, tsUs, receiptNs)
}

func (a *Arcus) publishDeltaBook(
	symID uint16,
	st *arcusSymbolState,
	states map[uint16]arcusSymbolState,
	gseq uint64,
	tsUs int64,
	receiptNs uint64,
) error {
	bboFresh := arcusFresh(st.bboSeq, st.bboTsUs, st.bboAllowEqual, gseq, tsUs)
	depthFresh := arcusFresh(st.depthSeq, st.depthTsUs, st.depthAllowEqual, gseq, tsUs)
	if !bboFresh && !depthFresh {
		states[symID] = *st
		return nil
	}
	bids, asks := st.deltaBook.top5()
	tsNs := uint64(tsUs) * 1_000
	// Publish Depth BEFORE BBO so any SHM reader observing the updated BBO
	// seqlock immediately sees the matching 5-level depth snapshot.
	if depthFresh {
		if a.depthWriter != nil {
			a.depthWriter.WriteDepth(symID, ExchangeArcus, tsNs, bids, asks)
		}
		st.markDepth(gseq, tsUs, true)
	}
	if bboFresh {
		if a.matrix != nil {
			a.matrix.WriteBBOWithReceipt(ExchangeArcus, symID, tsNs, receiptNs, bids[0].Price, bids[0].Size, asks[0].Price, asks[0].Size)
		}
		st.markBBO(gseq, tsUs, true)
	}
	a.deltaPublished.Add(1)
	states[symID] = *st
	return nil
}

func (a *Arcus) syncDeltaFromL2Snapshot(
	st *arcusSymbolState,
	fullBids, fullAsks []shm.PriceLevel,
	topBids, topAsks [shm.DepthLevels]shm.PriceLevel,
	lastSeq, gseq uint64,
	tsUs int64,
) (drifted bool, replayed bool) {
	if !a.cfg.ArcusDeltaDepth || lastSeq == 0 {
		return false, false
	}
	book := st.deltaBook
	if book == nil {
		book = &arcusDeltaBook{
			bids: make([]shm.PriceLevel, 0, arcusSnapshotAnchorLevels),
			asks: make([]shm.PriceLevel, 0, arcusSnapshotAnchorLevels),
		}
		st.deltaBook = book
	}
	if book.inSync {
		if lastSeq != book.lastSeq {
			// While inSync, never overwrite a healthy sequential delta book with
			// an out-of-phase snapshot; only verify exact-sequence top-5 parity.
			return false, false
		}
		if book.matchesTop5(topBids, topAsks) {
			return false, false
		}
		a.deltaDriftResyncs.Add(1)
		book.seed(fullBids, fullAsks, lastSeq, gseq, tsUs)
		return true, false
	}
	// Currently out-of-sync (handshake gap, midstream gap, or depletion): re-anchor
	// from the authoritative 20-level snapshot and replay any strictly consecutive
	// pending deltas (seq == book.lastSeq + 1) buffered while waiting.
	if lastSeq < book.lastSeq {
		return false, false
	}
	if !book.seed(fullBids, fullAsks, lastSeq, gseq, tsUs) {
		return false, false
	}
	pending := book.pending
	book.pending = book.pending[:0]
	for _, p := range pending {
		if p.seq <= book.lastSeq {
			continue
		}
		if p.seq != book.lastSeq+1 {
			// Gap between snapshot and earliest buffered delta: remain out-of-sync
			// and keep remaining buffered deltas for the next snapshot.
			book.inSync = false
			book.pending = append(book.pending, p)
			continue
		}
		if !book.inSync {
			book.pending = append(book.pending, p)
			continue
		}
		nb, okB := applySideDelta(book.bids, p.bids, true)
		na, okA := applySideDelta(book.asks, p.asks, false)
		if !okB || !okA || len(nb) == 0 || len(na) == 0 || nb[0].Price >= na[0].Price ||
			len(nb) < book.minBidAnchor || len(na) < book.minAskAnchor {
			book.inSync = false
			clear(pending[len(book.pending):])
			return false, false
		}
		book.bids = nb
		book.asks = na
		book.lastSeq = p.seq
		book.lastGSeq = p.gseq
		book.lastTsUs = p.tsUs
	}
	clear(pending[len(book.pending):])
	if book.inSync {
		// Cross-check replayed top-of-book against any already-received BBO at the same gseq.
		if st.lastBBOGSeq == book.lastGSeq && book.lastGSeq > 0 {
			if book.bids[0].Price != st.lastBBOBidPx || book.bids[0].Size != st.lastBBOBidSz ||
				book.asks[0].Price != st.lastBBOAskPx || book.asks[0].Size != st.lastBBOAskSz {
				a.deltaDriftResyncs.Add(1)
				book.inSync = false
				return false, false
			}
		}
		a.deltaReanchors.Add(1)
		return false, book.lastSeq > lastSeq
	}
	return false, false
}

func (a *Arcus) verifyDeltaAgainstBBO(
	st *arcusSymbolState,
	gseq uint64,
	bidPrice, bidSize, askPrice, askSize float64,
) {
	if !a.cfg.ArcusDeltaDepth || st.deltaBook == nil || !st.deltaBook.inSync {
		return
	}
	if gseq == 0 || gseq != st.deltaBook.lastGSeq {
		return
	}
	b := st.deltaBook
	if len(b.bids) == 0 || len(b.asks) == 0 ||
		b.bids[0].Price != bidPrice || b.bids[0].Size != bidSize ||
		b.asks[0].Price != askPrice || b.asks[0].Size != askSize {
		a.deltaDriftResyncs.Add(1)
		b.inSync = false
	}
}
