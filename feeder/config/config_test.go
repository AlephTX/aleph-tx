package config

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestValidateLighterPositionScope(t *testing.T) {
	c := Config{Lighter: ExchangeSection{FeederEnabled: true, FeederWSURL: "wss://example.test", FeederSymbols: map[string]string{"ETH": "0", "BTC": "1"}}}
	if err := c.Validate(); err == nil {
		t.Fatal("multiple markets would overwrite one position slot")
	}
	if err := c.ValidateWithMode(true); err != nil {
		t.Fatalf("public-only mode should allow multi-market Lighter BBOs: %v", err)
	}
	delete(c.Lighter.FeederSymbols, "BTC")
	c.Lighter.FeederPublicSymbols = map[string]string{"BTC": "1"}
	if err := c.Validate(); err != nil {
		t.Fatalf("single private market + extra feeder_public_symbols rejected: %v", err)
	}
	c.Lighter.FeederWSURL = ""
	if err := c.Validate(); err == nil {
		t.Fatal("missing WebSocket URL accepted")
	}
}

func TestValidateMultiVenueDomainsAndHIP3Prefixes(t *testing.T) {
	c := Config{
		Symbols: map[string]uint16{"BTC": 1001, "ETH": 1002, "NVDA": 1003, "SNDK": 1004},
		LighterRobinhood: ExchangeSection{
			FeederEnabled: true,
			FeederWSURL:   "wss://api.rh.lighter.xyz/stream",
			FeederSymbols: map[string]string{"ETH": "0", "BTC": "1"},
		},
		Arcus: ExchangeSection{
			FeederEnabled: true,
			FeederWSURL:   "wss://api.arcus.xyz/v1/ws",
			FeederSymbols: map[string]string{"NVDA": "NVDA-USD", "ETH": "ETH-USD"},
		},
		Entropy: ExchangeSection{
			FeederEnabled: true,
			FeederWSURL:   "wss://api.hyperliquid.xyz/ws",
			FeederSymbols: map[string]string{"NVDA": "io:NVDA", "SNDK": "io:SNDK"},
		},
		TradeXYZ: ExchangeSection{
			FeederEnabled: true,
			FeederWSURL:   "wss://api.hyperliquid.xyz/ws",
			FeederSymbols: map[string]string{"NVDA": "xyz:NVDA", "SNDK": "xyz:SNDK"},
		},
	}
	if err := c.Validate(); err != nil {
		t.Fatalf("valid multi-venue config rejected: %v", err)
	}

	badEntropy := c
	badEntropy.Entropy.FeederSymbols = map[string]string{"NVDA": "xyz:NVDA"}
	if err := badEntropy.Validate(); err == nil {
		t.Fatal("entropy accepted non-io: prefix")
	}

	badTradeXYZ := c
	badTradeXYZ.TradeXYZ.FeederSymbols = map[string]string{"NVDA": "NVDA"}
	if err := badTradeXYZ.Validate(); err == nil {
		t.Fatal("tradexyz accepted unprefixed symbol")
	}
}

func TestValidateMarketBindings(t *testing.T) {
	section := func(ticker, remote string) ExchangeSection {
		return ExchangeSection{FeederEnabled: true, FeederWSURL: "wss://example.test", FeederSymbols: map[string]string{ticker: remote}}
	}
	lighter := section("ETH", "0")
	lighter.FeederPublicSymbols = map[string]string{"BTC": "00"}
	binance := section("ETH", "ETHUSDT")
	binance.FeederSymbols["BTC"] = "ethusdt"
	otherURL := section("ETH", "io:ETH")
	otherURL.FeederWSURL = "wss://other.test"
	for _, tc := range []struct {
		name string
		cfg  Config
	}{
		{"numeric Lighter aliases", Config{Lighter: lighter}},
		{"same Binance stream", Config{Binance: binance}},
		{"one HIP-3 coin two tickers", Config{Hyperliquid: section("ETH", "io:ETH"), Entropy: section("BTC", "io:ETH")}},
		{"two HIP-3 coins one slot", Config{Hyperliquid: section("ETH", "io:ETH"), Entropy: section("ETH", "io:BTC")}},
		{"two connections write one slot", Config{Hyperliquid: section("ETH", "io:ETH"), Entropy: otherURL}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if err := tc.cfg.Validate(); err == nil {
				t.Fatal("accepted ambiguous subscription")
			}
		})
	}
	lighter.FeederPublicSymbols = map[string]string{"ETH": "00"}
	valid := Config{
		Lighter: lighter, LighterRobinhood: section("BTC", "0"),
		Hyperliquid: section("ETH", "io:ETH"), Entropy: section("ETH", "io:ETH"),
		TradeXYZ: section("ETH", "xyz:ETH"),
	}
	if err := valid.Validate(); err != nil {
		t.Fatalf("valid domain or shared-socket binding: %v", err)
	}
}

