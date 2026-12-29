package exchanges

import (
	"container/list"
	"context"
	"encoding/json"
	"fmt"
	"log"
	"math"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/AlephTX/aleph-tx/feeder/internal/wsutil"
	"github.com/AlephTX/aleph-tx/feeder/shm"
	"github.com/coder/websocket"
	"github.com/tidwall/gjson"
)

const orderDetailCapacity = 4096

type orderDetailEntry struct {
	orderID  uint64
	terminal bool
	elem     *list.Element
}

// orderDetailTracker enforces orderDetailCapacity by evicting terminal
// (filled/completed) orders first before ever touching live resting orders.
type orderDetailTracker struct {
	cap             int
	activeQueue     *list.List
	terminalQueue   *list.List
	entries         map[uint64]*orderDetailEntry
	activeEvictions atomic.Uint64
}

func newOrderDetailTracker(capacity int) *orderDetailTracker {
	return &orderDetailTracker{
		cap:           capacity,
		activeQueue:   list.New(),
		terminalQueue: list.New(),
		entries:       make(map[uint64]*orderDetailEntry, capacity),
	}
}

func (t *orderDetailTracker) Track(orderID uint64, terminal bool) (evicted uint64, ok bool, evictedActive bool) {
	if entry, exists := t.entries[orderID]; exists {
		if terminal && !entry.terminal {
			t.activeQueue.Remove(entry.elem)
			entry.elem = t.terminalQueue.PushBack(orderID)
			entry.terminal = true
		} else if !terminal && entry.terminal {
			t.terminalQueue.Remove(entry.elem)
			entry.elem = t.activeQueue.PushBack(orderID)
			entry.terminal = false
		}
		return 0, false, false
	}
	if t.cap > 0 && len(t.entries) >= t.cap {
		if front := t.terminalQueue.Front(); front != nil {
			evicted = front.Value.(uint64)
			t.terminalQueue.Remove(front)
			delete(t.entries, evicted)
			ok = true
		} else if front := t.activeQueue.Front(); front != nil {
			evicted = front.Value.(uint64)
			t.activeQueue.Remove(front)
			delete(t.entries, evicted)
			t.activeEvictions.Add(1)
			ok = true
			evictedActive = true
		}
	}
	var elem *list.Element
	if terminal {
		elem = t.terminalQueue.PushBack(orderID)
	} else {
		elem = t.activeQueue.PushBack(orderID)
	}
	t.entries[orderID] = &orderDetailEntry{orderID: orderID, terminal: terminal, elem: elem}
	return evicted, ok, evictedActive
}

func (t *orderDetailTracker) MarkTerminal(orderID uint64) {
	entry, exists := t.entries[orderID]
	if !exists || entry.terminal {
		return
	}
	t.activeQueue.Remove(entry.elem)
	entry.elem = t.terminalQueue.PushBack(orderID)
	entry.terminal = true
}

func (t *orderDetailTracker) Remove(orderID uint64) {
	entry, exists := t.entries[orderID]
	if !exists {
		return
	}
	if entry.terminal {
		t.terminalQueue.Remove(entry.elem)
	} else {
		t.activeQueue.Remove(entry.elem)
	}
	delete(t.entries, orderID)
}

// LighterPrivate connects to Lighter private WebSocket for order/trade events
type LighterPrivate struct {
	cfg               config.ExchangeConfig
	eventBuffer       privateEventSink
	auth              *LighterAuth
	mktMap            map[int]uint16          // market_index -> symbol_id
	accountStats      *LighterAccountStats    // For updating position
	statsWriter       *shm.AccountStatsWriter // Direct SHM write for instant position updates
	orderSizes        map[uint64]float64      // order_id -> remaining_base_amount
	orderDetails      map[uint64]orderDetail  // order_id -> full order details
	detailTracker     *orderDetailTracker     // terminal-first bounded eviction for orderDetails
	completedOrderIDs *tradeIDSet             // prevents terminal filled updates resurrecting orderSizes
	seenTradeIDs      *tradeIDSet             // bounded trade_id dedupe for duplicate WS payloads
}

