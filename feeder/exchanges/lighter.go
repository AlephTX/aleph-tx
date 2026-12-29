package exchanges

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"log"
	"math"
	"strconv"
	"sync/atomic"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/AlephTX/aleph-tx/feeder/internal/metrics"
	"github.com/AlephTX/aleph-tx/feeder/internal/wsutil"
	"github.com/AlephTX/aleph-tx/feeder/shm"
	"github.com/coder/websocket"
)

// Lighter connects to a Lighter (Core or Robinhood Chain) orderbook WebSocket.
type Lighter struct {
	exchangeID  uint8
	loopName    string
	cfg         config.ExchangeConfig
	matrix      *shm.Matrix
	depthWriter *shm.DepthWriter
	mktMap      map[int]uint16
	framesCount atomic.Uint64
	bboWrites   atomic.Uint64
	depthWrites atomic.Uint64
	reconnects  atomic.Uint64
	lastFrameNs atomic.Int64
}

func (l *Lighter) MetricsSnapshot() metrics.VenueSnapshot {
	return metrics.VenueSnapshot{
		Venue:       l.loopName,
		Frames:      l.framesCount.Load(),
		Reconnects:  l.reconnects.Load(),
		BboWrites:   l.bboWrites.Load(),
		DepthWrites: l.depthWrites.Load(),
	}
}

func (l *Lighter) LastActivityUnixNano() int64 { return l.lastFrameNs.Load() }

func NewLighter(cfg config.ExchangeConfig, matrix *shm.Matrix, depthWriter *shm.DepthWriter) *Lighter {
	return NewLighterWithID(ExchangeLighter, "lighter-public", cfg, matrix, depthWriter)
}

func NewLighterWithID(exchangeID uint8, loopName string, cfg config.ExchangeConfig, matrix *shm.Matrix, depthWriter *shm.DepthWriter) *Lighter {
	mktMap := make(map[int]uint16)
	for localSym, exchIdxStr := range cfg.AllPublicSymbols() {
		log.Printf("%s: mapping symbol %s (exchIdx=%s)", loopName, localSym, exchIdxStr)
		if id, ok := SymbolNameToID[localSym]; ok {
			idx, err := strconv.Atoi(exchIdxStr)
			if err != nil || idx < 0 {
				log.Printf("%s: invalid market mapping for %s: %q", loopName, localSym, exchIdxStr)
				continue
			}
			mktMap[idx] = id
			log.Printf("%s: mapped market %d -> symbol %d (%s)", loopName, idx, id, localSym)
		} else {
			log.Printf("%s: WARNING: symbol %s not found in SymbolNameToID", loopName, localSym)
		}
	}
	log.Printf("%s: initialized with %d markets: %v", loopName, len(mktMap), mktMap)

	return &Lighter{
		exchangeID:  exchangeID,
		loopName:    loopName,
		cfg:         cfg,
		matrix:      matrix,
		depthWriter: depthWriter,
		mktMap:      mktMap,
	}
}

var (
	lighterTypePing                = []byte("ping")
	lighterTypeSubscribedOrderBook = []byte("subscribed/order_book")
	lighterTypeUpdateOrderBook     = []byte("update/order_book")
	lighterNullBytes               = []byte("null")
	lighterPongPayload             = []byte(`{"type":"pong"}`)
	lighterKeyPrice                = []byte("price")
	lighterKeySize                 = []byte("size")
)

// lighterFrameScratch holds reusable per-connection buffers for zero-alloc
// steady-state orderbook parsing and application.
type lighterFrameScratch struct {
	bids           []shm.PriceLevel
	asks           []shm.PriceLevel
	scratchType    []byte
	scratchChannel []byte
	scratchCode    []byte
	scratchKey     []byte
	scratchVal     []byte
	scratchPrice   []byte
	scratchSize    []byte
	parsed         lighterParsedBook
}

func newLighterFrameScratch() lighterFrameScratch {
	return lighterFrameScratch{
		bids:           make([]shm.PriceLevel, 0, 256),
		asks:           make([]shm.PriceLevel, 0, 256),
		scratchType:    make([]byte, 0, 32),
		scratchChannel: make([]byte, 0, 32),
		scratchCode:    make([]byte, 0, 16),
		scratchKey:     make([]byte, 0, 32),
		scratchVal:     make([]byte, 0, 64),
		scratchPrice:   make([]byte, 0, 32),
		scratchSize:    make([]byte, 0, 32),
	}
}

