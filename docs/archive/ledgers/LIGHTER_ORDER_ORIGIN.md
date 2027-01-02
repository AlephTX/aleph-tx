# Lighter Core 发单程序离线核对

先用账户持仓、终态订单和成交回溯到最近一次零仓，再逐单查哪个进程实际签署了创建交易。两步分开记录。仓位、成本与成交一致只支持第一步。第二步缺少独立的进程凭据或创建凭据时，归属保持未知。

[核对器](../scripts/lighter_origin.py) 只处理调用者已经核对过的内存记录。没有网络、文件、凭据或交易接口。例子见[合成测试](../scripts/test_lighter_origin.py)。不要把账户、日志、哈希、密钥或真实记录贴进报告及测试。此工具不能解除交易阻断。

## 单独核对 Core 活动订单

在受控主机用已绑定的账户执行只读采样。先后取得账户、首次新建的全账户订单订阅快照、全账户活动订单、目标市场活动订单、第二次新建的全账户订单订阅快照和末次账户。保持两次订阅独立，收到限流就停止。采集端须核对请求范围、响应日期、时钟和数据完整性，在解析时拒绝重复 JSON 字段。原始响应和账户标识均留在内存。

[核对函数](../scripts/lighter_exposure_review.py) `review_order_snapshots` 适用于只有一个非零永续仓位的事件复盘。整个采样不超过 20 秒。两个账户截面的交易时刻及仓位须一致，账户和每个市场的相关订单计数须为零。两个 REST 查询均须完整且为空。仅接受同一账户 `subscribed/account_all_orders` 中的空字典，更新消息或断线后的旧缓存无效。

`empty_at_samples` 只描述这些采样时点。它无法确认两次采样之间的活动、本地未决意图、其他账户或仓位的来源。别把结果写回持续监控的 `orders_verified` 或用来清除敞口告警。

## 查找发单记录

下表按源码中的写入路径整理。先在受控环境核实历史机器、实际运行的构建、启动实例、账户和市场，保留轮转前后的完整顺序。日志路径可由配置覆盖。不得把现有进程、提交时间或文件路径当作当时部署的证据。

| 路径 | 可核对的记录 | 证据边界 |
|---|---|---|
| [Entropy 和 TradeXYZ](../src/runtime/runners/entropy_lighter/live_exec.rs)、[Arcus](../src/runtime/runners/arcus_lighter/live_exec.rs) × Core | [session_start](../src/strategy/sequential_basis.rs) 的 track 为 `sequential_basis`，venue 分别为 `entropy_x_lighter`、`trade_xyz_x_lighter`、`arcus_x_lighter`。默认日志配置为 `state/entropy_lighter_basis_journal.ndjson`。Core 的 context 中也使用历史字段名 `lighter_rh_market_id` | 用同一会话内的本地 `client_id` 串起预写、签名、提交和终态。格式为 `l-<4 位十六进制 epoch>-<12 位十六进制序号>`。该字符串不会原样成为交易所的整数 COI |
| [队列做市](../src/runtime/runners/lighter_queue/live_ops.rs) | `state/lighter_queue_mm_journal.ndjson` 中 track 为 `track03_lighter_queue_mm`。本方 `intent_pending_create.client_id` 为十进制 COI，kind 区分开仓、只减仓、停机 IOC | 只核对 `venue=core`。默认域为 Robinhood。签名前置钩子记录 COI，缺少本地创建哈希时仅列为候选 |
| [库存做市](../src/bin/lighter_inventory_mm/session.rs) | [交易逻辑](../src/strategy/inventory_neutral_mm.rs) 用批量下单，常规报价受 `use_post_only` 控制。[批单日志](../src/live_hedge/journal.rs) schema 3 的 `lighter_create_batch` 携带 session、network、账户、市场、`client_order_ids` 和 `prepared_at_ms` | 当前实际会话写 schema 2。schema 3 为[离线试验](LIVE_TRADING.md)，缺记录无法排除该程序。即使有记录也只表示准备提交。清理 IOC 需单独核对 |
| [单笔 REST](../src/exchanges/lighter/trading.rs) 和[预写钩子](../src/exchanges/lighter/trading/pre_send.rs) | 受控进程日志可查短语 `Signed … order`、`tx_hash=`、`coi=`、`Order submitted`。双边 place_batch 可见 `Batch submitted` | WebSocket 和其他批量路径未必有同样短语。恢复及独立清理命令也会使用下单客户端。仅凭 IOC 或某段日志缺失无法定位进程 |
| [Arcus turnover](../src/runtime/runners/arcus_rh/live_ops.rs) | `signed_pre_send` 的 `order_id` 可存十进制 COI。检查启动时的 [lighter_domain 与链选择](../src/runtime/runners/arcus_rh/preflight.rs) | 自 `870ca382` 起，`arcus_rh_turnover` 也支持 Core 主网 304。只有确认是 Robinhood 链 466324 的实例才可排除。两种实例均可能记录 `lighter_rh` |
| [账户遥测](../src/telemetry_sink.rs) | `client_order_id`、`order_index`、`trade_id` 结合账户、市场和会话查重 | 共享账户会让旁观者收到同一成交。nonce 高水位只有链、密钥槽与最高 nonce，无法重建旧单。两者均不能替代发单端记录 |

