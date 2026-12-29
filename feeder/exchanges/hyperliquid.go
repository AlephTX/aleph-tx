package exchanges

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"log"
	"math"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/AlephTX/aleph-tx/feeder/internal/metrics"
	"github.com/AlephTX/aleph-tx/feeder/internal/wsutil"
	"github.com/AlephTX/aleph-tx/feeder/shm"
	"github.com/coder/websocket"
)

type hlTarget struct {
	exchangeID uint8
	symbolID   uint16
}

type hlSubOptions struct {
	fastBook   bool
	bboChannel bool
}

// Hyperliquid connects to the Hyperliquid L2/BBO WebSocket and routes native
// core coins (ExchangeHyperliquid), Entropy io:* coins (ExchangeEntropy), and
// TradeXYZ xyz:* coins (ExchangeTradeXYZ) into isolated SHM matrix and depth slots.
type hlReconnectState struct {
	bboLive         map[hlTarget]bool
	depthLive       map[hlTarget]bool
	bboAllowEqual   map[hlTarget]bool
	depthAllowEqual map[hlTarget]bool
}

func newHLReconnectState(n int) *hlReconnectState {
	return &hlReconnectState{
		bboLive:         make(map[hlTarget]bool, n),
		depthLive:       make(map[hlTarget]bool, n),
		bboAllowEqual:   make(map[hlTarget]bool, n),
		depthAllowEqual: make(map[hlTarget]bool, n),
	}
}

const hlDepthTailMaxAgeMs = 500

type hlCachedDepth struct {
	valid bool
	tsMs  int64
	bids  [shm.DepthLevels]shm.PriceLevel
	asks  [shm.DepthLevels]shm.PriceLevel
}

// mergeBBOTouchIntoDepth updates level 0 to the fast BBO touch and retains
// strictly monotonic non-crossing tail levels from `prev` only while fresh
// (0 <= bboMs - prev.tsMs <= hlDepthTailMaxAgeMs).
func mergeBBOTouchIntoDepth(
	prev hlCachedDepth,
	bboMs int64,
	bidPx, bidSz, askPx, askSz float64,
) ([shm.DepthLevels]shm.PriceLevel, [shm.DepthLevels]shm.PriceLevel) {
	var bids, asks [shm.DepthLevels]shm.PriceLevel
	bids[0] = shm.PriceLevel{Price: bidPx, Size: bidSz}
	asks[0] = shm.PriceLevel{Price: askPx, Size: askSz}
	if !prev.valid || bboMs < prev.tsMs || bboMs-prev.tsMs > hlDepthTailMaxAgeMs {
		return bids, asks
	}
	bOut := 1
	prevBid := bidPx
	for _, lvl := range prev.bids {
		if bOut >= shm.DepthLevels {
			break
		}
		if lvl.Price <= 0 || lvl.Size <= 0 || lvl.Price >= prevBid {
			continue
		}
		bids[bOut] = lvl
		prevBid = lvl.Price
		bOut++
	}
	aOut := 1
	prevAsk := askPx
	for _, lvl := range prev.asks {
		if aOut >= shm.DepthLevels {
			break
		}
		if lvl.Price <= 0 || lvl.Size <= 0 || lvl.Price <= prevAsk {
			continue
		}
		asks[aOut] = lvl
		prevAsk = lvl.Price
		aOut++
	}
	return bids, asks
}

type hlCachedBBO struct {
	valid bool
	tsMs  int64
	bidPx float64
	bidSz float64
	askPx float64
	askSz float64
}

type Hyperliquid struct {
	wsURL           string
	matrix          *shm.Matrix
	depthWriter     *shm.DepthWriter
	symMap          map[string]hlTarget
	subOpts         map[string]hlSubOptions
	reconnect       *hlReconnectState
	cacheMu         sync.Mutex
	depthCache      map[hlTarget]hlCachedDepth
	bboCache        map[hlTarget]hlCachedBBO
	errorFrames     atomic.Uint64
	framesCount     atomic.Uint64
	bboWrites       atomic.Uint64
	depthWrites     atomic.Uint64
	depthTouchSyncs atomic.Uint64
	reconnects      atomic.Uint64
	lastFrameNs     atomic.Int64
	// Optional hook invoked after reading a socket frame and stamping receivedAt (tests only).
	onFrameRead func(context.Context)
}