func (s *lighterFrameScratch) resetFrame() {
	s.bids = s.bids[:0]
	s.asks = s.asks[:0]
	s.scratchType = s.scratchType[:0]
	s.scratchChannel = s.scratchChannel[:0]
	s.scratchCode = s.scratchCode[:0]
	s.scratchKey = s.scratchKey[:0]
	s.scratchVal = s.scratchVal[:0]
	s.scratchPrice = s.scratchPrice[:0]
	s.scratchSize = s.scratchSize[:0]
	s.parsed = lighterParsedBook{}
}

func (l *Lighter) Run(ctx context.Context) error {
	l.invalidateAll()
	// Only run public orderbook stream
	// Private events are handled by LighterPrivate in lighter_private.go
	first := true
	return RunConnectionLoop(ctx, l.loopName, func(ctx context.Context) error {
		if !first {
			l.reconnects.Add(1)
		}
		first = false
		return l.connectPublic(ctx)
	})
}

func (l *Lighter) invalidateBook(symbolID uint16) {
	if l.matrix != nil {
		l.matrix.InvalidateBBO(l.exchangeID, symbolID)
	}
	if l.depthWriter != nil {
		l.depthWriter.InvalidateDepth(symbolID, l.exchangeID)
	}
}

type lighterMarketRecoveryError struct {
	mktIdx int
	symID  uint16
	cause  error
}

func (e *lighterMarketRecoveryError) Error() string {
	return fmt.Sprintf("market %d: %v", e.mktIdx, e.cause)
}

func (e *lighterMarketRecoveryError) Unwrap() error {
	return e.cause
}

func (l *Lighter) invalidateAll() {
	for _, symbolID := range l.mktMap {
		l.invalidateBook(symbolID)
	}
}

func (l *Lighter) invalidateActiveBooks(books map[int]*lighterBook) {
	for mktIdx, book := range books {
		if book != nil && book.initialized {
			if symbolID, ok := l.mktMap[mktIdx]; ok {
				l.invalidateBook(symbolID)
			}
		}
	}
}

const lighterRecoveryTimeout = 10 * time.Second

func earliestBookRecoveryDeadline(books map[int]*lighterBook) (time.Time, bool) {
	var earliest time.Time
	for _, book := range books {
		if book == nil || book.recoveringUntil.IsZero() {
			continue
		}
		if earliest.IsZero() || book.recoveringUntil.Before(earliest) {
			earliest = book.recoveringUntil
		}
	}
	return earliest, !earliest.IsZero()
}