在顺序基差程序中，`intent_pending_create` 的 venue 为 `lighter`，side 为 `BUY` 或 `SELL`。签名后发送前写入 `intent_accepted202`，status 格式为 `signed_pre_send:coi=…;qty=…;price=…`。此时 `order_id` 存签名得到的交易哈希。成功提交时再写 `submitted:coi=…`，HTTP 状态为 200。事件名里的 202 不能证明已发送、已接受或已成交。保留每条回执，遇到冲突停止归因。签名前后都可能有进程中断。

### 旧版顺序基差的双市场核对

旧版本可能在公共状态目录下按路线另建子目录，且文件名由配置覆盖。盘点时同时核对工作目录、配置中的 `journal_path`、服务专用目录和获准访问的轮转文件。例如 [Arcus 示例](../config.arcus_lighter_basis.example.toml) 使用 `state/arcus_lighter_mu_journal.ndjson`。只查以服务名命名的目录会漏掉公共目录下的记录。执行偏差日志也可能来自影子运行，不能代替签发日志。

先从最近零仓界线重建 Core 成交。逐笔使用同侧客户订单号、独立查询的创建交易和实盘会话中的发送前签发记录做唯一匹配，再核对原始方向、数量、价格、提交回执和终态。旧版会话头和主腿可能都沿用 Entropy 标签。保留原标签，另以同一会话内主腿客户号、交易所订单号、市场、方向、累计成交量和先后顺序核对 Arcus。仅靠市场名、时间邻近或反向数量不足以定位程序。

将路线判断与进程判断分别记录。交易所订单与成交时钟矛盾时，继续保留时间冲突。缺失历史构建和启动实例时，保持进程归属未验证。原始记录及标识不得进入版本库或报告。

### 追查最后一次成交后的遗留仓位

1. 从同一 `session_start` 逐个客户订单号还原到停机标记。将已证终态按买卖方向累加，对照最新独立持仓和 `shutdown_unverified` 的仓位审计。旧版单笔终态可能早于本笔成交入账。不能拿最后一笔的仓位字段直接代替合计，也不能拿未决计数推算未决订单数。
2. 分开核对只见签名、已提交、已证终态和 `pre_submit_failed`。连接在回执前断开时，按签名哈希核对交易，再查同一客户订单号的活跃订单、历史订单和逐笔成交。查无记录不能释放预留，后一笔提交前失败也不能解释前一笔的结果。
3. 结合[发单处理](../src/runtime/runners/arcus_lighter/live_exec.rs)、[停机复核](../src/runtime/runners/arcus_lighter/shutdown.rs)及交易跟踪器核对只减仓失败。上一笔结果未明时，跟踪器可能要求先完成对账。除非有同一实例的失败原因，仍须保留前置读仓失败等可能。不得清除跟踪标记或用手工填入的仓位替代证明。
4. 用同一主腿客户号核对成交后的行情记录，再核对启动窗口的可执行文件、构建摘要和调用实例。正常成交可有行情记录，停机减仓未必有。缺少行情记录不能单独划定停机边界。

