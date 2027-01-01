# Pair Basis 双臂连续组合回放

[回放器](../scripts/pair_basis_replay.py)用于检验一个具体问题。美股常规交易时段将 Arcus/TradeXYZ 的合格退出从 PostOnly 改为 IOC 后，等待、未平、成本与后续可交易集合怎样变化？

**只用于离线机制验证。** 一份行情带同时驱动两套组合。两臂各自推进库存、现金、深度消耗、订单时钟、冷却、亏损和额度。固定价格步长与统一限额模型仍缺实际场所规则和完整 Rust 执行一致性证明。结果始终保留 `live_authorized=false`。证据不足返回 `INCOMPLETE_EVIDENCE`，出现未配平的第二腿等风险事件返回 `STOP_RISK`。不要用合成结果设定交易参数。

## 复验入口

从仓库根目录运行。第一条执行合成故障测试，第二条把含 38 槽的合成样本交给真实命令行，第三条复测对应 Rust 退出路由。

```sh
python3 -B -S scripts/test_pair_basis_replay.py
PYTHONPATH=scripts python3 -B -S -c 'from test_pair_basis_replay import branch,canonical; print(canonical(branch()))' \
  | python3 -B -S scripts/pair_basis_replay.py
cargo test --offline --locked -p aleph-tx --lib --features research-replay \
  paired_arcus_exit_paths_only_switch_eligible_rth_orders
```

接口只从标准输入读取单个 JSON 对象。禁止提供账户明细、运行时私有日志、地址、密钥或封存窗口。输入格式错误、重复字段、封存标识、越界时钟、网格错误和未知配置应返回退出码 2 及 `invalid_evidence`，不得带回原值。命令行仅输出汇总和摘要。退出码 0 仅表示完成计算。

## 输入契约

[合成构造器](../scripts/test_pair_basis_replay.py)中的 `tape()`、`pair()`、`event()`、`trade()`、`branch()` 覆盖全部字段。以下范围与约束同时生效。

| 层 | 必填及语义 |
|---|---|
| 数据 | `schema` 为 `pair_basis_market_tape_v1` 或 `pair_basis_market_tape_v2`。仅接受 `origin=synthetic` 或 `public_development`。后者的 `windows` 必须列出全部获准开发窗口。源文件和窗口归属由受控上游核验。禁止用改名方式纳入封存数据 |
| 时钟 | 正整数 UTC 毫秒。`start_ms`、`cutoff_ms` 对齐零点，覆盖 1 至 730 个整日。决策时间严格早于截止点，新增持仓和根候选还须早于 `entry_end_ms`。首尾帧与两端严格一致。中途帧严格递增，同毫秒合成一帧 |
| 额度 | `equity_usd` 为期初权益，包含已有库存的初始盯市。`gross_limit_usd`、`gross_leverage` 约束双腿总名义额。`max_order_usd` 约束单笔限价名义额。`max_daily_loss_usd` 触发当日禁开。`requests_per_second` 约束滚动一秒内模拟发单和撤单数 |
| 延时 | v1 的 `arrival_ms`、`ack_ms`、`cancel_ms` 分别为发送至抵达、终态至可见、撤单至生效的延时。v2 用下表的 `latency_by_market` 取代这三个字段。两版均有 `cooldown_ms`、`max_hold_ms`、`max_book_age_ms`、`max_fx_age_ms`、`max_depeg_bp`、`improve_inside_spread` 及 `prints_complete`。后三者分别控制最大脱锚、是否改善被动报价、上游逐笔覆盖声明 |
| 槽 | `slots` 以匿名槽名为键。每项含 `route`、`equity`、`primary`、`hedge`、`opening_primary_qty`、`opened_ms`、`clip_qty`、`entry_bp`、`exit_bp`、`cancel_floor_bp`、`slippage_bp`。初始两腿等量反向或同为空仓。主腿正数代表做多。零仓的开仓时刻填 0。路线为 `arcus_trade_xyz`、`trade_xyz_entropy` 或 `other`。限 1 至 256 个槽 |
| 合约 | 每腿给出全局唯一的市场键 `market`、`contract=linear_unit`、`tick_rule=fixed`、`tick`、`step`、`min_qty`、`min_order_usd`、`maker_bp`、`taker_bp`。返佣为负。禁止重复市场，否则会重复使用同一深度。分档 tick、非单位乘数须在上游另行建模，不能冒充固定网格 |
| 行情 | 每个 `frames` 元素含 `ms`、`books`、`prints`、`funding`、`poll`。未更新字典或列表仍需提供空值。初帧提供全部槽。更新以槽为单位，每槽顺序为主腿、对冲腿，每腿给出 `source_ms`、`fx_ms`、`fx_usd`、`bids` 和 `asks`。每侧为由优至劣的价格数量二元组，最多 128 档。两腿来源时刻须分别严格前进，FX 同时刻不得改值。两种时刻均不可晚于本帧接收时刻 |
| 成交 | `prints` 只含对冲腿的主动成交。逐条给出 `slot`、`seq`、`source_ms`、`aggressor`、`px`、`qty`。方向取 `buy` 或 `sell`。每槽序号严格递增。没有逐笔的时段不得填造记录或宣称覆盖完整 |
| 资金费 | 每个整点提供全槽 `funding`，不含起点，包含截止点。每槽顺序为主腿、对冲腿，每腿给出有符号费率小数、原币结算价、结算时的原币对美元汇率。正费率由多头支付。未结算时须以已核验的零费率表明，缺失时保留缺口 |
| 调度 | `poll` 按时间列出可轮询槽的有序列表。同一帧不得重复槽号。使用无条件预先排定的轮询机会，不能截取真实已成交或某一臂曾访问的子集。等待中的组合跳过该拍后续普通机会 |

数量、金额、汇率与基点使用十进制字符串，精确整数也可。快照和逐笔的时钟以接收端顺序为准。上游负责证明成交量、盘口及费率来源真实完整。声明本身不足以获得前向签收。

## 双腿入场保护与退出对照

每个槽可选填十进制字段 `leg1_edge_bounded_min_net_bps`，范围为 −50 至 200。省略时保留原有入场价格，显式空值会被拒绝。该参数参与行情带和模型摘要。回放的 `entry_bp` 是按对冲腿名义额计的毛 VWAP 门槛。Rust 组合的信号另计手续费、点差与准入条件。比较前应分别核对信号参数、可取深度比例和最终订单，不能直接照抄净门槛。

启用保底后，[Rust 组合](../src/strategy/pair_basis.rs)的 `entry_limits` 模块与[回放](../scripts/pair_basis_replay_market.py)都先按次腿交易规则将价格向保护侧取整，再收紧首腿。回放固定对冲腿先行，Rust 支持两种先手。令 `S`、`B` 分别为同一计价币下每单位的卖出下限、买入上限，`f_s`、`f_b` 为各自单次 taker 费率，`m` 为保底，三项均用 bp。等量配对时须满足

```text
S × (10000 − 2 f_s) ≥ B × (10000 + 2 f_b + m)
S ≥ B
```

