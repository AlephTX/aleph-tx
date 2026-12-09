# AlephTX 2.0 工程与治理演进蓝图（Benchmark Engineering Specification · Consolidated Final）

> **基线提交**：`HEAD = 49f03d5`（GitHub Actions `Offline verification` Run `46872775827` 全绿；三赛道策略实盘持续 **HOLD**）
>
> **目标定位**：在严格守住冻结契约（[inventory_neutral_mm.rs](../../src/strategy/inventory_neutral_mm.rs) SHA-256 `ce0930d3a843ee4b8a15d27f3d9987ec1cea7d2c60bcd1c5a3a4064501fe1488`、[feeder/shm/](../../feeder/shm) V2 128B C-ABI、独立非交叉补贴三赛道账本与密封留出集纪律）的前提下，将 AlephTX 从「高强度单仓原型 + 多二进制脚本生态」升级为 **Jane Street / Citadel / NautilusTrader / TigerBeetle** 级别的可验证程序化交易工程标杆。

> **状态更新（2026-12-09）**：本文保留 2026-12-02 的原始计划与当时基线。Step 1 已完成：`crates/aleph-{abi,domain,shm,exec}` 已拆出；[check_repo_hygiene.py](../../scripts/check_repo_hygiene.py) 现扫描 `src`、`crates`、`tests`、`examples`、`benches`；[build.rs](../../build.rs) 已支持 `ALEPH_PORTABLE_RELEASE=1` 的 `$ORIGIN/../lib` rpath；[install.sh](../../deploy/oasis/install.sh) 的 `release_bins` 已包含 `entropy_lighter_basis`、`arcus_lighter_basis` 与 `arcus_rh_turnover`；`deploy/oasis/rollback.sh`、`.github/workflows/security-audit.yml` 与 `tests/zero_alloc_hotpath.rs` 均已存在。下文表格中的基线数字不再代表当前仓库。

---

## 1. 基线快照与新旧双栈边界（`HEAD = 49f03d5` 实测数据）

过去一轮迭代已完成 `legacy/v3_archive/` 清理、56 篇过程文档瘦身、`guard_secrets_and_live.py`、`check_repo_hygiene.py`、`invariants.rs`、`app_harness.rs`、`alephtx_research/` 与三赛道新策略模块落盘。

> **架构前置原则（Strangler Fig 新旧双栈物理隔离）**：为避免全局重构打破 `inventory_neutral_mm.rs` 字节级 SHA-256 冻结契约，冻结栈（[inventory_neutral_mm.rs](../../src/strategy/inventory_neutral_mm.rs) 及其专用 `Exchange`/`OrderTracker` 适配层、[lighter_inventory_mm](../../src/bin/lighter_inventory_mm.rs) 入口及 [session.rs](../../src/bin/lighter_inventory_mm/session.rs) `1,126 LOC`，以及离线校准工具 [venue_mm_calibrator.rs](../../src/bin/venue_mm_calibrator.rs) `3,133 LOC`）保持原样隔离直至正式退役，不强行侵入 `VenueGateway<C: Clock>` 与强类型 Newtype；下文所有同核抽象、薄入口瘦身与编译期状态机指标均精准作用于**活跃演进栈**（`SequentialBasisEngine`、`track_shadow`、`arcus_rh_turnover`、`arcus_xyz_basis`、`entropy_lighter_basis`、`cross_venue`、`quant_alpha_v2`、`track02_allocator`、`track03_shield`）。

