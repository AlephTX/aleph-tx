package config

import (
	"fmt"
	"os"
	"strconv"
	"strings"

	"github.com/pelletier/go-toml/v2"
)

// Config represents the unified configuration structure
// Feeder reads only the feeder-specific fields from each exchange section
type Config struct {
	// Symbols maps tickers (BTC, ETH, NVDA, ...) to global SHM symbol IDs.
	// When empty, DefaultSymbols applies. Rust reads the same table.
	Symbols          map[string]uint16 `toml:"symbols"`
	Lighter          ExchangeSection   `toml:"lighter"`
	LighterRobinhood ExchangeSection   `toml:"lighter_robinhood"`
	EdgeX            ExchangeSection   `toml:"edgex"`
	Backpack         ExchangeSection   `toml:"backpack"`
	Hyperliquid      ExchangeSection   `toml:"hyperliquid"`
	Entropy          ExchangeSection   `toml:"entropy"`
	TradeXYZ         ExchangeSection   `toml:"tradexyz"`
	Arcus            ExchangeSection   `toml:"arcus"`
	Binance          ExchangeSection   `toml:"binance"`
}

// ExchangeSection contains both feeder and strategy config
// Feeder only uses the feeder_* fields
type ExchangeSection struct {
	// Feeder settings
	FeederEnabled       bool              `toml:"feeder_enabled"`
	FeederWSURL         string            `toml:"feeder_ws_url"`
	FeederRESTURL       string            `toml:"feeder_rest_url"`
	FeederSymbols       map[string]string `toml:"feeder_symbols"`
	FeederPublicSymbols map[string]string `toml:"feeder_public_symbols"`
	FeederFastBook      bool              `toml:"feeder_fast_book"`
	FeederBBOChannel    bool              `toml:"feeder_bbo_channel"`

	// ArcusThrottleMs sets the optional Arcus `bbo` subscription throttleMs
	// (default 0 = unthrottled). Allowed values: 0, 100, 250, 500, 1000, 2000.
	// Note: throttleMs is for reference-only non-quoting symbols; NEVER use
	// throttleMs on active quoting symbols.
	ArcusThrottleMs int `toml:"arcus_throttle_ms"`

	// ArcusDisableL2Depth disables Arcus `l2Orderbook` depth subscription when
	// true. Default false preserves `l2Orderbook + bbo` subscriptions.
	ArcusDisableL2Depth bool `toml:"arcus_disable_l2_depth"`

	// ArcusDeltaDepth subscribes to `l2OrderbookUpdates` alongside `l2Orderbook`
	// and `bbo` to maintain a sequence-verified, drift-checked in-memory L2 book
	// that publishes aligned BBO + 5-level depth atomically across upstream
	// `l2Orderbook` snapshot pauses. Default false preserves legacy behavior.
	ArcusDeltaDepth bool `toml:"arcus_delta_depth"`

	// Strategy settings (ignored by feeder)
	ExchangeID uint16 `toml:"exchange_id"`
	// ... other fields ignored by feeder
}

// ExchangeConfig is the normalized feeder configuration per venue domain.
type ExchangeConfig struct {
	Enabled       bool              `toml:"enabled"`
	Testnet       bool              `toml:"testnet"`
	WSURL         string            `toml:"ws_url"`
	RESTURL       string            `toml:"rest_url"`
	Symbols       map[string]string `toml:"symbols"`
	PublicSymbols map[string]string `toml:"public_symbols"`
	FastBook      bool              `toml:"fast_book"`
	BBOChannel    bool              `toml:"bbo_channel"`

	// ArcusThrottleMs sets the optional Arcus `bbo` subscription throttleMs
	// (default 0 = unthrottled). Allowed values: 0, 100, 250, 500, 1000, 2000.
	// Note: throttleMs is for reference-only non-quoting symbols; NEVER use
	// throttleMs on active quoting symbols.
	ArcusThrottleMs int `toml:"arcus_throttle_ms"`

	// ArcusDisableL2Depth disables Arcus `l2Orderbook` depth subscription when
	// true. Default false preserves `l2Orderbook + bbo` subscriptions.
	ArcusDisableL2Depth bool `toml:"arcus_disable_l2_depth"`

	// ArcusDeltaDepth subscribes to `l2OrderbookUpdates` alongside `l2Orderbook`
	// and `bbo` for sequence-verified incremental L2 depth.
	ArcusDeltaDepth bool `toml:"arcus_delta_depth"`
}

// AllPublicSymbols merges primary Symbols with optional PublicSymbols for
// public orderbook subscription while keeping private streams bound to Symbols.
func (e ExchangeConfig) AllPublicSymbols() map[string]string {
	merged := make(map[string]string, len(e.Symbols)+len(e.PublicSymbols))
	for k, v := range e.PublicSymbols {
		merged[k] = v
	}
	for k, v := range e.Symbols {
		merged[k] = v
	}
	return merged
}