首腿仍受原静态保护价与距盘口 35 bp 上限约束。无法跨价时返回 `entry_net_edge_floor`。固定数量的 Python 回放在调整后的限价内再次检查两腿深度，数量不足时记录 `entry_bounded_depth`。Rust 首腿 IOC 可能部分成交，按实际成交量对冲。该规则只在开仓首单前执行，不禁止已有敞口的对冲、撤险或到期退出。

以主腿买入 100、对冲腿卖出 100.20、步长 0.01、两腿汇率均为 1、费率 2.25 与 0.90 bp 为例。滑点为 8 bp、保底为 1 bp 时，组合首卖下限 100.16，次买上限 100.08。按入场名义额预留两次费用，边际约 1.692 bp。实际退出价格、资金费、汇率变化和孤腿损益仍会改变结果。组合未启用资金费时点门控。只对已核实的结算事件记账，未来费率仅作独立压力假设。

```sh
cargo test --offline --locked -p aleph-tx --lib -- entry_floor_ pair_differential cash_tests kalman_basis
python3 -B -S scripts/test_pair_basis_entry_limits.py
python3 -B -m unittest scripts.test_pair_basis_day_calibration
```

[差分测试入口](../src/strategy/basis_replay_causality_tests.rs)中的 `pair_differential`向组合协调器与顺序回放提供相同的合成行情和延时。价格再估、部分成交、撤险重试都可能造成两端分歧。组合决策以协调器为准。历史顺序回放净值不能替代组合结果。测试中的 12 小时持仓和双边不利资金费属于合成压力，不能当作观测费率。

日级校准模块 `scripts/pair_basis_day_calibration.py`需要成对的逐日净清算额。先固定版本、日期、目标路线和方向，校验资金费与现金恒等式。缺失、停机残仓或清算价格未知会阻止该组评分。每次对同日所有路线共同翻转符号，用原始 B−A 做联合检验。另用经验偏斜、相邻日重复、仅目标臂注入收益检验误报率和检出率。仅有已消费开发日或缺真实 FX 的结果只能用于诊断。

### 双仓轮换的收益复核与历史对照

[M26 双仓轮换](../src/strategy/basis_rotation.rs)在第二仓退出前重新检查挑战者能实际使用的额度和净收益。首仓释放量按单边绝对仓位差计算。两腿各减 0.2，只能证明单边释放了 0.2。计划减 0.4 时，此结果会中止后续轮换。被盘口或单笔限额缩小的挂单也不能沿用原计划权重。

只有当前计划的足量、双腿配平、无残余且价格可核实的退出才能使用实际成本。待成交挂单须核对原量且尚无成交。缺少可靠成交价时按首仓最坏成本复核，历史归因和上一次挂单的结算不能给新计划增加额度。恢复中断扫描时，初选和重选都只使用本次仍可执行的槽。

[历史消融](../src/strategy/basis_replay_ablation.rs)和[滚动窗口](../src/strategy/basis_replay_walkforward.rs)都应分别用单仓、双仓基础清单校验。历史组保持单仓，只有显式启用双仓的实验组使用双仓，避免将同一策略当成对照。

## 分市场延迟对照

v2 的 `latency_by_market` 必须逐一覆盖 `slots` 中出现的市场键。每个动作填写正整数毫秒 `{"arrival_ms":100,"ack_ms":25}`。前者记录从发送到交易所生效的耗时，后者记录从终态到本地获知的耗时。不要用往返耗时的一半推算单程。缺项、多项、混用两版字段均会拒收。

| 市场 | 必填动作 | 时钟用途 |
|---|---|---|
| `hedge` | `post_only`、`ioc`、`cancel` | 首腿抵达、拒单或全成可见、撤单生效和撤销终态可见。部分成交后由撤单终结的订单等撤单确认 |
| `primary` | `ioc` | 每一片第二腿的抵达与确认。上一片确认后才能再发 |

延迟对照工具 `scripts/pair_basis_latency_sensitivity.py` 接收 `schema=pair_basis_latency_sensitivity_v1`、`tape` 和 `samples`。后两项为 v1 行情带和与上表同结构的匿名样本。样本中每个动作对应一个非空数组，每项含同一动作的两段时延。下面只用合成数据演示。

```sh
PYTHONPATH=scripts python3 -B -S - <<'PY' | python3 -B -S scripts/pair_basis_latency_sensitivity.py
from test_pair_basis_latency import observations
from test_pair_basis_replay import canonical, tape, trade
data = tape()
trade(data, 90, "3")
samples = observations(data)
samples["hs0"]["post_only"] = [{"arrival_ms": 80, "ack_ms": 20}, {"arrival_ms": 110, "ack_ms": 30}]
print(canonical(dict(schema="pair_basis_latency_sensitivity_v1", tape=data, samples=samples)))
PY
```

- `shared` 保留 v1 配置。`p50`、`p95`、`p99` 对每个市场、动作和延迟分量分别取排序后的第 `ceil(p × n)` 项。两段时延可能来自不同样本。这是压力情景，不能据此声称联合分位数或实测尾延迟。先检查 `minimum_samples_per_action`。
- 四个情景的同根对照均使用 `shared` 的可见排前 A 冻结状态。用 `baseline_roots_digest` 核对样本批次。`fixed_root_first_fills` 是各臂首尝试有成交的根数，分母为 `root_count`。根样本缺证或出现风险事件时留空。
- 连续组合仍各自调度。对照 `counts.busy_polls`、`counts.cancel_transit_fill`、`longest_unpaired_ms`、`open_slots` 和 `model_delta_bp`。次数未出现代表未触发，缺证导致的空差值不能按零计算。平仓后的迟报查验按槽与接收时间建立索引，仍检查当前帧及以后该槽的逐笔。

## 执行与记账

成交的生效时间和接收时间分开处理。被动成交按 `source_ms` 起算未配平风险，收帧后才能启动下一腿。可成交的迟报若跨过整点结算、UTC 日界，或当前可用汇率晚于成交时间，停止对应臂并保留缺证分类。该臂的未配平时长视为未知，组合增量留空。不能用后来的汇率补写过去的现金，不能按迟报前的旧仓位领取资金费。

