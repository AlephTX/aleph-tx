package main

import (
	"context"
	"errors"
	"log"
	"os"
	"os/signal"
	"strconv"
	"sync"
	"syscall"
	"time"

	"github.com/AlephTX/aleph-tx/feeder/config"
	"github.com/AlephTX/aleph-tx/feeder/exchanges"
	"github.com/AlephTX/aleph-tx/feeder/internal/e4boundary"
	"github.com/AlephTX/aleph-tx/feeder/internal/metrics"
	"github.com/AlephTX/aleph-tx/feeder/internal/systemd"
	"github.com/AlephTX/aleph-tx/feeder/shm"
)

func main() {
	// This binary uses WebSockets for HL and Arcus. The optional private
	// Lighter REST client is outside both shared E4 quota domains.
	finishBoundary := e4boundary.Start(func(send func(uint64, uint64, uint64)) { send(0, 0, 0) })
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

	if err := cleanupStaleLegacyV1Ring(shm.Path("aleph-events")); err != nil {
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
	depthPath := shm.Path("aleph-depth")
	depthWriter, err := shm.NewDepthWriter(depthPath, 2048)
	if err != nil {
		log.Fatalf("depth writer: %v", err)
	}
	defer depthWriter.Close()
	if err := ensureGroupReadMode(depthPath); err != nil {
		log.Fatalf("depth writer chmod 0640: %v", err)
	}
	log.Printf("📡 Depth writer: %s (~3 MB)", depthPath)

	var wg sync.WaitGroup

	// Convert unified config to exchange map for backward compatibility
	exchangeConfigs := cfg.ToExchangeMap()
	enabledExchanges := 0
	for _, exCfg := range exchangeConfigs {
		if exCfg.Enabled {
			enabledExchanges++
		}
	}

	type venueProbe struct {
		snapshot func() metrics.VenueSnapshot
		lastAct  func() int64
	}
	var probes []venueProbe
	var starters []func()

	hlByURL := make(map[string][]config.ExchangeConfig)
	for _, key := range []string{"hyperliquid", "entropy", "tradexyz"} {
		if sec, ok := exchangeConfigs[key]; ok && sec.Enabled {
			hlByURL[sec.WSURL] = append(hlByURL[sec.WSURL], sec)
		}
	}
	hlIdx := 0
	for wsURL, group := range hlByURL {
		hlIdx++
		url := wsURL
		secs := group
		label := "hyperliquid"
		if len(hlByURL) > 1 {
			label = "hyperliquid_" + strconv.Itoa(hlIdx)
		}
		hl := exchanges.NewHyperliquidGroupWithDepth(url, secs, matrix, depthWriter)
		probes = append(probes, venueProbe{
			snapshot: func() metrics.VenueSnapshot { return hl.MetricsSnapshot(label) },
			lastAct:  hl.LastActivityUnixNano,
		})
		starters = append(starters, func() {
			wg.Add(1)
			go func() {
				defer wg.Done()
				log.Printf("🔌 Hyperliquid/HIP-3 (%s): starting %d section(s)...", url, len(secs))
				if err := hl.Run(ctx); err != nil && err != context.Canceled {
					log.Printf("Hyperliquid (%s): %v", url, err)
				}
			}()
		})
	}

	if arcusCfg, ok := exchangeConfigs["arcus"]; ok && arcusCfg.Enabled {
		arc := exchanges.NewArcus(arcusCfg, matrix, depthWriter)
		probes = append(probes, venueProbe{
			snapshot: arc.MetricsSnapshot,
			lastAct:  arc.LastActivityUnixNano,
		})
		starters = append(starters, func() {
			wg.Add(1)
			go func() {
				defer wg.Done()
				log.Println("🔌 Arcus: starting...")
				if err := arc.Run(ctx); err != nil && err != context.Canceled {
					log.Printf("Arcus: %v", err)
				}
			}()
		})
	}

	if bnCfg, ok := exchangeConfigs["binance"]; ok && bnCfg.Enabled {
		bn := exchanges.NewBinance(bnCfg, matrix)
		probes = append(probes, venueProbe{
			snapshot: bn.MetricsSnapshot,
			lastAct:  bn.LastActivityUnixNano,
		})
		starters = append(starters, func() {
			wg.Add(1)
			go func() {
				defer wg.Done()
				log.Println("🔌 Binance: starting...")
				if err := bn.Run(ctx); err != nil && err != context.Canceled {
					log.Printf("Binance: %v", err)
				}
			}()
		})
	}

	if rhCfg, ok := exchangeConfigs["lighter_robinhood"]; ok && rhCfg.Enabled {
		rh := exchanges.NewLighterWithID(exchanges.ExchangeLighterRobinhood, "lighter-robinhood-public", rhCfg, matrix, depthWriter)
		probes = append(probes, venueProbe{
			snapshot: rh.MetricsSnapshot,
			lastAct:  rh.LastActivityUnixNano,
		})
		starters = append(starters, func() {
			wg.Add(1)
			go func() {
				defer wg.Done()
				log.Println("🔌 Lighter Robinhood (public): starting...")
				if err := rh.Run(ctx); err != nil && err != context.Canceled {
					log.Printf("Lighter Robinhood (public): %v", err)
				}
			}()
		})
	}

	if ltCfg, ok := exchangeConfigs["lighter"]; ok && ltCfg.Enabled {
		lt := exchanges.NewLighter(ltCfg, matrix, depthWriter)
		probes = append(probes, venueProbe{
			snapshot: lt.MetricsSnapshot,
			lastAct:  lt.LastActivityUnixNano,
		})
		starters = append(starters, func() {
			wg.Add(1)
			go func() {
				defer wg.Done()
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
		})
	}

	startTime := time.Now()
	metricsSrv, err := metrics.Start(ctx, os.Getenv("ALEPH_FEEDER_METRICS_ADDR"), metrics.Config{
		ConfiguredExchanges: len(exchangeConfigs),
		EnabledExchanges:    enabledExchanges,
		StartTime:           startTime,
		VenueSnapshots: func() []metrics.VenueSnapshot {
			out := make([]metrics.VenueSnapshot, 0, len(probes))
			for _, p := range probes {
				out = append(out, p.snapshot())
			}
			return out
		},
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

	for _, start := range starters {
		start()
	}

	if cfg.Backpack.FeederEnabled {
		log.Println("⚠️ [backpack] feeder_enabled=true ignored (removed in v5)")
	}
	if cfg.EdgeX.FeederEnabled {
		log.Println("⚠️ [edgex] feeder_enabled=true ignored (removed in v5)")
	}

	_, _ = systemd.Ready()
	if wdInterval := systemd.WatchdogInterval(); wdInterval > 0 {
		wg.Add(1)
		go func() {
			defer wg.Done()
			ticker := time.NewTicker(wdInterval)
			defer ticker.Stop()
			maxSilence := max(30*time.Second, wdInterval*2)
			for {
				select {
				case <-ctx.Done():
					return
				case now := <-ticker.C:
					alive := len(probes) == 0 || now.Sub(startTime) <= 60*time.Second
					if !alive {
						cutoff := now.Add(-maxSilence).UnixNano()
						for _, p := range probes {
							if p.lastAct() >= cutoff {
								alive = true
								break
							}
						}
					}
					if alive {
						_, _ = systemd.Watchdog()
					}
				}
			}
		}()
	}

	wg.Wait()
	_, _ = systemd.Stopping()
	cancel()
	metricsSrv.Wait()
	finishBoundary(true)
	log.Println("👋 Feeder stopped.")
}

// ensureGroupReadMode sets 0640 on SHM files whose frozen writer opens with
// 0600 so co-located strategy processes in SupplementaryGroups=aleph-tx can
// read L2 depth cleanly even after a host reboot wipes /run/aleph-tx-market.
func ensureGroupReadMode(path string) error {
	return os.Chmod(path, 0o640)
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