复查 Arcus 时分别按订单号和成交号单查，并与列表逐字段比对。按[订单](https://docs.arcus.xyz/api-reference/public/get-order-status.md)和[成交](https://docs.arcus.xyz/api-reference/public/get-fill-by-id.md)的微秒字段检查创建、成交与更新的先后。即使单查一致，也不能用相同的序列号覆盖时间矛盾。保留数量核对结果，隔离有冲突的时序样本。

新版本在停机减仓失败时可留下 `lighter_stop_stage`。见[停机诊断](../src/runtime/runners/arcus_lighter/shutdown.rs)。

| 标记 | 可确认的阶段 |
|---|---|
| `position_read` | 提交前取仓失败 |
| `tracker_reconciliation` | 本地跟踪器明确要求先做对账 |
| `order_pre_submit` | 下单接口返回提交前错误，仍须检查签名及持久化回调 |
| `signed_journal` | 签名后进入日志回调，追加记录报错 |
| `post_sign_error` | 签名后出错，送达和成交需独立验证 |

标记只描述当次失败的阶段。缺少标记时保留未知，不能用新版分类补写历史，也不能凭标记释放预留或重发。

`lighter_stop_signing` 将签名观测和日志回调分开。`not_observed` 表示未取得签名时间点，`signed_before_callback` 表示已观测签名但未见回调结果，`append_failed` 和 `appended` 分别表示回调报错、返回成功。都不能据此推断送达。针对仅有意图和失败终态两行的减仓，离线检查拒绝 `appended`、互相矛盾或重复的标记，并分别限制减仓前、后的历史查询记录为至多五条、三条。

在 `shutdown_unverified` 中分别检查 `lighter_history_before` 与
`lighter_history_after`。每个列表按实际查询先后保留分类，分别对应减仓前与减仓后的核验。
只采集原路径已经发起的查询，空列表不写入日志。缺少标记的旧日志不能推断查询成功。

| 结果 | 复核解释 |
|---|---|
| `ws_complete` / `rest_complete` | 每个请求编号在对应账户和市场有唯一终态。仍需核对委托数量、持仓水位与挂单。 |
| `ws_gap` / `rest_gap` | 返回记录不足、有冲突或未终结。恢复连接本身不能证明断线期间的订单终态。 |
| `rest_blocked` | 本地 WAF 保护阻止本轮 REST 请求。保留保护。 |
| `rest_error` | REST 查询报错。此时无法从历史结果判断订单是否成交。 |

在受控侧完成来源、账户、市场和唯一会话绑定后，可把同一会话按原始顺序传入
`lighter_stop_review.review_stop_trace(records)`。该函数只返回固定分类。
它要求先有已签名、无回执且未见终态的普通 IOC，随后是另一个客户号的只减仓 IOC，
后者仅有意图和零成交的 `pre_submit_failed`。检查失败或存在矛盾时返回 `unverified`。
只保留汇总结果，不导出身份、哈希、原始报错或流水。

`e33be142_normalization` 只用于复核该旧版。先独立确认版本、同一交易客户端和市场。
预检和交易客户端可能分别读取精度。复核函数对价格与数量各枚举 0 至 12 位，
用前一笔已签 IOC 的归一化值排除不相容的精度，再按该版本的方向取整、近整数修正和编码范围复算。
只有价量均有确定相容的候选且所有可能精度都通过才返回 `all_compatible_scales_pass`。
空候选、精度越界或任一候选失败都返回 `unknown`。此结果不证明当次请求已进入下单函数。

该版本在下单前先写入意图，再读仓。前置读仓失败与本地对账拦截均可记录为
`pre_submit_failed`。已确认同一 WS 实例时，可结合该次减仓的传输路径继续区分。
前次回执不明会让订单跟踪器要求对账。只减仓在未提供独立仓位证明时仍受该保护，
第一次检查发生在同步 nonce 和签名前。该版本的 WS 和 REST 路径在签名后、日志回调前还会复查准入。复查失败或日志回调出错也可能没有成功写入的 `signed_pre_send`。仅凭缺行无法确定是否已签名。历史终态若同时报告成交量和成交额，两者应同为零或同为正。
矛盾时保留未决和风险预留。缺失成交额不能推导出均价。

`e33be142_stop_path` 将断线前的 Lighter 意图、Arcus 停机减仓和随后失败的
Lighter 减仓按同一会话的连续流水号关联。核对 Arcus 回执与全成终态，再比较
Arcus 成交入账前、Lighter 减仓失败和最终停机时的三份引擎快照。
只有 Arcus 余量归零、Lighter 减仓方向和数量恰好抵消原余量、后两份快照的
风险预留保持一致等条件都成立，才返回 `arcus_fill_lighter_engine_unchanged`。
旧版存在未结预留时，即使读仓成功也可能不更新引擎。这里不能据此推断交易所持仓。

### 断线之前已经确认的净仓

`e33be142` 的 `arcus_lighter/live.rs` 用零值初始化本进程的
[`OwnedPositions`](../src/runtime/runners/entropy_lighter/owned_positions.rs)。
旧版 `live_exec.rs` 先检查减仓量没有超过本地已确认的同向净仓，再执行风险检查并写意图。
普通订单只有执行成功后才累计实际成交，等待回执的争议单留在未决预留内。
停机对账补记的成交还需要独立核验其停机终态。

`e33be142_owned_replay` 按完整会话的原始顺序重算争议单之前的 Lighter 净成交。
每笔仅接受同一市场的 IOC 意图、发送前回调写入的签名结果、提交回执与终态四条记录。
逐笔比对客户订单索引、交易哈希、方向、数量及限价，要求签名索引连续且哈希不重复。
买入累加、卖出扣减，部分成交只计已成数量。出现缺行、重复、交错、不可解释的状态、
减仓超额或交易标识冲突时保留 `unknown`。该严格子集不接受仅凭停机补记的终态。
只有先前净额与停机减仓的方向相反、数量完全相等，且满足上述双腿快照条件，
才报告 `prior_net_matches_reduction`。这表示原有已确认成交足以解释本地减仓目标。

`e33be142_disputed_effect` 仅回答假设争议 IOC 全部成交、未发生其他仓位变动时，
上述净仓会怎样变化。结果依次为同向增加 `would_increase`、反向减小 `would_reduce`、
抵消至零 `would_flatten`、穿过零点反向 `would_reverse`。同向时部分成交也会增加风险。
该推演不把争议单计入确认净额。即使今天的余额与此前本地净额相等，仍需独立排除中间的
抵消交易或其他仓位变动，且无法仅凭余额区分未送达、被拒和零成交撤销。不得据此核销未决。

### 停机查询与减仓失败

`e33be142_poll_clock` 另行检查墙钟跨度能否容纳前四次、后两次各 200 毫秒的等待。
`compatible` 不证明任何一次查询成功。若墙钟发生回拨，保留流水核验结果，
单独报告等待时长不足。缺少同一调用的传输记录时，仍须保留前置读仓失败和对账拦截两种可能。

在确认运行的是 `e33be142` 且两次意图共用同一交易客户端和跟踪器时，可使用
`e33be142_same_client_candidates`。它要求 WS 读阶段断线、旧版归一化成立、
双腿减仓流水与快照一致，且没有新版阶段标记。该路径中断线会要求对账。
若减仓前置读仓成功，首次跟踪器准入会在 nonce 同步、签名和发送之前拒绝请求。
旧日志未保存第二笔的原始错误。`e33be142_read_timeout_clock` 仅比较墙钟跨度与
旧版 15 秒完整请求超时，短于该值仍可能是快速读仓失败。不能据此填写实际失败阶段。

独立复核可用 [accountOrders](https://docs.lighter.xyz/api/orders/accountorders.md)
查询原签名记录的客户订单索引。同一账户、市场和会话中已经成交的订单应作为阳性对照。
批量与单索引查询若连对照都缺失，历史覆盖尚未建立。仍需核实原生订单身份、终态、
成交量、交易水位和当时的仓位增量。活动订单为空、当前仓位稳定或交易哈希查不到都不能代替这些证据。

### 用上一笔已确认交易复核停机后的序号

仅在同一受控现场已具备完整原始输入时调用
`lighter_stop_review.review_stop_nonce`。只读复核本身不联网。
若日志、交易响应与账户快照分存，保留各自的核查结果，缺一项就不能声称完成联合复核。
不得跨机器复制账户记录、交易哈希或签名材料以拼接结果。

```python
verdict = review_stop_nonce(
    records, account=account, market=market, expected_key_slot=registered_ioc_slot,
    price_decimals=price_decimals, size_decimals=size_decimals, tx=previous_tx,
    before=first_read, position=position_read, after=second_read,
)
```

- `records` 沿用本页的完整会话输入，限定已核实的 `e33be142` 主网实例。
  独立确认账户、市场、当时 IOC 使用的整数签名槽和交易客户端的价量小数位。
  旧版本的会话头使用 `entropy_x_lighter`，不能仅凭该标签推断程序身份。
- `tx` 为争议 IOC 之前紧邻的上一笔已确认、有正成交的 Lighter IOC 的独立
  `GET /tx` 响应。要求 `code=200`，交易对象可以平铺或位于 `tx` 内，`info` 保留原始
  JSON 字符串。按交易哈希、交易类型和状态、账户、市场、签名槽、客户订单索引、
  限价、数量、方向、只减仓与到期策略核对。若上一笔不合格，不向前挑选另一笔。
- `before` 和 `after` 分别是两次独立的 `nextNonce` 查询。两者字段均为
  `account_index, api_key_index, started_ns, ended_ns, reply`。
  `reply` 只含整数 `code=200` 和 `nonce`。同一份结果不能拆成两次读取。
  `position` 为独立权威仓位读取，字段为 `account_index, market_id, started_ns, ended_ns, net`，
  其中 `net` 为带方向的十进制字符串。三次请求使用同一 Unix 纳秒时钟，全部晚于停机，
  严格依次完成，不得重叠或共用边界。该离线检查要求总跨度至多 60 秒。
  调用方还需核实原始数据来源、网络、响应新鲜度、请求参数、时间可信度及重复字段。

只有上述条件成立、两次读数相同且均大于对照交易的 `info.Nonce` 时，才返回
`diagnostic_only`。检查结果分别记录稳定读数等于对照值加一或大于对照值加一，
以及仓位是否与断线前本地确认净额一致。失败时返回 `unverified`，各项布尔值均为假。
交易所订单字段 `nonce`、客户订单索引、交易 `info.Nonce` 和接口返回的
`nextNonce` 不能互换。后者按账户和签名槽查询，不区分市场或发单进程。

旧版在确认前一笔交易后更新已提交序号的高水位。同一实例、同一签名通道
持续有效时，下次创建的签名前检查要求序号高于该水位，未要求连续。
因此相邻的客户订单索引不能证明争议交易实际签名序号恰为前值加一。
读数前移也可能来自同槽的其他操作。旧版与当前
[普通创建路径](../src/exchanges/lighter/trading/ws_ext.rs)
均在序号同步与签名前检查订单跟踪器。当前针对同一撤单内容的重试条件
不适用于 IOC 创建。停机后读到的序号无法定位当时首先发生的是前置读仓失败
还是本地对账拦截。无论读数如何，争议单签名序号、送达、终态与交易放行均保持未验证。

### 传输日志的适用范围

旧版断线原因完整匹配 `stream read error` 时，检查传输循环中的顺序。
该分支在本地发送函数成功返回、进入读帧后才会执行。
`socket write error` 则可能影响同一连接的其他在途请求，不能单独归因到争议订单。
服务端错误文本也可能与本地分支相似。两种分类均不证明交易所收单或终态。

旧版 `e33be142` 中，`socket disconnected before ACK` 来自在途请求路径。请求在尝试写入前已登记，故仍需独立提交或终态证明。只读刷新仓位和确认单笔订单均不能清除跟踪器的待对账状态。若有 `track02_order_latency` 记录，先绑定同一启动实例、交易腿、方向、订单类型、只减仓标志和时间窗，排除交错请求。只有确认当时存在 WS 会话时，才能用传输路径区分前置读仓和已进入提交函数。该日志不含订单号，单独使用无法确定故障归属或是否送达。

### 按订单核对账户成交、逐笔交易与非活动订单

在同一受控来源内，先独立确认主网账户、市场、原始响应、分页连续性和共同时间范围。
用 `lighter_stop_review.review_order_fills(account=account, market=market, orders=orders,
trades=trades, fills=fills)` 对照三组记录。每组应当完整且包含 1 至 4,096 条。
如果某张订单被窗口截断或任一来源覆盖不清，保留缺口。禁止按三组交集过滤后再报告匹配。

- `orders` 只纳入共同区间内所有有成交的非活动订单。按本方账户、市场、订单编号、
  唯一非零客户索引、方向和实际已成量核对。全量成交必须标为 `filled`。
  `canceled` 或 `cancelled` 可以带部分成交，但已成量须严格小于原量。
- `trades` 保留对应的全部普通成交。每个 `trade_id` 必须唯一且为正数。
  从买卖双方中识别唯一的本方，只用本方订单号和相应方向。若有本方客户索引则逐笔匹配。
  客户索引缺失时 `all_trade_clients_checked` 为假。
- `fills` 使用独立查询的 [accountOrderFills](https://docs.lighter.xyz/api/orders/accountorderfills.md)。
  本诊断只接收每单一行的普通 `order` 记录。该投影的 `trade_id` 为字符串 `"0"`，
  不能用它匹配逐笔交易或据此去重。使用 `order_id` 的十进制字符串匹配 `order_index`，
  比较方向、毫秒时刻、数量和金额。同单逐笔可以合并，要求均在该行所示的同一毫秒。
  重复行、非普通成交、跨毫秒、行数覆盖冲突或金额不等均保留未验证。

三组完全匹配也只返回 `diagnostic_only`。如果在同一现场已有原始争议签名回调里的
客户索引，可另传 `disputed_coi`。缺少它时 `disputed_coi_checked` 与
`disputed_coi_matched` 都为假。不得跨域搬运账户记录或从相邻序号推算。
索引命中不证明是同一交易，未命中也无法排除未成交的已送达、拒绝或撤销。
此核验不能证明争议交易终态或授权交易。

### 区分旧版的前置读仓失败与跟踪器拦截

在 `e33be142`，`src/runtime/runners/arcus_lighter/shutdown.rs` 第 660 至 671 行只把
交易循环的原始错误写进 `shutdown_unverified`。第二次减仓失败的详细错误出现在
`live_exec.rs` 第 646 至 649 行，晚于该笔 `pre_submit_failed`。
`src/bin/arcus_lighter_basis.rs` 第 17 至 21 行指定 tracing 写入标准错误流。
需要追查原启动实例保全的 stderr。环境过滤、重定向、缺失或轮转都可能使事件不可用。

仅在已独立绑定旧版主网进程、交易账户、同一 WS 客户端和跟踪器、
完整交易会话、连续 stderr 覆盖及可靠应用时钟之后，调用
`lighter_stop_review.review_stop_failure(records, invocation=invocation, events=events)`。
`invocation` 只含原始 `boot_id`、`invocation_id`、整数 `pid`。
两个标识均为非零的 32 位小写十六进制字符串。仅在原地内存处理原始值。

`events` 依次包含以下四条事件。每条都要保留三个来源字段和消息名 `message`。
`emitted_us` 取应用生成的 Unix 微秒时间，整个微秒必须严格处在相应边界内。
不能用接收时间、查询时间或估算的顺序代替。下表的左右边界均取执行日志中的 `journal_ns`。

| 事件 | 左边界 | 右边界 |
| --- | --- | --- |
| 争议 Lighter 普通 IOC 的 `track02_order_latency` | 签名回调 | Arcus 减仓意图 |
| Arcus 减仓的 `track02_order_latency` | Arcus 成交终态 | Lighter 减仓意图 |
| Lighter 减仓的 `track02_order_latency` | Lighter 减仓意图 | `pre_submit_failed` |
| `shutdown flatten error` | `pre_submit_failed` | `shutdown_unverified` |

三条时延投影另保留 `venue, network, transport, clock_domain, tif, reduce_only, is_buy,
terminal_proven, risk_to_signed_ns, signed_to_submit_ns, submit_to_ack_ns, ack_to_terminal_ns`。
只把完整且可解析的原日志中未设置的可选耗时表示为 `None`。
旧 Arcus REST 不记录写入套接字的时刻，因此即使已成也没有依赖该阶段的两段耗时。
最后一条保留 `leg` 和完整 `error`，仅比对已知精确文本，禁止回显。
同一进程的时延事件没有订单号。若有交错、冲突、缺行或不明来源，不可挑选四条拼接。
四段已记录的单调耗时互不重叠，合计不能超过该进程的单调时钟表示范围。
Unix 墙钟只用于检查事件所在区间，不能直接替代单调耗时。

旧版 `live_exec.rs` 第 319、405 至 475 行先设默认传输标签 `rest`，读仓后才调用下单函数。
WS 客户端存在时，进入下单后会更新为 `lighter_ws` 或 `rest_fallback`。
默认标签与已知读仓错误同时出现时，`failure_branch` 返回 `position_read`。
后两种标签需要同时出现 `trading.rs` 第 2014 行的跟踪器对账错误，且没有进入签名阶段，
才返回 `tracker_reconciliation`。两种匹配均只作为本地失败阶段诊断。
任何证据不足时保留 `unknown`。不能由此判断上一笔争议交易的送达、终态或恢复权限。

若保留了该实例的警告日志，另查 `ws_session.rs` 的
`Lighter API-key lane entered Reconciling after ambiguous send` 和
`rest_guard.rs` 的 `lighter_rest_waf_breaker_tripped`。前者有本次传入的签名序号和密钥槽，
内部跟踪状态可以保留更大的旧序号。按启动实例、客户端和时间段独立绑定后才能比较。
后者只能说明读请求可能被熔断。两条警告均不能替代此次减仓的实际错误。

### 旧版缺少 INFO 记录时的旁证

先完成原启动实例、客户端、跟踪器及其时间窗口的独立绑定，再使用以下入口。
两类结果都只定位该次减仓的失败阶段。若同时留存多类材料，必须交叉核对，
互相矛盾时保留未知。

- `review_stop_filtered_error` 仅用于启动时明确采用 `RUST_LOG=warn` 或
  `RUST_LOG=error` 且标准错误流完整的情形。需同一来源的唯一减仓错误，
  其应用时间严格落在失败记录和停机摘要之间。缺失 INFO 不能证明当时的过滤设置。
- `review_stop_position_call` 接受独立保全的应用调用链，要求父减仓编号、
  客户端、账户、市场和完整起止时间一致。已知的读仓错误须匹配最终 HTTP 状态。
  成功路径须有已解码的 `PositionEvidence`，并且旧版跟踪器、下单前归一化等前提成立。
  网关状态码、现时读仓和账户快照都无法替代当时的返回值。
  旧程序默认不生成这份外部调用记录。

### 新版停机减仓的前置失败记录

新版会把 `lighter_pre_submit_stage` 与该次减仓的 `pre_submit_failed`
同步写入同一条执行日志。阶段值 `position_read` 表示读仓失败，
`tracker_reconciliation` 表示跟踪器要求先对账，`signed_journal`
表示签名日志追加失败。其余前置失败归入 `order_pre_submit`。
复核时要求字段只出现在对应的失败记录上，且与停机摘要一致。
旧记录缺少此字段时仍按原有证据核查，不能回填推断值。

若已记录签名订单标识，保留未决意图和风险预留。日志或摘要写入失败须上报。
前置失败阶段只能定位这一次减仓的本地路径，不能确定上一笔断线订单是否送达。

### 队列做市的未决记录

[对账逻辑](../src/runtime/runners/lighter_queue/live_reconcile.rs) 对已签名的创建请求保留原始客户订单编号。交易所已确认、但本地提交记录写入失败时，按待核对处理。历史查无记录与活动订单为空同时成立，也不能证明拒单。在线每个编号的回查间隔至少一秒，超出四秒仍无结论时转入受保护停机，不能据此释放订单或重复提交。停机有独立的对账步骤，遇明确限流须停止本轮受限请求。

终态累计成交量必须覆盖已见的私有成交，且不能超过原始下单量。挂单还须等私有成交追平。只减仓 IOC 的回执可能领先成交，此时进入停机核对剩余仓位，不能从旧仓位重复减仓，也不能用部分成交均价填充整单。归一化私流与历史订单使用相同的账户、市场与终态检查。私流可能含本地回填字段，仍须保留独立的原始发单和成交证据。

## 历史版本线索

- `c5eab930` 修正了顺序基差的路线标记。在此前的相关版本，Arcus、TradeXYZ 与 Entropy 都可能在会话头写入 `entropy_x_lighter`。查验当时的二进制、配置、主腿符号及签发日志。保留冲突的原始标签，禁止重写后归因。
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

## 把一组主动成交连接到同一个签发程序

当整段成交属于本方主动侧时，使用 `correlate_taker_sender` 联合核对。先按上述 `correlate` 准备六项输入，再传入以下受控内存投影。 [合成例子](../scripts/test_lighter_origin.py)中的 `sender_suffix` 展示了两张订单的逐笔关联。

- `transactions` 每张订单一项，严格只含整数 `order_index` 与 `tx`。后者为 `correlate_taker_tx` 使用的完整独立响应。创建投影的交易哈希及交易 nonce 都必须吻合。任一单缺失、重复、槽号不在登记范围或外层字段矛盾，都无法建立整段关联。
- `process` 来自另行核实的历史启动凭据。包含 `chain_id`、`account_index`、`market_id`、`started_at_ms`、`through_ms`、`binary_sha256`、`process_sha256`、`binary_name`、`journal_venue`、`systemd_unit`、`expected_key_slot`、`price_decimals` 和 `size_decimals`。保全时间窗要覆盖所有本地事件。必须从当时实际执行的文件和启动实例分别取摘要，再依据当时的配置确认路线、账户、槽号、精度与日志去向。不得将当前服务配置或待查日志中的路线复制到启动凭据中。
- 可选的 `telemetry` 提供 `session` 和未经挑选的对应 `fills`。使用时，`process.telemetry_session_id` 必须由启动记录独立绑定。根据[会话定义](../src/telemetry_sink/basis.rs)核对会话的 `session_id`、`exchange`、`systemd_unit`、`network`、`started_ms`、`symbol`、`hedge_account` 和 `hedge_market_id`。该表的 `symbol` 为主腿符号，签发日志在 `context.arcus_symbol` 中记录同一值。后两个对冲腿字段用十进制字符串。保留原始重叠、重复和冲突行，不能只取展示层已过滤的数据。

| 日志 venue | 进程可执行文件 | 遥测 exchange | 由 cgroup 核定的单元 |
|---|---|---|---|
| `arcus_x_lighter` | `arcus_lighter_basis` | `arcus_lighter_basis` | `aleph-tx-arcus-core-mu` |
| `trade_xyz_x_lighter` | `entropy_lighter_basis` | `trade_xyz_lighter_basis` | `aleph-tx-xyz-lighter` |
| `entropy_x_lighter` | `entropy_lighter_basis` | `entropy_lighter_basis` | 原生遥测为空。仅有独立启动证据时可在进程凭据中登记 `aleph-tx-entropy-lighter` |

非服务启动的 `systemd_unit` 填 `None`。原生遥测为空不能证明启动方式。对[逐笔遥测](../src/telemetry_sink/basis/fills.rs)，要求同一会话、网络、账户和市场，且 `leg=hedge`、`venue=lighter`、`evidence_source=lighter_ws_fills`、`order_id_source=venue_order_index`。逐条比对 `trade_id`、`order_id`、`client_order_id`、`side`、`price`、`size`，以及本地 `ts_ms` 是否在签名之后和保全时间窗内。此处 `order_id` 是交易所订单号，`client_order_id` 是日志里的本地字符串。原生记录的 `network` 由已绑定的会话提供。[遥测表](../deploy/oasis/telemetry_store.py)以非空的 `venue_order_id` 保存已标明的原生订单号，保留 `integrity_conflict` 和 `duplicate_of` 供复核。缺少原生标记的历史行不能擅自补标。

顺序基差程序的[签名策略](../src/exchanges/lighter/trading.rs)要求 IOC 在签名对象中使用整数 `OrderExpiry=0`。关联发单进程时须逐单核对，缺失、布尔值、字符串或非零都无法建立关联。单笔交易核对只描述交易所记录的一致性。符合签名策略的程序可能有多个。

顺序基差的同一客户端使用固定 IOC 签名槽。本地意图按同一 epoch 内序号排序后，COI 和交易 `info.Nonce` 必须各自严格递增，允许有缺号。另核对主腿名称、路线与整数编码范围。交易所订单的 `nonce` 不参与排序。

`process_tx_join` 仅说明这组输入与给定进程一致。没有遥测时 `telemetry_join` 为假，提供了遥测且有任何冲突时两项均为假。主动 IOC 如有成交哈希即核对其与签名交易的一致性。挂单成交可携带对手方哈希，不使用这条规则。所有输出都隐藏账户、程序实例和订单标识。仍需由保管方独立证实来源完整性及凭据真实性，任何结果都不能授权交易。

## 缺少发单端记录时的交叉核对

调用方须独立绑定两端账户、市场、历史窗口和时间单位，核实完整分页，保留窗口内未配对的订单与成交。下面两个函数只提供排查线索。

1. `review_ioc_sequence` 接收 `account, market, orders, trades, transactions, expected_key_slot, price_decimals, size_decimals`。至少两笔主动 IOC 核对通过，且属于同一签名槽、交易 nonce 按 COI 递增时，才解释 `turnover_exit_conflict`。受检历史版本的单个 turnover 实例退出循环后才会走只减仓路径，后续再出现常规对冲与该假设冲突。仍可能有重启、不同版本或多个签发者。
2. `review_arcus_primary` 以同一组参数字典作为 `lighter`，另传 `arcus_market, arcus_symbol, arcus_orders, arcus_fills`。按原订单合并 Arcus 成交片段，要求数量守恒、终态及时间一致。每笔 Lighter IOC 向前查五秒，要求唯一反向成交组，数量等于 IOC 初始量。先核对唯一性，再检验[客户编号](../src/runtime/runners/arcus_lighter/arcus_exec.rs)的共同前缀与顺序，禁止用编号挑选候选。订单更新时间早于创建或成交位于订单时间窗外会返回 `order_clock_conflict`。不得修改时刻或丢弃冲突行以求匹配。

即使 `primary_pattern` 成立，也不能据此确认签发进程、计入 E4 或充当 maker 排队样本。