1. 同毫秒先更新可见盘口，再按变仓前仓位结算资金费，然后处理已挂单的逐笔成交，最后处理抵达和回执时钟、日界与普通轮询。截止时仍在途的订单留下缺口，已经成交部分按固定末帧盯市。拒绝截止点之后的行情。
2. 对冲腿首发。A 在非超时退出使用 3,500 ms 被动等待，两腿在限价以内均有足量深度且折算后跨腿 VWAP 边际至少 2 bp 时直接走 IOC。B 仅对覆盖日历内的美股 RTH、Arcus/TradeXYZ、原本合格的被动退出改变路由。复用[已有美股日历校验](../scripts/pair_basis_comparison.py)。其他时段、其他路线及原已主动的机会作为对照。
3. [深度与现金计算](../scripts/pair_basis_replay_market.py)在订单抵达时按当时的原生限价逐档消耗。重复可见量不补回已耗流动性。PostOnly 在抵达时穿价则拒绝。两套排队假设分别取零排前与可见量全部在前。只有对侧同价成交才消耗队列，触价不算成交。跨价成交、同毫秒先后不明、迟到的撤单前成交和可见区外未知排队均保留证据缺口。撤单在生效前仍可成交。可挂出的订单若恰在抵达毫秒出现可匹配逐笔，无论该帧收到还是迟到，均标记 `ambiguous_print_at_arrival`，该笔不撮合，比较差值留空。
4. 每次按实成数量推进另一腿。遇到第二腿重新定价后超限则按步长分片，无法形成合法分片或第二腿成交不足则停止，保留敞口。单笔与组合的控制不足以证明场所请求权重合规。等待全过程不主动推断其他槽成交。
5. 每日净增量按买卖现金流加库存盯市变化、扣费用、加资金费计算。交易以各自成交时的可见 FX 折算。组合逐日总额与所有槽逐日增量必须桥接到期末权益。输出按臂分别报告等待并集、最长暴露、未配平时长、净偏离峰值、未平名义与最大回撤。截面未知时不得以未来成交替换。CLI 在证据缺口或风险停止时隐藏受影响臂的现金与权益结果。

## 可选的保守排队对照

直接传入原始回放带时仍运行 `visible_ahead` 和 `zero_ahead`。做排队敏感性分析时，向 `python3 -B -S scripts/pair_basis_replay.py` 的标准输入传入仅含 `schema` 和 `tape` 的对象。将 `schema` 设为 `pair_basis_queue_sensitivity_v1`，`tape` 为原始回放对象。输出增加 `risk_averse_v1`，用 `baseline_roots_digest` 核对三个场景共用的冻结起点。该入口不参加前向签收。

新场景从挂单抵达时同价完整可见量的末尾排起。新增量排在后面，撤量先消耗后排。只有收到同价对手方逐笔成交时，才将严格早于这笔成交且已经收到的快照用于收紧排前量，取原排前量与同价可见量的较小者，然后由逐笔成交消耗排前量。同毫秒的快照暂缓使用，避免迟报成交对应的减量重复记账。触价或撤量本身不会产生成交。

例如合成挂单数量为 1，初始排前 2，同价深度依次变为 4、1.5、10，随后对侧同价成交 2。忽略撤量的 `visible_ahead` 首次成交 0，`risk_averse_v1` 成交 0.5，`zero_ahead` 成交 1。撤量分配是模型假设，无法据此给出收益下界。限价滑出可见区、延迟收到入队前快照、相关逐笔来源时间倒退时，分别检查 `unknown_queue`、`late_queue_book`、`queue_trade_regression`。发生缺口时不采用该臂收益。

### 用真实挂单检查保守排队假设