func (l *Lighter) connectPublic(ctx context.Context) error {
	c, _, err := wsutil.Dial(ctx, l.cfg.WSURL, nil)
	if err != nil {
		return fmt.Errorf("dial: %w", err)
	}
	defer c.CloseNow()
	c.SetReadLimit(1 << 20) // 1MB — initial snapshot is large

	log.Printf("%s: connected to %s", l.loopName, l.cfg.WSURL)

	mktIndices := make([]int, 0, len(l.mktMap))
	channels := make([]string, 0, len(l.mktMap))
	for mktIdx := range l.mktMap {
		mktIndices = append(mktIndices, mktIdx)
		channels = append(channels, fmt.Sprintf("order_book/%d", mktIdx))
	}
	connCtx, cancelConn := context.WithCancel(ctx)
	defer cancelConn()

	guard := newSubscriptionGuard(connCtx, "order_book", channels, subscriptionTimeout)
	defer guard.cancel()

	// Enqueue initial subscriptions in deterministic sorted order and pace them
	// on a dedicated writer goroutine so inbound pings, errors, and early
	// snapshots are processed concurrently without blocking reads.
	subQueue := newLighterSubQueue(lighterSubMaxInterval)
	subQueue.EnqueueInitial(mktIndices, time.Now().Add(subscriptionTimeout))
	writerDone := make(chan struct{})
	go func() {
		defer close(writerDone)
		if writeErr := subQueue.Run(connCtx, func(wctx context.Context, payload []byte) error {
			return wsutil.Write(wctx, c, websocket.MessageText, payload)
		}); writeErr != nil && connCtx.Err() == nil {
			cancelConn()
		}
	}()
	defer func() {
		cancelConn()
		<-writerDone
	}()

	// Reconnection always starts from a fresh snapshot. Never reuse a book
	// across a disconnect, during which arbitrary deltas may have been lost.
	books := make(map[int]*lighterBook, len(l.mktMap))
	for mktIdx := range l.mktMap {
		books[mktIdx] = &lighterBook{}
	}
	defer l.invalidateActiveBooks(books)
	stopKeepalive := wsutil.StartKeepalive(connCtx, l.loopName, c, 15*time.Second, nil)
	defer stopKeepalive()

	var frameBuf bytes.Buffer
	frameBuf.Grow(16 * 1024)
	scratch := newLighterFrameScratch()

	for {
		readCtx := guard.readContext(connCtx)
		var cancelRead context.CancelFunc
		if deadline, ok := earliestBookRecoveryDeadline(books); ok {
			readCtx, cancelRead = context.WithDeadline(readCtx, deadline)
		}
		msgType, r, err := c.Reader(readCtx)
		if err != nil {
			if cancelRead != nil {
				cancelRead()
			}
			if wErr := subQueue.Err(); wErr != nil {
				return wErr
			}
			return err
		}
		if msgType != websocket.MessageText && msgType != websocket.MessageBinary {
			_, readErr := io.Copy(io.Discard, r)
			if cancelRead != nil {
				cancelRead()
			}
			if readErr != nil {
				return readErr
			}
			continue
		}
		frameBuf.Reset()
		_, readErr := frameBuf.ReadFrom(r)
		if cancelRead != nil {
			cancelRead()
		}
		if readErr != nil {
			return readErr
		}
		receivedAt := time.Now()
		sendPong, err := l.processOrderBookFrameAt(frameBuf.Bytes(), receivedAt, guard, books, &scratch)
		if err != nil {
			var recErr *lighterMarketRecoveryError
			if errors.As(err, &recErr) {
				log.Printf("%s: per-market recovery for market %d (sym=%d): %v",
					l.loopName, recErr.mktIdx, recErr.symID, recErr.cause)
				l.invalidateBook(recErr.symID)
				recoveryDeadline := receivedAt.Add(lighterRecoveryTimeout)
				books[recErr.mktIdx] = &lighterBook{recoveringUntil: recoveryDeadline}
				subQueue.EnqueueResubscribe(recErr.mktIdx, recoveryDeadline)
				continue
			}
			return err
		}
		if sendPong {
			subQueue.EnqueuePriority(lighterPongPayload)
		}
	}
}

func (l *Lighter) processOrderBookFrame(
	data []byte,
	nowMs int64,
	guard *subscriptionGuard,
	books map[int]*lighterBook,
	scratch *lighterFrameScratch,
) (sendPong bool, err error) {
	return l.processOrderBookFrameAt(data, time.UnixMilli(nowMs), guard, books, scratch)
}

