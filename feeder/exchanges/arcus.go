package exchanges

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"log"
	"math"
	"slices"
	"strconv"
	"sync"
	"sync/atomic"
	"time"
	"unsafe"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/AlephTX/aleph-tx/feeder/internal/metrics"
	"github.com/AlephTX/aleph-tx/feeder/internal/wsutil"
	"github.com/AlephTX/aleph-tx/feeder/shm"
	"github.com/coder/websocket"
)

// Arcus connects to the Arcus WebSocket (wss://api.arcus.xyz/v1/ws). The
// event-driven `bbo` channel and the ~200 ms `l2Orderbook` snapshot both feed
// validated top-of-book quotes into SHM (newest globalSequenceId wins);
// l2Orderbook alone feeds 5-level depth.
type Arcus struct {
	cfg         config.ExchangeConfig
	matrix      *shm.Matrix
	depthWriter *shm.DepthWriter
	symMap      map[string]uint16

	framesEnqueued    atomic.Uint64
	framesDropped     atomic.Uint64
	ringOverflows     atomic.Uint64
	deltaPublished    atomic.Uint64
	deltaSeqGaps      atomic.Uint64
	deltaReanchors    atomic.Uint64
	deltaDriftResyncs atomic.Uint64
	bboWrites         atomic.Uint64
	depthWrites       atomic.Uint64
	reconnects        atomic.Uint64
	badFrames         atomic.Uint64
	lastFrameNs       atomic.Int64

	// Optional hook invoked by the frame consumer before handleMessage (tests only).
	onFrameConsume func(context.Context)
	// Optional bounded ring capacity override (tests only; <= 0 uses arcusFrameRingCapacity).
	ringCapacity int
	// Optional cumulative byte budget override (tests only; <= 0 uses arcusFrameRingMaxBytes).
	ringMaxBytes int64
	// Optional max frame queue age override (tests only; <= 0 uses arcusFrameMaxQueueAge).
	maxQueueAge time.Duration
	// Optional per-symbol unsynced breaker window override (tests only; <= 0 uses arcusMaxSymUnsynced).
	maxSymUnsynced time.Duration
	// Optional per-symbol resync cooldown override (tests only; <= 0 uses arcusSymResyncCooldown).
	symResyncCooldown time.Duration
	// Optional in-flight resync grace period overriding arcusResyncInFlightGrace (tests only).
	resyncGrace time.Duration
}

func (a *Arcus) frameRingCapacity() int {
	if a.ringCapacity > 0 {
		return a.ringCapacity
	}
	return arcusFrameRingCapacity
}

func (a *Arcus) frameRingMaxBytes() int64 {
	if a.ringMaxBytes > 0 {
		return a.ringMaxBytes
	}
	return arcusFrameRingMaxBytes
}

func (a *Arcus) frameMaxQueueAge() time.Duration {
	if a.maxQueueAge > 0 {
		return a.maxQueueAge
	}
	return arcusFrameMaxQueueAge
}

// FramesEnqueued returns the cumulative count of WebSocket frames pushed into
// the bounded decode ring.
func (a *Arcus) FramesEnqueued() uint64 { return a.framesEnqueued.Load() }

// FramesDropped returns the cumulative count of WebSocket frames dropped due
// to bounded ring overflow.
func (a *Arcus) FramesDropped() uint64 { return a.framesDropped.Load() }

// RingOverflows returns the number of bounded ring overflow events observed.
func (a *Arcus) RingOverflows() uint64 { return a.ringOverflows.Load() }

// DeltaPublished returns the number of SHM updates published from sequence-verified l2OrderbookUpdates.
func (a *Arcus) DeltaPublished() uint64 { return a.deltaPublished.Load() }

// DeltaSeqGaps returns the number of l2OrderbookUpdates sequence gaps that triggered fail-closed resync.
func (a *Arcus) DeltaSeqGaps() uint64 { return a.deltaSeqGaps.Load() }

// DeltaReanchors returns the number of times the delta book re-anchored from an authoritative l2Orderbook snapshot.
func (a *Arcus) DeltaReanchors() uint64 { return a.deltaReanchors.Load() }

// DeltaDriftResyncs returns the number of times cross-checks against l2Orderbook or bbo detected drift and resynced.
func (a *Arcus) DeltaDriftResyncs() uint64 { return a.deltaDriftResyncs.Load() }

// BadFrames returns the cumulative count of isolated malformed or crossed symbol frames.
func (a *Arcus) BadFrames() uint64 { return a.badFrames.Load() }

func (a *Arcus) maxSymUnsyncedDuration() time.Duration {
	if a.maxSymUnsynced > 0 {
		return a.maxSymUnsynced
	}
	return arcusMaxSymUnsynced
}

func (a *Arcus) symResyncCooldownDuration() time.Duration {
	if a.symResyncCooldown > 0 {
		return a.symResyncCooldown
	}
	return arcusSymResyncCooldown
}

func (a *Arcus) resyncGraceDuration() time.Duration {
	if a.resyncGrace > 0 {
		return a.resyncGrace
	}
	return arcusResyncInFlightGrace
}

// MetricsSnapshot exports current per-venue health and Arcus delta counters.
func (a *Arcus) MetricsSnapshot() metrics.VenueSnapshot {
	return metrics.VenueSnapshot{
		Venue:            "arcus",
		Frames:           a.framesEnqueued.Load(),
		Dropped:          a.framesDropped.Load(),
		RingOverflows:    a.ringOverflows.Load(),
		Reconnects:       a.reconnects.Load(),
		BadFrames:        a.badFrames.Load(),
		BboWrites:        a.bboWrites.Load(),
		DepthWrites:      a.depthWrites.Load(),
		ArcusDeltaPub:    a.deltaPublished.Load(),
		ArcusDeltaGaps:   a.deltaSeqGaps.Load(),
		ArcusDeltaResync: a.deltaDriftResyncs.Load(),
	}
}

// LastActivityUnixNano returns the last inbound WS frame timestamp in Unix nanoseconds.
func (a *Arcus) LastActivityUnixNano() int64 { return a.lastFrameNs.Load() }