Lighter 的公开成交只能解释外部成交量。订阅快照只建立去重基线，
必须明确包含成交数组，各行应能绑定市场与成交编号。
同帧的编号冲突在整帧通过前拒收，不能先用前几笔更新队列。
如同时出现 `trade_id` 和 `trade_id_str`，两者须精确相同。
按 [Lighter WebSocket 成交字段](https://docs.lighter.xyz/api/websocket.md)
区分毫秒级 `timestamp` 和微秒级 `transaction_time`。
不得把分块时刻当作自己的成交时刻。回放校准仍须独立私有逐笔成交与委托终态。

在主机上用以下只读命令复算。提前指定完整配置和私有主日志目录（两者均须为规范绝对路径，不得含符号链接，且配置固定覆盖 38 个槽位）。时间参数均为 UTC Unix 毫秒。命令只输出聚合计数和评分，返回 0 也只表示条件基线可计算。

```bash
python3 -B -S scripts/pair_basis_queue_sample.py \
  --portfolio "$portfolio" --journal-dir "$journals" \
  --start-ms "$start" --split-ms "$split" --end-ms "$end"
```

在日志所在主机调用 `pair_basis_queue_calibration.audit_journals`，按配置传入 38 份主日志的行迭代器。预先固定 UTC 毫秒起点、分割点和截止点，两个区间均左闭右开。仅统计有明确 resting 回执的 PostOnly 退出单来估计条件成交率。全成和部分成交计作有成交，明确零成交留在分母。未确认挂单单列，未决和冲突保留上下界。校准期的订单不得用验证期回执补标签。恢复或非正常退出记录会阻断该窗口的点估计验证。

`journal_baseline(audit)` 冻结前窗成交概率，在后窗报告预测减实测的基点差和 Brier 分数。Wilson 区间假设订单相互独立，同一标的集中交易会使区间偏窄。此基线只回答已确认挂单有多大比例成交。日志中相同的本机时间戳不能当成交所入队或撤单生效时刻。

纯日志采样会在输出前复查全部日志和配置。任一文件的身份或内容改变就放弃该次采样。`leave_one_slot_out` 在前后窗同时去掉同一槽，遍历全部 38 槽，仅报告各指标范围。若删掉一个槽后任一窗口没有可用挂单，或全量审计存在缺口，该字段为 `null`。`error_sign_can_flip` 为真表示不同剔除组中有的高估、有的低估。这项检查用于识别样本集中风险，不提供置信区间或逐笔排队参数。

匿名总量无法排除同一时间段内的成交结果互换。旧的 `pair_basis_queue_calibration_v1` 仅给合成夹具评分。对 `controlled_redacted` 返回 `missing_keyed_order_evidence` 并隐藏两窗评分。真实逐单核对应在日志所在主机、脱敏前运行。只有上述日志时仍可计算条件基线。

### 停单后核对历史挂单

`maker_evidence` 按窗口统计所有 PostOnly 退出意图。每笔只有一个首要本地阻断原因。
`remaining_orders_needing_proof` 分列还需原生拒单、盘口与公开逐笔、私有成交和撤单生效证据的订单数。
同一订单可同时缺少多种证据，各列不能相加。重复回执或身份冲突的订单不能用来估计成交率。

在受控主机上，可调用 `scripts/pair_basis_queue_history.py` 的 `review_hl_history`
交叉核对 Hyperliquid 系列历史成交。先独立核对账户、网络、配置和日志身份，
按 [运行时账户绑定规则](../src/runtime/account_locks.rs) 计算 `account_scope`。
提供每笔有成交的本地意图、挂单回执、终态三元组，以及同一账户完整分页的
未聚合 `userFillsByTime` 和按订单号归组的 `orderStatus` 响应。
原生订单号查不到时可附客户订单号的查询结果。按
[Hyperliquid 查询接口](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint)
的返回字段核对订单号、客户订单号、市场、方向、价格、逐笔成交身份及数量总和。
调用方负责分页和输入完整性，函数只返回计数。未知订单不能推算为撤单或零成交。

若另有完整的 `historicalOrders`，可用 `review_hl_fill_history` 独立复核有成交的退出单。
同一原生订单号和客户号必须同时对应一次 `open` 和一次终态。全成要求 `filled` 且余量为零，
部分成交后撤销要求 `canceled` 且余量等于原量减去未聚合成交之和。两次回报除余量外的订单字段
必须相同。缺少其中一次回报时保留终态未知。客户号大小写变体与其他订单号冲突、触发条件或
附带子单均阻断核对。两种来源分别检查，禁止拼接不完整的事件或用本地时刻回填。

成交匹配、终态匹配和时间顺序相容分开计数。若有成交订单的挂单和终态同毫秒，所有成交也必须在该毫秒，
此时仅记录终态和 `same_ms_terminals`，无法判断排队先后。零成交对照仍要求撤销严格晚于挂单。
入队与首笔成交同毫秒、部分成交与撤单同毫秒、
全成时末笔时间和终态不一致，都不能计入时序相容。即使三项均匹配，仍缺独立接收时刻、
预登记、入队盘口和完整公开成交序列。该核对不产生排队得分，也不修改模型参数。

对私有逐笔还要检查减仓方向与成交前仓位。多段成交必须严格按时间排列、余量逐次衔接，
且没有同市场的其他成交插入。无法排序的片段只保留原始成交匹配，不推测先后。
可通过 `public_trades` 提供独立公开成交，核对市场、原生成交编号、源时间、
主动方向、价格与数量。按[共享公开归档](PUBLIC_MARKET_ARCHIVE.md)规则省略交易哈希时，
只计入 `public_candidate_fragments` 和 `public_candidate_orders`。
只有双方的非零交易哈希也相同才计入 `public_matched_fragments` 和 `public_matched_orders`。
这些计数不能证明流完整或还原入队前深度。

将已收到挂单回执、最终零成交的撤单对照单独传给
`review_hl_zero_cancels(triples, fills, responses, account_scope=scope, horizon_ms=1000)`。
只选同账户完整三元组和对应的原始查询结果，按整数订单号将每笔一至两份响应放入列表。
本地日志中的 `rejected` 只表示最终零成交。须由交易所确认同一笔只减仓 Alo 限价单
已撤销且剩余量等于原量。照常传入完整分页的私有成交列表。空列表单独不能证明未成交，
任一成交的原生订单号或客户订单号命中对照单，都使整组结果为 `UNVERIFIED`。

`cancellations_matched` 统计有交易所撤单证据的笔数，`terminal_unknown` 保留未查到终态的笔数。
只有本地起止时刻对齐整毫秒且满足本地意图早于交易所创建、创建早于撤销、
撤销不晚于本地终态，才计入 `compatible_clock_intervals`。在这些订单中，交易所在簿时长
严格超过预设观察时长的才计入 `resting_beyond_horizon`。恰好等于观察时长的要排除。
有未知终态或时间不相容时返回 `INCOMPLETE`，全部相容时返回 `HISTORICAL_ZERO_ONLY`。
这些汇总仅供检查历史对照样本。成交与未成交两组仍须按同一预登记规则独立取证后才能评分。

若独立保留的是同账户原始 `historicalOrders` 列表，可改用
`review_hl_zero_history(triples, fills, historical_orders, account_scope=scope, horizon_ms=1000)`。
同一订单须各有一条 `open` 和 `canceled`，两条的 `order` 内容完全相同，
开单时刻等于订单创建时刻且严格早于撤单时刻，允许接口按逆序返回。
少任一条都计入 `terminal_unknown`，不从另一条推算。重复事件、错配的原生订单号与客户订单号、
额外响应字段或私有成交矛盾均拒绝整组数据。调用方仍须核验分页和账户归属。

### 合并核对历史快照和逐单查单

`review_hl_archives(triples, fills, archives, responses, account_scope=scope)`
接收同一账户的一组完整历史快照和以原生订单号为键的查单结果。
每笔已查询的订单保留一至两条原始响应，可分别通过原生号和客户号查得。
允许只查部分订单。用 `zero=True` 单独核对零成交对照组。

同一快照必须独立包含挂单和终态，跨快照的两条残缺事件不能拼接。
单独的查单结果须能独立验证时间和终态。两种来源都完整时仅计一次，
即便只有一条孤立事件，若与另一来源冲突也要拒绝整组数据。
`not_queried` 记录未查单数，`terminal_unknown` 记录仍然缺终态的订单数。
行情覆盖、交易所排队时点与可评分性仍须单独复核。

### 零成交撤单与公开深度的交叉检查

在受控主机内存中，将已逐笔核实终态和时钟的零成交撤单传入
`scripts/pair_basis_queue_depth.py` 中的 `review_zero_depth(orders, events, max_book_age_ms=1000)`。
调用方先检查账户、身份、合约精度、独立录播清单和原始频道连续性。只读取开放开发窗口。
`orders` 中每笔保留 `window`、`market`、`side`、`price`、`qty`、`arrival_ms`、`cancel_ms`。
其中 `window` 是非负整数录播编号，`side` 是 `buy` 或 `sell`，价格、数量用十进制字符串，
创建与撤销使用交易所毫秒时钟。不要将本地请求时刻当作撤销生效时刻。

两组公开事件按各自原始次序输入。每行的前六列为录播编号、市场、事件、接收毫秒、
可用毫秒、录播原始序号。盘口行再附来源毫秒和两侧价量列表，成交行再附一组
`[tid, source_ms, side, px, sz]`。主动买卖分别为 `B` 和 `A`。保留重订阅和断流记录。
处理时按录播序号合并。入场使用创建前最后一张可见盘口。原始同价对向成交按来源时刻筛查，
到达过晚、穿价、边界同毫秒、盘口过旧或重复逐笔都不能获得合格计数。

| 汇总 | 解释 |
| --- | --- |
| `one_second` | 创建后首秒。撤销恰好发生在一秒边界或更早时剔除 |
| `full_lifetime` | 创建到撤销的实际在簿期。与首秒独立计算，不能合并两窗样本 |
| `raw_ahead_and_print` | 入场同价前排非零且窗内出现同价对向成交的原始笔数，尚未验证完整窗口 |
| `eligible_ahead_and_print` | 上述交集中逐笔通过时序、价格、覆盖检查的笔数 |
| `visible_preprint_and_ahead` | 合格交集中，至少一次对向成交前的当前可见盘口仍有同价量，且盘口来源时刻更早 |
| `raw_exclusions`、`excluded` | 原始交集与全部订单的剔除原因，单笔可有多个原因 |

复用 [Book 和 Order](../scripts/pair_basis_replay_market.py) 的前排与成交逻辑。
`visible_positive`、`risk_averse_positive`、`zero_positive` 分别统计三种模型在合格窗口内
产生正成交预测的笔数。即使预测与历史结果不同，也不能从只含撤单的样本推断总体错报率。
本检查不验证私有终态来源，不提供校准分数、参数修改、E4 证明或交易许可。

### 缺少交易所终态时，单独检查自有挂量的影响

当历史订单查询仍返回未知时，可在受控主机内存调用
`scripts/pair_basis_queue_depth.py` 中的 `review_local_depth(orders, events, max_book_age_ms=1000)`。
公开盘口和成交沿用上节投影。每个本地候选仅传入下列字段。

| 字段 | 含义 |
| --- | --- |
| `window`、`market`、`side`、`price`、`qty` | 与上节相同，数量为原始申报量 |
| `intent_ms`、`resting_ms`、`terminal_ms` | 本地意图、在簿回执和本地终态的毫秒时刻，要求意图不晚于回执、回执早于本地终态 |
| `other_qty` | 除本单外，可能出现在观察期任一张盘口中的同账户、同市场、同侧同价自有单的原始申报量之和，非负十进制字符串 |

调用前须核对原始录播、账户范围、时钟、挂单回执和全部可能发单来源。自有量包括可能仍显示在
快照中的上一笔刚撤委托。无法界定来源时保留未知，不能把缺失量填成零。函数会拒绝重叠的
同市场候选，检查已提供的前序候选是否超出申报的 `other_qty`。调用方仍须核查未传入的其他订单。

本地意图前最后一张已可见盘口给出初始展示量。只观察来源、接收及可用时刻都严格位于
在簿回执与本地终态之间的同价对向成交。检查入场至最后一笔匹配成交的盘口连续性。
按原始序号处理，逐笔只使用源时刻和可用时刻都严格早于本次成交的盘口。
晚到、过期、序号冲突、重复逐笔、穿价或时刻歧义均会排除该候选。

原始展示量和压力假设分别走固定前排、按可见量封顶两种模型。压力假设从每张盘口的
展示量中扣去 `other_qty + qty`，不足时取零。即使是本次意图前的快照，也额外扣去本单全部申报量。
这样能检查结论对自有展示量是否敏感。成交之外的撤单、新增和重排仍无法单独识别，
扣减后的展示量不能证明真实 FIFO 排位。

`LOCAL_DIAGNOSTIC_ONLY` 仅输出汇总。`counts.orders` 保留输入总数，`diagnosed` 统计能复算的候选，
`excluded` 分列可重叠的排除原因。`after_first_second_only` 统计全部同价对向成交源时刻
都严格晚于在簿回执后一秒的候选。`minimum_above_all_self_and_trades` 要求全程最小展示量
严格超过全部潜在自有量与同价成交量之和。`stress_changes_hit` 统计扣减后至少一种模型
改变是否成交判断的候选，`stress_models_disagree` 统计两种压力模型的预测量不同的候选。
这些结果不能合并到交易所时钟对照、确定订单终态、拟合参数、计入 E4 或授权交易。

### 逐单证据与固定时长校准

在日志所在主机读取外部保管的独立记录，不启动交易、不连接交易所、不签发凭证。只处理已结束的开发窗口，沿用上节的 38 份主日志、规范绝对路径和禁用封存材料规则。需要已安装项目锁定版 `cryptography` 的受控 Python 环境。缺少验签库、预登记或任一必要数据源会阻断真实诊断。使用 `-I` 隔离用户站点和环境变量。

```bash
python3 -IB scripts/pair_basis_queue_sample.py \
  --portfolio "$portfolio" --journal-dir "$journals" \
  --start-ms "$start" --split-ms "$split" --end-ms "$end" \
  --queue-sources "$private_streams" \
  --queue-receipt "$custodian_receipt" \
  --queue-authority "$trusted_public_key"
```

独立来源入口要求三个选项同时提供。受控目录、回执和公钥文件须归运行用户所有。目录和其中的输入文件、独立回执及公钥文件不得向组或其他人开放，推荐目录 0700、文件 0600。输入文件必须为普通单链接文件并以换行结尾，不跟随软链接。七份输入合计最多 512 MiB，单行、计划或回执最多 1 MiB。若无法完整纳入，事前另行登记更短时窗，禁止事后挑单或截尾。

#### 输入及来源边界

[离线重建程序](../scripts/pair_basis_queue_sources.py)只读取固定文件名。每条流须由独立保管人按预先审定的范围投影为 JSONL，先保留原始记录与完整采集条件，再交付必要字段。每行包含 `role`、`collector`、`seq`、`observed_ms` 和 `data`。接收序号与签收的起点和条数一一对应，禁止补号、重排或在缺帧后重建序号。按同一已校准时钟域记录实际可用毫秒，不能用来源时刻替代接收时刻。因交易所可能跨频道共用序号，还须在上游独立核验原生序号连续性、断线和筛选范围。下游校验投影流，无法凭本地连续序号证明上游未漏报。

| 文件 | 独立输入要求 |
|---|---|
| `plan.json` | `pair_basis_queue_plan_v1`。在前窗开始前冻结起止与分割点、`frozen_ms`、`origin`、下文的观察时长与样本门槛、`max_delivery_ms`、`slots`、四个采集公钥 `collectors` 和 `tooling()` 计算的代码摘要。禁止放入订单结果或模型预测 |
| `dispatch.jsonl` | `dispatch` 独立发送名册，涵盖每笔 PostOnly 退出，包括拒单。记录客户标识、槽名、两腿作用域、场所、市场和编号、方向、数量、限价、只减仓位及 TIF。不从策略日志重建名册 |
| `orders.jsonl` | `orders` 以 `venue`、`scope` 和 `raw` 保留原生挂单、部分进度和终态，或明确的原生拒单。每笔已入队订单须有独立开单与终态。部分进度必须和同一来源时刻的累计分片一致。缺失、未知或互相矛盾时拒收 |
| `fills.jsonl` | `fills` 独立逐笔 maker 回报，字段为 `venue`、`scope` 和 `raw`。HL 系按 CLOID、OID、`tid` 和市场核对公开成交。Arcus 保留微秒时刻和独立成交 ID，另须提供有原始匹配证据的 `matches` 公开成交 ID 列表。不得按同价同毫秒猜配。每个公开成交仅能绑定一次，逐项核对方向、时刻、价格与合计量 |
| `market.jsonl` | `market` 原始接收顺序的公共行情。逐行提供 `venue`、`market`、`kind` 和 `raw`，不含客户、订单或成交标签。盘口采用下文 Book 投影，逐笔保留原生标识和来源时间。先检查全流延迟上限和顺序，再按入队前最后一份可见盘口至观察终点后 `max_delivery_ms` 切片。只有匿名汇总、已删逐笔 ID 或缺少连续覆盖证据的历史行情不能补齐此链路 |

[原生消息解析](../scripts/pair_basis_queue_wire.py)采用本仓库 Arcus 与 Hyperliquid 家族适配器所用的字段子集。[合成用例](../scripts/test_pair_basis_queue_sources.py)中的 `streams()` 提供精确字段和时间单位，`Synthetic.prepare()` 展示签收格式。字段未保留、真实成交时间域未校准、原始数据不支持关联时须保留缺口。测试代码中的临时身份和合成签名不能用于签收实盘。

Arcus 私流若提供 `originalSize` 或 `remainingSize`，投影应逐笔保留。按独立接收顺序核对原量和每笔成交后的剩余量，同一毫秒内也不得重排。强制成交、与只减仓方向矛盾的成交、明确的非 ALO 委托，以及用撤单或改单失败代替原单被拒，都会使该组样本失效。更新采集代码后须在新窗口开始前重新登记摘要。旧日志无法补签成独立证据。

HL 系原始消息若提供 `dir`、`startPosition`、`reduceOnly`、`tif` 等字段，须在精简投影前排除开仓、穿过零仓、强平、非限价或非只挂单等矛盾。Arcus 显式市场名在同一批次内须一致，投影在 `data.market_sha256` 中保留公开市场名称的摘要，与独立派发名册比对。同一市场名称和编号在整个窗口内保持一一对应。不能用订阅标识代替市场名。

Arcus 订单和私有成交分别保留原生行序号 `data.native_seq` 与批次序号 `data.batch_seq`。按来源角色、账户作用域、市场和字段分别检查，出现后缺失、倒退或布尔值均拒收。相同批次序号或向前跳号本身不足以判断丢帧。全程没有原生序号的旧格式无法证明连续性。公开行情帧、盘口与逐笔成交的显式市场名和编号须一致。盘口如有 `raw.marketId`，保留至逐单联结并与独立派发名册比对。变更采集或解析程序后，须在新窗口开始前重新登记代码摘要。

#### 独立采集端的管道

每个保管方在各自的受控环境独立启动一次[单路接收器](../scripts/pair_basis_queue_capture.py)，通过专用本机管道输入已按计划划定范围的 JSONL。运行用户要有独占目录，四方不共享写权限。先经独立渠道收到完全相同的 `plan.json` 与授权方已签的预登记文件。后者位于目录外，只有 `assignment` 和 `signature` 两个字段，分别为下节所述 `pair_basis_queue_assignment_v1` 对象和它的授权方签名。此程序无交易所连接、下单或签发功能。已有的匿名录播和策略主日志不能代替上游。

```bash
# 由独立采集进程将输出直接接入以下命令的标准输入
python3 -IB scripts/pair_basis_queue_capture.py \
  --role "$role" --queue-sources "$collector_private_dir" \
  --queue-registration "$signed_registration" \
  --queue-authority "$trusted_public_key"
```

- 起始行必须有 `type="begin"`、`role`、`collector`、`plan_sha256`、`first_seq`、`begin_ms`。计划摘要按文件原始字节计算。受控采集仅允许管道，冻结之后、窗口开始前须收到起始行并完成登记核验。应预留足够启动时间。历史区间只可通过另行登记的 `synthetic` 夹具测试接收器，不能标为本次受控采集。
- 每个数据行都提供 `role`、`collector`、`observed_ms`、`seqs`。同帧多条消息共用上游观测时间。`seqs` 由独立采集端按原始接收次序逐条给出，长度与帧内记录数严格相等，单条也用数组。不得将原生跨频道序号当作该投影序号。受控模式要求本机读取时刻不早于上游观测时刻，两者间隔不超过登记的 `max_delivery_ms`，与复核端另查的行情来源延迟分别计算。
- `dispatch` 另外给出 `data`，包含下表规定的独立发送记录。其他三路额外提供 `venue` 和原生 WebSocket 对象 `frame`。Arcus 接 `channel_data` 的 `contents`，HL 系接 `channel` 和 `data`。私有两路还需独立核定的 `scope`。订单接 Arcus `orders` 或 HL `orderUpdates`，私有成交接 `userFills`。Arcus 成交另需 `matches`，按帧内顺序每个分片给出一组有原始证据的公开成交编号。
- `market` 接 `trades` 及完整深度 Arcus `l2Orderbook` 或 HL `l2Book`，每帧深度另给实际可用的 `fx_ms`、`fx_usd`。不能以订阅历史、降级帧或增量深度冒充有效数据。独立保管方还须审查原始订阅、账号和作用域的对应关系、上游漏报、时钟及筛选过程。接收器仅保留关联所需字段，不能自行证明这些事实。
- 收尾行必须有 `type="end"`、`role`、`collector`、`plan_sha256`、`count`、`through_ms`、`drops`、`disconnects`，随后关闭管道。条数按展开后的记录计算，覆盖需达到登记结束点，丢帧与断线均须为零。不允许尾随数据、空流、重复字段、补号或续写。开窗前就要按最终七份文件的总预算规划规模，单端无法预知其他三路的实际大小。

Arcus 私有流在提取字段前检查整帧。外层包装不能另带方向、成交角色、状态或委托标识。每条成交须同时有委托和成交标识，不能混入订单状态或另一层批次。订单记录不能带成交标识或成交角色。任一成员冲突就拒绝整批，不能从中选择看似有效的挂单成交来评分。接收器有改动时，在新的采集窗开始前登记新版工具摘要。

Arcus 行情另保留原生序号。采集端与复核端均按市场核对完整深度图的 `lastSequenceId`、`globalSequenceId` 和逐笔的 `sequenceNumber`。完整图允许向前跳号。同一 `lastSequenceId` 对应的两侧价量须按十进制逐档一致，汇率和采集时钟可独立更新。计数器回退、时有时无，或盘口和逐笔只有一边有全局序号，均拒绝评分。全程没有原生序号的旧样本仍可回放，仅凭本地接收顺序无法验证上游覆盖。

盘口与逐笔的来源时间和全局序号须相互吻合，无论哪路先抵达。图的来源毫秒严格早于逐笔时，图的全局序号必须更小。图的来源毫秒严格晚于逐笔时，图可以已包含该笔，全局序号须大于或等于该笔。同毫秒不据此判断先后，模型仍暂缓使用同毫秒的图。跨频道检查在切片前进行，只用于拒绝矛盾样本，模型仍按原始接收顺序使用当时可见的数据。比如全局序号为 25 的逐笔后，来源时间更晚的图却只到 20，不能据此缩减排前量。

在投影后的深度记录中，买卖两侧均须是数组，每档须是恰好含价格和数量的二元素数组。独立签收复核在截取队列窗口前检查完整深度，回放入口再检查一次。字符串或对象即使能解包为两个数字也须拒绝。采集与复核代码有改动时按新摘要登记，不重写旧计划。

实时 [Arcus 增量簿](../feeder/exchanges/arcus_delta.go) 另有连续性要求。市场序号须逐次加一，同一全局事件可含多次更新。20 档快照之外零散出现的价格不能直接补进前五档。已知档位耗尽时撤下相应的过期视图，待完整快照恢复。独立最优报价和深度各自核对水位，停市空盘可以没有市场序号。回放评分仍要求原始完整图。

受控管道以同一个单调时钟预算约束整窗。首行必须在 `start_ms` 之前或当时收齐。收尾行及 EOF 的截止时间均为 `end_ms + max_delivery_ms`。写入半行、一直不关闭或缓慢追加字节都不能续期。稀疏行情无需额外心跳。墙钟回退、墙钟与单调时钟的偏差超过投递上限，或目录身份和权限发生变化时，不得签收。接收器属于预登记工具集合，修改之后须用新摘要重新登记。

Arcus 私有增量单帧只能包含一个市场编号，显式市场名必须一致。投影前核对 [订单频道](https://docs.arcus.xyz/api-reference/account/orders.md) 中的撤单原因与[订单状态](https://docs.arcus.xyz/api-reference/public/get-order-status.md)。`MODIFY_CANCELED`、未知或与状态不符的原因都会阻断采集。对只减仓 ALO，`status=OPEN` 且 `state=PARTIALLY_FILLED`、剩余量严格在零与原量之间才按该形态记录部分进度。仍须核对逐笔成交与最终状态。不得将这套采集规则用于判断 IOC 停机单已验平。

接收器复验登记与落盘字节后留下 `<role>.jsonl` 及 `<role>.unsigned.json`。返回 `PENDING_EXTERNAL_SIGNATURE` 仅表示生成了待签对象。失败时保留私有残件，禁止覆盖或续写，不能把失败尝试重新包装为无缺口时窗。独立采集方核对原件后在外部签署待签对象的完整字节，各方保管签名。复核端按原字节接收四份 JSONL 与同一计划，核对各路签名并按下节完成外部签收，再运行上面的 `pair_basis_queue_sample.py`。缺少任何签收均不得用合成数据补齐。[合成管道测试](../scripts/test_pair_basis_queue_capture.py)中的 `frames()` 和 `native()` 给出全部字段、批量封装及实际 CLI 贯通示例。

#### 登记与验签

- `--queue-authority` 只接受通过独立可信渠道预先固定的 Ed25519 **公钥**文件，内容为 64 位小写十六进制和换行。`--queue-receipt` 为外部保管的回执。两份文件均须位于数据目录外。严禁从待验数据包、工具示例或现场临时签发的身份取得信任锚。验收端不需要任何私钥。
- 回执由 `statement` 和 `signatures` 构成。签名对象使用本仓库规范 JSON 的 UTF-8 字节加一个换行，签名为小写十六进制。授权方签署 `pair_basis_queue_assignment_v1`，绑定计划及组合文件的 SHA-256、独立日志保管公钥、复核公钥和冻结时刻。计划绑定四流公钥。七个角色必须分别使用不同公钥。
- 四个采集方分别签署 `pair_basis_queue_attestation_v1`，绑定登记计划摘要、角色和该流的 `seal`。每个 `seal` 包含采集公钥、原始文件字节摘要、首序号、条数、首尾覆盖时刻、丢帧及断线次数。独立日志保管方按同格式签署 `journal_collector`，其 `seal.sha256` 是将 38 个槽名映射至各自完整主日志字节摘要的规范 JSON 摘要。文件追加或替换后需重新审验，旧回执不可复用。
- 独立复核方在整个时窗结束后签署完整的 `pair_basis_queue_receipt_v1` 声明，其中包括上述登记绑定、四份流凭据、日志摘要、时钟及覆盖实证摘要和逐项核验的七项前提。各流首尾须包住整个时窗，丢帧和断线均须为零。回执、日志、配置和源文件在输出评分前再次核对身份与字节。
- 签名通过只能确认与带外公钥匹配的承诺和数据内部一致性。是否由真实独立系统采集、是否按时冻结、时钟偏差界是否可信、原始数据是否完整，均须另查。回执重复读取只能复现同一离线诊断，禁止将同一窗口当作多轮新实测。

#### 内存关联对象与合成兼容

先核对注册窗口起点之前的挂单。相同场所和市场若有此前发起、在起点前没有终态的只挂单委托，返回 `unverified_prior_maker` 并停止评分。窗口内才出现的终态无法证明窗口起点的队列已经排除自单。入场盘口的源时间也必须落在注册窗口内，迟到的旧盘口不能用于校准。

核对旧单时按意图、回执、终态的顺序检查时间、订单号和成交数量。收到交易所回执后，本地取消标记无法清除该挂单。同一会话、同一腿内，交易所订单号不能跨窗口归给另一条意图。先前签收的工具摘要不能替代新版核验。

入场盘口的来源毫秒须严格早于订单创建所在毫秒。同毫秒无法排除自单已展示，首次收到挂单更新的时间也不能替代创建时间。每笔与私有成交关联的公开成交都须符合对应腿的冻结数量步长。预测窗口外、订单终态前的成交仍参加核验，但不延长预测窗口。校验器变化会改变工具摘要，须按新摘要独立签收。

主机内存中按客户标识关联订单，仅从主日志取客户标识及本机意图、终态时间戳供关联使用。名册、量价、交易所状态、分片和行情来自独立流，再与完整日志交叉核验。程序不将合并后的记录写盘。所有真实输入均不得提交、上传、复制进报告或将原始内容打印到终端。

旧 `--queue-evidence` 只保留给 `origin=synthetic` 的单文件夹具。直接传入 `controlled` 的拼接文件会返回 `missing_external_source_receipt`。下表说明内存中的 `pair_basis_queue_join_v1`。可参考[合成关联夹具](../scripts/test_pair_basis_queue_join.py)的 `fixture()` 和[逐单检查代码](../scripts/pair_basis_queue_join.py)。

| 字段 | 含义与校验 |
|---|---|
| `schema`、`origin` | `pair_basis_queue_join_v1`，真实受控数据标为 `controlled`，测试标为 `synthetic` |
| `start_ms`、`split_ms`、`end_ms`、`frozen_ms` | 前三个须与命令行完全一致。冻结时刻不晚于前窗起点。两窗左闭右开 |
| `horizon_ms`、`max_book_age_ms`、`min_resting`、`min_days` | 预先指定的正整数。分别为入队后观察时长、最大簿龄、每窗已确认挂单最低笔数与覆盖的最低 UTC 日数 |
| `proofs` | 逐项核验 [原有七项前提](../scripts/pair_basis_queue_calibration.py) 后方可声明。任何一项不确定都不得标真，核验器本身不能认证声明、独立来源或冻结历史 |
| `slots` | 按已确认挂单涉及的槽名传入规范化回放槽配置。检查两腿市场、价格与数量步长。价格、数量和费用均用十进制字符串 |
| `orders` | 每笔 PostOnly 退出提交一行，含拒单和零成交。以客户标识关联，复算组合配置、槽、两腿作用域、会话、腿与请求绑定。逐项检查原量、方向、最终委托价、本地日志创建和终结戳、交易所订单标识及累计量。交易所时刻和本地日志时刻分开保留。未确认挂单、状态矛盾或未决均阻止评分 |
| `fills` | 独立逐笔 maker 成交，包含交易所订单和成交标识、客户标识、场所、账户作用域、市场、方向、数量、价格、来源和观测时刻。重复、缺失、非挂单成交或错配使全组失效。分片总量须与独立终态及本地记录一致 |
| `windows` | 每笔确认挂单一份独立的市场窗口，按可用时刻与连续序号排列。每项事件含 `seq`、`available_ms`、`kind`。盘口使用回放 Book 字段，成交使用 `trade_id`、`source_ms`、`aggressor`、`px`、`qty`。保留预测截止后的迟到检查尾段，`complete_through_ms` 晚于评价截止且早于阶段末尾，`gap_free` 必须有外部覆盖证据。订单的 `window_digest` 用 [规范 JSON 摘要](../scripts/pair_basis_evidence.py) 绑定整份窗口。未确认入队的明确拒单不附行情窗口 |

必须先在同一已校准的时间域内确定 `arrival_ms`、`terminal_ms` 和 `observed_ms`。本地的 `intent_ns`、`terminal_ns` 只用于核验日志关联。挂单有未成交余量时，另须提供独立确认的撤单生效时刻 `cancel_ms`，须与交易所终态一致。全成和拒单该项留空。不得把收到撤单请求或本地判定超时的时刻当成生效时刻。完整成交不会缩短模型时长。较早的实际撤单会截断模型的可成交区间，因此结果以实际撤单路径为条件。

同一场所、同一市场上，下一笔用于估计入队位置的盘口来源时间须严格晚于上一笔的交易所终态，避免把自己的旧挂单计入排前量。模型只消费观察时长内可用的同价对侧逐笔。成交源时间与入队、撤单或观察终点同毫秒而无法确定先后，或有效期内的成交在截止后才可见时，整组不评分。保守模型只使用源时间严格早于该逐笔的已可见盘口来收紧排前量。触价、增量、撤量本身不会生成成交。重叠市场窗口、重复消费同一成交、逐笔量无法覆盖该时刻独立实成量、盘口过旧或缺档均会阻断结果。观察期后的分笔仍须核对累计量，但不计入较早的成交标签。

三个模型使用同一批挂单，按单计算成交比例平均绝对误差、偏差、误报与漏报。另按预测零成交、部分成交、全成分组，冻结前窗每组实测有成交的比例，计算后窗 Brier 和偏差。如果后窗出现前窗缺失的分组，保留 `unseen_rows` 并隐藏整窗概率评分。评分前重新检查全部文件身份与内容。返回 0 只表示可以出具固定模型诊断，返回 1 表示证据不足，返回 2 表示文件或输入无效。所有结果保持 `live_authorized=false` 和 `provenance_verified=false`，不拟合排前参数、不修改交易配置，也不替代 E4。合成关联复验使用 `python3 -B -S scripts/test_pair_basis_queue_join.py`。独立来源复验使用 `python3 -IB scripts/test_pair_basis_queue_sources.py`，须核对签名用例实际运行，无依赖跳过。

## 成交后的价格与费用

在每个队列场景下查看 `portfolio_A.fill_markouts` 和 `portfolio_B.fill_markouts`。两臂分别按 `hedge_maker`（对冲腿挂单）、`hedge_ioc`（对冲腿主动成交）、`primary_ioc`（主腿主动成交）汇总。只计连续组合实际记账的成交，分片逐笔计数，同根退出对照不重复计入。无成交时 `groups` 为空，该臂有证据缺口或风险事件时整个字段为 `null`。

`scripts/pair_basis_markouts.py` 从模拟成交入账时刻 `fill_credit_ms` 起，分别观察 0、1、2、4、8、16、32、64、128、256 秒。长窗口沿用相同的盘口和汇率新鲜度要求。越过回放截止时间的观察点记为 `past_cutoff`，不再加入待观察队列。IOC 在订单抵达并撮合时入账，回执延时仍约束下一笔下单。挂单在接收逐笔成交时入账，未配平风险仍从成交来源时刻起算。每个观察时点采用当时已收到的最后一份本腿盘口，与组合盯市共用美元中间价 `book_mid_usd`。同毫秒的新盘口可用，晚一毫秒的更新不可回填。

每笔毛额等于成交时的有符号美元现金流加上有符号成交数量乘以观察时点的美元中间价。费用沿用成交当时的金额，返佣为负。阅读每个 `horizons` 项时先看覆盖，再看成本。

| 字段 | 用法 |
|---|---|
| `matched`、`invalid_mark`、`past_cutoff` | 有效、盘口或汇率无效、超出窗口的笔数。三者之和为本组 `fills`。截止毫秒仍可计入 |
| `matched_notional_usd`、`gross_usd`、`fees_usd`、`net_usd` | 只统计本时点有效的成交。不得向已失去价格覆盖的样本分摊费用 |
| `matched_net_bp` | 净额除以有效成交名义额再乘 10,000。无有效样本时为空。比较两臂时同时检查样本覆盖差异 |

例如合成买入 1 单位，成交价 99.98 美元，即时中间价 99.99 美元，返佣 0.004999 美元，即时净额为 0.014999 美元。这个指标单独衡量成交后的价格变化，不含资金费或已有库存损益。各观察时点会重复观察同一笔成交，不能跨时点相加或再计入组合收益。

### 用同一批成交拆分成本

每个观察时点的 `paired` 只对即时与目标时点都有有效中间价的成交做归因。`by_side.buy` 和 `by_side.sell` 同样按成交方向分开统计，只显示有成交的一侧。用带符号数量乘以成交价减即时中间价得到 `slippage_usd`，乘以目标中间价减即时中间价得到 `drift_usd`。价格均折算为美元，正滑点是成本，正漂移有利于持仓。净额满足 `net_usd = drift_usd - slippage_usd - fees_usd`。各项基点均以本组双时点有效成交名义额加权。

先按笔数和美元名义额核对 `invalid_zero`、`invalid_after_zero`、`past_cutoff_after_zero` 和 `matched` 四类，合计应覆盖全组。没有双时点有效成交时金额分解和基点为 `null`。例如在五笔合成成交中，总名义额 1,529 美元，目标时点有效 804 美元，同时具备即时价格的仅 299 美元。直接相减两个时点全组结果会混入样本变化。已成交样本无法衡量未成交机会，也不能单独证明策略有优势。

从仓库根目录分别运行 `python3 -B -S scripts/test_pair_basis_markouts.py` 和 `python3 -B -S scripts/test_pair_basis_queue.py` 复验。新计算模块纳入前向登记的程序摘要。旧登记保留原版本，程序摘要变化时不能复用旧签收。

## 核查结论与边界

- **同根对照**在可见排前 A 的持仓段第一次退出选择前冻结，摘出单槽独立回放。包括根之前的已耗深度、接收时刻、订单请求窗口及仓位。反复挂单仅计一次根。两种队列和两臂使用完全相同的根。局部现金不能叠加组合增量。
- **连续组合**在每种队列下独立演化 A、B，固定市场数据及普通轮询，允许未来开仓机会、仓位和资金自然分化。首个命令分叉必须位于目标路径。输出 `model_delta_bp` 仅为该模型下两臂期末权益差相对期初权益的基点值。
- **接口与签收**在受控进程调用 `replay(data)` 可取各队列的 `paired`、`portfolio_A`、`portfolio_B`。与[既有比较器和前向检查](PAIR_BASIS_OFFLINE_EVIDENCE.md)字段兼容。不得将回放摘要倒填成预注册摘要。独立复核、五项压力、尾部覆盖和实际成本均未获签收。即使上游强行将整体验收置为完整，分项缺口仍须拦截。
- **尚未覆盖**完整 Rust 风控状态机、实际交易所分档价格、签名与账户反馈、动态保证金、非等量初仓、真实账户限频和流动性冲击。轮询表模拟串行等待，不能代替生产调度器。模拟确认延迟由输入设定，不证明线上 200 ms 时限。两种队列均为假设，不能解释为真实上下界。
- **回退**只需停止调用新离线入口。保留输入摘要、受控结果和原有登记，不修改任何实盘配置。
