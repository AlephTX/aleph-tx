# W41–W43 组合名义上限口径勘误与语义拆分说明（2026-12-02）

> **边界声明**：本说明为只读语义勘误与字段映射补充，**不修改任何已冻结的 `W41–W43` 预登记 JSON 原件**；三条赛道继续严格维持 **`HOLD`**。

## 1. 背景与口径冲突根因

在 [`src/strategy/basis_replay.rs`](../src/strategy/basis_replay.rs) 的原实现中，`PortfolioBasisReplayReport` 仅输出两项峰值指标：

- `peak_portfolio_gross_notional_usd`：按逐帧实时盯市中间价（MTM mid）计算的已成交组合总名义敞口 `sum(|inv_primary| * pm + |inv_hedge| * hm)`。
- `peak_portfolio_reserved_gross_notional_usd`：在实时 MTM `portfolio_gross` 之上叠加在途入场限价预留与未确认撤单入场预留（in-flight + pending-cancel entry reservation）。

在 `W35–W39` 历史回放诊断中，即使每笔开仓准入（entry admission）均严格满足 `reserved_before + 2 * candidate_usd <= cap`（零越界开仓），持仓后标的价格仅发生 `+0.5%` 的正常日内波动，就会使 MTM 含浮盈亏的 `peak_portfolio_reserved_gross_notional_usd` 抬升至 `$500.54`–`$502.72`（以 `cap = $500` 为例）。若对含 MTM 波动的字段直接施加零容差硬断言 `<= cap + 0.01`（`strict_reserved_within_cap`），会在 `W41–W43` 盲测裁决时产生与开仓风控无关的误杀。

## 2. 语义拆分与向后兼容字段映射

为在不破坏 `v5b` 与冻结 `W41–W43` `forward.py` 解析兼容性的前提下消除门禁歧义，`PortfolioBasisReplayReport` 保留原有两项字段的语义与 JSON 字段名 `100%` 不变，并新增两项正交增量字段：

| 字段名（JSON Key） | 口径定义（Semantics） | MTM 漂移影响 | 对应门禁阈值（Gate Bound） | 兼容性说明 |
| --- | --- | --- | --- | --- |
| `peak_portfolio_entry_reserved_gross_notional_usd` | **入场准入瞬时建仓成本 + 在途预留峰值**：`sum(|inv_primary| * primary_cost + |inv_hedge| * hedge_cost) + in_flight_entry_notional`（按建仓成本与在途入场预留逐帧取峰，不含后续 MTM 盯市漂移） | **不受后续 MTM 价格漂移影响** | **严格准入红线**：`<= cap + 0.01` | 新增字段，映射原预登记 `strict_reserved_within_cap` |
| `peak_portfolio_reserved_gross_notional_usd` | **MTM 盯市已成交 + 在途预留峰值**：`current_gross_notional_usd() + in_flight_entry_notional` | **包含持仓后 MTM 波动** | **MTM 波动容差**：`<= cap * 1.02`（同时超 `cap` 时自动拒新单） | 语义与 JSON 名称 `100%` 保持不变 |
| `peak_portfolio_gross_notional_usd` | **MTM 盯市已成交组合总名义峰值** | **包含持仓后 MTM 波动** | **MTM 波动容差**：`<= cap * 1.02`（`gross_within_2pct_mtm`） | 语义与 JSON 名称 `100%` 保持不变 |
| `mtm_drift_above_cap_events` | **纯 MTM 越界计数**：MTM `portfolio_gross` 或 `portfolio_reserved_gross` 超过 `cap`、但建仓成本预留仍 `<= cap + 0.01` 的时间步数 | 用于量化 MTM 漂移贡献 | 诊断计数（辅助验证无非法超额开仓） | 新增字段 |

## 3. 盲测裁决与 Opt-In 压测开关约束

1. **盲测门禁解耦（不改动冻结预登记原件）**：
   - `W41–W43` 预登记原件中的 `strict_reserved_within_cap` 裁决口径对应 `peak_portfolio_entry_reserved_gross_notional_usd <= cap + 0.01`；
   - `gross_within_2pct_mtm` 及含 MTM 预留检查对应 `peak_portfolio_gross_notional_usd <= cap * 1.02` 与 `peak_portfolio_reserved_gross_notional_usd <= cap * 1.02`。
2. **默认零变更保证（Bit-Identical Default）**：
   - 新增配置字段 `synthetic_rate_limit_bursts`（`Vec<SyntheticRateLimitBurst>`）、`jitter_seed`（`Option<u64>`）、`order_delay_jitter_ms`（`u64`）、`quota_priority`（`Option<PortfolioQuotaPriorityConfig>`）以及每标的 `max_notional_usd_override` / `clip_usd_override` 均采用 `#[serde(default)]`；
   - 在默认值（empty / `None` / `0`）下，回放交易序列、成交量、费用、PnL 及原峰值指标与改动前 **比特级一致**，确保不污染 `W41–W43` 基线对照。
3. **Opt-In 压力与配额优先级用途**：
   - `synthetic_rate_limit_bursts` 用于注入交易所 `HTTP 429` 突发冷却（触发 `ReplayLegBudget::record_rate_limit(now_ms)`，`60s` 冷却期拦截新开仓同时严格放行平仓与孤儿减仓）；
   - `jitter_seed` + `order_delay_jitter_ms` 通过确定性 `SplitMix64` 为订单延迟注入可控异尾 RTT 抖动；
   - `quota_priority` 在共享 L1 配额利用率超过 `high_water_pct` 或剩余组合名义额低于 `notional_reserve_frac` 时，要求额外 `high_water_extra_edge_bps` 净边缘方可准入新单。