func (l *Lighter) processOrderBookFrameAt(
	data []byte,
	receivedAt time.Time,
	guard *subscriptionGuard,
	books map[int]*lighterBook,
	scratch *lighterFrameScratch,
) (sendPong bool, err error) {
	nowMs := receivedAt.UnixMilli()
	var receiptNs uint64
	if ns := receivedAt.UnixNano(); ns > 0 {
		receiptNs = uint64(ns)
	}
	if scratch == nil {
		tmp := newLighterFrameScratch()
		scratch = &tmp
	}
	scratch.resetFrame()

	msgType, channel, errCode, orderBookRaw, hasNonNullErr, tsMs, ok := scanLighterOrderBookEnvelope(data, scratch)
	if !ok {
		return false, nil
	}
	if guard != nil {
		if err := guard.observeFields(msgType, channel, hasNonNullErr, errCode); err != nil {
			return false, err
		}
	}

	if bytes.Equal(msgType, lighterTypePing) {
		return true, nil
	}

	isSnapshot := bytes.Equal(msgType, lighterTypeSubscribedOrderBook)
	isUpdate := bytes.Equal(msgType, lighterTypeUpdateOrderBook)
	if !isSnapshot && !isUpdate {
		return false, nil
	}

	mktIdx := parseLighterMarketIndexBytes(channel)
	symID, ok := l.mktMap[mktIdx]
	if !ok {
		return false, nil
	}
	book := books[mktIdx]
	if book == nil {
		book = &lighterBook{}
		books[mktIdx] = book
	}
	if !isSnapshot && !book.initialized {
		if !book.recoveringUntil.IsZero() {
			if receivedAt.Before(book.recoveringUntil) {
				return false, nil
			}
			l.invalidateBook(symID)
			return false, fmt.Errorf("market %d recovery snapshot timed out", mktIdx)
		}
		l.invalidateBook(symID)
		return false, &lighterMarketRecoveryError{mktIdx: mktIdx, symID: symID, cause: errBookDeltaBeforeSnap}
	}
	if err := parseLighterBookJSON(orderBookRaw, scratch); err != nil {
		l.invalidateBook(symID)
		return false, &lighterMarketRecoveryError{mktIdx: mktIdx, symID: symID, cause: err}
	}
	changed, err := book.applyParsed(&scratch.parsed, isSnapshot)
	if err != nil {
		// Resubscribe this market instead of dropping healthy markets or quoting a corrupted book.
		l.invalidateBook(symID)
		return false, &lighterMarketRecoveryError{mktIdx: mktIdx, symID: symID, cause: err}
	}
	if isSnapshot {
		book.recoveringUntil = time.Time{}
	}
	if !changed {
		return false, nil
	}
	bids, asks := book.depth()
	if bids[0].Size == 0 || asks[0].Size == 0 {
		l.invalidateBook(symID)
		return false, nil
	}
	if tsMs <= 0 && book.hasLastUpdatedAt {
		tsMs = book.lastUpdatedAt / 1000
	}
	if tsMs <= 0 {
		l.invalidateBook(symID)
		return false, &lighterMarketRecoveryError{
			mktIdx: mktIdx,
			symID:  symID,
			cause:  errors.New("missing exchange book timestamp"),
		}
	}
	if tsMs > nowMs+1000 {
		l.invalidateBook(symID)
		return false, &lighterMarketRecoveryError{
			mktIdx: mktIdx,
			symID:  symID,
			cause:  errors.New("future book timestamp"),
		}
	}
	tsNs := uint64(tsMs) * 1_000_000
	l.framesCount.Add(1)
	if receiptNs > 0 {
		l.lastFrameNs.Store(int64(receiptNs))
	}
	// Publish Depth BEFORE BBO so any SHM reader observing the updated BBO
	// seqlock immediately sees the matching 5-level depth snapshot.
	if l.depthWriter != nil {
		l.depthWriter.WriteDepth(symID, l.exchangeID, tsNs, bids, asks)
		l.depthWrites.Add(1)
	}
	if l.matrix != nil {
		l.matrix.WriteBBOWithReceipt(l.exchangeID, symID, tsNs, receiptNs,
			bids[0].Price, bids[0].Size, asks[0].Price, asks[0].Size)
		l.bboWrites.Add(1)
	}
	return false, nil
}