// ToExchangeMap converts the unified config to the active feeder map.
// Legacy [edgex] and [backpack] sections remain accepted in TOML for backward
// compatibility (adapters removed in v5; preserved in git history).
func (c *Config) ToExchangeMap() map[string]ExchangeConfig {
	return map[string]ExchangeConfig{
		"lighter": {
			Enabled:       c.Lighter.FeederEnabled,
			WSURL:         c.Lighter.FeederWSURL,
			RESTURL:       c.Lighter.FeederRESTURL,
			Symbols:       c.Lighter.FeederSymbols,
			PublicSymbols: c.Lighter.FeederPublicSymbols,
		},
		"lighter_robinhood": {
			Enabled:       c.LighterRobinhood.FeederEnabled,
			WSURL:         c.LighterRobinhood.FeederWSURL,
			RESTURL:       c.LighterRobinhood.FeederRESTURL,
			Symbols:       c.LighterRobinhood.FeederSymbols,
			PublicSymbols: c.LighterRobinhood.FeederPublicSymbols,
		},
		"hyperliquid": {
			Enabled:    c.Hyperliquid.FeederEnabled,
			WSURL:      c.Hyperliquid.FeederWSURL,
			RESTURL:    c.Hyperliquid.FeederRESTURL,
			Symbols:    c.Hyperliquid.FeederSymbols,
			FastBook:   c.Hyperliquid.FeederFastBook,
			BBOChannel: c.Hyperliquid.FeederBBOChannel,
		},
		"entropy": {
			Enabled:    c.Entropy.FeederEnabled,
			WSURL:      c.Entropy.FeederWSURL,
			RESTURL:    c.Entropy.FeederRESTURL,
			Symbols:    c.Entropy.FeederSymbols,
			FastBook:   c.Entropy.FeederFastBook,
			BBOChannel: c.Entropy.FeederBBOChannel,
		},
		"tradexyz": {
			Enabled:    c.TradeXYZ.FeederEnabled,
			WSURL:      c.TradeXYZ.FeederWSURL,
			RESTURL:    c.TradeXYZ.FeederRESTURL,
			Symbols:    c.TradeXYZ.FeederSymbols,
			FastBook:   c.TradeXYZ.FeederFastBook,
			BBOChannel: c.TradeXYZ.FeederBBOChannel,
		},
		"arcus": {
			Enabled:             c.Arcus.FeederEnabled,
			WSURL:               c.Arcus.FeederWSURL,
			RESTURL:             c.Arcus.FeederRESTURL,
			Symbols:             c.Arcus.FeederSymbols,
			ArcusThrottleMs:     c.Arcus.ArcusThrottleMs,
			ArcusDisableL2Depth: c.Arcus.ArcusDisableL2Depth,
			ArcusDeltaDepth:     c.Arcus.ArcusDeltaDepth,
		},
		"binance": {
			Enabled: c.Binance.FeederEnabled,
			WSURL:   c.Binance.FeederWSURL,
			RESTURL: c.Binance.FeederRESTURL,
			Symbols: c.Binance.FeederSymbols,
		},
	}
}

func Load(path string) (*Config, error) {
	return LoadWithMode(path, false)
}

func LoadWithMode(path string, publicOnly bool) (*Config, error) {
	b, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}

	var c Config
	if err := toml.Unmarshal(b, &c); err != nil {
		return nil, err
	}

	if raw, ok := os.LookupEnv("ARCUS_THROTTLE_MS"); ok && strings.TrimSpace(raw) != "" {
		v, err := strconv.Atoi(strings.TrimSpace(raw))
		if err != nil {
			return nil, fmt.Errorf("invalid ARCUS_THROTTLE_MS %q: %w", raw, err)
		}
		c.Arcus.ArcusThrottleMs = v
	}

	if err := c.ValidateWithMode(publicOnly); err != nil {
		return nil, err
	}
	return &c, nil
}

// MaxSymbolID is the exclusive upper bound imposed by the SHM matrix layout.
const MaxSymbolID = 2048

// DefaultSymbols preserves the historical BTC/ETH IDs.
func DefaultSymbols() map[string]uint16 {
	return map[string]uint16{"BTC": 1001, "ETH": 1002}
}

// SymbolTable returns the configured symbols, or the defaults when unset.
func (c *Config) SymbolTable() map[string]uint16 {
	if len(c.Symbols) == 0 {
		return DefaultSymbols()
	}
	return c.Symbols
}

// ValidateArcusThrottleMs validates that throttleMs is 0 (unthrottled) or one
// of the discrete Arcus-supported throttle intervals: 100, 250, 500, 1000, 2000.
// Note: throttleMs is strictly for reference-only non-quoting symbols; NEVER
// use throttleMs on active quoting symbols.
func ValidateArcusThrottleMs(throttleMs int) error {
	switch throttleMs {
	case 0, 100, 250, 500, 1000, 2000:
		return nil
	default:
		return fmt.Errorf("arcus feeder invalid throttleMs %d: must be one of 0, 100, 250, 500, 1000, 2000", throttleMs)
	}
}

