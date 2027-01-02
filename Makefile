# AlephTX build, verification, and operations entry points. Run `make help`.

.PHONY: help build build-rust build-feeder build-release-portable build-release-portable-rust build-release-lean build-release-lean-rust test test-rust test-go test-miri check fmt-check benchmark clean status
.PHONY: trade check-example-profiles test-doc
.PHONY: dashboard-install dashboard-build dashboard-check dashboard-dev test-python test-research check-repo-hygiene
.PHONY: lighter-up lighter-down

# Configuration
STRATEGY      ?= lighter_inventory_mm
PID_DIR       ?= pids
BIN_DIR       ?= target/release
FEEDER_BIN    ?= feeder/feeder-app
MODE          ?= check
ifeq ($(MODE),testnet)
CONFIG        ?= config.testnet.toml
ENV_FILE      ?= .env.testnet
else
CONFIG        ?= config.toml
ENV_FILE      ?= .env.lighter
endif

# Colors for terminal output
BLUE   := \033[1;34m
GREEN  := \033[1;32m
YELLOW := \033[1;33m
RED    := \033[1;31m
NC     := \033[0m

help:
	@echo "$(BLUE)━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━$(NC)"
	@echo "$(BLUE)  AlephTX - execution and research infrastructure$(NC)"
	@echo "$(BLUE)━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━$(NC)"
	@echo ""
	@echo "$(YELLOW)Build Commands:$(NC)"
	@echo "  make build          - Compile Rust binaries and Go feeder"
	@echo "  make build-release-portable - Compile portable release binaries (fat LTO, ALEPH_PORTABLE_RELEASE=1) and check RPATH"
	@echo "  make build-release-lean     - Compile portable lean zero-Lighter pair_basis + Go feeder only (fat LTO) and check ELF"
	@echo "  make build-feeder   - Compile Go feeder only"
	@echo "  make trade          - Check the trading profile offline"
	@echo "  make trade MODE=shadow - Run zero-credential read-only SHM shadow observer"
	@echo "  make trade MODE=live - Run Lighter with optional Hyperliquid inventory hedge"
	@echo "  make trade MODE=testnet - Run the isolated Lighter/Hyperliquid testnet profile"
	@echo ""
	@echo "$(YELLOW)Local Lighter Session:$(NC)"
	@echo "  make lighter-up     - Start the supervised Lighter live profile"
	@echo "  make lighter-down   - Stop the recorded local Lighter session"
	@echo ""
	@echo "$(YELLOW)Monitoring:$(NC)"
	@echo "  make status         - Show all running components"
	@echo "  make dashboard-build - Check and build the trading console SPA"
	@echo "  make dashboard-dev  - Run the console against the oasis tunnel"
	@echo "  make test-python    - Test the monitor telemetry store"
	@echo ""
	@echo "$(YELLOW)Utilities:$(NC)"
	@echo "  make clean          - Remove Cargo build artifacts"
	@echo ""

# Offline verification never starts a strategy or submits exchange orders.
benchmark:
	cargo test --locked --release --lib benchmark_ -- --ignored --nocapture
	cd feeder && go test -run '^$$' -bench . -benchmem ./shm ./exchanges

test: test-rust test-doc test-go test-research

test-doc:
	cargo test --workspace --locked --features research-replay --doc

test-rust:
	@if command -v cargo-nextest >/dev/null 2>&1; then \
		cargo nextest run --workspace --locked --features research-replay --lib --bins --tests; \
	else \
		cargo test --workspace --locked --features research-replay --lib --bins --tests; \
	fi
	RUSTFLAGS="--cfg loom" cargo test --locked --release -p aleph-shm

test-go:
	cd feeder && go test -race ./...

test-miri:
	MIRIFLAGS="-Zmiri-disable-isolation" cargo +nightly-2026-12-02 miri test --locked -p aleph-shm -p aleph-abi -p aleph-domain
	MIRIFLAGS="-Zmiri-disable-isolation" cargo +nightly-2026-12-02 miri test --locked -p aleph-exec --lib -- dms:: oms:: risk_pipeline::

test-python:
	cd deploy/oasis && python3 -m unittest discover -v -p 'test_*.py'

test-research:
	python3 -m unittest discover -s scripts -p 'test_*.py'

check-repo-hygiene:
	python3 -S scripts/check_repo_hygiene.py

# Dashboard SPA (Vite + React). Built locally; install.sh ships dashboard/dist.
dashboard-install:
	cd dashboard && npm ci

dashboard-check: dashboard-install
	cd dashboard && npm run check

dashboard-build: dashboard-check
	cd dashboard && npm run build

# Dev server proxies /api to ALEPH_API (default: the IAP tunnel on 127.0.0.1:8765).
dashboard-dev:
	cd dashboard && npm run dev

check:
	cargo clippy --workspace --locked --features research-replay --all-targets -- -D warnings
	cd feeder && go vet ./...

fmt-check:
	cargo fmt --check
	test -z "$$(cd feeder && gofmt -l .)"

ifneq ($(filter $(MODE),live testnet),)
trade: build-feeder
	cargo build --locked --release --bin lighter_inventory_mm
	@record="$(PID_DIR)/lighter-lighter_inventory_mm.pid"; \
	python3 -m scripts.local_strategy "$$record" "$(BIN_DIR)/lighter_inventory_mm" \
		"--$(MODE)" "$(CONFIG)" "$(ENV_FILE)" "$(FEEDER_BIN)"; result=$$?; \
	python3 -m scripts.local_strategy "$$record" || exit 1; \
	exit $$result
else ifeq ($(MODE),check)
trade:
	cargo run --locked --quiet --bin lighter_inventory_mm -- --check "$(CONFIG)"
else ifeq ($(MODE),shadow)
trade:
	cargo run --locked --release --bin lighter_inventory_mm -- --shadow "$(CONFIG)"
else
trade:
	@echo "MODE must be check, shadow, live, or testnet" >&2; exit 2
endif

# Validate each route with its own offline entry point using the built binaries.
check-example-profiles:
	"$(BIN_DIR)/lighter_inventory_mm" --check config.example.toml
	"$(BIN_DIR)/arcus_xyz_basis" --check config.arcus_xyz_basis.example.toml
	"$(BIN_DIR)/arcus_lighter_basis" --check config.arcus_lighter_basis.example.toml
	"$(BIN_DIR)/entropy_lighter_basis" --check config.entropy_lighter_basis.example.toml
	"$(BIN_DIR)/entropy_lighter_basis" --check config.trade_xyz_lighter_basis.example.toml
	"$(BIN_DIR)/arcus_rh_turnover" --check examples/arcus_rh_turnover_canary.toml
	"$(BIN_DIR)/lighter_queue_mm" --check examples/lighter_queue_mm_meta_canary.toml
	"$(BIN_DIR)/pair_basis" --check config.pair_basis.arcus_xyz_mu.example.toml
	"$(BIN_DIR)/pair_basis" --check config.pair_basis.arcus_xyz_nvda.example.toml
	"$(BIN_DIR)/pair_basis" --check config.pair_basis.bulk_hl_btc.example.toml
	"$(BIN_DIR)/pair_basis" --check config.pair_basis.bulk_xyz_mu.example.toml
	"$(BIN_DIR)/pair_basis" --portfolio-check config.pair_basis.multivenue_portfolio.example.toml
	"$(BIN_DIR)/pair_basis" --portfolio-check config.pair_basis.canary_zero_lighter.example.toml
	"$(BIN_DIR)/track01_track02_shadow" --track 1 --config examples/track01_lead_lag_shadow.toml --check
	"$(BIN_DIR)/track01_track02_shadow" --track 2 --config examples/track02_shielded_maker_hedge_shadow.toml --check
	"$(BIN_DIR)/track01_track02_shadow" --track 3 --config examples/track03_arcus_rwa_shadow.toml --check
	"$(BIN_DIR)/track01_track02_shadow" --track 3 --config examples/track03_core4_patient_shadow.toml --check
	"$(BIN_DIR)/track01_track02_shadow" --track 3 --config examples/track03_lighter_rh_standard_shadow.toml --check
	"$(BIN_DIR)/track01_track02_shadow" --track 3 --config examples/track03_queue_priority_mm_shadow.toml --check

# Core Build
build: build-rust build-feeder

build-rust:
	@echo "$(BLUE)🔨 Building AlephTX binaries...$(NC)"
	cargo build --locked --release
	@echo "$(GREEN)✅ Rust binaries ready$(NC)"

build-feeder:
	@echo "$(BLUE)🔨 Building Go feeder...$(NC)"
	@cd feeder && go build -o feeder-app
	@cd feeder && go build -o perp-capture ./cmd/perp-capture
	@echo "$(GREEN)✅ Feeder binary ready$(NC)"

build-release-portable: build-feeder build-release-portable-rust

build-release-portable-rust:
	@echo "$(BLUE)🔨 Building portable AlephTX release binaries...$(NC)"
	ALEPH_PORTABLE_RELEASE=1 \
	ALEPH_BUILD_GIT_COMMIT="$${ALEPH_BUILD_GIT_COMMIT:-$$(git rev-parse --short=12 HEAD 2>/dev/null || printf unknown)}" \
	CARGO_PROFILE_RELEASE_LTO="$${CARGO_PROFILE_RELEASE_LTO:-fat}" \
	CARGO_PROFILE_RELEASE_CODEGEN_UNITS="$${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-1}" \
	cargo build --locked --release
	@if command -v readelf >/dev/null 2>&1; then \
		for bin in arcus_xyz_basis pair_basis entropy_lighter_basis arcus_lighter_basis arcus_rh_turnover cross_venue lighter_inventory_mm lighter_queue_mm track01_track02_shadow; do \
			dyn_info="$$(readelf -d "$(BIN_DIR)/$$bin" 2>/dev/null || true)"; \
			if echo "$$dyn_info" | grep -qE '/Users/|/home/|/tmp/|/__w/'; then \
				echo "Non-portable DT_RPATH/DT_RUNPATH detected in $(BIN_DIR)/$$bin" >&2; \
				exit 1; \
			fi; \
		done; \
	else \
		echo "readelf not found; skipping Linux DT_RPATH/DT_RUNPATH check"; \
	fi
	@echo "$(GREEN)✅ Portable release binaries ready$(NC)"

build-release-lean: build-feeder build-release-lean-rust

build-release-lean-rust:
	@echo "$(BLUE)🔨 Building portable lean zero-Lighter pair_basis release binary...$(NC)"
	ALEPH_PORTABLE_RELEASE=1 \
	ALEPH_BUILD_GIT_COMMIT="$${ALEPH_BUILD_GIT_COMMIT:-$$(git rev-parse --short=12 HEAD 2>/dev/null || printf unknown)}" \
	CARGO_PROFILE_RELEASE_LTO="$${CARGO_PROFILE_RELEASE_LTO:-fat}" \
	CARGO_PROFILE_RELEASE_CODEGEN_UNITS="$${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-1}" \
	cargo build --locked --release --no-default-features --bin pair_basis
	@if command -v readelf >/dev/null 2>&1; then \
		dyn_info="$$(readelf -d "$(BIN_DIR)/pair_basis" 2>/dev/null || true)"; \
		if echo "$$dyn_info" | grep -qE '/Users/|/home/|/tmp/|/__w/'; then \
			echo "Non-portable DT_RPATH/DT_RUNPATH detected in $(BIN_DIR)/pair_basis" >&2; \
			exit 1; \
		fi; \
		if echo "$$dyn_info" | grep -Fq 'lighter-signer-linux-amd64.so'; then \
			echo "Lean zero-Lighter pair_basis unexpectedly links lighter-signer-linux-amd64.so" >&2; \
			exit 1; \
		fi; \
	else \
		echo "readelf not found; skipping Linux DT_RPATH/DT_RUNPATH/DT_NEEDED check"; \
	fi
	@echo "$(GREEN)✅ Portable lean zero-Lighter pair_basis binary ready$(NC)"

# Exchange Targets
ifeq ($(STRATEGY),lighter_inventory_mm)
lighter-up:
	$(MAKE) trade MODE=live CONFIG="$(CONFIG)" ENV_FILE="$(ENV_FILE)"
else
lighter-up:
	@echo "lighter-up supports lighter_inventory_mm only. Use the selected route binary with its documented arguments." >&2
	@exit 2
endif

lighter-down:
	python3 scripts/stop_local_exchange.py "$(PID_DIR)" lighter "$(FEEDER_BIN)"

status:
	@echo "$(BLUE)📊 AlephTX System Status$(NC)"
	@echo "--------------------------------------------------"
	@python3 scripts/stop_local_exchange.py --status "$(PID_DIR)" "$(FEEDER_BIN)"

clean:
	@echo "🧹 Cleaning build artifacts..."
	cargo clean
	@echo "✅ Clean complete"
