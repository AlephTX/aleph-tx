# Pair Basis 离线证据工具

工具只读受控导出，除手动登记和单次任务外不写文件。收益结论需要来源验证、独立复算和单独审批。任何工具结果均不授权交易。

## 用合成输入复验

在仓库根目录运行，无需行情、账户、私有文件或网络。

```sh
python3 -B -S scripts/test_pair_basis_cli.py
python3 -B -S -m unittest discover -s scripts -p 'test_pair_basis*.py'
```

第一条用合成记录穿过五次真实的标准输入、输出和退出码检查。输出标有 `synthetic`。其中展示的 `REVIEW_READY` 只说明这组人为构造的全覆盖假设达到旁路判定条件。第二条还覆盖故障、仲裁、并发、重试和统计反例。

## 输入约定

每次从标准输入接收一个 JSON 对象。不接收输入目录、数据库名和要执行的命令。下面各命令需由受控上游提供相应对象。不要在交互终端粘贴私有记录。原始材料和明细保持在授权环境，聚合输出仍按内部证据处理。禁止读取封存窗口。

- 精确数量、费率和金额用十进制字符串。时间、行数及序号用整数。时间均为 UTC Unix 毫秒，带 `_ns` 后缀的日志字段为纳秒。缺失值不能替换成零。
- 按 [pair_basis_evidence.py](../scripts/pair_basis_evidence.py) 的 `digest` 对对象取摘要。保持数组顺序，不使用带缩进的文件摘要替代。源文件校验由接收端完成。重复 JSON 键和非法输入返回退出码 2 及 `invalid_evidence`，不输出输入内容。
- 下列合成构造函数既可用来查看完整字段，也可用于生成新的离线反例。身份、窗口、成本和费率仅用于测试。上游要用独立采集的真实字段替换，不能把测试常数用于验收。

## S1　核对一个组合会话

### 第一步　逐账户核销原币

运行 `python3 -B -S scripts/pair_basis_native.py`。输入契约为 `pair_basis_native_v1`，参见[完整合成样本](../scripts/test_pair_basis_native.py)和[校验器](../scripts/pair_basis_native.py)。上游须在授权环境内生成和传递输入。只留脱敏统计，不把原始材料写入仓库。