// privateEventSink permits deterministic replay without mmap or credentials.
type privateEventSink interface {
	PushOrderCreatedV2(uint8, uint16, uint64, int64, int64, float64, float64, bool, uint64)
	PushOrderFilledV2(uint8, uint16, uint64, int64, int64, float64, float64, float64, float64, bool, uint64, uint64, uint8)
	PushOrderCanceledV2(uint8, uint16, uint64, int64, int64, float64, uint64)
	PushPrivateStreamLost()
}

// orderDetail tracks order metadata for V2 events
type orderDetail struct {
	clientOrderIndex int64
	orderIndex       int64
	price            float64
	initialSize      float64
	isAsk            bool
}

// NewLighterPrivate creates a new Lighter private stream client
func NewLighterPrivate(
	cfg config.ExchangeConfig,
	eventBuffer *shm.EventRingBufferV2,
	accountStats *LighterAccountStats,
	statsWriter *shm.AccountStatsWriter,
) (*LighterPrivate, error) {
	// Load authentication from .env.lighter
	auth, err := LoadLighterAuthFromEnv()
	if err != nil {
		return nil, fmt.Errorf("failed to load Lighter auth: %w", err)
	}

	mktMap := make(map[int]uint16)
	for localSym, exchIdxStr := range cfg.Symbols {
		if id, ok := SymbolNameToID[localSym]; ok {
			idx, err := strconv.Atoi(exchIdxStr)
			if err != nil || idx < 0 {
				return nil, fmt.Errorf("invalid Lighter market for %s: %q", localSym, exchIdxStr)
			}
			mktMap[idx] = id
		}
	}

	return &LighterPrivate{
		cfg:               cfg,
		eventBuffer:       eventBuffer,
		auth:              auth,
		mktMap:            mktMap,
		accountStats:      accountStats,
		statsWriter:       statsWriter,
		orderSizes:        make(map[uint64]float64),
		orderDetails:      make(map[uint64]orderDetail),
		detailTracker:     newOrderDetailTracker(orderDetailCapacity),
		completedOrderIDs: newTradeIDSet(tradeIDCapacity),
		seenTradeIDs:      newTradeIDSet(tradeIDCapacity),
	}, nil
}

// lighterAccountMarket is the account_market channel response
type lighterAccountMarket struct {
	Type     string          `json:"type"`
	Channel  string          `json:"channel"`
	Account  int             `json:"account"`
	Orders   []lighterOrder  `json:"orders"`
	Trades   []lighterTrade  `json:"trades"`
	Position json.RawMessage `json:"position"`
}

// lighterOrder matches the Order JSON from Lighter docs
type lighterOrder struct {
	OrderIndex          int64  `json:"order_index"`
	ClientOrderIndex    int64  `json:"client_order_index"`
	OrderID             string `json:"order_id"`
	MarketIndex         int    `json:"market_index"`
	InitialBaseAmount   string `json:"initial_base_amount"`
	Price               string `json:"price"`
	RemainingBaseAmount string `json:"remaining_base_amount"`
	FilledBaseAmount    string `json:"filled_base_amount"`
	FilledQuoteAmount   string `json:"filled_quote_amount"`
	IsAsk               bool   `json:"is_ask"`
	Status              string `json:"status"` // "open", "canceled", "filled"
	Timestamp           int64  `json:"timestamp"`
}

// lighterTrade matches the Trade JSON from Lighter docs
type lighterTrade struct {
	TradeID     int64  `json:"trade_id"`
	TxHash      string `json:"tx_hash"`
	Type        string `json:"type"`
	MarketID    int    `json:"market_id"`
	Size        string `json:"size"`
	Price       string `json:"price"`
	USDAmount   string `json:"usd_amount"`
	AskID       int64  `json:"ask_id"`
	BidID       int64  `json:"bid_id"`
	IsMakerAsk  bool   `json:"is_maker_ask"`
	BlockHeight int64  `json:"block_height"`
	Timestamp   int64  `json:"timestamp"`
	TakerFee    int    `json:"taker_fee,omitempty"`
	MakerFee    int    `json:"maker_fee,omitempty"`
}