func (h *Hyperliquid) setCachedBBO(target hlTarget, entry hlCachedBBO) {
	h.cacheMu.Lock()
	defer h.cacheMu.Unlock()
	if h.bboCache == nil {
		h.bboCache = make(map[hlTarget]hlCachedBBO, len(h.symMap))
	}
	h.bboCache[target] = entry
}

func (h *Hyperliquid) clearCachedBBO(target hlTarget) {
	h.cacheMu.Lock()
	defer h.cacheMu.Unlock()
	if h.bboCache != nil {
		delete(h.bboCache, target)
	}
}

func (h *Hyperliquid) getCachedBBO(target hlTarget) hlCachedBBO {
	h.cacheMu.Lock()
	defer h.cacheMu.Unlock()
	if h.bboCache == nil {
		return hlCachedBBO{}
	}
	return h.bboCache[target]
}

func (h *Hyperliquid) MetricsSnapshot(venue string) metrics.VenueSnapshot {
	return metrics.VenueSnapshot{
		Venue:           venue,
		Frames:          h.framesCount.Load(),
		Reconnects:      h.reconnects.Load(),
		BboWrites:       h.bboWrites.Load(),
		DepthWrites:     h.depthWrites.Load(),
		DepthTouchSyncs: h.depthTouchSyncs.Load(),
	}
}

func (h *Hyperliquid) LastActivityUnixNano() int64 {
	return h.lastFrameNs.Load()
}

func (h *Hyperliquid) setCachedDepth(target hlTarget, entry hlCachedDepth) {
	h.cacheMu.Lock()
	defer h.cacheMu.Unlock()
	if h.depthCache == nil {
		h.depthCache = make(map[hlTarget]hlCachedDepth, len(h.symMap))
	}
	h.depthCache[target] = entry
}

func (h *Hyperliquid) clearCachedDepth(target hlTarget) {
	h.cacheMu.Lock()
	defer h.cacheMu.Unlock()
	if h.depthCache != nil {
		delete(h.depthCache, target)
	}
}

func (h *Hyperliquid) getCachedDepth(target hlTarget) hlCachedDepth {
	h.cacheMu.Lock()
	defer h.cacheMu.Unlock()
	if h.depthCache == nil {
		return hlCachedDepth{}
	}
	return h.depthCache[target]
}

func (h *Hyperliquid) allowEqualBBO(target hlTarget) bool {
	return h.reconnect != nil && h.reconnect.bboAllowEqual[target]
}

func (h *Hyperliquid) allowEqualDepth(target hlTarget) bool {
	return h.reconnect != nil && h.reconnect.depthAllowEqual[target]
}

func (h *Hyperliquid) markLiveBBO(target hlTarget) {
	if h.reconnect != nil {
		h.reconnect.bboLive[target] = true
		delete(h.reconnect.bboAllowEqual, target)
	}
}

func (h *Hyperliquid) clearLiveBBO(target hlTarget) {
	if h.reconnect != nil {
		delete(h.reconnect.bboLive, target)
		delete(h.reconnect.bboAllowEqual, target)
	}
}

func (h *Hyperliquid) markLiveDepth(target hlTarget) {
	if h.reconnect != nil {
		h.reconnect.depthLive[target] = true
		delete(h.reconnect.depthAllowEqual, target)
	}
}

func (h *Hyperliquid) clearLiveDepth(target hlTarget) {
	if h.reconnect != nil {
		delete(h.reconnect.depthLive, target)
		delete(h.reconnect.depthAllowEqual, target)
	}
}

func (h *Hyperliquid) armReconnectSnapshotAllowance() {
	if h.reconnect == nil {
		return
	}
	for target := range h.reconnect.bboLive {
		h.reconnect.bboAllowEqual[target] = true
		delete(h.reconnect.bboLive, target)
	}
	for target := range h.reconnect.depthLive {
		h.reconnect.depthAllowEqual[target] = true
		delete(h.reconnect.depthLive, target)
	}
}

func receiptNsFromTime(receivedAt time.Time) uint64 {
	if ns := receivedAt.UnixNano(); ns > 0 {
		return uint64(ns)
	}
	return 0
}

func classifyHyperliquidExchange(rawCoin string) (uint8, bool) {
	switch config.HyperliquidMarketDomain(rawCoin) {
	case "hyperliquid":
		return ExchangeHyperliquid, true
	case "entropy":
		return ExchangeEntropy, true
	case "tradexyz":
		return ExchangeTradeXYZ, true
	default:
		return 0, false
	}
}

func NewHyperliquid(cfg config.ExchangeConfig, matrix *shm.Matrix) *Hyperliquid {
	return NewHyperliquidWithDepth(cfg, matrix, nil)
}