1. 取同一组合一个稳定的启动会话，核对实际账户、市场清单、期初空仓与权益。记录共同的 `start_ms`、`cutoff_ms`、`slot_count`，确认所有日志在取样前后属于同一会话。逐槽提供下节的订单、周期、库存与身份字段。本入口只接受空仓开始的单位线性合约，不合并额外恢复会话。
2. 将账户按 `scope,venue` 唯一分组。每组的 `fills`、`funding`、`positions`、`open_orders`、`opening_equity`、`ending_equity` 必须来自独立的完整账单及实际快照。核实分页、并发变仓和起止余额后方可声明 `complete`。取价期间出现变仓或结算应重取截面。资金划转或利息另计，当前有此类记录直接拒收。
3. 按市场、委托 ID、线缆 ID、方向、时间、限价和流动性角色核对。每组账单内 Arcus 按 `trade_id` 去重，HL 系列按原始 `market, time_ms, trade_id` 去重。市场和时间必须保留成交源语义。不同订单号不能让同一成交重复入账，归属冲突时拒收这一组账单，保留原始记录待核。逐委托合计数量及成交额，要求与日志或唯一关联的周期 VWAP 相等。首开或同向加仓不能产生价格损益。每次回到零仓时逐市场闭合已实现损益，禁止前后两段相抵。资金费必须对应结算时仍在的仓位。成交和结算同毫秒不能定序时记缺口。
4. 买入现金为负，卖出为正，扣除手续费净支出。原币期末权益应同时等于“期初权益 + 交易现金 + 已入账资金费 + 期末库存带符号市值”和“期初权益 + 扣费后已实现损益 + 已入账资金费 + 未实现损益”。逐市场再核对现金和库存桥。使用 [Arcus 成交](https://docs.arcus.xyz/api-reference/public/get-fills.md)时此导出规定 `closed_pnl` 已含费用，另用[账户余额](https://docs.arcus.xyz/api-reference/public/get-account.md)复核现金。逐仓核对最后变仓后尚未进入余额的 `since_change`，从资金费累计中扣除待结部分。使用 [HL 成交查询](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint)时此导出规定 `closed_pnl` 为价格损益，另扣费用一次。上游口径改变必须重验两式。
5. `NATIVE_BALANCED` 只证明本次导出的原币账务关系。检查 `open_slots`、`position_rows` 和 `open_orders`，不得据此判断可重启。只读核对不改变交易日志。缺少对应时刻汇率不得假设稳定币等价，`usd_verified` 和 `live_authorized` 恒为假。

#### 多档成交的独立对照

1. HL 系列可以在每腿附同市场元数据的整数 `sz_decimals=d`。按 [价格与数量精度](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size) 校验每笔价格和数量。逐笔非整数价最多五位有效数字，整数价不受此限。此条不用于回执均价。逐笔金额合计乘一百万，将其除以整手数得到商和余数。仅当余数非零且直接回执按 `10^(6-d)` 换算后恰等于商，才计入 `<venue>_receipt_matches_integer_quotient`。此计数不证明交易所采用某种舍入规则，原始逐笔和回执之间的差异仍阻断核销。
2. Arcus 可逐账户给每条私有成交附上微秒 `time_us` 和非空 `matches`。每个涉及的市场必须在腿配置附同一交易期的 `step_size` 和 `tick_size`，使用[市场元数据](https://docs.arcus.xyz/api-reference/public/get-markets.md)中的基础刻度。两者乘积必须为 `1e-9`，公开成交的数量与价格须分别整除各自刻度。采集端须查完整的[公开撮合记录](https://docs.arcus.xyz/api-reference/public/get-recent-public-trades.md)，核对对应 maker 或 taker 地址、私有子账户与委托归属，归一到该账户的 `scope`、`order_id`、`maker`、`side`，保留公开 `trade_id`、`market_id`、`time_us`、`price` 和 `size`。禁止将两个接口的成交 ID 直接等同。截断、同一撮合多重归属或无法确定地址时拒收整份对照。工具复验绑定、时间、限价、最小记账单位和数量，手续费仍按私有成交只扣一次。
3. `arcus_public_market_bridges` 计按公开成交价重算后持仓损益与成本相符的市场，分母为 `arcus_public_markets`。`arcus_public_net_exact` 单独核对净现金。任何一条公开成交合计与对应私有成交价额不等都会新增 `arcus_match_notional`，反向差异互抵也不放行。对照结果不能替代原始账单、冲销尾差或证明美元收益。

#### 差异定位

- 交易所终态、写日志后本地取消、仍未决分别计入 `terminal`、`local_cancel`、`unresolved`。本地取消不计被动尝试。原币与统一计价入口共用此口径。
- 多档成交的直接终态均价若落在实际成交区间内，但均价乘数量与逐笔金额不等，记录 `unverified_vwap` 并继续核对其它账户。现金始终按逐笔价量计算。该委托不计入 `matched_legs`，结果必为 `INCOMPLETE_EVIDENCE`。单价冲突、越界、缺价和数量不符仍拒收。即使呈现固定截断，也不得从样本推定场所精度或扩大容差。
- 每个市场每次回到零仓时独立核对。若该段非零残差恰好等于按买正卖负计算的“回执价减成交价乘实成量”之和，计入 `segment_equals_signed_vwap_difference`。这只描述数值关系。持仓段、市场和总账可能反映同一差异，禁止累加成多笔损失。
- 新采集的资金费逐行附结算时有符号仓量 `size`，来源为 [Arcus funding](https://docs.arcus.xyz/api-reference/public/get-funding-payments.md) 的 size 或 HL 资金事件的 szi。同一账户一旦提供，逐行必填。按结算前逐笔重建库存精确比较。仅在 `funding_size_verified` 与 `funding_rows` 相等时才有全覆盖。成交与结算同毫秒仍列歧义。
- 新采集的 Arcus 仓位应逐行传入 `borrowed_capital`，取自 [Arcus account](https://docs.arcus.xyz/api-reference/public/get-account.md) 的 borrowedCapital。多仓为负，空仓为正。核对它与带符号市值之和是否等于浮盈、交易现金扣除已实现部分后是否与它相符，以及期初加已实现净额、已入账资金费和借入资本之和是否等于净报价余额。任一仓位提供此字段后必须全部提供。旧快照全缺时沿用基础核对，不能声称完成资本核对。
- 误差统计按场所和等式分组，`le_1e-4` 等标签表示绝对差额所属原币数量级的上界，仅用于定位。任何非零差额都阻断完整核销。不能根据退出码单独判定通过。

#### 原截面与新截面的独立结算复核

用 `python3 -B -S scripts/pair_basis_settlement.py` 从标准输入接收 `pair_basis_settlement_v1`。参见 `scripts/test_pair_basis_settlement.py`。分别提供同组合、同账户组的 `original` 及更晚的 `current` 两份完整原币导出。可以是同一启动会话的新截面，或之后另一个空仓启动的稳定会话。两个截面都重新核销，逐行提供资金费仓量，Arcus 未平仓还需借入资本。

- HL 系列多档委托在账户的 `order_costs` 提供独立成本明细，按市场和委托核对 `size` 与未扣费的 `gross_notional`。没有场所精度证明时仍保留 `unverified_vwap`。禁止把整数商或账单自身的合计当作独立凭证。
- Arcus 在账户的 `postings` 按过账次序记录每次变仓的成交号、市场、毫秒时间、变动前后净报价余额、此次实际入账资金费与账户累计入账资金费。用独立结算流水的 `opening_posted_funding` 与 `ending_posted_funding` 封住首尾。每笔单独核对前一仓段累计、本次实记和余额连续性。资金费指数必须先通过已核实的场所口径转换为实际入账金额。缺少凭证不得按差额反推。
- `NATIVE_STATEMENTS_CONSISTENT` 只描述两份输入的原币关系。账单来源、凭证独立性、时点汇率、当前验平和运行授权仍须分别核验。

### 第二步　按成交时点归因

运行 `python3 -B -S scripts/live_attribution.py --pair-basis`。输入由 [capture](../scripts/test_pair_basis_attribution.py) 展示。组合在通用 SQLite 中只有快照。原入口遇到此类会话会明确提示改用该模式。

1. 组合字段为 `schema=pair_basis_capture_v1`、`portfolio_id`、`session_id`、`start_ms`、`cutoff_ms`、`code_sha`、`config_digest`、`slot_count` 和 `slots`。按原清单列齐所有槽，包括无订单的槽。不得混合不同启动会话。
2. 每槽提供 `pair_id`、`epoch`、`primary`、`hedge`、单个 epoch 的 `journal` 记录数组及按发生顺序的 `cycles`。每腿给出实际场所、市场、市场数值 ID、既有的 scope 摘要、线性合约乘数、报价币、期初与截止库存。非零库存需同截面的 `opening_mark_usd` 或 `ending_mark_usd` 及对应毫秒时间。原记录见 [ExecutionJournalRecord](../crates/aleph-exec/src/journal/mod.rs) 和 [订单命名空间](../src/strategy/pair_basis_ids.rs)。上游须按原始账户绑定独立提取两个 scope，不得从待验证的同一条意图反推整份清单。
3. `cycles` 取 [组合遥测](../src/runtime/pair_basis_portfolio_telemetry.rs)的 `cash` 子模块中 `pair_basis_cycle_exec` 和 `pair_basis_single_leg_reduced` 的字段。新格式使用 `session_epoch`、`decision_seq`、`seq_start`、`seq_end`，后两项构成左闭右开的订单序列范围。单腿减仓将范围内同腿、同向的全部 `x` 分片按实成量合计，包括零成交。提供 `routes` 时应列齐 `pair_basis_route_decision` 的配对尝试，含零成交和未提交。漏报、与单腿减仓重叠或互相矛盾的决策无法核销。旧格式用角色、用途、数量、余仓和事件次序作双向唯一匹配。多解、未确认、仅有分片总均价均保留缺口。
4. 无 pending 的零成交减仓必须只占一个序号，按 `seq_start` 前最后一条委托重建两腿库存。首笔使用两腿各自的 `opening_qty`。即使位于日志尾部也需要独立预检拒绝证据，核实所有缺号后才能将 `sequence_gaps_verified` 置真。此标记无法豁免库存差异。可另提供紧随主会话后的 `flatten_epoch` 与 `flatten_journal`。签收记录不充当成交。存在外部变仓、跨会话衔接或未决时，先处理证据缺口。
5. 每个有成交的意图用 `settlements` 中唯一、已按交易所成交明细汇总的账单核对。含订单身份、方向、累计数量、均价、报告币手续费净支出，返还取负。非 USD 需成交时刻及可用的 `fx`、`fx_observed_ms`、`fx_valid_until_ms`。估费仅在账单缺失且有可用价格时采用该腿的 `maker_fee_bp` 或 `taker_fee_bp`。每槽需实际 `funding_usd` 和 `funding_covered_through_ms`。
6. `account` 提供相同起止时点的权益、外部净流量和已核实的其他调整。只有上游原币账簿核验完成才置 `native_ledger_verified=true`。本版采用严格零残差，剩余舍入差额不自动豁免。未提供账单、资金费或估值不能核销。

组合日志中 `paired_gross_edge_bps` 和兼容字段 `realized_edge_bps` 只描述配对部分的均价差。出现撤险、残仓或估值不全时，旧 `net_edge_bps` 留空。[配对执行](../src/strategy/pair_basis_exec.rs)的 `cash` 模块按实际数量和各笔 VWAP 分列 `est_trade_cash_usd`、`est_fee_usd`、`est_net_cash_usd`。入场孤腿反向核销的费前现金已包含在总额内，不能重复加上 `est_entry_unwind_round_trip_usd`。跨币种采用决策时的两条美元报价，同结算币按面值估算。成交价或必要汇率缺失时，相关字段未知，检查 `cash_fx_basis` 和 `cash_estimate_complete`。旧费用累计值仅含可估部分，同时检查 `incomplete_cash_cycles`。这些估算不含库存盯市和资金费，独立结算归因仍需成交时汇率、实际账单和权益桥接。

[归因输出](../scripts/pair_basis_attribution.py) 中 `closed_prefunding_bp` 是已闭合段按入场对冲腿名义额加权的扣费、计资金费前收益。组合 `model_net_usd` 另含期末和期初库存差及资金费。两者不可相加。捕获间隔使用意图日志时钟，不能当成交延时。状态从 `counts_only` 到 `estimated` 再到 `reconciled`。最后一项只确认给定导出内容的账务一致性，不证明原始账单和输入清单真实完整。

## S2　同一持仓段的退出对照

[连续双臂组合回放](PAIR_BASIS_REPLAY.md)负责生成逐臂状态与分段对照，下面的比较器单独复核相同根的分段证据。模型输出不能升级为真实前向证据。

运行 `python3 -B -S scripts/pair_basis_comparison.py`。参照 [comparison](../scripts/test_pair_basis_forward.py) 准备 `pair_basis_exit_paths_v1`。

- 由已有回放引擎生成两个路径的完整结果，本组件不模拟交易所撮合。根候选必须在路由前冻结。每个 `slot + holding_segment` 只有一个根，固定数量、可见时间、市场状态摘要、时段、股票认定、超时与现有主动越过资格。按相同根摘要为两臂各提供一次结果。不得用不同版本的时钟或成交子集拼接。
- 将 E5 的 `session_regime` 映射到 `regime`，允许 `us_rth`、`pre_market`、`post_market`、`off_hours` 或 `unknown`。脚本读取[仓内日历](../src/strategy/rwa_calendar.rs)的假日表与半日表，用系统 `America/New_York` 时区独立复算 2024–2028 年股票时段。未覆盖或标记矛盾时阻断晋级。缺少时区或日历源码时不能出具报告。
- 根候选使用 A 的 `eligible`、`timed_out` 和 `bypass`。A 保留原资格和主动越过，B 只修改常规时段的股票 Arcus/TradeXYZ 退出。计划路径取两臂各自完成数量和限价校验后的结果。被动不可行时仅按 `reason=passive_infeasible` 认可回退 IOC。完全不可行保留 `planned_route=none` 和 `reason=infeasible`。实际路径将 `none` 映射为 `no_submission`。未提交、零成交和后续重试均保留。
- 每臂同一截面报告完整现金流、费用、汇率、资金费、盯市差、未平数量和名义额。等待区间取并集。跟踪至原开仓时间后至少 24 小时并保留最后回执。截面后的成交不能替代截面估值。未覆盖情况返回 `INCOMPLETE_EVIDENCE`。
- 即使得到 `PAIRED_ONLY`，也只支持局部机制分析。没有完整组合连续回放不能用分段现金来代替组合增量。

## S3　冻结、手动触发、旁路裁决

完整输入见 [registration 和 experiment](../scripts/test_pair_basis_forward.py) 及 [bind](../scripts/test_pair_basis_forward_job.py)。同一版本应先通过合成测试，再在获准的离线环境触发。

1. 在首个入组窗口前，向 `python3 -B -S scripts/pair_basis_forward_job.py --register` 提供单独的研究清单。包括研究主体、构造者和复核者、已消费与允许窗口、时间、基线与代码摘要、唯一差异、风险约束、区块长度、有效天数与尾部要求、成本和延时、两种排队情景、检验家族与资源上限。填写 `calendar_version=nyse_2024_2028` 和 `slot_map`，以槽名为键，每项含 `primary_market`、`hedge_market`、`route` 和 `equity`，并填 `slot_map_digest=digest(slot_map)`。两个排队情景必须使用不同的策略摘要。样本量及经济门槛需事前校准。`min_active_days` 按实际从 PostOnly 切换到 IOC 的独立 UTC 日计算，主动越过或无提交均不增加该计数。损益与风险仍覆盖整段全部日历日。
2. 在允许窗口验收后由授权上游完成原始数据的校验和回放。为每个场景准备 S2 双臂结果、独立演化的 `portfolio_A` 与 `portfolio_B`、[原有五项压力测试](../scripts/quant_breaker_suite.py)的完整严格报告。逐 UTC 日提供每槽和组合增量、期末权益、风险极值、费用与时间覆盖。逐日槽集合必须与登记一致。总体及每一臂分别填 `safety_incident`，任一为真则停止，缺失则不可晋级。周末和跨日持仓都参与。不可用单一组合的重复估值虚构两条路径。
3. 复核者重算相同的 `evidence` 对象，独立输出 `replica_digest`。在冻结终点后，向 `python3 -B -S scripts/pair_basis_forward_job.py --run-once` 提供完整输入和 `receipt`。接收端需先核对源文件摘要并填写 `verified_windows`、`tape_digest`、`evidence_digest`、`complete` 及复核身份。组件核对摘要和声明的一致性，身份及签收可信性由外部权限隔离负责。
4. [手动触发器](../scripts/pair_basis_forward_job.py)只使用固定的本地忽略目录 `.agent-state/research/pair_basis_forward/`，目录须为所有者私有。注册时在同一把锁下核对窗口占用，并原子写入清单、程序、窗口归属的摘要及本地时刻。相同注册幂等。程序变更、半文件、收据错误或未到期均阻断正式判定。没有自动重试、外发或自动交易。
5. 纯离线预演可直接运行 `python3 -B -S scripts/pair_basis_forward.py`，输入同上但无需 `receipt`。预演不写登记，也不限制完整结果的查看次数。只用合成或已公开的开发样本预演。正式证据与执行权限须由独立复核者隔离，提议者不能读取原始结果、调用预演处理正式样本或改写本地登记。所有触发方式只输出旁路结果，不改原研究管道的候选和失败登记。

#### 窗口占用与补件

- 同一研究沿用稳定的 `parent_study`，按 Unicode NFKC、大小写折叠及空白归一化后，与标准化窗口编号逐项绑定。已登记窗口即保留，改名假设、改参数、改变家族或只复用部分编号都会被拦截。检查只覆盖同一目录内、有归属索引且使用相同研究标识的登记。跨主机、换研究标识、不同编号覆盖同一行情，均须由复核者核对原始时间范围和数据来源。注册回执的 `legacy_unindexed` 给出未带归属索引的历史登记数。有旧记录时需查原清单并补齐 `consumed_windows`，旧记录保留原样并用匹配程序复查。
- 到期、身份声明和摘要绑定通过后，任务在同一注册锁下先写带序号的 `.attempt.json`，记录收据绑定键、证据摘要、逐窗来源的联合摘要和时间。收据 `complete=true` 表示复核者完成签收，证据本身仍可能缺项。出现 `INCOMPLETE_EVIDENCE` 时写同序号 `.incomplete.json`，只返回补件原因、空场景及必要标识。早先完整的场景也不显示收益、区间或方向性裁决。可以用原始行情补齐证据并重新签收，保留历史尝试。若逐窗来源摘要发生变化，任务在评分前以 `changed_window_receipt` 停止本次提交，交独立复核者核对原件。
- 签收后先遍历整份证据中的显式风险标记，覆盖压力报告、摘要、各项攻击和明细。即使其它场景缺失，`safety_incident=true`、`status=STOP_RISK` 或 `verdict=STOP_RISK` 仍优先停止。普通压力测试失败沿用原裁决规则。
- 证据缺少完成标记、双臂路径、逐日记录、槽位、费用或风险字段时，按已识别的缺项补件。补件只列结构与覆盖方面的原因。全部场景通过完整性检查后才核对 `model_delta_bp`，数值核对未通过时统一返回 `unresolved_evidence`，不回传实际数值或差异方向。格式矛盾或执行中断可能不会生成补件记录，不能把异常当成更换收据的依据。
- `STOP_RISK` 单独写入 `.stop.json`，该注册永久停止。其它最终裁决先写 `.complete.json` 再返回，`recorded_ms` 记录首次可披露结果的本地时刻。两种终态都只允许原键重读，换收据不能重算。中断留下的临时文件不算已发布。若已有尝试而没有补件记录或终态，只能用相同收据恢复。无法原样重试时保留记录、停止并提交独立复核。各文件在同一目录原子发布，依赖本机文件锁和目录权限，不能抵御同一写入者删除历史。

正式证据必须明确 `synthetic=false`。总表、场景与每个组合臂均需明确 `safety_incident=false`。风险事件或显式 `STOP_RISK` 优先停止，任一层未清缺口、未完成标记或模型限定均阻断。场景的 `queue` 及 `policy_digest` 须与登记相符。每臂提供 `trace_digest`。发生路径切换或收益分化时应提供 `first_route_divergence_ms`，须落在覆盖的美股常规时段内，之前各整日每槽增量一致。每臂必须满足期末权益等于期初权益加 `gross_cash_usd`、减 `fees_usd`、加 `funding_usd` 和 `inventory_change_usd`。四项均须显式给出，峰值总敞口须覆盖期末总敞口与峰值净敞口。`model_delta_bp` 如有也须与独立计算一致。摘要只是核验索引，真实路径仍需独立回放。

主指标为连续组合全成本损益差除以同一期初权益并乘一万。保留日内回撤、最差日、下尾、未平风险与时长约束。按共同交易日联合重采样全部槽，固定种子运行一万次循环日期区块抽样并调整检验家族。缺数据、遗漏压力项或只做了局部回放均不能晋级。状态依次区分安全停止、证据不足、拒绝、不确定和可申请复核。所有输出均无实盘授权。

### 严格压力报告的生成与签收

使用 `python3 -B -S scripts/quant_breaker_suite.py --strict --input <已核实的脱敏输入>`，输入为带资金费证据的 Track 02 研究结果。参见 [pressure_input 合成构造](../scripts/test_pair_basis_forward.py)。通用报告不会自动取得 Pair Basis 资格。

1. 每个排队情景分别导出实际使用的 `pair_basis_policy`，包含 `family`、`queue`、非空 `parameters`。用 [digest](../scripts/pair_basis_evidence.py) 对该对象计算摘要，精确小数使用十进制字符串。中心各窗记录运行时的 `policy_digest`，所有参数和延时变体各窗记录 `base_policy_digest`。生成器逐窗比对原始记录，不读取前向登记的期望摘要。
2. 每窗的 `tape_sha256` 来自已核实的源字节。单文件用其摘要，多交易对用“交易对到摘要”的映射。将窗口号标准化为 `wNN`。单文件保留原摘要，多交易对对映射取 `digest`，由此得到 `verified_windows`。总摘要为 `digest({"windows": verified_windows})`。变体与中心的窗口、源摘要及基础策略必须一致。
3. 将原样输出放入场景的 `breaker`。前向入口从 `window_tapes` 重算摘要，签收端从独立的 `verified_windows` 再算一次。复核者按标准输入相同的 `parse_float=Decimal` 读取序列化证据后计算 `replica_digest`。缺项、错配或沿用旧版手填摘要均须重新生成和复核。模型回放仍不能替代连续前向证据。

## S4　漂移和风险解释

运行 `python3 -B -S scripts/pair_basis_diagnostics.py`。参照 [drift_sample 与 risk_sample](../scripts/test_pair_basis_diagnostics.py) 使用冻结的 `plan` 和 `plan_digest`。

- 漂移按槽、时段、开平和实际路径分层，需提供完整的固定时间窗输入。成交率、数量填充率、收益和方向调整后的固定期限 markout 用下限，等待和未平份额用上限。缺失不构成恢复。重复决策只认领一次，同一状态变化使用固定票据摘要，重算时由调用者去重。本地结果仅列分层序号和聚合，不发送告警。
- 四因子解释要求已核销、完整、等间隔的净收益和四列同期因子。方向敞口与静态资金费基准须由期初已知持仓构造。模型保留极端值，使用 QR 分解和[已有 Newey–West 方差估计](../scripts/audit_multiple_testing_overfitting.py)计算截距的稳健标准误。样本、秩或时段覆盖不足，不给显著性结论。区间仅作渐近解释，禁止据此重选交易参数。

撤回时停止调用新增入口，保留原始证据和已登记的结果。不要为重复试验删除完成文件或更换登记目录。