// lighterFeeTick is lighter-go's txtypes.FeeTick: fee rates are parts per
// million of notional, so a valid rate lies within +-lighterFeeTick.
const lighterFeeTick = 1_000_000

func lighterFeePaid(ratePPM float64, fillPrice float64, fillSize float64) float64 {
	return ratePPM / lighterFeeTick * fillPrice * fillSize
}

// lighterFeeSource labels the rate behind feePaid without changing it:
// feePaid keeps reading the selected field with gjson Float (absent and null
// read as 0). Lighter omits zero or empty fields, so an absent or null rate
// is missing, never a known zero. Only an integer within +-lighterFeeTick is
// a rate; without a boolean is_maker_ask the selected role was a guess.
func lighterFeeSource(makerAsk, rate gjson.Result) uint8 {
	if makerAsk.Type != gjson.True && makerAsk.Type != gjson.False {
		return shm.FeeSourceRoleUnknown
	}
	switch rate.Type {
	case gjson.Null: // absent or JSON null
		return shm.FeeSourceMissing
	case gjson.Number:
		ppm, err := strconv.ParseInt(rate.Raw, 10, 64)
		switch {
		case err != nil || ppm < -lighterFeeTick || ppm > lighterFeeTick:
			return shm.FeeSourceInvalid
		case ppm == 0:
			return shm.FeeSourceExplicitZero
		default:
			return shm.FeeSourceRateDerived
		}
	default:
		return shm.FeeSourceInvalid
	}
}

func (lp *LighterPrivate) Run(ctx context.Context) error {
	return RunConnectionLoop(ctx, "lighter-private", lp.connect)
}