func NewHyperliquidWithDepth(cfg config.ExchangeConfig, matrix *shm.Matrix, depthWriter *shm.DepthWriter) *Hyperliquid {
	return NewHyperliquidGroupWithDepth(cfg.WSURL, []config.ExchangeConfig{cfg}, matrix, depthWriter)
}

func NewHyperliquidGroup(wsURL string, sections []config.ExchangeConfig, matrix *shm.Matrix) *Hyperliquid {
	return NewHyperliquidGroupWithDepth(wsURL, sections, matrix, nil)
}

func NewHyperliquidGroupWithDepth(
	wsURL string,
	sections []config.ExchangeConfig,
	matrix *shm.Matrix,
	depthWriter *shm.DepthWriter,
) *Hyperliquid {
	symMap := make(map[string]hlTarget)
	subOpts := make(map[string]hlSubOptions)
	for _, sec := range sections {
		for localSym, rawCoin := range sec.AllPublicSymbols() {
			symID, ok := SymbolNameToID[localSym]
			if !ok {
				log.Printf("hyperliquid: WARNING: symbol %s not found in SymbolNameToID", localSym)
				continue
			}
			exchID, valid := classifyHyperliquidExchange(rawCoin)
			if !valid {
				log.Printf("hyperliquid: WARNING: unsupported HIP-3 coin %q for %s", rawCoin, localSym)
				continue
			}
			symMap[rawCoin] = hlTarget{exchangeID: exchID, symbolID: symID}
			opts := subOpts[rawCoin]
			opts.fastBook = opts.fastBook || sec.FastBook
			opts.bboChannel = opts.bboChannel || sec.BBOChannel
			subOpts[rawCoin] = opts
		}
	}
	return &Hyperliquid{
		wsURL:       wsURL,
		matrix:      matrix,
		depthWriter: depthWriter,
		symMap:      symMap,
		subOpts:     subOpts,
	}
}

// ErrorFrames reports the total number of server "error" frames observed.
func (h *Hyperliquid) ErrorFrames() uint64 {
	return h.errorFrames.Load()
}

// jsonRawBorrowed aliases the raw input slice without copying; callers MUST clear
// it to nil before returning the parent struct to a sync.Pool.
type jsonRawBorrowed []byte

func (r *jsonRawBorrowed) UnmarshalJSON(b []byte) error {
	*r = b
	return nil
}

type hlEnvelopeBorrowed struct {
	Channel jsonScratchString `json:"channel"`
	Data    jsonRawBorrowed   `json:"data"`
}

func (e *hlEnvelopeBorrowed) reset() {
	e.Channel.reset()
	e.Data = nil
}

type hlDepthSide struct {
	descending bool
	count      int
	valid      bool
	levels     [shm.DepthLevels]shm.PriceLevel
}

func (s *hlDepthSide) reset() {
	s.count = 0
	s.valid = true
	s.levels = [shm.DepthLevels]shm.PriceLevel{}
}

type hlL2Levels struct {
	sideCount int
	sides     [2]hlDepthSide
	scratchPx []byte
	scratchSz []byte
	scratchK  []byte
	scratchV  []byte
}

func (l *hlL2Levels) reset() {
	l.sideCount = 0
	l.sides[0].descending = true
	l.sides[0].reset()
	l.sides[1].descending = false
	l.sides[1].reset()
	l.scratchPx = l.scratchPx[:0]
	l.scratchSz = l.scratchSz[:0]
	l.scratchK = l.scratchK[:0]
	l.scratchV = l.scratchV[:0]
}

