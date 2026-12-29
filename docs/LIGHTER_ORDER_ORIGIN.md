# Lighter Core 发单程序离线核对

先用账户持仓、终态订单和成交回溯到最近一次零仓，再逐单查哪个进程实际签署了创建交易。两步分开记录。仓位、成本与成交一致只支持第一步。第二步缺少独立的进程凭据或创建凭据时，归属保持未知。

[核对器](../scripts/lighter_origin.py) 只处理调用者已经核对过的内存记录。没有网络、文件、凭据或交易接口。例子见[合成测试](../scripts/test_lighter_origin.py)。不要把账户、日志、哈希、密钥或真实记录贴进报告及测试。此工具不能解除交易阻断。

## 查找发单记录

下表按源码中的写入路径整理。先在受控环境核实历史机器、实际运行的构建、启动实例、账户和市场，保留轮转前后的完整顺序。日志路径可由配置覆盖。不得把现有进程、提交时间或文件路径当作当时部署的证据。

| 路径 | 可核对的记录 | 证据边界 |
|---|---|---|
| [Entropy 和 TradeXYZ](../src/runtime/runners/entropy_lighter/live_exec.rs)、[Arcus](../src/runtime/runners/arcus_lighter/live_exec.rs) × Core | [session_start](../src/strategy/sequential_basis.rs) 的 track 为 `sequential_basis`，venue 分别为 `entropy_x_lighter`、`trade_xyz_x_lighter`、`arcus_x_lighter`。默认日志配置为 `state/entropy_lighter_basis_journal.ndjson`。Core 的 context 中也使用历史字段名 `lighter_rh_market_id` | 用同一会话内的本地 `client_id` 串起预写、签名、提交和终态。格式为 `l-<4 位十六进制 epoch>-<12 位十六进制序号>`。该字符串不会原样成为交易所的整数 COI |
| [队列做市](../src/runtime/runners/lighter_queue/live_ops.rs) | `state/lighter_queue_mm_journal.ndjson` 中 track 为 `track03_lighter_queue_mm`。本方 `intent_pending_create.client_id` 为十进制 COI，kind 区分开仓、只减仓、停机 IOC | 只核对 `venue=core`。默认域为 Robinhood。签名前置钩子记录 COI，缺少本地创建哈希时仅列为候选 |
| [库存做市](../src/bin/lighter_inventory_mm/session.rs) | [交易逻辑](../src/strategy/inventory_neutral_mm.rs) 用批量下单，常规报价受 `use_post_only` 控制。[批单日志](../src/live_hedge/journal.rs) schema 3 的 `lighter_create_batch` 携带 session、network、账户、市场、`client_order_ids` 和 `prepared_at_ms` | 当前实际会话写 schema 2。schema 3 为[离线试验](LIVE_TRADING.md)，缺记录无法排除该程序。即使有记录也只表示准备提交。清理 IOC 需单独核对 |
| [单笔 REST](../src/exchanges/lighter/trading.rs) 和[预写钩子](../src/exchanges/lighter/trading/pre_send.rs) | 受控进程日志可查短语 `Signed … order`、`tx_hash=`、`coi=`、`Order submitted`。双边 place_batch 可见 `Batch submitted` | WebSocket 和其他批量路径未必有同样短语。恢复及独立清理命令也会使用下单客户端。仅凭 IOC 或某段日志缺失无法定位进程 |
| [Arcus × Robinhood](../src/runtime/runners/arcus_rh/live_ops.rs) | `signed_pre_send` 的 `order_id` 可能存十进制 COI | 链 466324，排除在 Core 主网 304 核对之外 |
| [账户遥测](../src/telemetry_sink.rs) | `client_order_id`、`order_index`、`trade_id` 结合账户、市场和会话查重 | 共享账户会让旁观者收到同一成交。nonce 高水位只有链、密钥槽与最高 nonce，无法重建旧单。两者均不能替代发单端记录 |

在顺序基差程序中，`intent_pending_create` 的 venue 为 `lighter`，side 为 `BUY` 或 `SELL`。签名后发送前写入 `intent_accepted202`，status 格式为 `signed_pre_send:coi=…;qty=…;price=…`。此时 `order_id` 存签名得到的交易哈希。成功提交时再写 `submitted:coi=…`，HTTP 状态为 200。事件名里的 202 不能证明已发送、已接受或已成交。保留每条回执，遇到冲突停止归因。签名前后都可能有进程中断。

## 历史版本线索

- `6eed2433` 的 `src/lighter_orders.rs` 从 1 开始递增，`9c9b6065` 改用 Unix 秒。`1fbb4a97` 的 `src/lighter_trading.rs` 使用 Unix 秒和原子计数器，`afb95bed` 将其移至交易所模块。
- `181ff8d3` 改用启动时 Unix 毫秒。`24bfc289` 起，每个新交易客户端从随机 UUID 的低 47 位加一开始，后续逐单递增。合法[整数范围](../crates/aleph-domain/src/ids.rs) 为 1 到 2⁴⁸−1，起点范围不能限制后续订单。连续、接近启动时间、相同序号均不足以判断程序。
- 历史 `examples/{adaptive_mm,inventory_neutral_mm}.rs` 和旧 `lighter_adaptive_mm` 也调用共同客户端。早期 Go 示例 `2e0ac29c:feeder/cmd/simple_mm.go` 用 Unix 纳秒构造请求，当时签名仍是占位实现。没有交易所成功创建记录就不能据此归因。
- [订单编码](../src/exchanges/lighter/trading.rs) 的 type 和 TIF 对为普通限价 (0,1)、只挂单 (0,2)、限价 IOC (0,0)、市价 (1,0)。这些组合由多条路径共享。