func (lp *LighterPrivate) connect(ctx context.Context) error {
	clear(lp.orderSizes)
	if lp.statsWriter != nil {
		lp.statsWriter.InvalidatePosition()
		defer lp.statsWriter.InvalidatePosition()
	}
	c, _, err := wsutil.Dial(ctx, lp.cfg.WSURL, nil)
	if err != nil {
		return fmt.Errorf("dial: %w", err)
	}
	defer c.CloseNow()
	c.SetReadLimit(1 << 20) // 1MB

	log.Printf("lighter-private: connected to %s", lp.cfg.WSURL)

	// Generate authentication token (valid for 10 minutes)
	authToken, err := lp.auth.CreateAuthToken()
	if err != nil {
		return fmt.Errorf("failed to create auth token: %w", err)
	}

	accountID := lp.auth.GetAccountIndex()

	log.Printf("lighter-private: authenticating with account_index=%d, api_key_index=%d",
		accountID, lp.auth.GetAPIKeyIndex())

	channels := make([]string, 0, len(lp.mktMap))
	for mktIdx := range lp.mktMap {
		channels = append(channels, fmt.Sprintf("account_market/%d/%d", mktIdx, accountID))
	}
	guard := newSubscriptionGuard(ctx, "account_market", channels, subscriptionTimeout)
	defer guard.cancel()
	// Subscribe to account_market for each configured market
	for mktIdx := range lp.mktMap {
		sub := fmt.Sprintf(
			`{"type":"subscribe","channel":"account_market/%d/%d","auth":"%s"}`,
			mktIdx,
			accountID,
			authToken,
		)
		if err := wsutil.Write(guard.ctx, c, websocket.MessageText, []byte(sub)); err != nil {
			return fmt.Errorf("subscribe account_market %d: %w", mktIdx, err)
		}
		log.Printf("lighter-private: subscribed to account_market/%d/%d", mktIdx, accountID)
	}

	stopKeepalive := wsutil.StartKeepalive(ctx, "lighter-private", c, 15*time.Second, nil)
	defer stopKeepalive()
	var refreshDone chan struct{}
	refreshCtx, stopRefresh := context.WithCancel(ctx)
	defer func() {
		stopRefresh()
		if refreshDone != nil {
			<-refreshDone
		}
		if guard.pending == 0 {
			lp.eventBuffer.PushPrivateStreamLost()
		}
	}()

	// Read loop with automatic pong responses
	for {
		msgType, data, err := c.Read(guard.readContext(ctx))
		if err != nil {
			return err
		}

		// Handle ping/pong automatically
		if msgType == websocket.MessageBinary || msgType == websocket.MessageText {
			// Zero-copy JSON parsing with gjson
			result := gjson.ParseBytes(data)
			if err := guard.observe(result); err != nil {
				return err
			}
			if result.Get("type").String() == "ping" {
				if err := wsutil.Write(ctx, c, websocket.MessageText, []byte(`{"type":"pong"}`)); err != nil {
					return fmt.Errorf("write app pong: %w", err)
				}
				continue
			}

			if !guard.acceptsData(result) {
				continue
			}
			if lp.statsWriter != nil && guard.pending == 0 && refreshDone == nil {
				refreshDone = make(chan struct{})
				go func() {
					defer close(refreshDone)
					lp.refreshPosition(refreshCtx)
				}()
			}
			// Process position data. Lighter sometimes sends `"position": null`
			// between real updates; that must not overwrite the last known
			// position with 0.
			positionData := result.Get("position")
			if positionData.Exists() {
				if positionData.Type == gjson.Null || positionData.Raw == "null" {
					log.Printf("lighter-private: position data is null, keeping last known position")
				} else {
					log.Printf("lighter-private: position data: %s", positionData.Raw)
					lp.processPositionFast(positionData)
				}
			}

			isSnapshot := result.Get("type").String() == "subscribed/account_market"
			// Process orders array
			ordersArray := result.Get("orders")
			if ordersArray.Exists() && ordersArray.IsArray() {
				log.Printf("lighter-private: received %d order event(s)", len(ordersArray.Array()))
				ordersArray.ForEach(func(key, value gjson.Result) bool {
					lp.processOrderWithMode(value, isSnapshot)
					return true // continue iteration
				})
			}

			// Process trades array
			tradesArray := result.Get("trades")
			if tradesArray.Exists() && tradesArray.IsArray() {
				log.Printf("lighter-private: received %d trade event(s)", len(tradesArray.Array()))
				tradesArray.ForEach(func(key, value gjson.Result) bool {
					if isSnapshot {
						if id := value.Get("trade_id").Int(); id > 0 {
							lp.seenTradeIDs.Add(uint64(id))
						}
						return true
					}
					lp.processTradeFast(value)
					return true // continue iteration
				})
			}
		}
		// websocket library handles ping/pong automatically
	}
}

func (lp *LighterPrivate) processPositionFast(positionData gjson.Result) {
	sign := positionData.Get("sign").Int()
	positionStr := positionData.Get("position").String()

	posSize, err := strconv.ParseFloat(positionStr, 64)
	if err != nil || posSize < 0 || math.IsNaN(posSize) || math.IsInf(posSize, 0) ||
		(sign != -1 && sign != 1 && !(sign == 0 && posSize == 0)) {
		log.Printf("lighter-private: invalid position update, retaining last known position")
		return
	}
	netPosition := float64(sign) * posSize

	symbol := positionData.Get("symbol").String()
	if symbol == "" {
		symbol = "BASE"
	}
	log.Printf("lighter-private: position updated: %.4f %s", netPosition, symbol)

	// Write position directly to SHM for instant Rust visibility
	if lp.statsWriter != nil {
		timestampNs := uint64(time.Now().UnixNano())
		lp.statsWriter.WritePosition(netPosition, timestampNs)
	}
}