func TestSymbolTableDefaultsAndValidation(t *testing.T) {
	c := Config{}
	if got := c.SymbolTable(); got["BTC"] != 1001 || got["ETH"] != 1002 || len(got) != 2 {
		t.Fatalf("default symbols changed: %v", got)
	}
	c.Symbols = map[string]uint16{"SOL": 1003}
	if err := c.Validate(); err != nil {
		t.Fatal(err)
	}
	for _, bad := range []map[string]uint16{
		{"SOL": 0},
		{"SOL": MaxSymbolID},
		{"SOL": 1003, "DOGE": 1003},
	} {
		c.Symbols = bad
		if err := c.Validate(); err == nil {
			t.Fatalf("accepted invalid symbols %v", bad)
		}
	}
}

func TestEnabledFeederSymbolsMustBeRegistered(t *testing.T) {
	c := Config{
		Symbols:     map[string]uint16{"ETH": 1002},
		Hyperliquid: ExchangeSection{FeederEnabled: true, FeederWSURL: "wss://example.test", FeederSymbols: map[string]string{"SOL": "SOL"}},
	}
	if err := c.Validate(); err == nil {
		t.Fatal("unregistered ticker accepted")
	}
	c.Symbols["SOL"] = 1003
	if err := c.Validate(); err != nil {
		t.Fatal(err)
	}
}

func TestRepositoryConfigsLoad(t *testing.T) {
	for _, path := range []string{
		"../../config.example.toml",
		"../../deploy/oasis/feeder.toml",
		"../../profiles/scenario1_quant_eth.example.toml",
		"../../profiles/scenario2_hedge_btc.example.toml",
		"../../profiles/scenario3_turnover_separate_l1.example.toml",
	} {
		c, err := Load(path)
		if err != nil {
			t.Fatalf("%s: %v", path, err)
		}
		if got := c.SymbolTable(); got["ETH"] != 1002 || got["BTC"] != 1001 {
			t.Fatalf("%s: symbols = %v", path, got)
		}
	}
}

func TestOasisFeederConfigEnablesHyperliquidLowLatency(t *testing.T) {
	c, err := Load("../../deploy/oasis/feeder.toml")
	if err != nil {
		t.Fatalf("load oasis feeder.toml: %v", err)
	}
	if err := c.Validate(); err != nil {
		t.Fatalf("validate oasis feeder.toml: %v", err)
	}
	for name, sec := range map[string]ExchangeSection{
		"hyperliquid": c.Hyperliquid,
		"entropy":     c.Entropy,
		"tradexyz":    c.TradeXYZ,
	} {
		if !sec.FeederFastBook {
			t.Fatalf("%s: expected feeder_fast_book = true", name)
		}
		if !sec.FeederBBOChannel {
			t.Fatalf("%s: expected feeder_bbo_channel = true", name)
		}
	}
	exMap := c.ToExchangeMap()
	for _, name := range []string{"hyperliquid", "entropy", "tradexyz"} {
		cfg := exMap[name]
		if !cfg.FastBook || !cfg.BBOChannel {
			t.Fatalf("%s: ToExchangeMap FastBook=%v BBOChannel=%v, want true/true", name, cfg.FastBook, cfg.BBOChannel)
		}
	}
}

