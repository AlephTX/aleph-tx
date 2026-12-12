package main

import (
	"context"
	"errors"
	"log"
	"os"
	"os/signal"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/AlephTX/aleph-tx/feeder/exchanges"
	"github.com/AlephTX/aleph-tx/feeder/internal/metrics"
	"github.com/AlephTX/aleph-tx/feeder/shm"
)

func main() {
	log.Println("🐙 AlephTX Feeder starting (Configuration Driven)...")

	// Load configuration
	cfgPath := "config.toml"
	if p := os.Getenv("ALEPH_FEEDER_CONFIG"); p != "" {
		cfgPath = p
	}
	publicOnly := false
	if value := os.Getenv("ALEPH_FEEDER_PUBLIC_ONLY"); value != "" {
		var err error
		publicOnly, err = strconv.ParseBool(value)
		if err != nil {
			log.Fatal("ALEPH_FEEDER_PUBLIC_ONLY must be a boolean")
		}
	}
	cfg, err := config.LoadWithMode(cfgPath, publicOnly)
	if err != nil {
		log.Fatalf("failed to load config %s: %v", cfgPath, err)
	}
	exchanges.SetSymbolRegistry(cfg.SymbolTable())

	shmName := "aleph-matrix"
	if s := os.Getenv("ALEPH_SHM"); s != "" {
		shmName = s
	}

	ctx, cancel := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer cancel()

	// Create shared memory matrix (~1.55 MB for 12 venue slots)
	matrix, err := shm.NewMatrix(shmName)
	if err != nil {
		log.Fatalf("shm: %v", err)
	}
	defer matrix.Close()
	log.Printf("📡 Shared matrix: %s (~1.55 MB)", shm.Path(shmName))

	enableLegacyV1, err := parseLegacyV1EventsEnabled(os.Getenv("ALEPH_ENABLE_LEGACY_V1_EVENTS"))
	if err != nil {
		log.Fatalf("ALEPH_ENABLE_LEGACY_V1_EVENTS: %v", err)
	}
	if enableLegacyV1 {
		// Opt-in legacy V1 event ring (~64 KB). Production consumers exclusively read V2 (`aleph-events-v2`).
		eventBuffer, err := shm.NewEventRingBuffer()
		if err != nil {
			log.Fatalf("event ring buffer: %v", err)
		}
		defer eventBuffer.Close()
		log.Printf("📡 Event ring buffer V1 (legacy opt-in): %s (~64 KB)", shm.Path("aleph-events"))
	} else if err := cleanupStaleLegacyV1Ring(shm.Path("aleph-events")); err != nil {
		log.Printf("⚠️ failed to remove stale legacy V1 event ring %s: %v", shm.Path("aleph-events"), err)
	}

	// Create V2 event ring buffer for per-order tracking (~128 KB)
	eventBufferV2, err := shm.NewEventRingBufferV2()
	if err != nil {
		log.Fatalf("event ring buffer v2: %v", err)
	}
	defer eventBufferV2.Close()
	log.Printf("📡 Event ring buffer V2: %s (~128 KB)", shm.Path("aleph-events-v2"))

	// Create account stats shared memory (~128 bytes)
	accountStats, err := shm.NewAccountStatsWriter("aleph-account-stats")
	if err != nil {
		log.Fatalf("account stats: %v", err)
	}
	defer accountStats.Close()
	log.Printf("📡 Account stats: %s (~128 bytes)", shm.Path("aleph-account-stats"))

	// Create depth writer for OBI+VWMicro pricing (~3 MB)
	depthWriter, err := shm.NewDepthWriter(shm.Path("aleph-depth"), 2048)
	if err != nil {
		log.Fatalf("depth writer: %v", err)
	}
	defer depthWriter.Close()
	log.Printf("📡 Depth writer: %s (~3 MB)", shm.Path("aleph-depth"))

	var wg sync.WaitGroup

	// Convert unified config to exchange map for backward compatibility
	exchangeConfigs := cfg.ToExchangeMap()
	enabledExchanges := 0
	for _, exCfg := range exchangeConfigs {
		if exCfg.Enabled {
			enabledExchanges++
		}
	}

	metricsSrv, err := metrics.Start(ctx, os.Getenv("ALEPH_FEEDER_METRICS_ADDR"), metrics.Config{
		ConfiguredExchanges: len(exchangeConfigs),
		EnabledExchanges:    enabledExchanges,
		StartTime:           time.Now(),
	})
	if err != nil {
		log.Fatalf("metrics server: %v", err)
	}
	if metricsSrv != nil {
		log.Printf("📊 Metrics server listening on http://%s/metrics", metricsSrv.Addr)
	}

	log.Printf("📋 Loaded config with %d exchanges", len(exchangeConfigs))
	for name, exCfg := range exchangeConfigs {
		log.Printf("  - %s: enabled=%v", name, exCfg.Enabled)
	}

	hlByURL := make(map[string][]config.ExchangeConfig)
	for _, key := range []string{"hyperliquid", "entropy", "tradexyz"} {
		if sec, ok := exchangeConfigs[key]; ok && sec.Enabled {
			hlByURL[sec.WSURL] = append(hlByURL[sec.WSURL], sec)
		}
	}
	for wsURL, group := range hlByURL {
		wg.Add(1)
		go func(url string, secs []config.ExchangeConfig) {
			defer wg.Done()
			hl := exchanges.NewHyperliquidGroupWithDepth(url, secs, matrix, depthWriter)
			log.Printf("🔌 Hyperliquid/HIP-3 (%s): starting %d section(s)...", url, len(secs))
			if err := hl.Run(ctx); err != nil && err != context.Canceled {
				log.Printf("Hyperliquid (%s): %v", url, err)
			}
		}(wsURL, group)
	}

	if arcusCfg, ok := exchangeConfigs["arcus"]; ok && arcusCfg.Enabled {
		wg.Add(1)
		go func() {
			defer wg.Done()
			arc := exchanges.NewArcus(arcusCfg, matrix, depthWriter)
			log.Println("🔌 Arcus: starting...")
			if err := arc.Run(ctx); err != nil && err != context.Canceled {
				log.Printf("Arcus: %v", err)
			}
		}()
	}

	if bnCfg, ok := exchangeConfigs["binance"]; ok && bnCfg.Enabled {
		wg.Add(1)
		go func() {
			defer wg.Done()
			bn := exchanges.NewBinance(bnCfg, matrix)
			log.Println("🔌 Binance: starting...")
			if err := bn.Run(ctx); err != nil && err != context.Canceled {
				log.Printf("Binance: %v", err)
			}
		}()
	}

	if rhCfg, ok := exchangeConfigs["lighter_robinhood"]; ok && rhCfg.Enabled {
		wg.Add(1)
		go func() {
			defer wg.Done()
			rh := exchanges.NewLighterWithID(exchanges.ExchangeLighterRobinhood, "lighter-robinhood-public", rhCfg, matrix, nil, depthWriter)
			log.Println("🔌 Lighter Robinhood (public): starting...")
			if err := rh.Run(ctx); err != nil && err != context.Canceled {
				log.Printf("Lighter Robinhood (public): %v", err)
			}
		}()
	}

	if ltCfg, ok := exchangeConfigs["lighter"]; ok && ltCfg.Enabled {
		// Start public orderbook stream
		wg.Add(1)
		go func() {
			defer wg.Done()
			lt := exchanges.NewLighter(ltCfg, matrix, nil, depthWriter)
			log.Println("🔌 Lighter (public): starting...")
			if err := lt.Run(ctx); err != nil && err != context.Canceled {
				log.Printf("Lighter (public): %v", err)
			}
		}()

		if publicOnly {
			log.Println("Lighter: public order book only")
		} else {
			startLighterPrivate(ctx, &wg, ltCfg, eventBufferV2, accountStats)
		}
	}

	if cfg.Backpack.FeederEnabled {
		log.Println("⚠️ [backpack] feeder_enabled=true ignored (removed in v5)")
	}
	if cfg.EdgeX.FeederEnabled {
		log.Println("⚠️ [edgex] feeder_enabled=true ignored (removed in v5)")
	}

	wg.Wait()
	cancel()
	metricsSrv.Wait()
	log.Println("👋 Feeder stopped.")
}