func (lp *LighterPrivate) trackOrderDetail(orderID uint64, detail orderDetail, terminal bool) {
	if lp.detailTracker == nil {
		lp.detailTracker = newOrderDetailTracker(orderDetailCapacity)
	}
	if evicted, ok, evictedActive := lp.detailTracker.Track(orderID, terminal); ok && evicted != orderID {
		delete(lp.orderDetails, evicted)
		delete(lp.orderSizes, evicted)
		if evictedActive {
			log.Printf("lighter-private: WARNING evicted active order %d at detail capacity %d", evicted, lp.detailTracker.cap)
		}
	}
	lp.orderDetails[orderID] = detail
}

func (lp *LighterPrivate) processOrderFast(order gjson.Result) {
	lp.processOrderWithMode(order, false)
}

func (lp *LighterPrivate) processOrderWithMode(order gjson.Result, isSnapshot bool) {
	marketIndex := int(order.Get("market_index").Int())
	symID, ok := lp.mktMap[marketIndex]
	if !ok {
		return
	}

	orderID := uint64(order.Get("order_index").Int())
	clientOrderIndex := order.Get("client_order_index").Int()
	orderIndex := order.Get("order_index").Int()
	status := order.Get("status").String()
	price := order.Get("price").Float()
	initialSize := order.Get("initial_base_amount").Float()
	remainingSize := order.Get("remaining_base_amount").Float()
	isAsk := order.Get("is_ask").Bool()
	timestampNs := uint64(time.Now().UnixNano())
	if orderIndex <= 0 || math.IsNaN(remainingSize) || math.IsInf(remainingSize, 0) || remainingSize < 0 {
		return
	}
	if (status == "open" || status == "filled") && (initialSize <= 0 || price <= 0 ||
		math.IsNaN(initialSize) || math.IsInf(initialSize, 0) || math.IsNaN(price) || math.IsInf(price, 0)) {
		return
	}
	// The API includes canceled-expired/reduce-only/self-trade and other
	// terminal cancellation reasons, all with the same risk-release semantics.
	if strings.HasPrefix(status, "canceled-") {
		status = "canceled"
	}
	switch status {
	case "open":
		if detail, ok := lp.orderDetails[orderID]; ok {
			// On reconnect snapshots, trades in the same snapshot are skipped so
			// refreshing remaining size here safely reconciles post-disconnect state.
			if isSnapshot {
				if remainingSize > 0 {
					lp.orderSizes[orderID] = remainingSize
				} else {
					lp.orderSizes[orderID] = initialSize
				}
			}
			// Incremental update/account_market trade messages own remaining accounting.
			lp.orderDetails[orderID] = orderDetail{
				clientOrderIndex: detail.clientOrderIndex,
				orderIndex:       detail.orderIndex,
				price:            price,
				initialSize:      initialSize,
				isAsk:            isAsk,
			}
			return
		}
		log.Printf("lighter-private: order event: id=%d coi=%d status=%s market=%d",
			orderID, clientOrderIndex, status, marketIndex)
		// Order created — track remaining size + details for V2
		if remainingSize > 0 {
			lp.orderSizes[orderID] = remainingSize
		} else {
			lp.orderSizes[orderID] = initialSize
		}
		lp.trackOrderDetail(orderID, orderDetail{
			clientOrderIndex: clientOrderIndex,
			orderIndex:       orderIndex,
			price:            price,
			initialSize:      initialSize,
			isAsk:            isAsk,
		}, false)
		lp.eventBuffer.PushOrderCreatedV2(
			uint8(ExchangeLighter),
			symID,
			orderID,
			clientOrderIndex,
			orderIndex,
			price,
			initialSize,
			isAsk,
			timestampNs,
		)

	case "canceled", "canceled-post-only":
		log.Printf("lighter-private: order event: id=%d coi=%d status=%s market=%d",
			orderID, clientOrderIndex, status, marketIndex)
		// Order canceled — clean up tracking
		cancelRemaining := remainingSize
		if cancelRemaining == 0.0 {
			if prev, ok := lp.orderSizes[orderID]; ok {
				cancelRemaining = prev
			}
		}
		coi := clientOrderIndex
		oi := int64(orderIndex)
		if detail, ok := lp.orderDetails[orderID]; ok {
			coi = detail.clientOrderIndex
			oi = detail.orderIndex
		}
		delete(lp.orderSizes, orderID)
		delete(lp.orderDetails, orderID)
		if lp.detailTracker != nil {
			lp.detailTracker.Remove(orderID)
		}
		if lp.completedOrderIDs != nil {
			lp.completedOrderIDs.Add(orderID)
		}
		lp.eventBuffer.PushOrderCanceledV2(
			uint8(ExchangeLighter),
			symID,
			orderID,
			coi,
			oi,
			cancelRemaining,
			timestampNs,
		)

	case "filled":
		log.Printf("lighter-private: order event: id=%d coi=%d status=%s market=%d",
			orderID, clientOrderIndex, status, marketIndex)
		if lp.completedOrderIDs != nil && lp.completedOrderIDs.Contains(orderID) {
			delete(lp.orderSizes, orderID)
			if lp.detailTracker != nil {
				lp.detailTracker.MarkTerminal(orderID)
			}
			return
		}
		if isSnapshot {
			delete(lp.orderSizes, orderID)
			delete(lp.orderDetails, orderID)
			if lp.detailTracker != nil {
				lp.detailTracker.Remove(orderID)
			}
			if lp.completedOrderIDs != nil {
				lp.completedOrderIDs.Add(orderID)
			}
			return
		}
		// Some immediate fills arrive without a prior "open" event. Seed bounded
		// detail tracking from the filled order payload so a following trade event
		// can bind client_order_index, without resurrecting remaining size when zero.
		if _, ok := lp.orderDetails[orderID]; !ok {
			lp.trackOrderDetail(orderID, orderDetail{
				clientOrderIndex: clientOrderIndex,
				orderIndex:       orderIndex,
				price:            price,
				initialSize:      initialSize,
				isAsk:            isAsk,
			}, remainingSize == 0)
		} else if remainingSize == 0 && lp.detailTracker != nil {
			lp.detailTracker.MarkTerminal(orderID)
		}
		if _, ok := lp.orderSizes[orderID]; !ok && remainingSize > 0 {
			lp.orderSizes[orderID] = remainingSize
		}
	}
}