func scanLighterOrderBookEnvelope(b []byte, scratch *lighterFrameScratch) (
	msgType, channel, errCode, orderBookRaw []byte,
	hasNonNullErr bool,
	tsMs int64,
	ok bool,
) {
	i := skipJSONSpace(b, 0)
	if i >= len(b) || b[i] != '{' {
		return nil, nil, nil, nil, false, 0, false
	}
	i = skipJSONSpace(b, i+1)
	if i < len(b) && b[i] == '}' {
		return nil, nil, nil, nil, false, 0, skipJSONSpace(b, i+1) == len(b)
	}
	for i < len(b) {
		key, next, okK, wrongK := parseJSONStringOrNull(b, i, &scratch.scratchKey)
		if !okK || wrongK || key == nil {
			return nil, nil, nil, nil, false, 0, false
		}
		i = skipJSONSpace(b, next)
		if i >= len(b) || b[i] != ':' {
			return nil, nil, nil, nil, false, 0, false
		}
		i = skipJSONSpace(b, i+1)
		switch string(key) {
		case "type":
			val, nextV, okV, wrongV := parseJSONStringOrNull(b, i, &scratch.scratchType)
			if okV && !wrongV {
				msgType = val
				i = nextV
			} else {
				nextV, okSkip := skipJSONValue(b, i)
				if !okSkip {
					return nil, nil, nil, nil, false, 0, false
				}
				msgType = nil
				i = nextV
			}
		case "channel":
			val, nextV, okV, wrongV := parseJSONStringOrNull(b, i, &scratch.scratchChannel)
			if okV && !wrongV {
				channel = val
				i = nextV
			} else {
				nextV, okSkip := skipJSONValue(b, i)
				if !okSkip {
					return nil, nil, nil, nil, false, 0, false
				}
				channel = nil
				i = nextV
			}
		case "error":
			valStart := skipJSONSpace(b, i)
			nextV, okV := skipJSONValue(b, valStart)
			if !okV {
				return nil, nil, nil, nil, false, 0, false
			}
			if !bytes.Equal(b[valStart:nextV], lighterNullBytes) {
				hasNonNullErr = true
			}
			i = nextV
		case "code":
			valStart := skipJSONSpace(b, i)
			if valStart < len(b) && b[valStart] == '"' {
				val, nextV, okV, wrongV := parseJSONStringOrNull(b, valStart, &scratch.scratchCode)
				if !okV || wrongV {
					return nil, nil, nil, nil, false, 0, false
				}
				errCode = val
				i = nextV
			} else {
				nextV, okV := skipJSONValue(b, valStart)
				if !okV {
					return nil, nil, nil, nil, false, 0, false
				}
				rawTok := b[valStart:nextV]
				if !bytes.Equal(rawTok, lighterNullBytes) {
					errCode = rawTok
				} else {
					errCode = nil
				}
				i = nextV
			}
		case "timestamp":
			val, _, _, nextV, okSyntax := parseLighterInt64Field(b, i, &scratch.scratchVal)
			if !okSyntax {
				return nil, nil, nil, nil, false, 0, false
			}
			tsMs = val
			i = nextV
		case "order_book":
			valStart := skipJSONSpace(b, i)
			nextV, okV := skipJSONValue(b, valStart)
			if !okV {
				return nil, nil, nil, nil, false, 0, false
			}
			orderBookRaw = b[valStart:nextV]
			i = nextV
		default:
			nextV, okV := skipJSONValue(b, i)
			if !okV {
				return nil, nil, nil, nil, false, 0, false
			}
			i = nextV
		}
		i = skipJSONSpace(b, i)
		if i < len(b) && b[i] == ',' {
			i = skipJSONSpace(b, i+1)
			continue
		}
		if i < len(b) && b[i] == '}' {
			if skipJSONSpace(b, i+1) != len(b) {
				return nil, nil, nil, nil, false, 0, false
			}
			return msgType, channel, errCode, orderBookRaw, hasNonNullErr, tsMs, true
		}
		return nil, nil, nil, nil, false, 0, false
	}
	return nil, nil, nil, nil, false, 0, false
}

func parseLighterInt64Field(b []byte, i int, scratch *[]byte) (val int64, rawTok []byte, okInt bool, next int, okSyntax bool) {
	i = skipJSONSpace(b, i)
	if i >= len(b) {
		return 0, nil, false, i, false
	}
	if b[i] == '"' {
		str, nextV, okV, wrongV := parseJSONStringOrNull(b, i, scratch)
		if !okV || wrongV {
			return 0, nil, false, i, false
		}
		v, err := strconv.ParseInt(unsafeString(str), 10, 64)
		if err == nil {
			return v, b[i:nextV], true, nextV, true
		}
		if isValidJSONNumberSyntax(str) {
			f, ferr := parseFloatBytes(str)
			if ferr == nil && !math.IsNaN(f) && !math.IsInf(f, 0) {
				return int64(f), b[i:nextV], true, nextV, true
			}
		}
		return 0, b[i:nextV], false, nextV, true
	}
	if b[i] == '-' || (b[i] >= '0' && b[i] <= '9') {
		start := i
		for i < len(b) && !isJSONSpace(b[i]) && b[i] != ',' && b[i] != '}' && b[i] != ']' {
			i++
		}
		tok := b[start:i]
		v, err := strconv.ParseInt(unsafeString(tok), 10, 64)
		if err == nil {
			return v, tok, true, i, true
		}
		if !isValidJSONNumberSyntax(tok) {
			return 0, tok, false, i, false
		}
		f, ferr := parseFloatBytes(tok)
		if ferr == nil && !math.IsNaN(f) && !math.IsInf(f, 0) {
			return int64(f), tok, true, i, true
		}
		return 0, tok, false, i, false
	}
	start := i
	nextV, okV := skipJSONValue(b, i)
	if !okV {
		return 0, nil, false, i, false
	}
	return 0, b[start:nextV], false, nextV, true
}