func (l *hlL2Levels) parseObjectLevel(b []byte, i int, pxOut, szOut *[]byte, hasPx, hasSz *bool) (int, bool, bool) {
	i = skipJSONSpace(b, i)
	if i >= len(b) {
		return i, false, false
	}
	if b[i] == 'n' && i+4 <= len(b) && string(b[i:i+4]) == "null" {
		return i + 4, false, true
	}
	if b[i] != '{' {
		return i, false, false
	}
	i = skipJSONSpace(b, i+1)
	if i < len(b) && b[i] == '}' {
		return i + 1, true, false
	}
	for i < len(b) {
		key, next, ok, wrong := parseJSONStringOrNull(b, i, &l.scratchK)
		if !ok || wrong || key == nil {
			return i, false, false
		}
		i = skipJSONSpace(b, next)
		if i >= len(b) || b[i] != ':' {
			return i, false, false
		}
		i = skipJSONSpace(b, i+1)
		if bytes.Equal(key, hlKeyPx) || asciiEqualFoldBytes(key, hlKeyPx) {
			val, nextV, okV, wrongV := parseJSONStringOrNull(b, i, &l.scratchV)
			if !okV || wrongV {
				return i, false, false
			}
			*pxOut = append((*pxOut)[:0], val...)
			*hasPx = val != nil
			i = nextV
		} else if bytes.Equal(key, hlKeySz) || asciiEqualFoldBytes(key, hlKeySz) {
			val, nextV, okV, wrongV := parseJSONStringOrNull(b, i, &l.scratchV)
			if !okV || wrongV {
				return i, false, false
			}
			*szOut = append((*szOut)[:0], val...)
			*hasSz = val != nil
			i = nextV
		} else {
			nextV, okV := skipJSONValue(b, i)
			if !okV {
				return i, false, false
			}
			i = nextV
		}
		i = skipJSONSpace(b, i)
		if i < len(b) && b[i] == ',' {
			i = skipJSONSpace(b, i+1)
			continue
		}
		if i < len(b) && b[i] == '}' {
			return i + 1, true, false
		}
		return i, false, false
	}
	return i, false, false
}

func (l *hlL2Levels) UnmarshalJSON(b []byte) error {
	l.reset()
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
		if i >= len(b) {
			return errJSONWrongType
		}
		sideIdx := l.sideCount
		l.sideCount++
		if sideIdx >= 2 {
			next, ok := skipJSONValue(b, i)
			if !ok {
				return errJSONWrongType
			}
			i = next
			goto nextSide
		}
		if b[i] == 'n' && i+4 <= len(b) && string(b[i:i+4]) == "null" {
			i += 4
			goto nextSide
		}
		if b[i] != '[' {
			return errJSONWrongType
		}
		i = skipJSONSpace(b, i+1)
		if i < len(b) && b[i] == ']' {
			i++
			goto nextSide
		}
		for i < len(b) {
			var hasPx, hasSz bool
			l.scratchPx = l.scratchPx[:0]
			l.scratchSz = l.scratchSz[:0]
			next, ok, isNull := l.parseObjectLevel(b, i, &l.scratchPx, &l.scratchSz, &hasPx, &hasSz)
			if isNull {
				l.sides[sideIdx].valid = false
				l.sides[sideIdx].count = 0
			} else if !ok {
				return errJSONWrongType
			} else if l.sides[sideIdx].valid && l.sides[sideIdx].count < shm.DepthLevels {
				side := &l.sides[sideIdx]
				px, errPx := parseFloatBytes(l.scratchPx)
				sz, errSz := parseFloatBytes(l.scratchSz)
				if !hasPx || !hasSz || errPx != nil || errSz != nil ||
					math.IsNaN(px) || math.IsInf(px, 0) ||
					math.IsNaN(sz) || math.IsInf(sz, 0) || px <= 0 || sz < 0 {
					side.valid = false
					side.count = 0
				} else if sz > 0 {
					if side.count > 0 {
						prev := side.levels[side.count-1].Price
						if (side.descending && px >= prev) || (!side.descending && px <= prev) {
							side.valid = false
							side.count = 0
							goto nextLevel
						}
					}
					side.levels[side.count] = shm.PriceLevel{Price: px, Size: sz}
					side.count++
				}
			}
		nextLevel:
			i = skipJSONSpace(b, next)
			if i < len(b) && b[i] == ',' {
				i = skipJSONSpace(b, i+1)
				continue
			}
			if i < len(b) && b[i] == ']' {
				i++
				break
			}
			return errJSONWrongType
		}

	nextSide:
		i = skipJSONSpace(b, i)
		if i < len(b) && b[i] == ',' {
			i = skipJSONSpace(b, i+1)
			continue
		}
		if i < len(b) && b[i] == ']' {
			return nil
		}
		return errJSONWrongType
	}
	return errJSONWrongType
}

type hlL2BookPooled struct {
	Coin   jsonScratchString `json:"coin"`
	Time   int64             `json:"time"`
	Levels hlL2Levels        `json:"levels"`
}

func (b *hlL2BookPooled) reset() {
	b.Coin.reset()
	b.Time = 0
	b.Levels.reset()
}

type hlBBOArray struct {
	len       int
	present   [2]bool
	px        [2][]byte
	sz        [2][]byte
	scratchK  []byte
	scratchV  []byte
	levelHelp hlL2Levels
}