func NewArcus(cfg config.ExchangeConfig, matrix *shm.Matrix, depthWriter *shm.DepthWriter) *Arcus {
	return &Arcus{
		cfg:         cfg,
		matrix:      matrix,
		depthWriter: depthWriter,
		symMap:      BuildReverseSymbolMap(cfg.AllPublicSymbols()),
	}
}

var errJSONWrongType = errors.New("unexpected JSON token type")

// jsonScratchString decodes JSON strings into a reusable byte buffer to avoid
// per-message heap string allocations on pooled message structs.
type jsonScratchString []byte

func (s *jsonScratchString) reset() {
	*s = (*s)[:0]
}

func (s *jsonScratchString) asString() string {
	if len(*s) == 0 {
		return ""
	}
	return unsafe.String(unsafe.SliceData(*s), len(*s))
}

func (s *jsonScratchString) UnmarshalJSON(b []byte) error {
	b = trimJSONSpace(b)
	if bytes.Equal(b, []byte("null")) {
		*s = (*s)[:0]
		return nil
	}
	if len(b) < 2 || b[0] != '"' || b[len(b)-1] != '"' {
		return errJSONWrongType
	}
	inner := b[1 : len(b)-1]
	if bytes.IndexByte(inner, '\\') < 0 {
		*s = append((*s)[:0], inner...)
		return nil
	}
	var decoded string
	if err := json.Unmarshal(b, &decoded); err != nil {
		return err
	}
	*s = append((*s)[:0], decoded...)
	return nil
}

func isValidDecimalFloatBytes(b []byte) bool {
	if len(b) == 0 {
		return false
	}
	for i := 0; i < len(b); i++ {
		c := b[i]
		if (c >= '0' && c <= '9') || c == '.' || c == '-' || c == '+' || c == 'e' || c == 'E' {
			continue
		}
		return false
	}
	return true
}

func parseFloatBytes(b []byte) (float64, error) {
	if !isValidDecimalFloatBytes(b) {
		return 0, strconv.ErrSyntax
	}
	return strconv.ParseFloat(unsafe.String(unsafe.SliceData(b), len(b)), 64)
}

func trimJSONSpace(b []byte) []byte {
	start := 0
	for start < len(b) && isJSONSpace(b[start]) {
		start++
	}
	end := len(b)
	for end > start && isJSONSpace(b[end-1]) {
		end--
	}
	return b[start:end]
}

func isJSONSpace(c byte) bool {
	return c == ' ' || c == '\t' || c == '\r' || c == '\n'
}

func skipJSONSpace(b []byte, i int) int {
	for i < len(b) && isJSONSpace(b[i]) {
		i++
	}
	return i
}

func scanJSONStringEnd(b []byte, start int) (int, bool, bool) {
	hasEscape := false
	for i := start + 1; i < len(b); i++ {
		if b[i] == '\\' {
			hasEscape = true
			i++
			continue
		}
		if b[i] == '"' {
			return i, hasEscape, true
		}
	}
	return 0, false, false
}

func parseJSONStringOrNull(b []byte, i int, scratch *[]byte) ([]byte, int, bool, bool) {
	i = skipJSONSpace(b, i)
	if i >= len(b) {
		return nil, i, false, false
	}
	if b[i] == 'n' && i+4 <= len(b) && string(b[i:i+4]) == "null" {
		return nil, i + 4, true, false
	}
	if b[i] != '"' {
		return nil, i, false, true
	}
	end, hasEscape, ok := scanJSONStringEnd(b, i)
	if !ok {
		return nil, i, false, true
	}
	if !hasEscape {
		return b[i+1 : end], end + 1, true, false
	}
	var decoded string
	if err := json.Unmarshal(b[i:end+1], &decoded); err != nil {
		return nil, i, false, true
	}
	*scratch = append((*scratch)[:0], decoded...)
	return *scratch, end + 1, true, false
}

func skipJSONValue(b []byte, i int) (int, bool) {
	i = skipJSONSpace(b, i)
	if i >= len(b) {
		return i, false
	}
	switch b[i] {
	case '"':
		end, _, ok := scanJSONStringEnd(b, i)
		if !ok {
			return i, false
		}
		return end + 1, true
	case '{', '[':
		depth := 0
		for i < len(b) {
			switch b[i] {
			case '"':
				end, _, ok := scanJSONStringEnd(b, i)
				if !ok {
					return i, false
				}
				i = end + 1
				continue
			case '{', '[':
				depth++
			case '}', ']':
				depth--
				if depth == 0 {
					return i + 1, true
				}
			}
			i++
		}
		return i, false
	default:
		start := i
		for i < len(b) && !isJSONSpace(b[i]) && b[i] != ',' && b[i] != ']' && b[i] != '}' {
			i++
		}
		return i, i > start
	}
}

type arcusDepthSide struct {
	descending  bool
	captureFull bool
	rawLen      int
	count       int
	valid       bool
	levels      [shm.DepthLevels]shm.PriceLevel
	fullLevels  []shm.PriceLevel
	scratchPx   []byte
	scratchSz   []byte
}

func (s *arcusDepthSide) reset() {
	s.rawLen = 0
	s.count = 0
	s.valid = true
	s.levels = [shm.DepthLevels]shm.PriceLevel{}
	s.fullLevels = s.fullLevels[:0]
	s.scratchPx = s.scratchPx[:0]
	s.scratchSz = s.scratchSz[:0]
}