func parseLighterNumOrStringBytes(b []byte, i int, scratch *[]byte) ([]byte, int, bool) {
	i = skipJSONSpace(b, i)
	if i >= len(b) {
		return nil, i, false
	}
	if b[i] == '"' {
		val, next, ok, wrong := parseJSONStringOrNull(b, i, scratch)
		if !ok || wrong {
			return nil, i, false
		}
		return val, next, true
	}
	if isJSONTokenNull(b, i) {
		return nil, i + 4, true
	}
	if b[i] == '-' || (b[i] >= '0' && b[i] <= '9') {
		start := i
		for i < len(b) && !isJSONSpace(b[i]) && b[i] != ',' && b[i] != '}' && b[i] != ']' {
			i++
		}
		return b[start:i], i, i > start
	}
	return nil, i, false
}

func parseLighterBookSide(b []byte, i int, out *[]shm.PriceLevel, scratchK, scratchPx, scratchSz *[]byte) (int, error) {
	i = skipJSONSpace(b, i)
	if i >= len(b) || b[i] != '[' {
		return i, errBookSideNotArray
	}
	i = skipJSONSpace(b, i+1)
	if i < len(b) && b[i] == ']' {
		return i + 1, nil
	}
	for i < len(b) {
		i = skipJSONSpace(b, i)
		if i >= len(b) || b[i] != '{' {
			return i, errInvalidBookPrice
		}
		i = skipJSONSpace(b, i+1)
		if i < len(b) && b[i] == '}' {
			return i, errInvalidBookPrice
		}
		var priceBytes, sizeBytes []byte
		for i < len(b) {
			key, next, okK, wrongK := parseJSONStringOrNull(b, i, scratchK)
			if !okK || wrongK || key == nil {
				return i, errJSONWrongType
			}
			i = skipJSONSpace(b, next)
			if i >= len(b) || b[i] != ':' {
				return i, errJSONWrongType
			}
			i = skipJSONSpace(b, i+1)
			if bytes.Equal(key, lighterKeyPrice) {
				var okV bool
				priceBytes, i, okV = parseLighterNumOrStringBytes(b, i, scratchPx)
				if !okV {
					return i, errInvalidBookPrice
				}
			} else if bytes.Equal(key, lighterKeySize) {
				var okV bool
				sizeBytes, i, okV = parseLighterNumOrStringBytes(b, i, scratchSz)
				if !okV {
					return i, errInvalidBookSize
				}
			} else {
				nextV, okV := skipJSONValue(b, i)
				if !okV {
					return i, errJSONWrongType
				}
				i = nextV
			}
			i = skipJSONSpace(b, i)
			if i < len(b) && b[i] == ',' {
				i = skipJSONSpace(b, i+1)
				continue
			}
			if i < len(b) && b[i] == '}' {
				i++
				break
			}
			return i, errJSONWrongType
		}

		lvl, err := validBookLevelBytes(priceBytes, sizeBytes)
		if err != nil {
			return i, err
		}
		*out = append(*out, lvl)

		i = skipJSONSpace(b, i)
		if i < len(b) && b[i] == ',' {
			i = skipJSONSpace(b, i+1)
			continue
		}
		if i < len(b) && b[i] == ']' {
			return i + 1, nil
		}
		return i, errJSONWrongType
	}
	return i, errJSONWrongType
}