func (a *hlBBOArray) reset() {
	a.len = 0
	a.present = [2]bool{}
	a.px[0] = a.px[0][:0]
	a.px[1] = a.px[1][:0]
	a.sz[0] = a.sz[0][:0]
	a.sz[1] = a.sz[1][:0]
	a.scratchK = a.scratchK[:0]
	a.scratchV = a.scratchV[:0]
}

func (a *hlBBOArray) UnmarshalJSON(b []byte) error {
	a.reset()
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
		if i >= len(b) {
			return errJSONWrongType
		}
		idx := a.len
		a.len++
		if idx < 2 {
			var hasPx, hasSz bool
			next, ok, isNull := a.levelHelp.parseObjectLevel(b, i, &a.px[idx], &a.sz[idx], &hasPx, &hasSz)
			if isNull {
				a.present[idx] = false
			} else if !ok {
				return errJSONWrongType
			} else {
				a.present[idx] = true
			}
			i = next
		} else {
			next, ok := skipJSONValue(b, i)
			if !ok {
				return errJSONWrongType
			}
			i = next
		}
		i = skipJSONSpace(b, i)
		if i < len(b) && b[i] == ',' {
			i = skipJSONSpace(b, i+1)
			continue
		}
		if i < len(b) && b[i] == ']' {
			return nil
		}
		return errJSONWrongType
	}
	return errJSONWrongType
}

type hlBBOPooled struct {
	Coin jsonScratchString `json:"coin"`
	Time int64             `json:"time"`
	BBO  hlBBOArray        `json:"bbo"`
}

func (e *hlBBOPooled) reset() {
	e.Coin.reset()
	e.Time = 0
	e.BBO.reset()
}

var (
	hlEnvPool = sync.Pool{
		New: func() any {
			return &hlEnvelopeBorrowed{
				Channel: make([]byte, 0, 24),
			}
		},
	}
	hlL2Pool = sync.Pool{
		New: func() any {
			b := &hlL2BookPooled{
				Coin: make([]byte, 0, 24),
			}
			b.Levels.scratchPx = make([]byte, 0, 32)
			b.Levels.scratchSz = make([]byte, 0, 32)
			b.Levels.scratchK = make([]byte, 0, 16)
			b.Levels.scratchV = make([]byte, 0, 32)
			b.Levels.reset()
			return b
		},
	}
	hlBBOPool = sync.Pool{
		New: func() any {
			ev := &hlBBOPooled{
				Coin: make([]byte, 0, 24),
			}
			ev.BBO.px[0] = make([]byte, 0, 32)
			ev.BBO.px[1] = make([]byte, 0, 32)
			ev.BBO.sz[0] = make([]byte, 0, 32)
			ev.BBO.sz[1] = make([]byte, 0, 32)
			ev.BBO.scratchK = make([]byte, 0, 16)
			ev.BBO.scratchV = make([]byte, 0, 32)
			ev.BBO.levelHelp.scratchK = make([]byte, 0, 16)
			ev.BBO.levelHelp.scratchV = make([]byte, 0, 32)
			return ev
		},
	}
	hlChannelL2Book = []byte("l2Book")
	hlChannelBBO    = []byte("bbo")
	hlChannelError  = []byte("error")
	hlKeyPx         = []byte("px")
	hlKeySz         = []byte("sz")
)

const minHyperliquidUnixMilli int64 = 1_000_000_000_000

func (h *Hyperliquid) invalidateBBO(target hlTarget) {
	if h.matrix != nil {
		h.matrix.InvalidateBBO(target.exchangeID, target.symbolID)
	}
}

func (h *Hyperliquid) invalidateTarget(target hlTarget) {
	h.invalidateBBO(target)
	if h.depthWriter != nil {
		h.depthWriter.InvalidateDepth(target.symbolID, target.exchangeID)
	}
}

func (h *Hyperliquid) invalidateAll() {
	h.cacheMu.Lock()
	clear(h.depthCache)
	clear(h.bboCache)
	h.cacheMu.Unlock()
	for _, target := range h.symMap {
		h.invalidateTarget(target)
	}
}

func (h *Hyperliquid) Run(ctx context.Context) error {
	h.invalidateAll()
	h.reconnect = newHLReconnectState(len(h.symMap))
	h.cacheMu.Lock()
	h.depthCache = make(map[hlTarget]hlCachedDepth, len(h.symMap))
	h.bboCache = make(map[hlTarget]hlCachedBBO, len(h.symMap))
	h.cacheMu.Unlock()
	lastBboPub := make(map[hlTarget]int64, len(h.symMap))
	lastDepthPub := make(map[hlTarget]int64, len(h.symMap))
	first := true
	return RunConnectionLoop(ctx, "hyperliquid", func(ctx context.Context) error {
		if !first {
			h.reconnects.Add(1)
		}
		first = false
		return h.connect(ctx, lastBboPub, lastDepthPub)
	})
}