func TestArcusThrottleMsValidationAndDefaults(t *testing.T) {
	base := func() Config {
		return Config{
			Symbols: map[string]uint16{"BTC": 1001},
			Arcus: ExchangeSection{
				FeederEnabled: true,
				FeederWSURL:   "wss://api.arcus.xyz/v1/ws",
				FeederSymbols: map[string]string{"BTC": "BTC-USD"},
			},
		}
	}

	// Backward-compatible defaults: 0 = unthrottled, L2 depth enabled.
	defCfg := base()
	if err := defCfg.Validate(); err != nil {
		t.Fatalf("default Arcus config rejected: %v", err)
	}
	arcMap := defCfg.ToExchangeMap()["arcus"]
	if arcMap.ArcusThrottleMs != 0 || arcMap.ArcusDisableL2Depth || arcMap.ArcusDeltaDepth {
		t.Fatalf("unexpected Arcus defaults: %+v", arcMap)
	}

	// Delta depth requires L2 snapshots for fail-closed re-anchoring and drift checks.
	conflictCfg := base()
	conflictCfg.Arcus.ArcusDeltaDepth = true
	conflictCfg.Arcus.ArcusDisableL2Depth = true
	if err := conflictCfg.Validate(); err == nil {
		t.Fatal("accepted arcus_delta_depth=true with arcus_disable_l2_depth=true")
	}

	deltaCfg := base()
	deltaCfg.Arcus.ArcusDeltaDepth = true
	if err := deltaCfg.Validate(); err != nil {
		t.Fatalf("valid arcus_delta_depth config rejected: %v", err)
	}
	if !deltaCfg.ToExchangeMap()["arcus"].ArcusDeltaDepth {
		t.Fatal("ToExchangeMap dropped ArcusDeltaDepth=true")
	}

	for _, valid := range []int{0, 100, 250, 500, 1000, 2000} {
		cfg := base()
		cfg.Arcus.ArcusThrottleMs = valid
		if err := cfg.Validate(); err != nil {
			t.Fatalf("valid throttleMs %d rejected: %v", valid, err)
		}
		if got := cfg.ToExchangeMap()["arcus"].ArcusThrottleMs; got != valid {
			t.Fatalf("ToExchangeMap ArcusThrottleMs=%d, want %d", got, valid)
		}
	}

	for _, invalid := range []int{-100, -1, 1, 50, 150, 300, 750, 1500, 5000} {
		cfg := base()
		cfg.Arcus.ArcusThrottleMs = invalid
		err := cfg.Validate()
		if err == nil {
			t.Fatalf("invalid throttleMs %d accepted", invalid)
		}
		if !strings.Contains(err.Error(), "throttleMs") {
			t.Fatalf("error for throttleMs %d should mention throttleMs: %v", invalid, err)
		}
		if err := ValidateArcusThrottleMs(invalid); err == nil {
			t.Fatalf("ValidateArcusThrottleMs(%d) returned nil", invalid)
		}
	}
}

func TestArcusConfigTOMLAndEnvOverrides(t *testing.T) {
	dir := t.TempDir()
	tomlPath := filepath.Join(dir, "arcus.toml")
	content := `
[symbols]
BTC = 1001

[arcus]
feeder_enabled = true
feeder_ws_url = "wss://api.arcus.xyz/v1/ws"
feeder_symbols = { BTC = "BTC-USD" }
arcus_throttle_ms = 250
arcus_disable_l2_depth = true
`
	if err := os.WriteFile(tomlPath, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}

	c, err := Load(tomlPath)
	if err != nil {
		t.Fatalf("Load valid TOML failed: %v", err)
	}
	arc := c.ToExchangeMap()["arcus"]
	if arc.ArcusThrottleMs != 250 || !arc.ArcusDisableL2Depth {
		t.Fatalf("unexpected TOML Arcus config: %+v", arc)
	}

	t.Setenv("ARCUS_THROTTLE_MS", "500")
	cEnv, err := Load(tomlPath)
	if err != nil {
		t.Fatalf("Load with valid ARCUS_THROTTLE_MS failed: %v", err)
	}
	if got := cEnv.ToExchangeMap()["arcus"].ArcusThrottleMs; got != 500 {
		t.Fatalf("ARCUS_THROTTLE_MS override=%d, want 500", got)
	}

	t.Setenv("ARCUS_THROTTLE_MS", "300")
	if _, err := Load(tomlPath); err == nil {
		t.Fatal("Load accepted invalid ARCUS_THROTTLE_MS=300")
	}

	t.Setenv("ARCUS_THROTTLE_MS", "not-an-int")
	if _, err := Load(tomlPath); err == nil {
		t.Fatal("Load accepted non-integer ARCUS_THROTTLE_MS")
	}
}
