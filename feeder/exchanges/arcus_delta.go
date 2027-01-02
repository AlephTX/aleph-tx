package exchanges

import (
	"bytes"
	"encoding/json"
	"math"
	"sort"
	"sync"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/shm"
)

const (
	// Maximum price levels accepted in a single l2OrderbookUpdates frame side.
	maxArcusDeltaFrameLevels = 1024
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
	inSync     bool
	lastSeq    uint64
	lastGSeq   uint64
	lastTsUs   int64
	bids, asks arcusKnownSide
	pending    []arcusPendingDelta
}

func (b *arcusDeltaBook) reset() {
	b.inSync = false
	b.lastSeq = 0
	b.lastGSeq = 0
	b.lastTsUs = 0
	b.bids.reset()
	b.asks.reset()
	clear(b.pending)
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

// A full image bounds the prices we can prove. When the worst level
// disappears, the next one may enter the window without a delta. A change
// outside this frontier is not evidence of the levels in between.
type arcusKnownSide struct {
	levels  []shm.PriceLevel // sorted best first
	worst   float64          // zero until an image or a delta fills the window
	minimum int              // minimum depth needed to keep publishing
}

func (s *arcusKnownSide) reset() {
	s.levels = s.levels[:0]
	s.worst = 0
	s.minimum = 0
}

func worseArcusPrice(price, than float64, bid bool) bool {
	if bid {
		return price < than
	}
	return price > than
}

func (s *arcusKnownSide) seed(image []shm.PriceLevel, bid bool) bool {
	s.reset()
	if cap(s.levels) < arcusSnapshotAnchorLevels {
		s.levels = make([]shm.PriceLevel, 0, arcusSnapshotAnchorLevels)
	}
	var last float64
	for _, lv := range image {
		if lv.Size <= 0 {
			return false
		}
		if last != 0 && !worseArcusPrice(lv.Price, last, bid) {
			return false
		}
		last = lv.Price
		if len(s.levels) < arcusSnapshotAnchorLevels {
			s.levels = append(s.levels, lv)
		}
	}
	s.minimum = min(shm.DepthLevels, len(s.levels))
	s.noteBoundary()
	return len(s.levels) > 0
}

func (s *arcusKnownSide) noteBoundary() {
	if len(s.levels) == arcusSnapshotAnchorLevels {
		s.worst = s.levels[arcusSnapshotAnchorLevels-1].Price
		s.minimum = shm.DepthLevels
	}
}

func (b *arcusDeltaBook) seed(bids, asks []shm.PriceLevel, lastSeq, gseq uint64, tsUs int64) bool {
	if !b.bids.seed(bids, true) || !b.asks.seed(asks, false) || b.crossed() {
		b.reset()
		return false
	}
	b.inSync = true
	b.lastSeq, b.lastGSeq, b.lastTsUs = lastSeq, gseq, tsUs
	return true
}

func (b *arcusDeltaBook) crossed() bool {
	return b.bids.levels[0].Price >= b.asks.levels[0].Price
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

// Unique prices let us apply removals first. A temporary insertion at
// capacity must not discard a valid tail that the same frame still needs.
func (s *arcusKnownSide) apply(changes []shm.PriceLevel, bid bool) {
	for _, remove := range [...]bool{true, false} {
		for _, entry := range changes {
			if (entry.Size == 0) != remove || (s.worst != 0 && worseArcusPrice(entry.Price, s.worst, bid)) {
				continue
			}
			levels := s.levels
			idx := sort.Search(len(levels), func(i int) bool {
				return !worseArcusPrice(entry.Price, levels[i].Price, bid)
			})
			if idx < len(levels) && levels[idx].Price == entry.Price {
				if remove {
					copy(levels[idx:], levels[idx+1:])
					s.levels = levels[:len(levels)-1]
				} else {
					levels[idx] = entry
				}
				continue
			}
			if remove || idx == arcusSnapshotAnchorLevels {
				continue
			}
			if len(levels) < arcusSnapshotAnchorLevels {
				levels = append(levels, shm.PriceLevel{})
			}
			copy(levels[idx+1:], levels[idx:])
			levels[idx] = entry
			s.levels = levels
		}
	}
	s.noteBoundary()
}

// Live and buffered updates must pass identical checks before a later
// message can reuse their state. Equal global sequences are legitimate.
func (b *arcusDeltaBook) apply(p arcusPendingDelta) bool {
	if p.seq != b.lastSeq+1 || p.gseq < b.lastGSeq || p.tsUs < b.lastTsUs ||
		hasDuplicateDeltaPrice(p.bids) || hasDuplicateDeltaPrice(p.asks) {
		b.inSync = false
		return false
	}
	b.bids.apply(p.bids, true)
	b.asks.apply(p.asks, false)
	b.lastSeq, b.lastGSeq, b.lastTsUs = p.seq, p.gseq, p.tsUs
	b.inSync = len(b.bids.levels) >= b.bids.minimum && len(b.asks.levels) >= b.asks.minimum
	return true
}

func (b *arcusDeltaBook) top5() ([shm.DepthLevels]shm.PriceLevel, [shm.DepthLevels]shm.PriceLevel) {
	var bids, asks [shm.DepthLevels]shm.PriceLevel
	copy(bids[:], b.bids.levels)
	copy(asks[:], b.asks.levels)
	return bids, asks
}

func (b *arcusDeltaBook) matchesTop5(bids, asks [shm.DepthLevels]shm.PriceLevel) bool {
	tb, ta := b.top5()
	return tb == bids && ta == asks
}

func (b *arcusDeltaBook) older(seq, gseq uint64, tsUs int64) bool {
	return seq < b.lastSeq || gseq < b.lastGSeq || tsUs < b.lastTsUs
}

// A single exchange event can carry multiple consecutive market updates.
// Only a withheld L2 view may recover on the exact same market sequence.
func (st *arcusSymbolState) advanceL2Depth(market, seq uint64, ts int64) bool {
	return st.depthMarketSeq != 0 && seq == st.depthSeq && ts >= st.depthTsUs &&
		(market > st.depthMarketSeq || (!st.depthLive && market == st.depthMarketSeq))
}

func (st *arcusSymbolState) advanceL2BBO(market, seq uint64, ts int64) bool {
	return st.bboMarketSeq != 0 && seq == st.bboSeq && ts >= st.bboTsUs &&
		(market > st.bboMarketSeq || (!st.bboLive && market == st.bboMarketSeq))
}

// A known depletion contradicts any older published ladder. Withdraw each
// view independently so a newer event-driven quote survives a delayed update.
func (a *Arcus) withdrawDelta(symID uint16, st *arcusSymbolState) {
	b := st.deltaBook
	seq, ts := b.lastGSeq, b.lastTsUs
	if arcusFresh(st.depthSeq, st.depthTsUs, st.depthAllowEqual, seq, ts) || st.advanceL2Depth(b.lastSeq, seq, ts) ||
		(st.depthLive && seq == st.depthSeq && ts >= st.depthTsUs) {
		a.invalidateDepth(symID)
		st.markDepth(seq, ts, false)
		st.depthMarketSeq = b.lastSeq
	}
	if arcusFresh(st.bboSeq, st.bboTsUs, st.bboAllowEqual, seq, ts) || st.advanceL2BBO(b.lastSeq, seq, ts) {
		a.invalidateBBO(symID)
		st.markBBO(seq, ts, false)
		st.bboMarketSeq = b.lastSeq
	}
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
		return newArcusSymbolFault(symID, string(env.ID), false, "market %s: future delta book timestamp %d", string(env.ID), tsUs)
	}

	st := states[symID]
	book := st.deltaBook
	if book == nil {
		book = &arcusDeltaBook{}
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
			return newArcusSymbolFault(symID, string(env.ID), true, "market %s: malformed delta bid ladder", string(env.ID))
		}
		if !env.Contents.Asks.valid && !env.Contents.Asks.overflowed {
			a.invalidateBook(symID)
			st.markBBO(gseq, tsUs, false)
			st.markDepth(gseq, tsUs, false)
			states[symID] = st
			return newArcusSymbolFault(symID, string(env.ID), true, "market %s: malformed delta ask ladder", string(env.ID))
		}
		return nil
	}

	var receiptNs uint64
	if ns := now.UnixNano(); ns > 0 {
		receiptNs = uint64(ns)
	}

	if isSub {
		if book.older(seq, gseq, tsUs) {
			return nil
		}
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
			return newArcusSymbolFault(symID, string(env.ID), true, "market %s: invalid delta snapshot", string(env.ID))
		}
		if len(book.pending) > 0 && !a.replayArcusDeltas(&st) {
			a.withdrawDelta(symID, &st)
			states[symID] = st
			return nil
		}
		return a.publishDeltaBook(symID, &st, states, book.lastGSeq, book.lastTsUs, receiptNs)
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

	if !book.apply(arcusPendingDelta{seq: seq, gseq: gseq, tsUs: tsUs, bids: env.Contents.Bids.levels, asks: env.Contents.Asks.levels}) {
		states[symID] = st
		return nil
	}

	if !book.inSync {
		a.withdrawDelta(symID, &st)
		states[symID] = st
		return nil
	}
	if book.crossed() {
		book.reset()
		a.invalidateBook(symID)
		st.markBBO(gseq, tsUs, false)
		st.markDepth(gseq, tsUs, false)
		states[symID] = st
		return newArcusSymbolFault(symID, string(env.ID), true, "market %s: crossed delta top-of-book", string(env.ID))
	}
	// Bidirectional BBO cross-check when bbo arrived before l2OrderbookUpdates for the same gseq.
	if st.lastBBOGSeq == gseq && gseq > 0 {
		if book.bids.levels[0].Price != st.lastBBOBidPx || book.bids.levels[0].Size != st.lastBBOBidSz ||
			book.asks.levels[0].Price != st.lastBBOAskPx || book.asks.levels[0].Size != st.lastBBOAskSz {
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
	bboFresh := arcusFresh(st.bboSeq, st.bboTsUs, st.bboAllowEqual, gseq, tsUs) ||
		st.advanceL2BBO(st.deltaBook.lastSeq, gseq, tsUs)
	depthFresh := arcusFresh(st.depthSeq, st.depthTsUs, st.depthAllowEqual, gseq, tsUs) ||
		st.advanceL2Depth(st.deltaBook.lastSeq, gseq, tsUs)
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
		st.depthMarketSeq = st.deltaBook.lastSeq
	}
	if bboFresh {
		if a.matrix != nil {
			a.matrix.WriteBBOWithReceipt(ExchangeArcus, symID, tsNs, receiptNs, bids[0].Price, bids[0].Size, asks[0].Price, asks[0].Size)
		}
		st.markBBO(gseq, tsUs, true)
		st.bboMarketSeq = st.deltaBook.lastSeq
	}
	a.deltaPublished.Add(1)
	st.consecBadFrames = 0
	st.unsyncedSince = time.Time{}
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
		book = &arcusDeltaBook{}
		st.deltaBook = book
	}
	if book.inSync {
		if lastSeq > book.lastSeq {
			// A complete periodic image can skip over changes that have not
			// yet arrived on the incremental channel. Never replay them twice.
			book.seed(fullBids, fullAsks, lastSeq, gseq, tsUs)
			return false, false
		}
		// A matching top five may still hide corrections below it. Refresh
		// the full known range before the next deletion exposes a deeper level.
		drifted = !book.matchesTop5(topBids, topAsks)
		if drifted {
			a.deltaDriftResyncs.Add(1)
		}
		book.seed(fullBids, fullAsks, lastSeq, gseq, tsUs)
		return drifted, false
	}
	// Currently out-of-sync (handshake gap, midstream gap, or depletion): re-anchor
	// from the authoritative 20-level snapshot and replay any strictly consecutive
	// pending deltas (seq == book.lastSeq + 1) buffered while waiting.
	if !book.seed(fullBids, fullAsks, lastSeq, gseq, tsUs) {
		return false, false
	}
	if !a.replayArcusDeltas(st) {
		return false, false
	}
	a.deltaReanchors.Add(1)
	return false, book.lastSeq > lastSeq
}

func (a *Arcus) replayArcusDeltas(st *arcusSymbolState) bool {
	book := st.deltaBook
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
		if !book.apply(p) || !book.inSync || book.crossed() {
			book.inSync = false
			clear(pending[len(book.pending):])
			return false
		}
	}
	clear(pending[len(book.pending):])
	if book.inSync {
		// Cross-check replayed top-of-book against any already-received BBO at the same gseq.
		if st.lastBBOGSeq == book.lastGSeq && book.lastGSeq > 0 {
			if book.bids.levels[0].Price != st.lastBBOBidPx || book.bids.levels[0].Size != st.lastBBOBidSz ||
				book.asks.levels[0].Price != st.lastBBOAskPx || book.asks.levels[0].Size != st.lastBBOAskSz {
				a.deltaDriftResyncs.Add(1)
				book.inSync = false
				return false
			}
		}
		return true
	}
	return false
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
	if len(b.bids.levels) == 0 || len(b.asks.levels) == 0 ||
		b.bids.levels[0].Price != bidPrice || b.bids.levels[0].Size != bidSize ||
		b.asks.levels[0].Price != askPrice || b.asks.levels[0].Size != askSize {
		a.deltaDriftResyncs.Add(1)
		b.inSync = false
	}
}