func (h *Hyperliquid) connect(ctx context.Context, lastBboPub, lastDepthPub map[hlTarget]int64) error {
	c, _, err := wsutil.Dial(ctx, h.wsURL, nil)
	if err != nil {
		return fmt.Errorf("dial: %w", err)
	}
	defer c.CloseNow()
	defer func() {
		h.invalidateAll()
		h.armReconnectSnapshotAllowance()
	}()

	log.Printf("hyperliquid: connected to %s", h.wsURL)

	coins := make([]string, 0, len(h.symMap))
	for rawCoin := range h.symMap {
		coins = append(coins, rawCoin)
	}
	slices.Sort(coins)

	// Subscribe to l2Book (optionally fast top-5) and optional block-driven bbo channel.
	for _, rawCoin := range coins {
		opts := h.subOpts[rawCoin]
		subReq := map[string]any{
			"type": "l2Book",
			"coin": rawCoin,
		}
		if opts.fastBook {
			subReq["fast"] = true
		}
		sub := map[string]any{
			"method":       "subscribe",
			"subscription": subReq,
		}
		if err := wsutil.WriteJSON(ctx, c, sub); err != nil {
			return fmt.Errorf("subscribe l2Book %s: %w", rawCoin, err)
		}
		if opts.bboChannel {
			bboSub := map[string]any{
				"method": "subscribe",
				"subscription": map[string]any{
					"type": "bbo",
					"coin": rawCoin,
				},
			}
			if err := wsutil.WriteJSON(ctx, c, bboSub); err != nil {
				return fmt.Errorf("subscribe bbo %s: %w", rawCoin, err)
			}
		}
		log.Printf("hyperliquid: subscribed to %s (fast=%v, bbo=%v)", rawCoin, opts.fastBook, opts.bboChannel)
	}

	stopKeepalive := wsutil.StartKeepalive(ctx, "hyperliquid", c, 15*time.Second, []byte(`{"method":"ping"}`))
	defer stopKeepalive()

	var frameBuf bytes.Buffer
	frameBuf.Grow(4096)
	for {
		msgType, r, err := c.Reader(ctx)
		if err != nil {
			return err
		}
		if msgType != websocket.MessageText && msgType != websocket.MessageBinary {
			continue
		}
		frameBuf.Reset()
		if _, err := frameBuf.ReadFrom(r); err != nil {
			return err
		}
		// Stamp FeederReceiptNs immediately upon reading the socket frame,
		// before optional test hooks or JSON decode/dispatch.
		receivedAt := time.Now()
		if h.onFrameRead != nil {
			h.onFrameRead(ctx)
		}
		if err := h.handleMessageWithDepth(frameBuf.Bytes(), receivedAt, lastBboPub, lastDepthPub); err != nil {
			return err
		}
	}
}

func (h *Hyperliquid) handleMessage(raw []byte, receivedAt time.Time, lastPublication map[hlTarget]int64) error {
	return h.handleMessageWithDepth(raw, receivedAt, lastPublication, lastPublication)
}

func (h *Hyperliquid) handleMessageWithDepth(
	raw []byte,
	receivedAt time.Time,
	lastBboPub, lastDepthPub map[hlTarget]int64,
) error {
	env := hlEnvPool.Get().(*hlEnvelopeBorrowed)
	env.reset()
	defer func() {
		env.reset()
		hlEnvPool.Put(env)
	}()

	if json.Unmarshal(raw, env) != nil {
		return nil
	}
	h.framesCount.Add(1)
	if ns := receivedAt.UnixNano(); ns > 0 {
		h.lastFrameNs.Store(ns)
	}
	switch {
	case bytes.Equal(env.Channel, hlChannelL2Book):
		return h.handleL2Book(env.Data, receivedAt, lastBboPub, lastDepthPub)
	case bytes.Equal(env.Channel, hlChannelBBO):
		return h.handleBBO(env.Data, receivedAt, lastBboPub, lastDepthPub)
	case bytes.Equal(env.Channel, hlChannelError):
		count := h.errorFrames.Add(1)
		log.Printf("hyperliquid: server error frame (count=%d): %s", count, sanitizeHyperliquidErrorData(env.Data))
		return nil
	default:
		return nil
	}
}