func parseLegacyV1EventsEnabled(raw string) (bool, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return false, nil
	}
	return strconv.ParseBool(trimmed)
}

func cleanupStaleLegacyV1Ring(path string) error {
	err := os.Remove(path)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	return nil
}

func startLighterPrivate(ctx context.Context, wg *sync.WaitGroup, ltCfg config.ExchangeConfig, eventBufferV2 *shm.EventRingBufferV2, accountStats *shm.AccountStatsWriter) {
	// Create account stats first (needed by private stream)
	ltStats, err := exchanges.NewLighterAccountStats(ltCfg, accountStats)
	if err != nil {
		log.Fatalf("Lighter (account-stats): failed to initialize: %v", err)
	}

	// Start private event stream (with account stats reference)
	wg.Add(1)
	go func() {
		defer wg.Done()
		ltPrivate, err := exchanges.NewLighterPrivate(ltCfg, eventBufferV2, ltStats, accountStats)
		if err != nil {
			log.Printf("Lighter (private): failed to initialize: %v", err)
			return
		}
		log.Println("🔌 Lighter (private): starting...")
		if err := ltPrivate.Run(ctx); err != nil && err != context.Canceled {
			log.Printf("Lighter (private): %v", err)
		}
	}()

	// Start account stats stream
	wg.Add(1)
	go func() {
		defer wg.Done()
		log.Println("🔌 Lighter (account-stats): starting...")
		if err := ltStats.Run(ctx); err != nil && err != context.Canceled {
			log.Printf("Lighter (account-stats): %v", err)
		}
	}()
}
