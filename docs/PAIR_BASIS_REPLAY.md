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

## 核查结论与边界

- **同根对照**在可见排前 A 的持仓段第一次退出选择前冻结，摘出单槽独立回放。包括根之前的已耗深度、接收时刻、订单请求窗口及仓位。反复挂单仅计一次根。两种队列和两臂使用完全相同的根。局部现金不能叠加组合增量。
- **连续组合**在每种队列下独立演化 A、B，固定市场数据及普通轮询，允许未来开仓机会、仓位和资金自然分化。首个命令分叉必须位于目标路径。输出 `model_delta_bp` 仅为该模型下两臂期末权益差相对期初权益的基点值。
- **接口与签收**在受控进程调用 `replay(data)` 可取各队列的 `paired`、`portfolio_A`、`portfolio_B`。与[既有比较器和前向检查](PAIR_BASIS_OFFLINE_EVIDENCE.md)字段兼容。不得将回放摘要倒填成预注册摘要。独立复核、五项压力、尾部覆盖和实际成本均未获签收。即使上游强行将整体验收置为完整，分项缺口仍须拦截。
- **尚未覆盖**完整 Rust 风控状态机、实际交易所分档价格、签名与账户反馈、动态保证金、非等量初仓、真实账户限频和流动性冲击。轮询表模拟串行等待，不能代替生产调度器。模拟确认延迟由输入设定，不证明线上 200 ms 时限。两种队列均为假设，不能解释为真实上下界。
- **回退**只需停止调用新离线入口。保留输入摘要、受控结果和原有登记，不修改任何实盘配置。