func parseLighterBookJSON(b []byte, scratch *lighterFrameScratch) error {
	if len(b) == 0 {
		return errBookSideNotArray
	}
	i := skipJSONSpace(b, 0)
	if i >= len(b) || b[i] != '{' {
		return errBookSideNotArray
	}
	i = skipJSONSpace(b, i+1)
	if i < len(b) && b[i] == '}' {
		if skipJSONSpace(b, i+1) != len(b) {
			return errJSONWrongType
		}
		return errBookSideNotArray
	}
	scratch.bids = scratch.bids[:0]
	scratch.asks = scratch.asks[:0]
	scratch.parsed = lighterParsedBook{}
	for i < len(b) {
		key, next, okK, wrongK := parseJSONStringOrNull(b, i, &scratch.scratchKey)
		if !okK || wrongK || key == nil {
			return errJSONWrongType
		}
		i = skipJSONSpace(b, next)
		if i >= len(b) || b[i] != ':' {
			return errJSONWrongType
		}
		i = skipJSONSpace(b, i+1)
		switch string(key) {
		case "nonce":
			val, rawTok, _, nextV, okSyntax := parseLighterInt64Field(b, i, &scratch.scratchVal)
			if !okSyntax {
				return errJSONWrongType
			}
			scratch.parsed.meta.hasNonce = true
			scratch.parsed.meta.nonce = val
			scratch.parsed.meta.nonceRaw = rawTok
			i = nextV
		case "begin_nonce":
			val, rawTok, _, nextV, okSyntax := parseLighterInt64Field(b, i, &scratch.scratchVal)
			if !okSyntax {
				return errJSONWrongType
			}
			scratch.parsed.meta.hasBeginNonce = true
			scratch.parsed.meta.beginNonce = val
			scratch.parsed.meta.beginNonceRaw = rawTok
			i = nextV
		case "last_updated_at":
			val, _, _, nextV, okSyntax := parseLighterInt64Field(b, i, &scratch.scratchVal)
			if !okSyntax {
				return errJSONWrongType
			}
			scratch.parsed.meta.hasLastUpdatedAt = true
			scratch.parsed.meta.lastUpdatedAt = val
			i = nextV
		case "offset":
			val, _, _, nextV, okSyntax := parseLighterInt64Field(b, i, &scratch.scratchVal)
			if !okSyntax {
				return errJSONWrongType
			}
			scratch.parsed.meta.hasOffset = true
			scratch.parsed.meta.offset = val
			i = nextV
		case "bids":
			nextV, err := parseLighterBookSide(b, i, &scratch.bids, &scratch.scratchKey, &scratch.scratchPrice, &scratch.scratchSize)
			if err != nil {
				return err
			}
			scratch.parsed.hasBids = true
			i = nextV
		case "asks":
			nextV, err := parseLighterBookSide(b, i, &scratch.asks, &scratch.scratchKey, &scratch.scratchPrice, &scratch.scratchSize)
			if err != nil {
				return err
			}
			scratch.parsed.hasAsks = true
			i = nextV
		default:
			nextV, okV := skipJSONValue(b, i)
			if !okV {
				return errJSONWrongType
			}
			i = nextV
		}
		i = skipJSONSpace(b, i)
		if i < len(b) && b[i] == ',' {
			i = skipJSONSpace(b, i+1)
			continue
		}
		if i < len(b) && b[i] == '}' {
			if skipJSONSpace(b, i+1) != len(b) {
				return errJSONWrongType
			}
			scratch.parsed.bids = scratch.bids
			scratch.parsed.asks = scratch.asks
			if !scratch.parsed.hasBids || !scratch.parsed.hasAsks {
				return errBookSideNotArray
			}
			return nil
		}
		return errJSONWrongType
	}
	return errJSONWrongType
}

func parseLighterMarketIndexBytes(channel []byte) int {
	for i := len(channel) - 1; i >= 0; i-- {
		if channel[i] == ':' || channel[i] == '/' {
			n, err := strconv.Atoi(unsafeString(channel[i+1:]))
			if err != nil || n < 0 {
				return -1
			}
			return n
		}
	}
	return -1
}