func sanitizeHyperliquidErrorData(raw []byte) string {
	var msg string
	if json.Unmarshal(raw, &msg) != nil {
		msg = string(raw)
	}
	msg = strings.Map(func(r rune) rune {
		if r < 0x20 || r == 0x7f {
			return ' '
		}
		return r
	}, strings.TrimSpace(msg))
	if len(msg) > 256 {
		return msg[:256] + "..."
	}
	return msg
}

func (h *Hyperliquid) handleL2Book(
	data []byte,
	receivedAt time.Time,
	lastBboPub, lastDepthPub map[hlTarget]int64,
) error {
	book := hlL2Pool.Get().(*hlL2BookPooled)
	book.reset()
	defer func() {
		book.reset()
		hlL2Pool.Put(book)
	}()

	if json.Unmarshal(data, book) != nil {
		return nil
	}

	target, ok := h.symMap[book.Coin.asString()]
	if !ok || book.Time < minHyperliquidUnixMilli {
		return nil
	}
	if book.Time > receivedAt.Add(time.Second).UnixMilli() {
		return fmt.Errorf("market %s: future book timestamp", string(book.Coin))
	}
	// Evaluate both streams before updating so aliased test maps work consistently.
	bboFresh := book.Time > lastBboPub[target] || (h.allowEqualBBO(target) && book.Time == lastBboPub[target])
	bboEqualOrNewer := book.Time >= lastBboPub[target]
	depthFresh := book.Time > lastDepthPub[target] || (h.allowEqualDepth(target) && book.Time == lastDepthPub[target])
	depthEqualOrNewer := book.Time >= lastDepthPub[target]
	if !bboEqualOrNewer && !depthEqualOrNewer {
		return nil
	}
	if book.Levels.sideCount != 2 {
		if bboEqualOrNewer {
			h.invalidateBBO(target)
			h.clearLiveBBO(target)
			lastBboPub[target] = book.Time
		}
		if depthEqualOrNewer {
			if h.depthWriter != nil {
				h.depthWriter.InvalidateDepth(target.symbolID, target.exchangeID)
			}
			h.clearCachedDepth(target)
			h.clearLiveDepth(target)
			lastDepthPub[target] = book.Time
		}
		return nil
	}

	bidSide := &book.Levels.sides[0]
	askSide := &book.Levels.sides[1]
	bids := bidSide.levels
	asks := askSide.levels
	if !bidSide.valid || !askSide.valid || bidSide.count == 0 || askSide.count == 0 || bids[0].Price >= asks[0].Price {
		// Explicit invalid/crossed book at the same or newer source ms must still
		// fail-closed clear Matrix BBO and Depth regardless of delivery order.
		if bboEqualOrNewer {
			h.invalidateBBO(target)
			h.clearLiveBBO(target)
			lastBboPub[target] = book.Time
		}
		if depthEqualOrNewer {
			if h.depthWriter != nil {
				h.depthWriter.InvalidateDepth(target.symbolID, target.exchangeID)
			}
			h.clearCachedDepth(target)
			h.clearLiveDepth(target)
			lastDepthPub[target] = book.Time
		}
		return nil
	}
	if !bboFresh && !depthFresh {
		return nil
	}

	tsNs := uint64(book.Time) * 1_000_000 // ms -> ns
	// Publish Depth BEFORE BBO so any SHM reader observing the updated BBO
	// seqlock immediately sees the matching 5-level depth snapshot.
	if depthFresh && h.depthWriter != nil {
		cached := hlCachedDepth{valid: true, tsMs: book.Time, bids: bids, asks: asks}
		h.setCachedDepth(target, cached)
		writeBids, writeAsks, writeTsNs := bids, asks, tsNs
		if newerBBO := h.getCachedBBO(target); newerBBO.valid && newerBBO.tsMs > book.Time {
			writeBids, writeAsks = mergeBBOTouchIntoDepth(cached, newerBBO.tsMs, newerBBO.bidPx, newerBBO.bidSz, newerBBO.askPx, newerBBO.askSz)
			writeTsNs = uint64(newerBBO.tsMs) * 1_000_000
		}
		h.depthWriter.WriteDepth(target.symbolID, target.exchangeID, writeTsNs, writeBids, writeAsks)
		lastDepthPub[target] = book.Time
		h.markLiveDepth(target)
		h.depthWrites.Add(1)
	}
	if bboFresh && h.matrix != nil {
		h.matrix.WriteBBOWithReceipt(target.exchangeID, target.symbolID, tsNs, receiptNsFromTime(receivedAt), bids[0].Price, bids[0].Size, asks[0].Price, asks[0].Size)
		h.setCachedBBO(target, hlCachedBBO{valid: true, tsMs: book.Time, bidPx: bids[0].Price, bidSz: bids[0].Size, askPx: asks[0].Price, askSz: asks[0].Size})
		lastBboPub[target] = book.Time
		h.markLiveBBO(target)
		h.bboWrites.Add(1)
	}
	return nil
}