func (lp *LighterPrivate) processTradeFast(trade gjson.Result) {
	marketID := int(trade.Get("market_id").Int())
	symID, ok := lp.mktMap[marketID]
	if !ok {
		return
	}

	tradeID := trade.Get("trade_id").Int()
	if tradeID <= 0 {
		return
	}
	tradeIDu64 := uint64(tradeID)
	if lp.seenTradeIDs.Contains(tradeIDu64) {
		return
	}

	price := trade.Get("price").String()
	size := trade.Get("size").String()
	fillPrice, priceErr := strconv.ParseFloat(price, 64)
	fillSize, sizeErr := strconv.ParseFloat(size, 64)
	if priceErr != nil || sizeErr != nil || fillPrice <= 0 || fillSize <= 0 ||
		math.IsNaN(fillPrice) || math.IsInf(fillPrice, 0) || math.IsNaN(fillSize) || math.IsInf(fillSize, 0) {
		return // Invalid payload must not poison dedup for a corrected replay.
	}
	isMakerAsk := trade.Get("is_maker_ask").Bool()

	askID := uint64(trade.Get("ask_id").Int())
	bidID := uint64(trade.Get("bid_id").Int())
	askTracked := lp.isTrackedOrderID(askID)
	bidTracked := lp.isTrackedOrderID(bidID)

	// Private trade payloads include both sides. The reliable way to identify
	// our order is to see which order ID we are already tracking locally,
	// rather than inferring from maker_ask.
	var orderID uint64
	switch {
	case askTracked && !bidTracked:
		orderID = askID
	case bidTracked && !askTracked:
		orderID = bidID
	default:
		// Maker side does not identify our account. The official Trade model
		// includes account IDs, allowing immediate taker fills to bind safely.
		if lp.auth == nil {
			return
		}
		accountID := lp.auth.GetAccountIndex()
		askAccount, bidAccount := trade.Get("ask_account_id"), trade.Get("bid_account_id")
		askOurs := askAccount.Exists() && askAccount.Int() == accountID
		bidOurs := bidAccount.Exists() && bidAccount.Int() == accountID
		if askOurs == bidOurs {
			log.Printf("lighter-private: ambiguous trade %d, awaiting authoritative reconciliation", tradeID)
			return
		}
		if askOurs {
			orderID = askID
		} else {
			orderID = bidID
		}
	}

	log.Printf(
		"lighter-private: trade event: id=%d market=%d price=%s size=%s maker_ask=%v ask_id=%d bid_id=%d ask_tracked=%v bid_tracked=%v selected=%d",
		tradeID, marketID, price, size, isMakerAsk, askID, bidID, askTracked, bidTracked, orderID,
	)

	orderIsAsk := orderID == askID
	// Fees are selected by OUR maker/taker role, not merely by maker side.
	rateField := trade.Get("taker_fee")
	if orderIsAsk == isMakerAsk {
		rateField = trade.Get("maker_fee")
	}
	feeRate := rateField.Float()
	feeSource := lighterFeeSource(trade.Get("is_maker_ask"), rateField)
	feePaid := lighterFeePaid(feeRate, fillPrice, fillSize)
	if math.IsNaN(feePaid) || math.IsInf(feePaid, 0) {
		return
	}
	lp.seenTradeIDs.Add(tradeIDu64)

	// Calculate remaining size from order tracking
	remainingSize := 0.0
	if prev, ok := lp.orderSizes[orderID]; ok {
		remainingSize = prev - fillSize
		if remainingSize < 0 {
			remainingSize = 0
		}
		if remainingSize == 0 {
			delete(lp.orderSizes, orderID)
			if lp.detailTracker != nil {
				lp.detailTracker.MarkTerminal(orderID)
			}
			if lp.completedOrderIDs != nil {
				lp.completedOrderIDs.Add(orderID)
			}
		} else {
			lp.orderSizes[orderID] = remainingSize
		}
	}

	// Look up client_order_id and order_index from tracked details
	coi := trade.Get("bid_client_id").Int()
	if orderIsAsk {
		coi = trade.Get("ask_client_id").Int()
	}
	oi := int64(orderID)
	if detail, ok := lp.orderDetails[orderID]; ok {
		coi = detail.clientOrderIndex
		oi = detail.orderIndex
		orderIsAsk = detail.isAsk
	}

	timestampNs := uint64(time.Now().UnixNano())

	lp.eventBuffer.PushOrderFilledV2(
		uint8(ExchangeLighter),
		symID,
		orderID,
		coi,
		oi,
		fillPrice,
		fillSize,
		remainingSize,
		feePaid,
		orderIsAsk,
		timestampNs,
		tradeIDu64,
		feeSource,
	)
}

func (lp *LighterPrivate) isTrackedOrderID(orderID uint64) bool {
	if orderID == 0 {
		return false
	}
	if _, ok := lp.orderDetails[orderID]; ok {
		return true
	}
	_, ok := lp.orderSizes[orderID]
	return ok
}

// GetAccountIndex returns the account index for testing
func (lp *LighterPrivate) GetAccountIndex() int64 {
	return lp.auth.GetAccountIndex()
}

// GetAPIKeyIndex returns the API key index for testing
func (lp *LighterPrivate) GetAPIKeyIndex() uint8 {
	return lp.auth.GetAPIKeyIndex()
}

// Start is an alias for Run for consistency
func (lp *LighterPrivate) Start(ctx context.Context) error {
	return lp.Run(ctx)
}