func (s *arcusDepthSide) UnmarshalJSON(b []byte) error {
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
		if i >= len(b) {
			return errJSONWrongType
		}
		if b[i] != '[' {
			return errJSONWrongType
		}
		s.rawLen++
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

		if s.valid && (s.count < shm.DepthLevels || (s.captureFull && len(s.fullLevels) < arcusSnapshotAnchorLevels)) {
			px, errPx := parseFloatBytes(pxBytes)
			sz, errSz := parseFloatBytes(szBytes)
			if errPx != nil || errSz != nil || math.IsNaN(px) || math.IsInf(px, 0) ||
				math.IsNaN(sz) || math.IsInf(sz, 0) || px <= 0 || sz < 0 || (s.captureFull && sz == 0) {
				s.valid = false
				s.count = 0
				s.fullLevels = s.fullLevels[:0]
			} else if sz > 0 {
				if s.captureFull {
					if len(s.fullLevels) > 0 {
						prev := s.fullLevels[len(s.fullLevels)-1].Price
						if (s.descending && px >= prev) || (!s.descending && px <= prev) {
							s.valid = false
							s.count = 0
							s.fullLevels = s.fullLevels[:0]
							goto nextElem
						}
					}
					s.fullLevels = append(s.fullLevels, shm.PriceLevel{Price: px, Size: sz})
				} else if s.count > 0 {
					prev := s.levels[s.count-1].Price
					if (s.descending && px >= prev) || (!s.descending && px <= prev) {
						s.valid = false
						s.count = 0
						goto nextElem
					}
				}
				if s.count < shm.DepthLevels {
					s.levels[s.count] = shm.PriceLevel{Price: px, Size: sz}
					s.count++
				}
			}
		}

	nextElem:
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

// arcusBBOLevel decodes a `bbo` channel level ({"price":"..","size":".."})
// without heap allocations. A null or missing level, or one with zero size,
// leaves present=false (empty side). Unparseable or negative values set
// valid=false (malformed side).
type arcusBBOLevel struct {
	present bool
	valid   bool
	price   float64
	size    float64
	scratch []byte
}

func (l *arcusBBOLevel) reset() {
	l.present = false
	l.valid = true
	l.price = 0
	l.size = 0
	l.scratch = l.scratch[:0]
}

var (
	arcusKeyPrice = []byte("price")
	arcusKeySize  = []byte("size")
)

func (l *arcusBBOLevel) UnmarshalJSON(b []byte) error {
	l.reset()
	b = trimJSONSpace(b)
	if bytes.Equal(b, []byte("null")) {
		return nil
	}
	if len(b) < 2 || b[0] != '{' {
		return errJSONWrongType
	}
	var pxBytes, szBytes []byte
	var havePx, haveSz bool
	i := skipJSONSpace(b, 1)
	if i < len(b) && b[i] == '}' {
		return nil
	}
	for i < len(b) {
		key, next, ok, wrong := parseJSONStringOrNull(b, i, &l.scratch)
		if wrong || !ok || key == nil {
			return errJSONWrongType
		}
		i = skipJSONSpace(b, next)
		if i >= len(b) || b[i] != ':' {
			return errJSONWrongType
		}
		i = skipJSONSpace(b, i+1)
		switch {
		case bytes.Equal(key, arcusKeyPrice):
			pxBytes, i, ok, wrong = parseJSONStringOrNull(b, i, &l.scratch)
			if wrong || !ok {
				return errJSONWrongType
			}
			px, err := parseFloatBytes(pxBytes)
			if err != nil || math.IsNaN(px) || math.IsInf(px, 0) || px <= 0 {
				l.valid = false
			}
			l.price = px
			havePx = true
		case bytes.Equal(key, arcusKeySize):
			szBytes, i, ok, wrong = parseJSONStringOrNull(b, i, &l.scratch)
			if wrong || !ok {
				return errJSONWrongType
			}
			sz, err := parseFloatBytes(szBytes)
			if err != nil || math.IsNaN(sz) || math.IsInf(sz, 0) || sz < 0 {
				l.valid = false
			}
			l.size = sz
			haveSz = true
		default:
			i, ok = skipJSONValue(b, i)
			if !ok {
				return errJSONWrongType
			}
		}
		i = skipJSONSpace(b, i)
		if i < len(b) && b[i] == ',' {
			i = skipJSONSpace(b, i+1)
			continue
		}
		if i < len(b) && b[i] == '}' {
			break
		}
		return errJSONWrongType
	}
	if !havePx || !haveSz {
		l.valid = false
	}
	// A valid level with zero size is an empty side, like a zero-size
	// l2Orderbook level.
	l.present = !l.valid || l.size > 0
	return nil
}

type arcusEnvelope struct {
	Type     jsonScratchString `json:"type"`
	Channel  jsonScratchString `json:"channel"`
	ID       jsonScratchString `json:"id"`
	Contents arcusBookBody     `json:"contents"`
}

// arcusBookBody is the union of the `l2Orderbook` (bids/asks) and `bbo`
// (bestBid/bestAsk) contents. Both carry a microsecond timestamp and the
// venue-wide globalSequenceId.
type arcusBookBody struct {
	Timestamp        int64          `json:"timestamp"`
	LastSequenceID   uint64         `json:"lastSequenceId"`
	GlobalSequenceID uint64         `json:"globalSequenceId"`
	Bids             arcusDepthSide `json:"bids"`
	Asks             arcusDepthSide `json:"asks"`
	BestBid          arcusBBOLevel  `json:"bestBid"`
	BestAsk          arcusBBOLevel  `json:"bestAsk"`
}

func (e *arcusEnvelope) reset() {
	e.Type.reset()
	e.Channel.reset()
	e.ID.reset()
	e.Contents.Timestamp = 0
	e.Contents.LastSequenceID = 0
	e.Contents.GlobalSequenceID = 0
	e.Contents.Bids.reset()
	e.Contents.Asks.reset()
	e.Contents.BestBid.reset()
	e.Contents.BestAsk.reset()
}

var arcusEnvelopePool = sync.Pool{
	New: func() any {
		return &arcusEnvelope{
			Type:    make([]byte, 0, 24),
			Channel: make([]byte, 0, 24),
			ID:      make([]byte, 0, 24),
			Contents: arcusBookBody{
				Bids:    arcusDepthSide{descending: true, valid: true, scratchPx: make([]byte, 0, 32), scratchSz: make([]byte, 0, 32)},
				Asks:    arcusDepthSide{descending: false, valid: true, scratchPx: make([]byte, 0, 32), scratchSz: make([]byte, 0, 32)},
				BestBid: arcusBBOLevel{valid: true, scratch: make([]byte, 0, 32)},
				BestAsk: arcusBBOLevel{valid: true, scratch: make([]byte, 0, 32)},
			},
		}
	},
}

// arcusSymbolState is the per-symbol publication watermark. The top-of-book
// watermark is shared by the `bbo` and `l2Orderbook` channels so a ~200 ms
// l2 snapshot never overwrites a fresher event-driven bbo. Depth has its own
// watermark because only l2Orderbook carries depth.
//
// Sequence watermarks are per connection (reset on reconnect); timestamp
// watermarks persist so a reconnect never republishes an older quote.
type arcusSymbolState struct {
	// A zero market sequence means the view came from a separate feed or
	// explicit invalidation. Only a sequenced L2 view can advance within a tie.
	bboMarketSeq, depthMarketSeq uint64
	bboSeq                       uint64
	bboTsUs                      int64
	bboLive                      bool
	bboAllowEqual                bool
	depthSeq                     uint64
	depthTsUs                    int64
	depthLive                    bool
	depthAllowEqual              bool
	lastBBOGSeq                  uint64
	lastBBOBidPx                 float64
	lastBBOBidSz                 float64
	lastBBOAskPx                 float64
	lastBBOAskSz                 float64
	deltaBook                    *arcusDeltaBook
	consecBadFrames              uint32
	unsyncedSince                time.Time
	lastResyncAt                 time.Time
}

const minArcusUnixMicro int64 = 1_000_000_000_000_000

// arcusFresh reports whether an update is strictly newer than the watermark, or
// restores a previously live quote at the exact same timestamp on initial post-reconnect
// snapshot (when lastSeq == 0 and allowEqual == true).
func arcusFresh(lastSeq uint64, lastTsUs int64, allowEqual bool, seq uint64, tsUs int64) bool {
	if lastSeq > 0 {
		return seq > lastSeq && tsUs >= lastTsUs
	}
	if allowEqual {
		return tsUs >= lastTsUs
	}
	return tsUs > lastTsUs
}

func (st *arcusSymbolState) markBBO(seq uint64, tsUs int64, live bool) {
	if seq > 0 {
		st.bboSeq = seq
	}
	st.bboTsUs = max(st.bboTsUs, tsUs)
	st.bboLive = live
	st.bboAllowEqual = false
	st.bboMarketSeq = 0
}

func (st *arcusSymbolState) markDepth(seq uint64, tsUs int64, live bool) {
	if seq > 0 {
		st.depthSeq = seq
	}
	st.depthTsUs = max(st.depthTsUs, tsUs)
	st.depthLive = live
	st.depthAllowEqual = false
	st.depthMarketSeq = 0
}

func (a *Arcus) Run(ctx context.Context) error {
	if err := config.ValidateArcusThrottleMs(a.cfg.ArcusThrottleMs); err != nil {
		return err
	}
	if a.cfg.ArcusDeltaDepth && a.cfg.ArcusDisableL2Depth {
		return fmt.Errorf("arcus feeder cannot enable arcus_delta_depth when arcus_disable_l2_depth is true")
	}
	a.invalidateAll()
	states := make(map[uint16]arcusSymbolState, len(a.symMap))
	first := true
	return RunConnectionLoop(ctx, "arcus", func(ctx context.Context) error {
		if !first {
			a.reconnects.Add(1)
		}
		first = false
		return a.connect(ctx, states)
	})
}

func (a *Arcus) invalidateBBO(symbolID uint16) {
	if a.matrix != nil {
		a.matrix.InvalidateBBO(ExchangeArcus, symbolID)
	}
}

func (a *Arcus) invalidateDepth(symbolID uint16) {
	if a.depthWriter != nil {
		a.depthWriter.InvalidateDepth(symbolID, ExchangeArcus)
	}
}

func (a *Arcus) invalidateBook(symbolID uint16) {
	a.invalidateBBO(symbolID)
	a.invalidateDepth(symbolID)
}

func (a *Arcus) invalidateAll() {
	for _, symbolID := range a.symMap {
		a.invalidateBook(symbolID)
	}
}

type arcusSubscribeRequest struct {
	Type       string `json:"type"`
	Channel    string `json:"channel"`
	ID         string `json:"id"`
	NLevels    int    `json:"nLevels,omitempty"`
	ThrottleMs int    `json:"throttleMs,omitempty"`
}

// arcusSubscribeRequests subscribes each market to the event-driven `bbo`
// channel (top of book) and the fixed-cadence `l2Orderbook` channel (depth).
func arcusSubscribeRequests(coins []string) []arcusSubscribeRequest {
	requests, _ := arcusSubscribeRequestsWithOptions(coins, 0, false)
	return requests
}

// arcusSubscribeRequestsWithOptions builds Arcus channel subscriptions.
// ThrottleMs is validated strictly and attached ONLY to `bbo` subscriptions
// when > 0 (never to `l2Orderbook`). Setting disableL2Depth omits `l2Orderbook`.
func arcusSubscribeRequestsWithOptions(coins []string, throttleMs int, disableL2Depth bool) ([]arcusSubscribeRequest, error) {
	return arcusSubscribeRequestsWithDelta(coins, throttleMs, disableL2Depth, false)
}

// arcusSubscribeRequestsWithDelta builds Arcus channel subscriptions with
// optional `l2OrderbookUpdates` incremental depth alongside `l2Orderbook` and `bbo`.
func arcusSubscribeRequestsWithDelta(coins []string, throttleMs int, disableL2Depth, deltaDepth bool) ([]arcusSubscribeRequest, error) {
	if err := config.ValidateArcusThrottleMs(throttleMs); err != nil {
		return nil, err
	}
	if deltaDepth && disableL2Depth {
		return nil, fmt.Errorf("arcus feeder cannot enable arcus_delta_depth when arcus_disable_l2_depth is true")
	}
	perCoin := 2
	if disableL2Depth {
		perCoin = 1
	} else if deltaDepth {
		perCoin = 3
	}
	requests := make([]arcusSubscribeRequest, 0, perCoin*len(coins))
	for _, coin := range coins {
		if !disableL2Depth {
			requests = append(requests,
				arcusSubscribeRequest{Type: "subscribe", Channel: "l2Orderbook", ID: coin, NLevels: arcusSnapshotAnchorLevels},
			)
			if deltaDepth {
				requests = append(requests,
					arcusSubscribeRequest{Type: "subscribe", Channel: "l2OrderbookUpdates", ID: coin},
				)
			}
		}
		requests = append(requests,
			arcusSubscribeRequest{Type: "subscribe", Channel: "bbo", ID: coin, ThrottleMs: throttleMs},
		)
	}
	return requests, nil
}

const (
	// Sized to absorb multi-market US equity RTH open bursts (~25+ symbols x
	// bbo + l2Orderbook) without disconnecting and invalidating SHM while
	// remaining strictly bounded in frame count, cumulative payload bytes, and queue age.
	arcusFrameRingCapacity = 8192
	arcusFrameRingMaxBytes = 32 << 20
	arcusFrameMaxQueueAge  = 2 * time.Second
	maxArcusPooledFrameCap = 64 << 10

	// Per-symbol fault isolation thresholds: isolate transient single-symbol crossed
	// or malformed frames without tearing down sibling symbols on the shared WS,
	// escalating to a full reconnect only when a symbol repeatedly faults or stays unsynced.
	arcusMaxSymBadFrames     = 5
	arcusMaxSymUnsynced      = 5 * time.Second
	arcusSymResyncCooldown   = 2 * time.Second
	arcusResyncInFlightGrace = 750 * time.Millisecond
)

type arcusSymbolFaultError struct {
	symID       uint16
	coin        string
	needsResync bool
	err         error
}

func (e *arcusSymbolFaultError) Error() string { return e.err.Error() }
func (e *arcusSymbolFaultError) Unwrap() error { return e.err }

func newArcusSymbolFault(symID uint16, coin string, needsResync bool, format string, args ...any) error {
	return &arcusSymbolFaultError{
		symID:       symID,
		coin:        coin,
		needsResync: needsResync,
		err:         fmt.Errorf(format, args...),
	}
}

func (a *Arcus) resyncSymbol(ctx context.Context, c *websocket.Conn, coin string) error {
	unsubs := make([]arcusSubscribeRequest, 0, 3)
	if !a.cfg.ArcusDisableL2Depth {
		unsubs = append(unsubs, arcusSubscribeRequest{Type: "unsubscribe", Channel: "l2Orderbook", ID: coin})
		if a.cfg.ArcusDeltaDepth {
			unsubs = append(unsubs, arcusSubscribeRequest{Type: "unsubscribe", Channel: "l2OrderbookUpdates", ID: coin})
		}
	}
	unsubs = append(unsubs, arcusSubscribeRequest{Type: "unsubscribe", Channel: "bbo", ID: coin})
	for _, req := range unsubs {
		if err := wsutil.WriteJSON(ctx, c, req); err != nil {
			return fmt.Errorf("unsubscribe %s %s: %w", req.Channel, req.ID, err)
		}
	}
	subs, err := arcusSubscribeRequestsWithDelta([]string{coin}, a.cfg.ArcusThrottleMs, a.cfg.ArcusDisableL2Depth, a.cfg.ArcusDeltaDepth)
	if err != nil {
		return err
	}
	for _, req := range subs {
		if err := wsutil.WriteJSON(ctx, c, req); err != nil {
			return fmt.Errorf("resubscribe %s %s: %w", req.Channel, req.ID, err)
		}
	}
	return nil
}

var (
	errArcusFrameRingOverflow     = errors.New("arcus frame ring overflow")
	errArcusFrameRingByteOverflow = errors.New("arcus frame ring byte budget exceeded")
	errArcusFrameQueueStale       = errors.New("arcus frame queue age exceeded")
)

var arcusFramePool = sync.Pool{
	New: func() any {
		b := new(bytes.Buffer)
		b.Grow(4096)
		return b
	},
}

func getArcusFrameBuf() *bytes.Buffer {
	b := arcusFramePool.Get().(*bytes.Buffer)
	b.Reset()
	return b
}

func putArcusFrameBuf(b *bytes.Buffer) {
	if b == nil {
		return
	}
	if b.Cap() > maxArcusPooledFrameCap {
		return
	}
	b.Reset()
	arcusFramePool.Put(b)
}

func (a *Arcus) connect(ctx context.Context, states map[uint16]arcusSymbolState) error {
	defer a.invalidateAll()

	coins := make([]string, 0, len(a.symMap))
	for coin := range a.symMap {
		coins = append(coins, coin)
	}
	slices.Sort(coins)
	subs, err := arcusSubscribeRequestsWithDelta(coins, a.cfg.ArcusThrottleMs, a.cfg.ArcusDisableL2Depth, a.cfg.ArcusDeltaDepth)
	if err != nil {
		return err
	}

	// Sequence numbers are only compared within one connection. Allow a previously
	// live quote to be restored at the exact same venue timestamp after reconnect.
	for symID, st := range states {
		st.bboSeq = 0
		st.depthSeq = 0
		st.bboMarketSeq, st.depthMarketSeq = 0, 0
		if st.bboLive {
			st.bboAllowEqual = true
			st.bboLive = false
		}
		if st.depthLive {
			st.depthAllowEqual = true
			st.depthLive = false
		}
		if st.deltaBook != nil {
			st.deltaBook.reset()
		}
		st.lastBBOGSeq = 0
		st.consecBadFrames = 0
		st.unsyncedSince = time.Time{}
		st.lastResyncAt = time.Time{}
		states[symID] = st
	}

	connCtx, connCancel := context.WithCancel(ctx)
	defer connCancel()

	c, _, err := wsutil.Dial(connCtx, a.cfg.WSURL, nil)
	if err != nil {
		return fmt.Errorf("dial: %w", err)
	}
	defer c.CloseNow()
	c.SetReadLimit(1 << 20)

	log.Printf("arcus: connected to %s", a.cfg.WSURL)

	for _, sub := range subs {
		if err := wsutil.WriteJSON(connCtx, c, sub); err != nil {
			return fmt.Errorf("subscribe %s %s: %w", sub.Channel, sub.ID, err)
		}
	}
	if a.cfg.ArcusDisableL2Depth {
		log.Printf("arcus: subscribed to bbo (l2Orderbook disabled, throttleMs=%d) for %v", a.cfg.ArcusThrottleMs, coins)
	} else if a.cfg.ArcusDeltaDepth {
		log.Printf("arcus: subscribed to l2Orderbook+l2OrderbookUpdates+bbo (throttleMs=%d) for %v", a.cfg.ArcusThrottleMs, coins)
	} else {
		log.Printf("arcus: subscribed to l2Orderbook+bbo (throttleMs=%d) for %v", a.cfg.ArcusThrottleMs, coins)
	}

	stopKeepalive := wsutil.StartKeepalive(connCtx, "arcus", c, 15*time.Second, nil)
	defer stopKeepalive()

	type arcusQueuedFrame struct {
		buf        *bytes.Buffer
		bytes      int64
		receivedAt time.Time
	}

	ringCap := a.frameRingCapacity()
	ringMaxBytes := a.frameRingMaxBytes()
	maxQueueAge := a.frameMaxQueueAge()
	frameCh := make(chan arcusQueuedFrame, ringCap)
	var queuedBytes atomic.Int64
	var errMu sync.Mutex
	var firstErr error
	setErr := func(err error) {
		if err == nil {
			return
		}
		errMu.Lock()
		if firstErr == nil {
			firstErr = err
		}
		errMu.Unlock()
	}

	var wg sync.WaitGroup
	wg.Add(2)

	// Reader goroutine: drains socket frames into the bounded non-blocking ring
	// so transient downstream decode/SHM stalls never back up TCP into 4408.
	go func() {
		defer wg.Done()
		defer close(frameCh)
		for {
			msgType, r, err := c.Reader(connCtx)
			if err != nil {
				setErr(err)
				return
			}
			if msgType != websocket.MessageText && msgType != websocket.MessageBinary {
				continue
			}
			frame := getArcusFrameBuf()
			if _, err := frame.ReadFrom(r); err != nil {
				putArcusFrameBuf(frame)
				setErr(err)
				return
			}
			// Stamp FeederReceiptNs immediately upon reading the socket frame,
			// before ring queuing or JSON decode.
			receivedAt := time.Now()
			frameBytes := int64(frame.Len())
			if queuedBytes.Add(frameBytes) > ringMaxBytes {
				queuedBytes.Add(-frameBytes)
				putArcusFrameBuf(frame)
				if connCtx.Err() != nil {
					setErr(connCtx.Err())
					return
				}
				a.framesDropped.Add(1)
				a.ringOverflows.Add(1)
				log.Printf("arcus: frame ring byte budget exceeded (max_bytes=%d, frame_bytes=%d, dropped=%d); closing connection for clean reconnect",
					ringMaxBytes, frameBytes, a.framesDropped.Load())
				setErr(errArcusFrameRingByteOverflow)
				connCancel()
				return
			}
			select {
			case frameCh <- arcusQueuedFrame{buf: frame, bytes: frameBytes, receivedAt: receivedAt}:
				a.framesEnqueued.Add(1)
				if ns := receivedAt.UnixNano(); ns > 0 {
					a.lastFrameNs.Store(ns)
				}
			default:
				queuedBytes.Add(-frameBytes)
				putArcusFrameBuf(frame)
				if connCtx.Err() != nil {
					setErr(connCtx.Err())
					return
				}
				a.framesDropped.Add(1)
				a.ringOverflows.Add(1)
				log.Printf("arcus: frame ring overflow (cap=%d, dropped=%d); closing connection for clean reconnect",
					ringCap, a.framesDropped.Load())
				setErr(errArcusFrameRingOverflow)
				connCancel()
				return
			}
		}
	}()

	// Consumer goroutine: owns `states` exclusively and decodes/publishes frames.
	go func() {
		defer wg.Done()
		checkInterval := min(time.Second, max(50*time.Millisecond, a.maxSymUnsyncedDuration()/4))
		unsyncedTicker := time.NewTicker(checkInterval)
		defer unsyncedTicker.Stop()
		for {
			select {
			case <-connCtx.Done():
				return
			case <-unsyncedTicker.C:
				maxAge := a.maxSymUnsyncedDuration()
				for symID, st := range states {
					if !st.unsyncedSince.IsZero() && time.Since(st.unsyncedSince) > maxAge {
						log.Printf("arcus: symbol id=%d stayed unsynced for %v (> %v); reconnecting",
							symID, time.Since(st.unsyncedSince), maxAge)
						setErr(fmt.Errorf("arcus symbol %d unsynced timeout", symID))
						connCancel()
						return
					}
				}
			case frame, ok := <-frameCh:
				if !ok {
					return
				}
				queuedBytes.Add(-frame.bytes)
				if a.onFrameConsume != nil {
					a.onFrameConsume(connCtx)
				}
				if connCtx.Err() != nil {
					putArcusFrameBuf(frame.buf)
					return
				}
				if queueAge := time.Since(frame.receivedAt); maxQueueAge > 0 && queueAge > maxQueueAge {
					putArcusFrameBuf(frame.buf)
					a.framesDropped.Add(1)
					a.ringOverflows.Add(1)
					log.Printf("arcus: frame queue age exceeded (%v > %v); closing connection for clean reconnect",
						queueAge, maxQueueAge)
					setErr(errArcusFrameQueueStale)
					connCancel()
					return
				}
				err := a.handleMessage(frame.buf.Bytes(), frame.receivedAt, states)
				putArcusFrameBuf(frame.buf)
				if err != nil {
					var symFault *arcusSymbolFaultError
					if errors.As(err, &symFault) {
						a.badFrames.Add(1)
						st := states[symFault.symID]
						st.consecBadFrames++
						if st.unsyncedSince.IsZero() {
							st.unsyncedSince = frame.receivedAt
						}
						maxAge := a.maxSymUnsyncedDuration()
						inFlightResync := !st.lastResyncAt.IsZero() && time.Since(st.lastResyncAt) < a.resyncGraceDuration()
						if (!inFlightResync && st.consecBadFrames >= arcusMaxSymBadFrames) || time.Since(st.unsyncedSince) > maxAge {
							states[symFault.symID] = st
							log.Printf("arcus: symbol %s fault breaker tripped (bad=%d/%d, unsynced=%v): %v; reconnecting",
								symFault.coin, st.consecBadFrames, arcusMaxSymBadFrames, time.Since(st.unsyncedSince), symFault.err)
							setErr(symFault.err)
							connCancel()
							return
						}
						if symFault.needsResync && (st.lastResyncAt.IsZero() || time.Since(st.lastResyncAt) >= a.symResyncCooldownDuration()) {
							st.lastResyncAt = time.Now()
							states[symFault.symID] = st
							if resyncErr := a.resyncSymbol(connCtx, c, symFault.coin); resyncErr != nil {
								setErr(fmt.Errorf("resync %s: %w", symFault.coin, resyncErr))
								connCancel()
								return
							}
						} else {
							states[symFault.symID] = st
						}
						log.Printf("arcus: isolated symbol fault %s (bad=%d/%d, resync=%v): %v",
							symFault.coin, st.consecBadFrames, arcusMaxSymBadFrames, symFault.needsResync, symFault.err)
						continue
					}
					setErr(err)
					connCancel()
					return
				}
			}
		}
	}()

	wg.Wait()
	for frame := range frameCh {
		queuedBytes.Add(-frame.bytes)
		putArcusFrameBuf(frame.buf)
	}
	if firstErr != nil {
		return firstErr
	}
	return connCtx.Err()
}

var (
	arcusChannelBytes    = []byte("l2Orderbook")
	arcusBBOChannelBytes = []byte("bbo")
	arcusTypeSubscribed  = []byte("subscribed")
	arcusTypeChannelData = []byte("channel_data")
)

func (a *Arcus) handleMessage(raw []byte, now time.Time, states map[uint16]arcusSymbolState) error {
	if a.cfg.ArcusDeltaDepth && bytes.Contains(raw, arcusDeltaChannelQuoted) {
		return a.handleDeltaRaw(raw, now, states)
	}

	env := arcusEnvelopePool.Get().(*arcusEnvelope)
	env.reset()
	env.Contents.Bids.captureFull = a.cfg.ArcusDeltaDepth
	env.Contents.Asks.captureFull = a.cfg.ArcusDeltaDepth
	defer func() {
		env.Contents.Bids.captureFull = false
		env.Contents.Asks.captureFull = false
		env.reset()
		arcusEnvelopePool.Put(env)
	}()

	if json.Unmarshal(raw, env) != nil {
		return nil
	}
	if !bytes.Equal(env.Type, arcusTypeSubscribed) && !bytes.Equal(env.Type, arcusTypeChannelData) {
		return nil
	}
	isL2 := bytes.Equal(env.Channel, arcusChannelBytes)
	if !isL2 && !bytes.Equal(env.Channel, arcusBBOChannelBytes) {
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
	st := states[symID]
	seq := env.Contents.GlobalSequenceID
	bboFresh := arcusFresh(st.bboSeq, st.bboTsUs, st.bboAllowEqual, seq, tsUs)
	depthFresh := isL2 && arcusFresh(st.depthSeq, st.depthTsUs, st.depthAllowEqual, seq, tsUs)
	if !bboFresh && !depthFresh && !a.cfg.ArcusDeltaDepth {
		return nil
	}
	if tsUs > now.Add(time.Second).UnixMicro() {
		return newArcusSymbolFault(symID, string(env.ID), false, "market %s: future book timestamp %d", string(env.ID), tsUs)
	}
	var receiptNs uint64
	if ns := now.UnixNano(); ns > 0 {
		receiptNs = uint64(ns)
	}
	if isL2 {
		return a.handleL2(env, symID, &st, states, seq, tsUs, receiptNs, bboFresh, depthFresh)
	}
	return a.handleBBO(env, symID, &st, states, seq, tsUs, receiptNs, bboFresh)
}

func (a *Arcus) handleBBO(env *arcusEnvelope, symID uint16, st *arcusSymbolState, states map[uint16]arcusSymbolState, seq uint64, tsUs int64, receiptNs uint64, bboFresh bool) error {
	bid := &env.Contents.BestBid
	ask := &env.Contents.BestAsk
	if !bid.present || !ask.present {
		if !bboFresh {
			return nil
		}
		if st.deltaBook != nil {
			st.deltaBook.inSync = false
		}
		// An authoritative empty side; advance both BBO and depth watermarks
		// alongside invalidateBook so later stale l2 snapshots cannot resurrect
		// either the previous quote or pre-invalidation depth.
		a.invalidateBook(symID)
		st.markBBO(seq, tsUs, false)
		st.markDepth(seq, tsUs, false)
		states[symID] = *st
		return nil
	}
	if !bid.valid {
		if !bboFresh {
			return nil
		}
		a.invalidateBook(symID)
		st.markBBO(seq, tsUs, false)
		st.markDepth(seq, tsUs, false)
		states[symID] = *st
		return newArcusSymbolFault(symID, string(env.ID), false, "market %s: malformed bbo bid", string(env.ID))
	}
	if !ask.valid {
		if !bboFresh {
			return nil
		}
		a.invalidateBook(symID)
		st.markBBO(seq, tsUs, false)
		st.markDepth(seq, tsUs, false)
		states[symID] = *st
		return newArcusSymbolFault(symID, string(env.ID), false, "market %s: malformed bbo ask", string(env.ID))
	}
	if bid.price >= ask.price {
		if !bboFresh {
			return nil
		}
		a.invalidateBook(symID)
		st.markBBO(seq, tsUs, false)
		st.markDepth(seq, tsUs, false)
		states[symID] = *st
		return newArcusSymbolFault(symID, string(env.ID), false, "market %s: crossed or empty top-of-book", string(env.ID))
	}
	a.verifyDeltaAgainstBBO(st, seq, bid.price, bid.size, ask.price, ask.size)
	if seq > 0 && seq >= st.lastBBOGSeq {
		st.lastBBOGSeq = seq
		st.lastBBOBidPx = bid.price
		st.lastBBOBidSz = bid.size
		st.lastBBOAskPx = ask.price
		st.lastBBOAskSz = ask.size
	}
	if !bboFresh {
		states[symID] = *st
		return nil
	}
	// If a transient crossed BBO invalidated SHM depth while deltaBook remained healthy,
	// republish depth BEFORE BBO so quiet books do not stay stuck without L2 depth.
	if !st.depthLive && st.deltaBook != nil && st.deltaBook.inSync && a.depthWriter != nil {
		dBids, dAsks := st.deltaBook.top5()
		a.depthWriter.WriteDepth(symID, ExchangeArcus, uint64(st.deltaBook.lastTsUs)*1_000, dBids, dAsks)
		a.depthWrites.Add(1)
		st.markDepth(st.deltaBook.lastGSeq, st.deltaBook.lastTsUs, true)
		st.depthMarketSeq = st.deltaBook.lastSeq
	}
	if a.matrix != nil {
		a.matrix.WriteBBOWithReceipt(ExchangeArcus, symID, uint64(tsUs)*1_000, receiptNs, bid.price, bid.size, ask.price, ask.size)
		a.bboWrites.Add(1)
	}
	st.markBBO(seq, tsUs, true)
	st.consecBadFrames = 0
	st.unsyncedSince = time.Time{}
	states[symID] = *st
	return nil
}

func (a *Arcus) handleL2(env *arcusEnvelope, symID uint16, st *arcusSymbolState, states map[uint16]arcusSymbolState, seq uint64, tsUs int64, receiptNs uint64, bboFresh, depthFresh bool) error {
	// A higher exchange-wide sequence cannot repair a backwards market
	// sequence. Reject the whole image before either SHM write or reset.
	market := env.Contents.LastSequenceID
	empty := env.Contents.Bids.rawLen == 0 || env.Contents.Asks.rawLen == 0
	if a.cfg.ArcusDeltaDepth {
		// OFFLINE images may omit the market sequence entirely.
		if st.deltaBook != nil && (!empty || market != 0) && st.deltaBook.older(market, seq, tsUs) {
			return nil
		}
		bboFresh = bboFresh || st.advanceL2BBO(market, seq, tsUs)
		depthFresh = depthFresh || st.advanceL2Depth(market, seq, tsUs)
	}
	if empty {
		// Only invalidate the views this snapshot is fresh for: a stale
		// snapshot must not clear a newer bbo.
		if bboFresh {
			a.invalidateBBO(symID)
			st.markBBO(seq, tsUs, false)
		}
		if depthFresh {
			if st.deltaBook != nil {
				st.deltaBook.inSync = false
			}
			a.invalidateDepth(symID)
			st.markDepth(seq, tsUs, false)
		}
		states[symID] = *st
		return nil
	}

	if !env.Contents.Bids.valid {
		if !bboFresh && !depthFresh {
			return nil
		}
		if st.deltaBook != nil {
			st.deltaBook.reset()
		}
		a.invalidateBook(symID)
		st.markBBO(seq, tsUs, false)
		st.markDepth(seq, tsUs, false)
		states[symID] = *st
		return newArcusSymbolFault(symID, string(env.ID), true, "market %s: malformed bid ladder", string(env.ID))
	}
	if !env.Contents.Asks.valid {
		if !bboFresh && !depthFresh {
			return nil
		}
		if st.deltaBook != nil {
			st.deltaBook.reset()
		}
		a.invalidateBook(symID)
		st.markBBO(seq, tsUs, false)
		st.markDepth(seq, tsUs, false)
		states[symID] = *st
		return newArcusSymbolFault(symID, string(env.ID), true, "market %s: malformed ask ladder", string(env.ID))
	}

	bids := env.Contents.Bids.levels
	asks := env.Contents.Asks.levels
	bidCount := env.Contents.Bids.count
	askCount := env.Contents.Asks.count
	if bidCount == 0 || askCount == 0 || bids[0].Price >= asks[0].Price {
		if !bboFresh && !depthFresh {
			return nil
		}
		if st.deltaBook != nil {
			st.deltaBook.reset()
		}
		a.invalidateBook(symID)
		st.markBBO(seq, tsUs, false)
		st.markDepth(seq, tsUs, false)
		states[symID] = *st
		return newArcusSymbolFault(symID, string(env.ID), true, "market %s: crossed or empty top-of-book", string(env.ID))
	}

	drifted, replayed := a.syncDeltaFromL2Snapshot(st, env.Contents.Bids.fullLevels, env.Contents.Asks.fullLevels, bids, asks, env.Contents.LastSequenceID, seq, tsUs)
	if a.cfg.ArcusDeltaDepth && st.deltaBook != nil && !st.deltaBook.inSync {
		// Buffered changes already disproved this seed or failed to bridge.
		a.withdrawDelta(symID, st)
		states[symID] = *st
		return nil
	}
	if replayed {
		// Pending buffered deltas were replayed on top of this snapshot: publish
		// the newer replayed state directly instead of emitting the older snapshot.
		return a.publishDeltaBook(symID, st, states, st.deltaBook.lastGSeq, st.deltaBook.lastTsUs, receiptNs)
	}

	tsNs := uint64(tsUs) * 1_000 // us -> ns
	// Publish Depth before BBO so a reader observing the new BBO seqlock sees matching depth.
	// Repair only the view whose watermark the image matches. A newer BBO
	// can already have arrived independently of a same-sequence depth repair.
	if depthFresh || (drifted && st.depthLive && market == st.depthMarketSeq && seq == st.depthSeq && tsUs >= st.depthTsUs) {
		if a.depthWriter != nil {
			a.depthWriter.WriteDepth(symID, ExchangeArcus, tsNs, bids, asks)
			a.depthWrites.Add(1)
		}
		st.markDepth(seq, tsUs, true)
		st.depthMarketSeq = market
	}
	if bboFresh || (drifted && st.bboLive && market == st.bboMarketSeq && seq == st.bboSeq && tsUs >= st.bboTsUs) {
		if a.matrix != nil {
			a.matrix.WriteBBOWithReceipt(ExchangeArcus, symID, tsNs, receiptNs, bids[0].Price, bids[0].Size, asks[0].Price, asks[0].Size)
			a.bboWrites.Add(1)
		}
		st.markBBO(seq, tsUs, true)
		st.bboMarketSeq = market
	}
	if st.bboLive || st.depthLive {
		st.consecBadFrames = 0
		st.unsyncedSince = time.Time{}
	}
	states[symID] = *st
	return nil
}