func (h *Hyperliquid) handleBBO(
	data []byte,
	receivedAt time.Time,
	lastBboPub, lastDepthPub map[hlTarget]int64,
) error {
	ev := hlBBOPool.Get().(*hlBBOPooled)
	ev.reset()
	defer func() {
		ev.reset()
		hlBBOPool.Put(ev)
	}()

	if json.Unmarshal(data, ev) != nil {
		return nil
	}
	target, ok := h.symMap[ev.Coin.asString()]
	if !ok || ev.Time < minHyperliquidUnixMilli || ev.Time < lastBboPub[target] {
		return nil
	}
	if ev.Time > receivedAt.Add(time.Second).UnixMilli() {
		return fmt.Errorf("market %s: future bbo timestamp", string(ev.Coin))
	}
	invalidateBoth := func() {
		h.invalidateBBO(target)
		h.clearCachedBBO(target)
		h.clearLiveBBO(target)
		lastBboPub[target] = ev.Time
		if ev.Time >= lastDepthPub[target] {
			if h.depthWriter != nil {
				h.depthWriter.InvalidateDepth(target.symbolID, target.exchangeID)
			}
			h.clearCachedDepth(target)
			h.clearLiveDepth(target)
			lastDepthPub[target] = ev.Time
		}
	}
	if ev.BBO.len != 2 || !ev.BBO.present[0] || !ev.BBO.present[1] {
		invalidateBoth()
		return nil
	}
	bidPx, bidSz, bidOK := parsePositiveLevelBytes(ev.BBO.px[0], ev.BBO.sz[0])
	askPx, askSz, askOK := parsePositiveLevelBytes(ev.BBO.px[1], ev.BBO.sz[1])
	if !bidOK || !askOK || bidPx >= askPx {
		invalidateBoth()
		return nil
	}
	// Require strictly newer source ms for valid quotes unless this is the first
	// post-reconnect snapshot restoring a previously live quote at the same ms.
	if ev.Time < lastBboPub[target] || (ev.Time == lastBboPub[target] && !h.allowEqualBBO(target)) {
		return nil
	}
	tsNs := uint64(ev.Time) * 1_000_000 // ms -> ns
	// Synchronize Depth level 0 BEFORE BBO so L2 readers never observe L1/L2 touch skew,
	// without advancing lastDepthPub past the last authoritative l2Book timestamp.
	if h.depthWriter != nil && ev.Time >= lastDepthPub[target] {
		bids, asks := mergeBBOTouchIntoDepth(h.getCachedDepth(target), ev.Time, bidPx, bidSz, askPx, askSz)
		h.depthWriter.WriteDepth(target.symbolID, target.exchangeID, tsNs, bids, asks)
		h.markLiveDepth(target)
		h.depthWrites.Add(1)
		h.depthTouchSyncs.Add(1)
	}
	if h.matrix != nil {
		h.matrix.WriteBBOWithReceipt(target.exchangeID, target.symbolID, tsNs, receiptNsFromTime(receivedAt), bidPx, bidSz, askPx, askSz)
		h.bboWrites.Add(1)
	}
	h.setCachedBBO(target, hlCachedBBO{valid: true, tsMs: ev.Time, bidPx: bidPx, bidSz: bidSz, askPx: askPx, askSz: askSz})
	lastBboPub[target] = ev.Time
	h.markLiveBBO(target)
	return nil
}

func parsePositiveLevelBytes(pxBytes, szBytes []byte) (float64, float64, bool) {
	px, errPx := parseFloatBytes(pxBytes)
	sz, errSz := parseFloatBytes(szBytes)
	if errPx != nil || errSz != nil || math.IsNaN(px) || math.IsInf(px, 0) ||
		math.IsNaN(sz) || math.IsInf(sz, 0) || px <= 0 || sz <= 0 {
		return 0, 0, false
	}
	return px, sz, true
}