// Validate rejects configurations that cannot be represented by the current
// single-position account SHM ABI when private account tracking is active.
func (c *Config) Validate() error {
	return c.ValidateWithMode(false)
}

// HyperliquidMarketDomain selects the SHM venue for a raw subscription coin.
func HyperliquidMarketDomain(coin string) string {
	prefix, market, prefixed := strings.Cut(coin, ":")
	if !prefixed && coin != "" {
		return "hyperliquid"
	}
	if market != "" {
		switch prefix {
		case "io":
			return "entropy"
		case "xyz":
			return "tradexyz"
		}
	}
	return ""
}

// marketKey uses the same identity as the venue subscription. Lighter market
// IDs are numeric, Binance stream names are lowercase, and HIP-3 shares a
// connection with Hyperliquid while publishing to separate venue slots.
type marketKey struct{ venue, remote string }

// BinanceMarketSymbol returns the uppercase symbol used in bookTicker frames.
func BinanceMarketSymbol(remote string) string {
	return strings.ToUpper(strings.TrimSpace(remote))
}

func feederMarketKey(venue, remote string) (marketKey, error) {
	switch venue {
	case "lighter", "lighter_robinhood":
		id, err := strconv.Atoi(remote)
		if err != nil || id < 0 {
			return marketKey{}, fmt.Errorf("expected a non-negative market ID, got %q", remote)
		}
		remote = strconv.Itoa(id)
	case "binance":
		remote = BinanceMarketSymbol(remote)
	case "hyperliquid", "entropy", "tradexyz":
		domain := HyperliquidMarketDomain(remote)
		if domain == "" || (venue != "hyperliquid" && venue != domain) {
			return marketKey{}, fmt.Errorf("unsupported %s market %q", venue, remote)
		}
		venue = domain
	}
	return marketKey{venue, remote}, nil
}

// ValidateWithMode validates symbol tables and per-venue mappings. When
// publicOnly is true, [lighter] is not bound to the single-market private
// account-stats SHM limit and may subscribe multiple public markets directly.
func (c *Config) ValidateWithMode(publicOnly bool) error {
	if err := ValidateArcusThrottleMs(c.Arcus.ArcusThrottleMs); err != nil {
		return err
	}
	if c.Arcus.ArcusDeltaDepth && c.Arcus.ArcusDisableL2Depth {
		return fmt.Errorf("arcus feeder cannot enable arcus_delta_depth when arcus_disable_l2_depth is true")
	}
	seen := make(map[uint16]string, len(c.Symbols))
	for name, id := range c.Symbols {
		if name == "" || id == 0 || id >= MaxSymbolID {
			return fmt.Errorf("symbol %q: id %d must be in 1..%d", name, id, MaxSymbolID-1)
		}
		if other, dup := seen[id]; dup {
			return fmt.Errorf("symbols %q and %q share id %d", other, name, id)
		}
		seen[id] = name
	}
	symbols := c.SymbolTable()
	exchanges := c.ToExchangeMap()
	type slotKey struct{ venue, ticker string }
	type writer struct{ remote, url string }
	remoteTickers := make(map[marketKey]string)
	slotWriters := make(map[slotKey]writer)
	for name, exchange := range exchanges {
		if !exchange.Enabled {
			continue
		}
		allSyms := exchange.AllPublicSymbols()
		if exchange.WSURL == "" || len(allSyms) == 0 {
			return fmt.Errorf("%s feeder requires a WebSocket URL and symbol mapping", name)
		}
		for ticker, remote := range allSyms {
			if _, ok := symbols[ticker]; !ok {
				return fmt.Errorf("%s feeder maps %q, which is not in [symbols]", name, ticker)
			}
			if strings.TrimSpace(remote) == "" {
				return fmt.Errorf("%s feeder maps %q to an empty remote market", name, ticker)
			}
			market, err := feederMarketKey(name, remote)
			if err != nil {
				return fmt.Errorf("%s feeder market for %q: %w", name, ticker, err)
			}
			if pub, exists := exchange.PublicSymbols[ticker]; exists && pub != remote {
				publicKey, err := feederMarketKey(name, pub)
				if err != nil || publicKey != market {
					return fmt.Errorf("%s feeder maps %q to conflicting markets %q and %q", name, ticker, remote, pub)
				}
			}
			if prior, exists := remoteTickers[market]; exists && prior != ticker {
				return fmt.Errorf("%s market %q maps to both %q and %q", market.venue, market.remote, prior, ticker)
			}
			remoteTickers[market] = ticker
			slot := slotKey{market.venue, ticker}
			source := writer{market.remote, exchange.WSURL}
			if prior, exists := slotWriters[slot]; exists && prior != source {
				return fmt.Errorf("%s slot for %q has conflicting market subscriptions", slot.venue, ticker)
			}
			slotWriters[slot] = source
		}
	}
	if c.Lighter.FeederEnabled && !publicOnly && len(c.Lighter.FeederSymbols) != 1 {
		return fmt.Errorf("lighter feeder requires exactly one market: account position SHM is single-market")
	}
	return nil
}