## 内存输入与结论

调用 `correlate(account=…, market=…, orders=…, trades=…, sources=…, creations=…)`。每组列表最多 4096 条，按受控来源投影，不含密钥、令牌、签名原文。缺少某类独立记录时传入空列表，禁止从同一订单或成交反填其他来源。

1. `orders` 和 `trades` 只含已核对的最近零仓以来的全部成交及其终态订单。排除无成交订单。每笔成交按买卖双方账户选出恰好一个本方，再用本方 `ask_id` 或 `bid_id` 关联 `order_index`，用同侧 `ask_client_id` 或 `bid_client_id` 检查 COI。数量、价格和名义金额按十进制字符串精确核对。该函数不负责分页、时间新鲜度或重建持仓。
2. `sources` 每笔候选含 `account_index, market_id, chain_id, order_index, binary_sha256, process_sha256, started_at_ms, session, pending`。其中 order_index 仅是调用者提出的待查对象。binary 摘要来自实际运行文件，process 摘要来自独立保全的进程启动记录，包含主机、启动实例、程序及日志绑定。需在函数外核验来源与时间。session 和 pending 使用原始事件字段。顺序基差另需 `signed`，有提交或终态时附上 `submitted` 和 `terminal`。同一订单出现多个候选时一起传入，不能挑选其中一条。
3. `creations` 使用独立核实的交易所创建记录投影。要求 `event=create_order`、`chain_id=304`、`tx_hash, created_at_ms, owner_account_index, market_index, order_index, client_order_index, nonce, is_ask, reduce_only, type, time_in_force, initial_base_amount, price`。金额用十进制字符串。支持 64 或 80 位小写十六进制交易哈希，可带 `0x` 前缀。成交的交易哈希可能属于对手方，不能充当本方创建凭据。没有独立映射就留空。
4. `status=unverified` 表示输入不足以进行一致核对或存在冲突。`diagnostic_only` 下，`any_sender_candidate` 只表示出现候选，`any_create_hash_join` 只表示至少一笔哈希关联。完整关联还要求每笔都有同侧非零 COI、所有订单 COI 唯一、每条成交为普通交易。`single_process_join` 仅表示提供的数据指向同一进程会话。函数无法自行验证日志来源、进程真实性、遗漏的其他发单端或交易所凭据真伪。`origin_strategy_verified`、`provenance_verified` 和 `live_authorized` 始终为假。

运行 `python3 -BS scripts/test_lighter_origin.py` 可用合成记录复核。不得在实盘试单、撤单或制造失败来验证归属。

## 单笔主动成交与独立交易查询

对于已确定全为本方主动成交的单一订单，可进一步调用下方函数。独立查询应由受控调用者按成交哈希读取正确网络的 `GET /tx`，同时核实市场精度和当时的签名槽登记。调用者负责确认原始响应、网络、时间与登记范围。函数自行执行的操作限于内存计算。

```python
result = correlate_taker_tx(
    account=account,
    market=market,
    order=order,
    trades=order_fills,
    tx=independent_tx_response,
    expected_key_slot=registered_slots,
    price_decimals=price_decimals,
    size_decimals=size_decimals,
)
```

`expected_key_slot` 接受一个整数或一组不重复整数的列表。只传槽号，禁止传入密钥。不得将交易响应中的槽号用作预期值。传入本单的全部成交，不能只挑出其中的主动成交片段。不要打印输入、异常内容或原始响应。

| 布尔诊断项 | 成立条件 |
|---|---|
| `taker_order_matched` | 本单所有普通成交都明确属于本方主动侧，账户、订单号、非零 COI 和终态成交数量及金额一致 |
| `create_tx_hash_matched` | 独立响应满足 code 200、type 14、status 3，交易哈希为 80 位十六进制，并与每个成交片段的哈希一致 |
| `create_scope_matched` | 交易外层与 info 中的账户、签名槽一致，并且市场和 COI 对应本单 |
| `taker_tx_matched` | info 是无重复字段的单笔创建对象。方向、价格和初始数量的整数缩放、类型、有效期策略、只减仓标志均吻合。交易外层如有 nonce 也与 info.Nonce 一致 |
| `expected_slot_match` | 上一项成立且签名槽属于独立登记的集合。即使匹配，仍可能由共用同一槽的不同程序发单 |
| `order_nonce_equal` | 完整核对后单独比较订单 nonce 与交易 Nonce 的数值。两字段各自保留，禁止用相等或不等判断订单归属 |

兼容订单缺少 `side` 或该字段恰好为空字符串的情形。非空时必须与 `is_ask` 对应的 `buy` 或 `sell` 完全一致。无论是否有 side，都要求布尔 `is_ask`、成交账户方向及精确数量通过核对。仓位复盘、主动成交的交易字段核对和进程归属有不同的证据要求。函数不解释未核实的 `event_info`。若 `status=unverified`，已通过的前段标志仅用于定位问题，后段 false 表示未通过核验，不能据此判定签名槽冲突。只有 `taker_tx_matched=true` 时才解读槽号和 nonce 的比较结果。