| 工程维度 | `49f03d5` 实测基线 | 2.0 标杆目标 |
| --- | --- | --- |
| **Rust Crate 粒度** | 单体 crate：`197` 文件 / `248,130 LOC`，Release LTO 编译 `2m29s` | `7–8` crate 单向 DAG Cargo Workspace（两步拆分），增量测试 `< 15s` |
| **单体巨石密度** | `> 2,500 LOC` **25 个**、`> 800 LOC` **88 个**（最大 `11,174 LOC`）；[check_repo_hygiene.py](../../scripts/check_repo_hygiene.py#L90) 仅扫描 `src/` | 活跃非测试生产文件 `<= 800 LOC`；卫生门禁同步覆盖 `src/` + `crates/` 并单向扣紧棘轮 |
| **入口与内核统一度** | `src/bin/` 9 个入口中 `transport::` **`0/9`**、`core_affinity` **`0/9`**、`app_harness` 仅 `3/9`（仅 env 加载）、`VenueGateway` **`0`** 处、非冻结栈 `Instant::now` 散落（全仓 `322` 处） | 活跃演进栈统一由 `trait Clock` + `trait VenueGateway<C: Clock>` 同核驱动实盘与回放，活跃交易入口（含附属子模块）`<= 600 LOC` |
| **编译期类型防呆** | `#[allow(clippy::too_many_arguments)]` **`91` 处**、`#[allow(dead_code)]` **`14` 处** | 活跃演进栈 `< 5` 处（全仓含冻结区 `< 10` 处）；强类型 Newtype + 消费型 Typestate 状态机 |
| **热路径与形式化验证** | 生产 `unsafe` **`37` 处**（耦合 `memmap2` 与 `std::sync::atomic`，尚未解耦跑 `Miri`/`Loom`）；热路径零分配断言 **`0`**；生产非 test/trial `.unwrap()` `7` 处 | 解耦对齐内存视图后 `Miri` + 单槽 `Loom` 过 CI，线程局部报价热路径 `thread_allocs == 0` 硬门禁，`HdrHistogram` 6 段微秒级分位 |
| **盲测网关与模块接线** | `aleph-sealed-eval` 存在 `sudo` 任意命令执行、可写路径劫持与磁盘侧信道风险；`quant_alpha_v2`、`track02_allocator` 等新模块主链路调用 `0` | `/usr/local/libexec` `root` 属主隔离 + `python3 -I` + `0700` 沙箱目录 + 独占锁账本；新模块 100% 接入主引擎并配端到端测试 |
| **Python 覆盖与发布链** | `scripts/` `216` 文件中 [pyproject.toml](../../pyproject.toml) 仅覆盖 `17` 项（`< 8%`）；[build.rs:111](../../build.rs#L111) 硬编码宿主绝对 `rpath`；[install.sh:28](../../deploy/oasis/install.sh#L28) 缺新 bin、`systemd` 版本化回滚与 Expand-Only DB 约束 | 核心科研/部署包 `100%` `ruff`+`pyright`；`$ORIGIN/../lib` 可移植发布 + 软链/`systemd` 双原子回滚 + 离线/联网双轨 CI |

---

## 2. 本轮核查暴露的 2 个高危盲区与红队补丁（P0 优先处置）

### 盲区 A：三赛道新模块「幽灵接线（Ghost Wiring）」

静态单测虽已全绿，但全仓引用审计发现多份 Wave 2–4 新增工程与策略模块尚未真正接入运行主链路：

| 模块 | 体量 | 现状实证 | 必须补齐的真实接线 |
| --- | :---: | --- | --- |
| [quant_alpha_v2.rs](../../src/strategy/quant_alpha_v2.rs) | `468 LOC` | 全仓仅 [strategy/mod.rs](../../src/strategy/mod.rs) 声明 `pub mod`，`track_shadow` / `cross_venue` 调用数 **`0`** | 接入 `track_shadow` 与 `maker_replay` 的 Track 01 RWA 残差报价/毒流门控路径 |
| [track02_allocator.rs](../../src/strategy/track02_allocator.rs) | `565 LOC` | 仅在 `strategy/mod.rs` 导出，`sequential_basis` / `basis_replay` / `arcus_xyz_basis` / `entropy_lighter_basis` 调用数 **`0`** | 在通过 **Phase 2 黄金基线对拍** 后，接入 `SequentialBasisEngine` 组合预算、L2 限幅、混合对冲与资金费内生化退出链路 |
| [track03_shield/](../../src/strategy/track03_shield/mod.rs) | `621 LOC` | 仅 `validate_track03_shadow_config`、`PendingCancelQueue`、`compute_track03_cost_decomposition` 接入 [track_shadow.rs](../../src/strategy/track_shadow.rs)；`LeadVenueCancelShield` 与 `LagrangianTurnoverController` 调用数 **`0`** | 将 `LeadVenueCancelShield` 与 `LagrangianTurnoverController` 正式接入 `track_shadow` 回放环 |
| [app_harness.rs](../../src/runtime/app_harness.rs) | `277 LOC` | 仅 `load_credential_env_map` 被 `arcus_rh_turnover` / `arcus_xyz_basis` / `entropy_lighter_basis` 调用；`ShutdownLatch` 与 `PreflightReport` 调用数 **`0`** | 由完整运行时框架接管信号锁存、preflight、`flock`、DMS 租约与优雅停机，消除三大活跃实盘 bin（合计 `22,479 LOC`）重复壳代码 |

### 盲区 B：盲测网关 [aleph_sealed_eval_gateway.py](../../scripts/aleph_sealed_eval_gateway.py) 与 [setup_aleph_vault.sh](../../deploy/sealed_holdout/setup_aleph_vault.sh) 提权、重放与侧信道漏洞

1. **任意命令 `sudo` 提权执行**：`setup_aleph_vault.sh:40` 授予 `NOPASSWD: /usr/local/bin/aleph-sealed-eval`（以 `aleph-vault` 身份运行），而 `aleph_sealed_eval_gateway.py:132,173` 直接 `subprocess.run(list(eval_command))` 执行调用者传入的任意 CLI 命令——任何调用方都可通过 `-- python3 -c "..."` 直接读取 `tokyo_holdout_vault`。
2. **防重放与完整性门禁可被 CLI 参数绕过**：`--prereg-manifest`、`--expected-manifest-sha256`、`--ledger`（L165–170）和 `--skip-git-clean-check`（L172）均由调用方传入，可通过指定临时账本与跳过 clean 检查无限次重跑密封数据。
3. **脚本属主劫持、环境变量注入与磁盘侧信道泄密**：`setup_aleph_vault.sh:33` 指向 `/opt/aleph-tx/scripts/`（不仅与 `install.sh` 的 `/opt/aleph-tx/current/scripts/` 路径错位，且若发布目录对运维/研发用户可写，可直接篡改网关脚本提权）；`python3 -S` 未开启 `-I` 隔离环境变量；子进程若把中间明细或报错写到 `/tmp` 等全局可读路径仍会造成逐笔数据外泄。

**红队级修复契约**：
- **不可变 `root` 属主安装与环境隔离**：`setup_aleph_vault.sh` 将网关脚本以 `root:root 0755` 独立安装至 `/usr/local/libexec/aleph-sealed-eval.py`（脱离任何研发可写工作区），包装器强制使用 `/usr/bin/python3 -I`（Isolated mode，自动启用 `-E -s` 屏蔽 `PYTHONPATH` 等一切用户环境变量），并在 `/etc/sudoers.d/aleph-sealed-eval` 显式声明 `Defaults!/usr/local/bin/aleph-sealed-eval env_reset`；
- **裁剪 CLI 自由度与独占锁账本**：生产网关 CLI 禁止接受外部 `eval_command`、`--ledger`、`--skip-git-clean-check`（仅在内部可测试函数层保留依赖注入供 [test_claude_hooks.py](../../scripts/test_claude_hooks.py) 单元测试）；账本路径硬编码为 `/var/lib/aleph-vault/sealed_eval_ledger.jsonl`（`aleph-vault:aleph-vault 0700` + `fcntl.flock(LOCK_EX)` 包裹“查重 → 执行 → 追加回执”全临界区）；
- **固定白名单执行与私有临时沙箱**：预注册 Manifest 仅允许从干净 Git 提交树下的注册表加载并强校验 SHA-256，同时自动核读 `methodology_inventory.ndjson` 累计试次 `M_cum` 注入 `DSR_eff` 惩罚；受控子进程固定为白名单编译产物，工作与输出目录强制锁定在 `/var/lib/aleph-vault/runs/<uuid>/`（`0700`），提取脱敏聚合指标写入回执后立即销毁临时明细。

---

## 3. 落地前必须遵守的 6 项底层工程防坑准则

| 准则 | 常见施工误区 | AlephTX 标准工程方案 |
| --- | --- | --- |
| **A. [build.rs:111](../../build.rs#L111) 相对 `rpath`** | 直接只注入 `-Wl,-rpath,$ORIGIN/../lib`，导致本地与 CI `cargo test`（产物在 `target/debug/deps/`）找不到 `lighter-signer-linux-amd64.so` | 通过 `ALEPH_PORTABLE_RELEASE=1` 区分发布构建（仅注入 `$ORIGIN/../lib`）与开发/测试构建；CI 对发布二进制运行 `readelf -d` 断言 **0 处** `/Users/`、`/home/` 或临时工作区绝对路径 |
| **B. `mlockall` 与 Go `c-shared` 运行时** | 对链接了 `12 MiB` Go 编译动态库 `lighter-signer-linux-amd64.so` 的 Rust 进程调用 `mlockall(MCL_CURRENT \| MCL_FUTURE)`，锁死 Go runtime 巨额预留虚拟地址引发 `ENOMEM` 崩溃 | 纯 Go `feeder` 或无 CGO 辅助进程可按需锁定；链接 `lighter-signer` 的 Rust 进程仅在 SHM `mmap` 与固定对象池预分配完成后调用 **`mlockall(MCL_CURRENT)`**（或对 SHM 页做 `MAP_POPULATE` + `mlock`），配合 systemd `LimitMEMLOCK=infinity` |
| **C. `Miri` / `Loom` 前置解耦** | 直接在耦合了 `memmap2::Mmap`（[shm_reader.rs:130](../../src/shm_reader.rs#L130)）与 `std::sync::atomic` 的 `shm_*_reader` 上裸跑 `Miri`/`Loom`，触发 `mmap` FFI 不支持报错或 12 槽状态爆炸 | 先为 `ShmReader` / `ShmDepthReader` / `ShmEventReaderV2` 抽离纯对齐内存切片构造函数 `unsafe fn from_aligned_slice(buf: &[Align64])` 供 `Miri`（固定可用 `nightly-YYYY-MM-DD`）校验指针别名与偏移；引入内部 `#[cfg(loom)]` 原子切换层，仅对“单槽位 1W × 1R、2 轮翻转”运行 `Loom` 穷举 |
| **D. 无串扰热路径 `allocs == 0` 门禁** | 使用进程级原子计数 `#[global_allocator]` 在多线程默认 `cargo test` 下断言 `allocs == 0`，被并行测试线程或 `tracing` TLS 首次分配污染导致随机假红灯 | 在独立集成测试二进制 `tests/zero_alloc_hotpath.rs` 中实现基于 `thread_local!` 显式开关的 `ScopedThreadAllocCounter`：先执行 1 次预热初始化 TLS，再断言当前线程连续 `10,000` 次稳态报价评估 `thread_allocs == 0` |
| **E. 两步渐进 Workspace 与卫生门禁联动** | 一步搬迁全部文件破坏冻结文件 SHA-256；或拆出 `crates/*` 后遗漏更新仅扫描 `src/` 的 `check_repo_hygiene.py` 导致新 crate 脱离 800 LOC 监管 | **Step 1**：拆前先升级 [check_repo_hygiene.py](../../scripts/check_repo_hygiene.py#L90) 同步扫描 `["src", "crates"]` 并支持单向扣紧 [file_size_ratchet.json](../../scripts/file_size_ratchet.json)，随后抽离 `crates/aleph-{abi,domain,shm,exec}`，保持冻结文件零改动；**Step 2（`W42+` 裁决后）**：再拆出 `aleph-{venues,strat,replay}` |
| **F. 离线 CI 纯净度与全状态原子回滚** | 把扫外网 URL 的断链工具和联网 CVE 扫描塞进 `Offline verification` 引发 429 抖动；`rollback.sh` 只切软链却遗留新版 `.service` 与不兼容 SQLite | 主 CI 仅跑 100% 离线门禁（`ruff`、`pyright`、仅扫仓内相对路径与标题锚点的断链脚本、`cargo deny check licenses bans sources`），`cargo audit` + `govulncheck` 独立至 `.github/workflows/security-audit.yml`；[install.sh](../../deploy/oasis/install.sh) 将 unit 存入 `$dest/systemd/` 并用 [check-stopped-units.sh](../../deploy/oasis/check-stopped-units.sh) 检查全部实盘 unit 已停机，`rollback.sh` 同步回切软链与 systemd 配置，`telemetry.sqlite3` 严格遵循 Expand-Only 迁移 |

---

## 4. AlephTX 2.0 目标架构

```mermaid
flowchart TB
    subgraph FROZEN["Frozen Legacy Island (Zero Modification Until Retirement)"]
        FMM["inventory_neutral_mm.rs (SHA-256 Locked) + lighter_inventory_mm / session.rs"]
    end

    subgraph LIVE["Active Live Runtime Shell (aleph-bins)"]
        BIN["Thin Active Runners (<= 600 LOC incl. submodules): app_harness + core_affinity + mlockall(CURRENT)"]
        LGW["LiveVenueGateway (MonotonicClock + Multi-Lane HTTP/WS + WAL)"]
    end

    subgraph REPLAY["Deterministic Replay & DST"]
        RBIN["cross_venue / maker_replay / DST Seed Runner"]
        SGW["SimVenueGateway (VirtualClock + Queue/429/CancelDelay + Faults)"]
    end

    subgraph CORE["Unified Same-Kernel Core (Zero IO / Zero Wall-Clock)"]
        ABI["aleph-abi + aleph-shm (12-Slot Matrix ABI · Miri & Single-Slot Loom Verified)"]
        DOM["aleph-domain (PriceTicks/SizeLots/SourceNs/ReceiptNs Newtypes)"]
        EXEC["aleph-exec (Draft -> Reserved -> Journaled -> Dispatched Typestate)"]
        STRAT["aleph-strat (SequentialBasis · QuantAlphaV2 · Track02Allocator · Track03Shield)"]
        ABI --> DOM --> EXEC --> STRAT
    end

    BIN --> LGW --> CORE
    RBIN --> SGW --> CORE
```

---

## 5. 四阶段实施路线图与验收门禁

### Phase 1（Day 1–3 · 安全纵深、可移植发布与双轨 CI 工业化）

1. **红队级加固密封盲测网关**：
   - 重构 [aleph_sealed_eval_gateway.py](../../scripts/aleph_sealed_eval_gateway.py) 与 [setup_aleph_vault.sh](../../deploy/sealed_holdout/setup_aleph_vault.sh)：网关以 `root:root 0755` 独立部署至 `/usr/local/libexec/aleph-sealed-eval.py`，启用 `/usr/bin/python3 -I` 与 `sudoers` `env_reset`；移除外部 `eval_command`、`--ledger`、`--skip-git-clean-check` CLI 入口，使用 `fcntl.flock(LOCK_EX)` 锁定 `/var/lib/aleph-vault/sealed_eval_ledger.jsonl` 并在 `/var/lib/aleph-vault/runs/<uuid>/`（`0700`）沙箱目录内运行白名单二进制；在 [test_claude_hooks.py](../../scripts/test_claude_hooks.py) 覆盖提权、环境变量注入、磁盘泄密、并发锁与重放拦截单测。
2. **可移植构建与全状态原子回滚**：
   - 更新 [build.rs](../../build.rs#L111) 支持 `ALEPH_PORTABLE_RELEASE=1` 相对 `$ORIGIN/../lib` 并加 `readelf -d` 零宿主路径断言；
   - 更新 [install.sh](../../deploy/oasis/install.sh)：补齐 `entropy_lighter_basis`、`arcus_rh_turnover` 二进制与 `$dest/systemd/*.service` 版本归档，扩展 [check-stopped-units.sh](../../deploy/oasis/check-stopped-units.sh) 覆盖全部实盘服务（防带仓位误重启 Feeder）；新增 `deploy/oasis/rollback.sh`（原子回切 `/opt/aleph-tx/current` 软链 + 恢复上一版 `systemd` unit + `daemon-reload`），并在 `/api/status` 健康检查失败时自动回滚；固化 [telemetry_store.py](../../deploy/oasis/telemetry_store.py) SQLite Expand-Only 迁移约束。
3. **离线/联网双轨 CI 与 SHM 形式化底座**：
   - 升级 [ci.yml](../../.github/workflows/ci.yml)（100% 离线确定性）：接入 `ruff check`、`pyright`（覆盖 `alephtx_research/` + `deploy/oasis/` + 核心 `scripts/`）、仓内相对路径/锚点断链检查、`cargo deny check licenses bans sources`、升级 `actions/setup-node@v5`；新增独立 `.github/workflows/security-audit.yml` 执行联网 `cargo audit` 与 `govulncheck ./...`；
   - 为 `shm_*_reader` 抽离对齐内存切片接口与 `#[cfg(loom)]` 原子层，落地固定 `nightly` 的 `Miri` 测试、单槽位 `Loom` 模型检验、`tests/zero_alloc_hotpath.rs` 线程局部 `thread_allocs == 0` 门禁，以及 `ws_codec` / `feeder/` 种子化模糊测试。

### Phase 2（Week 1–2 · 分层 Workspace、同核黄金对拍与全面接线）

1. **卫生门禁升级与 Step 1 Workspace 拆分（`crates/aleph-{abi,domain,shm,exec}`）**：
   - 先升级 [check_repo_hygiene.py](../../scripts/check_repo_hygiene.py#L90) 同时扫描 `src/` 与 `crates/` 并强制文件瘦身后同步下调 [file_size_ratchet.json](../../scripts/file_size_ratchet.json)；
   - 抽离底层四件套子 crate，落地 `#[inline]` 强类型 `PriceTicks` / `SizeLots` / `Bps` / `SourceNs` / `ReceiptNs` / `JournalNs`（保持 `[profile.release]` 与 `[profile.bench]` 开启 Fat LTO 确保跨 crate 零性能损耗）；
   - 将 [execution/mod.rs](../../src/execution/mod.rs) 订单/对冲主路径改造为消费型 Typestate（`DraftIntent -> RiskReservedIntent -> JournaledIntent -> DispatchedOrder`），将活跃演进栈 `#[allow(clippy::too_many_arguments)]` 压至 `< 5` 处（全仓 `< 10` 处）。
2. **同核抽象 `trait Clock` + `trait VenueGateway<C: Clock>` 与 Step 2.0 黄金对拍门禁**：
   - 清理活跃演进栈硬编码的 `Instant::now()`（不触碰冻结的 `inventory_neutral_mm.rs`）；
   - 让 [basis_replay.rs](../../src/strategy/basis_replay.rs) 直接用 `VirtualClock + SimVenueGateway` 驱动 [sequential_basis.rs](../../src/strategy/sequential_basis.rs)，并在关闭一切新策略开关的等价配置下通过 **Step 2.0 黄金基线对拍门禁**（在标准历史切片上与 P0 修复后参考仿真器账本净误差 `< 1e-6`）；
   - 用完整版 [app_harness.rs](../../src/runtime/app_harness.rs) + [transport/dual_exec.rs](../../src/transport/dual_exec.rs) 统一接管 `arcus_rh_turnover`、`arcus_xyz_basis`、`entropy_lighter_basis`、`track01_track02_shadow`，将各活跃入口（含附属子模块）精简至 `<= 600 LOC`。
3. **清零幽灵接线**：在黄金对拍通过后，将 `quant_alpha_v2.rs`、`track02_allocator.rs`、`track03_shield.rs`（含 `LeadVenueCancelShield` 与 `LagrangianTurnoverController`）全部接通主回放/执行内核并新增端到端合成集成测试。

### Phase 3（Week 2–3 · 三赛道确定性压测与未来密封裁决，严守 `HOLD`）

> **数据集与多重检验卫生红线**：`W35–W39` 为已消耗诊断样本；`W41` 已产出各自冻结方法学回执（`Phase4`/`MSTR`/`v5b`，严禁在其上二次调参）；每一次 `quant_research_runner.py` 在 `tokyo_selection_dev` 上的运行（含失败臂）必须单调递增 `methodology_inventory.ndjson` 全局试次计数 `M_cum`；唯有通过 5 项 [quant_breaker_suite.py](../../scripts/quant_breaker_suite.py) 与 [dead_hypothesis_gate.py](../../scripts/dead_hypothesis_gate.py) 的冻结候选，方可通过加固网关带完整 `M_cum` 惩罚一次性消费尚未触碰的未来密封窗（`W42+`/`W43+`）。

1. **Track 03**：同核验证 `S4_hold600s_only + LeadVenueCancelShield + LagrangianTurnoverController` 在 `cancel_delay_ms=300` 与 `50%` `strict_through` + `opposite_touch` 毒流下 `Core 4` 与 `ex-META` 双分组净现金转正边界。
2. **Track 02**：结合实测 `Arcus` `available_at_ms` 资金费率序列，验证 `SequentialBasisEngine + Track02Allocator` 在 `$1,000/$2,000` clip 与 `10/310` vs `feed250` 时延档上的孤儿率（`< 12%`）与 5 项 Breaker 存活率。
3. **Track 01**：仅保留 RWA 行业中性残差 Maker 模式（`quant_alpha_v2`）在 `selection_dev` 做 Purged CV 检验，未过门槛绝不消耗密封窗口。

### Phase 4（Week 4+ · 确定性混沌仿真与东京微秒级治理）

1. **单种子混沌仿真（DST）**：在 `VirtualClock + SimVenueGateway` 上运行 `--seed <u64>` 随机故障流（WS 乱序/断连、429/502、部分成交与撤单竞态、随机进程崩溃 + WAL 重启恢复），强制每步校验资金守恒与零孤儿仓位。
2. **全链路观测与节点优化**：无锁 `HdrHistogram` 6 段延迟直方图、Go Feeder / [monitor.py](../../deploy/oasis/monitor.py) loopback-only Prometheus `/metrics`、`aleph-perp-capture-*` / `monitor` systemd `WatchdogSec=`（实盘交易 unit 严禁 `Restart=always` 自动无脑重启），以及 `oasis-tokyo` `CPUAffinity` + `mlockall(MCL_CURRENT)` + `LimitMEMLOCK=infinity` 落地。

---

## 6. 世界级标杆退出验收标准（KPI Exit Gates）

- **架构与体积**：冻结文件 [inventory_neutral_mm.rs](../../src/strategy/inventory_neutral_mm.rs) SHA-256 保持 `ce0930d3...` 零变动；底层四件套 `crates/aleph-{abi,domain,shm,exec}` 独立编译测试通过且 [check_repo_hygiene.py](../../scripts/check_repo_hygiene.py) 100% 覆盖 `src/` + `crates/`；活跃演进交易入口（含子模块）`<= 600 LOC` 且共用 `app_harness` 与 `VenueGateway<C: Clock>`；全仓 `#[allow(clippy::too_many_arguments)]` `< 10` 处；新模块幽灵接线 `== 0`。
- **安全与发布卫生**：`aleph-sealed-eval` 满足 `/usr/local/libexec` `root` 属主 + `python3 -I` + `0700` 运行沙箱 + `flock` 独占账本 + `M_cum` 自动注入；[pyproject.toml](../../pyproject.toml) 覆盖 `alephtx_research/` + `deploy/oasis/` + 核心 `scripts/`（`ruff` + `pyright` 0 错）；离线 CI 与联网安全审计双轨全绿；发布二进制 `readelf -d` 0 宿主路径且 `rollback.sh` 通过软链+systemd 双回滚演练。
- **确定性与延迟**：同核重构通过 Step 2.0 黄金对拍（净误差 `< 1e-6`）；`shm_*_reader` 经对齐切片 `Miri` + 单槽 `Loom` 验证；线程局部报价热路径测试 `thread_allocs == 0`；单种子 DST 混沌测试在多随机故障种子下 100% 满足资金与敞口不变量。
