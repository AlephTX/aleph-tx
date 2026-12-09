# 开源量化全栈与对抗式 AI 研究台深度研究及 AlephTX 改进方案（2026-12-02）

> **边界与合规声明（`HEAD = 73669cc`）**：本文档为只读深度研究与架构演进建议，基于对 X 推文 [`@helicerat0x/status/2127810737418457197`](https://x.com/helicerat0x/status/2127810737418457197)（含 3 张配图、引用文章与论文）、9 个开源量化仓库的 2025–2026 一手核验、业界机构量化工程实践，以及对 AlephTX 现行源码的逐行审阅。当前三条赛道（`01_quant_profit`、`02_hedge_arbitrage`、`03_incentive_turnover`）继续严格维持 **`HOLD`**（零实盘下单、撤单、重启或部署）；`W35–W39` 已重分类为**已消耗诊断样本**，**`W41–W43` 为唯一未触碰 OOS 留出集**；冻结模块 [`inventory_neutral_mm.rs`](../../src/strategy/inventory_neutral_mm.rs) 与 [`feeder/shm/`](../../feeder/shm) 保持零修改。

**Top-Line Summary：** 目标推文表面的“9 个 GitHub 仓库 = 基金 `\$300k` 量化全栈”将开源脚手架误等同于生产基础设施（9 仓仅 2 个是实盘执行引擎，其余多为研究/绘图/SDK 甚至失效入口），但其引用的 **Builder / Breaker / 不可篡改 Harness / 负结果记忆账本** 长文方法论及实证论文直击 AI 量化“拟合过去却死在未见样本”的核心痛点。对照源码现状，AlephTX 在低延迟 SHM/WAL 执行底座、湖仓与微秒归因上已显著领先该开源清单，但在**静默合规缺陷防线、回测—实盘同核收敛、物理隔离的留出集与一键 Breaker 压测、自相关统计修正与统一 Tear-Sheet、以及稀缺 L1 配额组合调度**上存在明确可落地的补强空间。

> **状态更新（2026-12-09）**：本文保留 2026-12-02 的原始调研口径，下列事实已变化。`src/bin/` 现有 11 个顶层入口；`arcus_rh_turnover`、`arcus_xyz_basis`、`entropy_lighter_basis` 已是薄壳，主体位于 `src/runtime/runners/*`，并新增 `arcus_lighter_basis`。`scripts/quant_breaker_suite.py`、`scripts/quant_tearsheet.py`、`scripts/dead_hypothesis_gate.py` 已存在。`.claude/settings.json` 已有非空 `deny` 与 `PreToolUse` 钩子（`.claude/hooks/guard_sealed_holdout.py`、`guard_secrets_and_live.py`）。`src/strategy/portfolio_risk.rs` 已被 `cross_venue`、`multiday_carry.rs`、`cross_venue_router.rs` 与 `carry_caps.rs` 引用。`directional_alpha.rs`、`funding_basis_carry.rs`、`track_coordinator.rs`、`stat_arb.rs` 已从仓库删除，且不存在 `legacy/` 目录。`scripts/` 现有 195 个顶层 Python 文件（含子目录共 304 个）。

---

## 第一部分：精华总结（推文三层内容、引用论文、9 大开源栈与业界实践）

### §1.1 原推文三层信息完整拆解

目标推文由**主推文 + 3 张配图**、**引用推文及长文**、以及长文实证引用的 **2 篇核心论文** 共同构成。剥离营销修辞后，真正具备工程指导价值的是第二、三层的方法论内核。

#### 1. 主推文与 3 张配图实证核验
- **来源元数据**：[`https://x.com/helicerat0x/status/2127810737418457197`](https://x.com/helicerat0x/status/2127810737418457197)（作者 `@helicerat0x`，发布于 `2026-12-01 17:03 UTC`，约 1.55 万浏览、415 收藏、188 点赞、22 转发）。
- **主推文核心主张**：宣称从免费 GitHub 仓库拉取了完整量化栈，基金需花费 `\$300k` 自建而个人只需 `git clone`，并列出 `QuantConnect/Lean`、`microsoft/qlib`、`polakowo/vectorbt`、`ranaroussi/quantstats`、`goldmansachs/gs-quant`、`stefan-jansen/machine-learning-for-trading`、`nautechsystems/nautilus_trader`、`PyPortfolio/PyPortfolioOpt`、`wilsonfreitas/awesome-quant` 共 9 个仓库。
- **3 张配图转写核验**：3 张附图均为暗色 iOS 备忘录风格纯文字卡片（不含行情图表、收益曲线或源码截图），分别对 9 个仓库做了摘要注释。关键补充细节包括：`Qlib` 卡片明确提及 **RD-Agent** 自动化因子发现；`NautilusTrader` 强调 Rust 核心 + Python API 的确定性回测-实盘一致及 OMS/风控；`PyPortfolioOpt` 配图链接已使用迁至组织命名空间后的 `https://github.com/PyPortfolio/PyPortfolioOpt`。

#### 2. 隐藏核心精华：引用的 X 长文《How to Turn Claude Code Into a Desk That Reverse-Engineers Any Trading Strategy》
主推文通过 Quote 绑定了作者早前发布的 [`status/2116176531248615645`](https://x.com/helicerat0x/status/2116176531248615645)（约 8.4 万浏览）及其关联 X 长文（`article/2115863236813692928`，`2026-10-30`）。这篇长文的核心主张是：**“不要问模型规则是什么，要逼它证明规则（Stop asking a model what the rules are. Make it prove them.）”**，拆解出 5 项对抗式 AI 研发支柱：

1. **Builder / Breaker 职责与模型隔离（`.claude/agents/`）**：
   - `builder`（`.claude/agents/builder.md`）：只读取训练期交易记录与磁盘价量/因子数据，负责提取**最小规则**（*"One feature beats 3"*——条件越多越容易把随机抛硬币拟合到 100%），并且**严禁给自己打分**（*"Do not grade your own rule. That is not your job."*）。
   - `breaker`（`.claude/agents/breaker.md`）：强制绑定团队最强模型，唯一任务是**在 Builder 未见过的维度上击穿规则**——密封年份（sealed years）、跨标的迁移（如从 SPY 迁至 QQQ / IWM）、单年最差回撤年份，以及参数局部抖动（*"Move every number a little and watch what happens"*）。
2. **确定性 Harness 独占评估权**：
   - Builder 与 Breaker 之间必须横亘一个确定性代码 Harness：*"only the harness is allowed to turn a rule into a number. A model cannot hand you a Sharpe ratio it never ran the math for."*——杜绝 LLM 口头编造夏普比或回测匹配率。
3. **三条 House Rules 与不可遗忘的负结果账本（`research.md`）**：
   - 规则一：任何测试结果在写总结前必须先落盘至 `research.md`；
   - 规则二：未经 Breaker 攻击而不倒的规则一律不算数；
   - 规则三：**被证伪的规则（`DEAD`）也是正式研究成果**，必须记录失败证据且**无新理由禁止重跑**——防止“每次重开对话窗口失忆，半年后同一条死路换个新名字再烧掉整个下午”。
4. **两大一阶数据偏差防线**：
   - 点名 **幸存者偏差**（示例用 Kenneth French 因子库规避退市样本丢失）与 **前视偏差**（季报/财报发布日期 vs 报告期末日）。
5. **10 月均线教学案例的方法论边界**：
   - 长文以 SPY（1994–2012 训练 / 2013+ 密封）演示：1 个特征（`close > 10m SMA`）在样本内与密封期匹配度均为 `100%` 且回撤从 `52%` 降至 `18%`（年化 `8.1%` vs 买入持有 `8.8%`）；而 3 特征“记忆规则”样本内同样 `100%`，一进密封期便跌至 `84%`（约 6 个月错 1 个月）。
   - **业界背景校准**：该规则原型即 Meb Faber（2007/2013）《A Quantitative Approach to Tactical Asset Allocation》的战术资产配置均线。它在 2008/2022 长熊中回撤控制极强，但在 2013 年后的持续单边牛市及 2018 Q4、2020 年 3 月 V 型反转中，单标的 SPY 会遭遇明显 whipsaw 磨损、实现收益税负与滑点拖累——因此该案例证明的是**密封验证与最小复杂度原则的价值**，而非把低频均线当高夏普 Alpha。

#### 3. 两篇核心引用论文的原始核验与 2025–2026 多 Agent 研发脉络
1. **`Quant-Arena: Benchmarking LLM Agents for Quantitative Trading Research`（[`arXiv:2610.30113`](https://arxiv.org/abs/2610.30113), 2026-10, Qian et al.）**：
   - **实验设计**：在真实中国 A 股数据上测评 9 组前沿大模型/Agent（覆盖 GPT-6 Astra、Claude、Gemini、DeepSeek、GLM、Kimi、Sol 等及不同推理强度档位）。Agent 可在 2022–2023 历史窗口内执行最多 **5 轮迭代研发**，最终冻结单一策略投入 **2024 密封样本外（OOS）现金账户**。
   - **核验实证数字**：2024 密封 OOS 窗口等权市场基准毛收益为 **`+17.1%`**，**`9/9` 模型无一跑赢该朴素基准**；等权市场在暴跌期录得 **`-29.6%`** 回撤，表现最佳的防御配置并非靠选股胜出，而是通过下行空仓把回撤压低至 **`-1.7%`**。迭代轮次越多，模型样本内回测分数几乎轮轮攀升，但样本外真实收益却不升反停——直接击碎“让 AI 自主多轮调参就能自动印钞”的幻觉。
2. **`Where Backtests and Live Trading Part Ways: Six Defects from One Intraday System`（[`arXiv:2610.21846`](https://arxiv.org/abs/2610.21846), 2026-10, Vidovich & Zerjal）**：
   - **核心命题**：系统解剖同一套美股日内策略从回测走向实盘时产生背离的 **6 类“静默合理型缺陷”（3 数据 + 2 代码 + 1 配置）**——它们的共同特征是**不会把回测跑崩，反而让回测显得合理且更诱人**：
     1. **数据—开盘成交量/行情源偏差**：默认回测源在开盘首分钟仅包含真实成交量的极小比例；
     2. **数据—公司行动复权口径错位**：回测使用分红后向复权历史价，而实盘面对的是未复权实时价格；
     3. **数据—线上线下数据不同步**：实盘运行期动态拉取的辅助数据在离线回测环境缺失或过期；
     4. **代码—仓位超账户上限**：Sizing 逻辑产出的名义仓位高于实盘经纪商账户限制，导致大量模拟成交在实盘根本下不出；
     5. **代码—UTC 与纽约当地时间错位**：时间戳解析混淆导致日内 bar 对齐偏移；
     6. **配置—开关未真正接线**：配置文件已启用的参数或风控开关未传递到实盘路由执行代码。
3. **2025–2026 业界自主多 Agent 量化研发脉络**：
   - **Microsoft `RD-Agent(Q)` + `Qlib`**：以 `Co-STEER` 框架实现假设提出 → 代码生成 → 回测反馈的多臂老虎机协同优化；
   - **`TradingAgents` / `QuantAgent`**：引入基本面/情绪/技术专职分析师与多空对抗辩论、风控否决环节；
   - **共同演进方向**：业界正从“单次 Prompt 生成因子公式”迅速收口到**“确定性执行 Harness + 对抗证伪 Agent + 多重检验统计门禁 + 物理隔离留出集”**，而 `Quant-Arena` 正好验证了缺乏后者时多轮自治搜索必然滑向过拟合。

---

### §1.2 推文 9 大开源仓库 2025–2026 一手体检与 AlephTX 取舍矩阵

下表基于 2025–2026 年公开代码库状态、协议条款与生产限制，对照 **AlephTX（Rust + Go 12 槽无锁 Seqlock SHM、128B V2 私有事件环、东京 `< 10 ms` 跨所 RWA/Crypto 永续做市与套利底座）** 给出明确工程结论：

| # | 仓库与链接 | 语言 / 许可 / 2025–2026 现状 | 核心能力与真实定位 | 生产陷阱、付费墙与核心局限 | 对 AlephTX 的明确取舍 |
| :-: | --- | --- | --- | --- | --- |
| **1** | [`QuantConnect/Lean`](https://github.com/QuantConnect/Lean) | C# (.NET) + `pythonnet` / Apache-2.0 / 约 2.24 万★，周更活跃 | 真正的多资产回测-实盘同码引擎；`AddCryptoFuture` 支持保证金与资金费 | C# GC 停顿与跨语言桥接不适于 `<10 ms` 高频；云数据与缓存受商业付费墙及反爬协议限制；无 Lighter/Arcus/HIP-3 适配，无 L2 队列竞争/撤单赛跑模拟 | **不采用运行时**<br>仅可参考其多资产合约与美股交易日历抽象 |
| **2** | [`microsoft/qlib`](https://github.com/microsoft/qlib) | Python (C++/Cython) / MIT / 约 5.07 万★，持续维护 | AI 量化研究平台（`D.features` 表达式、`Alpha158/360`、Parquet/MLflow、联动 `RD-Agent`） | **深植 A 股日频横截面排名假设**（在 10–20 个高相关币种/RWA 永续上易负 IC）；零实盘 OMS/L2 盘口；配合 `RD-Agent` 会成倍放大多重检验过拟合 | **不用于核心研究/执行**<br>仅借鉴实验追踪与特征流水线组织规范 |
| **3** | [`polakowo/vectorbt`](https://github.com/polakowo/vectorbt) | Python + NumPy + Numba / Apache-2.0 + **Commons Clause** / 数千★ | 基于向量的超快网格参数扫描（秒级扫千组参数） | **开源版已停滞于兼容维护**，核心功能迁至付费闭源 **VectorBT PRO**（个人约 `\$25/月` 或 `\$225–240/年`）；Numba 冷启动与调试僵化；向量化天然**无法建模 L2 队列消耗、双腿异步延迟与撤单毒成交** | **直接跳过**<br>已有更强的 Rust `cross_venue` + DuckDB 2.0，引入属于技术倒退 |
| **4** | [`ranaroussi/quantstats`](https://github.com/ranaroussi/quantstats) | Python / Apache-2.0 / 约 7.8k★，上游维护稀疏 | 单页 HTML Tear-Sheet（Sharpe、Sortino、Calmar、最大回撤、月度热力图） | 衍生社区分支 `quantstats-lumi` 修复 Pandas 2.x/3.x 兼容；默认硬编码美股 `periods=252` 年化（直接喂 24×7 币圈或日内 10h 窗会严重失真）；**完全缺失 PSR/DSR/MinTRL/CSCV-PBO、Markout 与 IS 拆账** | **不作为真值计算器**<br>仅吸收其“一页式标准化 Tear-Sheet”呈现交互 |
| **5** | [`goldmansachs/gs-quant`](https://github.com/goldmansachs/gs-quant) | Python / Apache-2.0 / 约 1.45 万★，高盛官方维护 | 面向高盛 **Marquee 平台** 的机构客户端 SDK + `gs_quant.timeseries` 纯 Python 工具 | **推文最严重的误导项**：除 `timeseries` 本地统计外，衍生品定价、Greeks、波动率曲面与风控引擎**全数锁在高盛 Marquee 机构 OAuth2 API 后台**，仓库内并无本地多资产定价引擎 | **直接跳过**<br>与永续 DEX 微结构零交集 |
| **6** | [`stefan-jansen/machine-learning-for-trading`](https://github.com/stefan-jansen/machine-learning-for-trading) | Python (Jupyter) / MIT / 约 2.21 万★，已更新至第 3 版 | 配套教材工程（第 3 版已迁至 `uv`+Docker，涵盖 LightGBM/TabPFN/PatchTST/特征工程/执行演示） | 教学仓库而非可安装生产库；案例聚焦中低频股票/ETF，不覆盖微秒订单簿与多所永续 | **方法论吸收**<br>吸收其 **Purged / Embargoed K-Fold CV** 与 `alphalens-reloaded` 检验纪律用于 CUDA `XGBoost` 毒流模型 |
| **7** | [`nautechsystems/nautilus_trader`](https://github.com/nautechsystems/nautilus_trader) | Rust 核心 + PyO3（迁离 Cython）/ **LGPL-3.0** / 约 3.1 万★，活跃演进至 v2 | 9 仓中**工程含金量最高**：纳秒 `Clock` + `Cache`（先写缓存再派回调）+ `MessageBus` + `ExecutionEngine`/`RiskEngine` 实现回测—实盘同核同码；原生含 Binance SBE 与 Hyperliquid | 若未来对外分发静态链接 Rust 二进制需满足 LGPL 重链接要求；Python 策略层仍有 GIL/FFI 开销；无 Lighter 3-lane CGo 签名器、Arcus、HIP-3 及 12 槽 POSIX SHM；队列/延迟拟真度仍弱于 `hftbacktest` | **首选架构标杆（非直接替换）**<br>吸收其 `Clock`/`Cache`/`ExecutionEngine` 同核同码范式，保留自研 Go+Rust SHM/WAL 底座 |
| **8** | [`PyPortfolio/PyPortfolioOpt`](https://github.com/PyPortfolio/PyPortfolioOpt) | Python (CVXPY/SciPy) / MIT / 约 6.2k★（已从 `robertmartin8` 迁入 org，社区恢复维护） | 均值-方差（MVO）、Black-Litterman、**Ledoit-Wolf 收缩协方差**与 **HRP（层次风险平价）** | 现代生态中已被 **`Riskfolio-Lib`**（CVaR/HERC/NCO）与 **`skfolio`**（sklearn 交叉验证管道）超越；古典日频优化**完全忽略永续杠杆保证金、ADL 自动减仓、`USDG/USDC` 抵押域隔离与共享 L1 限频配额** | **离线研究层局部借鉴**<br>借“收缩协方差 + HRP/HERC + 单位风险/配额预算”分配跨标的限额 |
| **9** | [`wilsonfreitas/awesome-quant`](https://github.com/wilsonfreitas/awesome-quant) | Markdown 目录 / 约 3.03 万★，2025–2026 持续合并 PR | 量化开源项目索引大全（已收录 `hftbacktest`、Databento、Tardis、Polars、DuckDB） | 仅是链接集合，缺乏架构甄别与质量门槛；对高频永续做市的核心难题（队列优先权、撤单赛跑、资金费/ADL、Nonce 分道、WAL 崩溃恢复、VDSO/PTP 时钟）几乎盲区 | **仅作工具检索索引**<br>无直接工程复用价值 |

---

### §1.3 破除“\$300k = `git clone`”迷思：7 层机构级量化栈真相

真实量化对冲基金与自营做市台（Prop Desk）每年在研发与基础设施上投入 `\$300k–\$3M+`，**根本不是买 9 个仓库能拼出来的界面或工具箱**，而是以下 6 项在开源世界几乎买不到现成货的“苦活”：

1. **Point-in-Time 无污染 L2/L3 与高精度时钟对齐数据（`\$50k–\$1M+/yr`）**：包含退市合约/公司行动门禁、WS 断包与乱序序列核验、单调/墙钟双基准（`<25 µs` VDSO/PTP）、盘口连续性校验与 SHA-256 封存。
2. **交易所协议奇点与 Fail-Closed OMS / WAL（防死逻辑）**：处理 `202 Accepted` 网关异步受理与真正入簿 `OPEN` 竞态、REST 持仓显著滞后于 WS 成交水位线、多线程 Nonce 冲突回滚、以及双场所写前恢复日志（WAL）与重启对账屏障。
3. **微结构队列位置、双程延迟与撤单毒成交仿真**：在 CLOB 做市与跨所对冲中，行情到达延迟与下单/撤单 RTT 分离建模、同价段盘口累计耗用、以及撤单在途被知情流扫穿的毒成交建模（业界标杆如 `nkaz001/hftbacktest`），直接决定“账面暴赚 vs 实盘流血”。
4. **永续合约特有风险治理**：资金费率结构漂移、ADL 减仓队列破对冲、`USDG` 与 `USDC` 跨抵押域隔离、共享 L1 地址限频池与减速带（Speed-Bump）拓扑路由。
5. **多重检验防过拟合门禁**：把 **PSR / DSR / MinTRL / CSCV-PBO**、带自相关修正的块自助法/HAC、以及物理隔离的冻结留出集写成不可绕过的代码门禁。
6. **7×24 边缘节点运维与毫秒级归因闭环**：东京 `<10 ms` 网络调优、避免 Linux `CPUQuota` 导致 CFS 80–90ms 冻结、以及盘后毫秒 `ASOF JOIN` Markout 归因（`-500ms..+30s`）。

下面用 **7 层机构级量化栈全景图** 标明推文 9 仓的真实覆盖度与 **AlephTX 的当前站位**：

| 机构量化栈层级 | 机构级硬要求 | 推文 9 仓覆盖与盲区 | AlephTX 当前站位（`73669cc`） |
| :--- | :--- | :--- | :--- |
| **L1 · 数据与湖仓底座** | 时钟同步 L2/L3、连续性校验、不可变 Parquet 湖仓、防偷看归档 | **极弱**：仅 `Lean` 卖付费数据、`qlib` 偏股票日频 | **明显领先**：Go `perp-capture` VDSO `<25 µs` + 10h15m 无缝分段 + DuckDB Medallion 湖仓 |
| **L2 · 特征、筛选与 ML 管道** | 多 TB 微结构特征复用、高速矢量扫描、标准化特征存储 | **偏股票**：`qlib`/`vectorbt`(PRO)/`ml-for-trading` | **中等偏散**：DuckDB + CUDA XGBoost 算力强，但 `scripts/` 存在 `201` 个脚本碎片化且缺通用特征/Purged CV 库 |
| **L3 · 统计验证与对抗证伪** | Purged/Embargoed CV、PSR/DSR/PBO、HAC 自相关修正、物理密封留出集、Builder/Breaker | **几乎空白**：仅 `ml-for-trading` 讲 Purged CV；`RD-Agent` 反易放大过拟合 | **部分领先、治理待硬化**：有 PSR/DSR/PBO、RFC-3161 与 4-Agent 人工交叉审校，但缺 **Newey-West HAC**、一键 Breaker、自动化死假设拦截与 `.claude` 物理隔离 |
| **L4 · 事件驱动同核仿真** | 回测—实盘同核同码、队列深度、Feed/Order 延迟分离、突发 429 与断腿保护 | **局部优秀**：`nautilus_trader` 同核最佳，但缺定制 DEX 与微结构队列/429 注入 | **强但双核分裂**：`basis_replay.rs` 已做延迟/同价段耗用/毒成交/ADL，但**未直接驱动实盘 `SequentialBasisEngine`**，且缺突发 429 注入 |
| **L5 · 组合优化与多约束预算** | 协方差收缩、HRP/HERC/CVaR、杠杆保证金、跨所配额与资金效率调度 | **偏古典**：`PyPortfolioOpt` 无杠杆/限频/抵押域建模 | **研究与实盘脱节**：`portfolio_risk.rs` 已写但 0 实盘接线；Track 2 仍靠均分 `\$50` + FCFS 抢 `\$500` 与 `40/min` 配额 |
| **L6 · 低延迟执行、OMS 与 WAL** | `<10 ms` 无锁 IPC、多通道签名、最坏在途预留、写前恢复屏障 | **仅 2 仓涉足**：`Lean`(.NET 慢)、`Nautilus`(无自研 DEX/SHM) | **显著领先（但内部未收口）**：12 槽 SHM + 128B V2 环 + 3-lane 签名 + WAL 双所屏障，但 `src/bin/` 仅 `0/10` 接 `transport/`、`3/10` 接 `execution/` |
| **L7 · 盘后归因、Tear-Sheet 与运维** | 毫秒 ASOF Markout、两腿实施缺口 IS、标准化 Tear-Sheet、24×7 监控 | **极弱**：`quantstats` 仅做日频股指图表且有年化缺陷 | **归因强、报告散**：`live_attribution.py` 与 React 19 控制台极强，但缺标准离线 Tear-Sheet（Sortino/Calmar/Underwater/HAC） |

---

## 第二部分：AlephTX 源码现状深度诊断、改进建议与实施步骤

### §2.1 AlephTX 源码 6 维实证诊断（`HEAD = 73669cc`）

结合前述研究对标与对本仓库全量静态审阅，当前阻止策略高效迭代与安全推进实盘的 **6 大结构性现状** 如下：

#### 1. “静默合理型缺陷”实证命中（直接呼应 `arXiv:2610.21846`）
- **实盘 P0 Bug — `sync_portfolio_ledger` 双倍复计已成交持仓**：在 [`src/bin/entropy_lighter_basis.rs#L602-L630`](../../src/bin/entropy_lighter_basis.rs#L602-L630) 中，`L624-L625` 先计算 `reserved_gross_usd = filled_gross_usd + reserved_qty * safe_px`，紧接着 `L626` 将其作为第 3 个参数传给 [`SharedPortfolioGrossLedger::sync_slot_gross`](../../src/order_budget.rs#L829-L855)；而 `sync_slot_gross` 内部（`L851`）会再加一次 `filled_gross_usd`，导致写入跨进程 `flock` 账本的实际金额变成 **`2 * filled_gross_usd + reserved_qty * safe_px`**。该缺陷不会触发编译或运行报错，却会在实盘成交后**将 `\$500` 多进程组合上限的有效额度悄悄腰斩**。
- **预登记门禁口径矛盾**：[`src/strategy/basis_replay.rs`](../../src/strategy/basis_replay.rs#L2848-L2890) 将 `current_reserved_gross_notional_usd()` 叠加在含浮盈亏的实时 MTM `current_gross_notional_usd()` 之上。结果即便开仓预留 `0` 越界，仅仅 `+0.5%` 的正常价格波动就会使峰值到达 `\$500.54–\$502.72`，在 `W35–W39` 上导致 `reserved_within_cap <= cap + 0.01` **全军覆没（`0/9`）**，而 `gross_within_2pct_mtm` 全过（`9/9`）。目前 `W41–W43` 预登记文件中的 `strict_reserved_within_cap: true` 与实际门禁脚本硬断言之间若不事前拆分口径，将在盲测时造成误杀。

#### 2. 执行核孤岛化与回测—实盘状态机分裂（对照 `NautilusTrader`）
- **4 个二进制各自为政**：统计 `src/bin/` 下的 10 个可执行入口（共 12 个文件）：
  - **`0 / 10` 导入 `aleph_tx::transport`**（[`src/transport/`](../../src/transport) 仅在策略库和私流编解码内被局部引用）；
  - **仅 `3 / 10` 部分导入 `aleph_tx::execution`**：[`entropy_lighter_basis.rs`](../../src/bin/entropy_lighter_basis.rs) 仅导入 `ExecutionJournal` 并把 `UnifiedOms` 委托给 `SequentialBasisEngine`，但自己仍实例化老旧 `OrderTracker`、绕过 `CancelLeaseSupervisor`（[`dms.rs`](../../crates/aleph-exec/src/dms.rs)）且实盘直接裸调 REST；[`arcus_rh_turnover.rs`](../../src/bin/arcus_rh_turnover.rs)（`10,056` 行）用自建 `ArcusMakerOms`；[`arcus_xyz_basis.rs`](../../src/bin/arcus_xyz_basis.rs)（`9,030` 行）用自建 `BasisJournal`。全仓并存 **3 套 OMS 与 3 套 Journal**。
- **Track 2 回测引擎未驱动实盘核心**：[`src/strategy/basis_replay.rs`](../../src/strategy/basis_replay.rs)（`5,942` 行）**并没有调用**实盘状态机 [`SequentialBasisEngine`](../../src/strategy/sequential_basis.rs)（`5,302` 行），而是在 `BasisCoreEngine` 之上独立重写了 `ReplaySession`、`pending_legs` 与风控门控；且 `basis_replay.rs` **从未调用 `record_rate_limit`**（没有模拟交易所突发 `HTTP 429` 冷却，导致此前报告中 `429 = 0`），也未注入随机 RTT 延迟抖动。

#### 3. 对抗式研发闭环与密封留出集的物理防线缺位（对照 `@helicerat0x` 长文与 `Quant-Arena`）
- **强项**：AlephTX 已经建成了跨模型交叉审校纪律（Gemini 只读复算就成功拦截了上述两项 P0 缺陷）、连续 10h 验证单元、SHA-256 固定二进制与 RFC-3161 TSA 时间戳。
- **痛点**：
  - **`W35–W39` 为何退化为“已消耗诊断样本”**：当历史窗口落在可读盘路径后，随着代码从 `db0ee4d → 892590f → 73669cc` 演进，人在无物理阻断的情况下对同一批样本做了 Phase 4 → C1 v2 → Phase 5 → v5 → v5b 多轮重跑与复盘。查看 [`.claude/settings.json#L32`](../../.claude/settings.json#L32) 可见 `"deny": []` 为空，仓内**零 `.claude/agents/` 角色文件**，也**零 `PreToolUse` 密封路径隔离钩子**。
  - **缺一键式自动化 Breaker 压测台**：`Ex-NVDA` 留一标的斩首（此前正是它揭露出慢波段 `97.74%` 收益来自单标 NVDA）目前仅硬编码在 [`scripts/run_oos_validation_gate.py`](../../scripts/run_oos_validation_gate.py) 的 W15 检查里，没有作为所有候选策略晋级前的统一强制 Breaker 套件。
  - **负结果记忆停留在散文**：`.agent-state/research/methodology_inventory.ndjson` 虽已累计 `981` 行，但前后 Schema 漂移，且全仓仅 [`scripts/audit_multiple_testing_overfitting.py#L345-L347`](../../scripts/audit_multiple_testing_overfitting.py#L345-L347) 读过一次它的**行数**；已证伪路线（`B0`、`t50_iso0`、无条件 `VVV`、高频 `G4` 等）只靠人工阅读交接文档约束，没有脚本运行前的自动化拒绝门槛。

#### 4. 统计自相关修正与标准化 Tear-Sheet 缺口（对照 `QuantStats` / `ML4T`）
- [`scripts/audit_multiple_testing_overfitting.py`](../../scripts/audit_multiple_testing_overfitting.py) 已实现 PSR、DSR、MinTRL、CSCV-PBO；[`scripts/live_attribution.py`](../../scripts/live_attribution.py) 已实现毫秒 `ASOF JOIN` Markout；[`scripts/score_strategy_arms.py`](../../scripts/archive/score_strategy_arms.py) 与 [`dashboard/src/analytics.ts`](../../dashboard/src/analytics.ts) 已覆盖核心实盘运维指标。
- **核心短板**：全仓库 **0 处 Newey–West HAC 自相关修正**（此前小时级 `DSR ≈ 1` 受自相关与 `N_eff ≈ 1.35` 放大正是该缺口的直接后果）；Politis–Romano 平稳块自助法在 3 个 Python 脚本中各自重复实现；全仓 **0 处 Sortino、Calmar、Ulcer Index 或 Underwater 回撤持续期分布**；离线多实验回放之间缺少一份标准的单页对比 Tear-Sheet。

#### 5. 组合资金与稀缺 L1 配额调度粗放（对照 `PyPortfolioOpt` / `Riskfolio-Lib`）
- [`src/strategy/portfolio_risk.rs`](../../src/strategy/portfolio_risk.rs)（`1,291` 行）已完整写好反波动率权重、`stress_rho_floor = 0.70` 危机相关性收缩、Euler 风险贡献、VaR/ES、分数 Kelly 与回撤刹车，但 **0 个实盘二进制调用它**。
- 在 Track 2 组合回放（[`src/strategy/basis_replay.rs#L3872-L3945`](../../src/strategy/basis_replay.rs#L3872-L3945)）中，全部 10 个标的均使用静态均匀上限（`clip_usd = \$50`、`max_notional = \$100`），并按堆时间戳 **先到先得（FCFS）** 抢占 `\$500` 总槽位与共享 `40 creates/min` L1 配额——在 `cap500` 压测下触发了 **`42,684–49,339` 次组合上限拦截** 与 **`19–233` 次限频拦截**，让低边缘机会频繁挤占高期望收益标的的宝贵配额。

#### 6. 研究脚本碎片化与死代码债务（对照 `Qlib` / `ML4T`）
- [`scripts/`](../../scripts) 下共有 **201 个 Python 文件**（113 个业务脚本 + 88 个测试），其中包含 `26` 个 `*replay*.py` 与 `26` 个 `research_*.py` 大量重复造轮子；[`scripts/lakehouse_grid.py#L25-L41`](../../scripts/lakehouse_grid.py#L25-L41) 硬编码仅支持 `w19/w23/w24`，[`scripts/causal_book_forecast.py#L268-L270`](../../scripts/archive/causal_book_forecast.py#L268-L270) 硬编码单一 `6h/4h` 切分，全仓缺乏可复用的 **Purged & Embargoed K-Fold / CPCV** 交叉验证器。
- [`src/strategy/`](../../src/strategy) 中存在 **`7,640` 行零实盘调用的死代码**（`directional_alpha.rs` 2,015 行、`funding_basis_carry.rs` 1,654 行、`track_coordinator.rs` 666 行、`stat_arb.rs` 1,892 行、`cross_sectional.rs` 1,413 行），且核心引擎和二进制文件普遍膨胀至 `5,000–10,000+` 行单体结构，显著拉高多 Agent 协作时的理解与审查成本。

---

### §2.2 明确“不做清单”（Anti-Patterns 与架构硬红线）

在给出改进步骤前，必须先把**绝不能做的四件事**钉死：
1. **绝不用 NautilusTrader / LEAN 重写低延迟核心**：我们的 Go 12 槽 SHM、128B V2 私有事件环、Lighter CGo 3 通道签名器、Arcus/HIP-3 适配与写前双所恢复屏障已远超通用开源框架的定制深度，迁移只会丧失确定性并重踩协议坑。
2. **绝不把 `gs-quant`、`vectorbt` 或 `quantstats` 接入生产或真值裁决链路**：前两者各有商业闭源壁垒或股票日频局限，`quantstats` 存在 252 天年化与多列污染隐患，不得充当收益/风险真值来源。
3. **绝不在无物理留出集与多重检验门禁下启动 `Qlib RD-Agent` 式自动挖因子**：否则只会以机器速度复现 `Quant-Arena`“样本内节节高、样本外归零”的过拟合灾难。
4. **绝不越界触碰冻结区与未开封样本**：任何阶段都严禁改动 [`inventory_neutral_mm.rs`](../../src/strategy/inventory_neutral_mm.rs) 与 [`feeder/shm/`](../../feeder/shm)；除按预登记盲测入口授权运行外，严禁在研发迭代中提前窥探 `W41–W43`。

---

### §2.3 10 项优先级改进方案与 4 阶段实施步骤（`QS-IMP-01` ~ `QS-IMP-10`）

遵循“**先止血与防泄密 → 再补强证伪与评估武器 → 待 `W41–W43` 盲测落地后推进同核收敛与组合调度 → 最后清理债务**”的渐进路线，共拆解为 4 个阶段、10 项工程任务：

```mermaid
flowchart LR
    P0["Phase 0 (1-2天): 止血与物理锁仓<br/>QS-IMP-01 2x复计与6大静默自检<br/>QS-IMP-02 预留/MTM口径拆分<br/>QS-IMP-03 Builder/Breaker路径隔离"]
    P1["Phase 1 (3-5天): 证伪与度量武器<br/>QS-IMP-04 一键Breaker对抗套件<br/>QS-IMP-05 HAC+块自助+TearSheet<br/>QS-IMP-06 死假设机器防火墙"]
    GATE{{"门禁关卡:<br/>W41-W43 盲测裁决<br/>(HOLD 不变)"}}
    P2["Phase 2 (1-2周): 同核与配额优化<br/>QS-IMP-07 Replay直驱实盘核心+429注入<br/>QS-IMP-08 接入PortfolioRisk+边缘/配额调度"]
    P3["Phase 3 (2-4周): 收口与减债<br/>QS-IMP-09 收敛OMS/Transport+删7.6k死代码<br/>QS-IMP-10 通用Grid/PurgedCV/Runner"]

    P0 --> P1 --> GATE --> P2 --> P3
```

---

#### Phase 0：止血与留出集物理防泄密（立即执行 · `W41–W43` 盲测裁决前，1–2 天）

1. **`QS-IMP-01` · 修复 `sync_portfolio_ledger` 2× 复计并固化“6 大静默缺陷” Pre-flight 自检**
   - **依据**：`arXiv:2610.21846` 静默合理型缺陷警示 + [`src/bin/entropy_lighter_basis.rs#L624-L626`](../../src/bin/entropy_lighter_basis.rs#L624-L626) 实锤 bug。
   - **实施步骤**：
     1. 将 [`sync_portfolio_ledger`](../../src/bin/entropy_lighter_basis.rs#L602-L630) 第 `L626` 行传给 [`SharedPortfolioGrossLedger::sync_slot_gross`](../../src/order_budget.rs#L829-L855) 的第 3 参数由 `reserved_gross_usd` 修正为纯在途量 **`reserved_qty * safe_px`**（或直接拆出 `in_flight_gross_usd` 局部变量，消除歧义）。
     2. 在 [`order_budget.rs`](../../src/order_budget.rs) 或 `entropy_lighter_basis.rs` 新增单元/跨进程回归测试：模拟双进程各持仓 `$200` 后再同步账本，断言全组合剩余可用额度确为 `$100` 而非错误归零。
     3. 在 `scripts/replay_trade_preflight.py` 或统一启动自检器中增设对标 `arXiv:2610.21846` 的 **6 大静默缺陷自动核验清单**：① 配置开关透传到实际执行结构体校验（防“配置开了、代码没接”）；② RTH/盘外时区 (`America/New_York` vs `UTC`) 跨日夏令时边界测试；③ 单腿/组合名义额 vs 实盘账户精度/上限核对；④ 复权/分割公司行动门禁；⑤ 线上线下依赖数据集一致性哈希；⑥ 首分钟流动性/盘口口径一致。
   - **验收标准（DoD）**：`make test` 全绿；`sync_slot_gross` 后单槽 `reserved_gross_usd == filled_gross_usd + in_flight_entry_gross_usd` 精确成立。

2. **`QS-IMP-02` · 拆解“入场预留峰值”与“持仓 MTM 峰值”消除预登记门禁矛盾**
   - **依据**：[`src/strategy/basis_replay.rs#L2848-L2890`](../../src/strategy/basis_replay.rs#L2848-L2890) 口径混同导致 `0/9` 误杀。
   - **实施步骤**：
     1. 在 `basis_replay.rs` 指标结构体中把单一口径拆分为两个正交字段：`peak_entry_reserved_notional_usd`（开仓/加仓入场决策瞬间“已有持仓建仓名义额 + 在途新增预留”，严格要求 `<= cap + 0.01`）与 `peak_mtm_gross_notional_usd`（持仓后随市场价格波动的 MTM 盯市峰值，接受 `<= cap * 1.02` 波动容差，超限触发降仓/拒新单）。
     2. 保留原 `W41–W43` 预登记原件不动，通过增补一条带签名时间戳的版本化勘误记录与 `forward.py` 字段映射，确保盲测结果无歧义裁决。
   - **验收标准（DoD）**：在 `W35–W39` 历史回归上，`peak_entry_reserved_notional_usd <= cap + 0.01` 精确通过，不再因正常浮盈触发假失败。

3. **`QS-IMP-03` · 落地 `.claude/agents/` Builder/Breaker 硬隔离与留出集 Vault 锁**
   - **依据**：`@helicerat0x` X 长文的 Builder/Breaker/Harness 范式 + 本仓 `W35–W39` 屡次被迭代消费教训。
   - **实施步骤**：
     1. 新建 `.claude/agents/quant-builder.md`（明确：仅允许读取 `tokyo_selection_dev` 与已批准诊断样本，禁止直接修改 Harness 评分逻辑，禁止自行出具通过结论，优先单/双特征与可解释物理约束）。
     2. 新建 `.claude/agents/quant-breaker.md`（明确：强制只读代码权限，专门调用独立 Harness 对候选策略施加破坏性攻击并输出原始数字，一票否决权）。
     3. 配置 [`.claude/settings.json`](../../.claude/settings.json) 的 `permissions.deny` 与 `PreToolUse` Hook，在常规研发会话中物理禁止读取 `W41–W43` 对应的冻结 Silver/Bronze 路径与原始标的数据目录——只有经签名的正式盲测入口脚本才能在特定只读上下文中解封执行。
   - **验收标准（DoD）**：常规调研会话尝试读取配置中的密封 `W41–W43` 路径时被 Hook/权限规则当场拦截，实现制度与技术双重防偷看。

---

#### Phase 1：对抗证伪引擎、统计自相关修正与统一 Tear-Sheet（3–5 天）

4. **`QS-IMP-04` · 构建一键式确定性 Breaker 对抗压测套件（`scripts/quant_breaker_suite.py`）**
   - **依据**：长文 Breaker 理念 + `Quant-Arena` 警示 + 慢波段 `97.74%` 单标集中教训。
   - **实施步骤**：
     1. 编写独立确定性 CLI 套件（严禁依赖 LLM 口头跑数，全部由固定 Rust 二进制或确定性 Python 引擎吐出结果），对任意候选策略配置运行 **5 项标准化破坏性攻击**：
        - **攻击 A（留一标的斩首 / LOSO）**：自动逐一剔除贡献排名前 2 的标的（如 `Ex-NVDA`、`Ex-AAPL`），校验剩余组合是否仍为正期望且盈利集中度不超阈值（例如单标贡献 `<= 50%`）；
        - **攻击 B（参数局部扰动悬崖）**：对所有核心阈值/半衰期/冷却参数自动执行 `±10%` 与 `±20%` 网格微调，计算邻居存活率与收益方差；
        - **攻击 C（最差单一 10h 窗生存）**：报告最差连续 10h 窗净损、最大日内/窗内回撤及保证金利用率峰值；
        - **攻击 D（成本边际崩塌测试）**：自动扫描 `+0 / +0.25 / +0.50 / +1.00 bp` 额外滑点与费率抬升，输出精确盈亏平衡费率（`BE_bps`）；
        - **攻击 E（环境退化敏感度）**：对比 `10/310 ms` 与 `310/310_feed250` 退化下的净值跌幅与孤儿率跳升。
     2. 任一项触及红线即自动输出 `BREAKER_KILLED` 并附带确凿反例切片。
   - **验收标准（DoD）**：对任意 Track 2 候选配置可在单条命令内输出结构化 `breaker_report.json`，无需人工逐个拼接脚本。

5. **`QS-IMP-05` · 补全 Newey–West HAC 自相关修正、统一块自助法与标准化 Tear-Sheet（`scripts/quant_tearsheet.py`）**
   - **依据**：弥补 `QuantStats` 缺口与本仓此前小时级 `DSR` 虚高缺陷。
   - **实施步骤**：
     1. 在 [`scripts/audit_multiple_testing_overfitting.py`](../../scripts/audit_multiple_testing_overfitting.py) 新增：
        - **Bartlett 核 Newey–West HAC 方差与调整后 t 统计量**（默认滞后阶数 $L = \lceil 4(T/100)^{2/9} \rceil$ 且允许按策略最大持仓周期显式传参 $L$，同时严禁对 4h–8h 持仓用小时收益直接算独立样本 DSR）；
        - **统一的 Politis–Romano 平稳块自助法库函数**（以期望块长 $\bar{b} \ge \tau_{1/2}$ 产出夏普比与 10h 窗净现金的 95% 置信下界），逐步替换分散在 `research_track03_core4_hold_ablation.py` 等 3 个脚本中的重复实现。
     2. 结合 `QuantStats` 的可读性与 [`scripts/live_attribution.py`](../../scripts/live_attribution.py) / [`scripts/score_strategy_arms.py`](../../scripts/archive/score_strategy_arms.py) 的微结构真值，构建 **`scripts/quant_tearsheet.py`**：
        - **输出模块**：① 连续 10h 单元净现金与年化归因曲线；② Underwater 回撤深度与持续期分布；③ 传统风险比（Sortino / Calmar / Ulcer / 盈亏比）+ **机构级统计学指标**（PSR / DSR_raw / DSR_eff / MinTRL / CSCV-PBO / Newey-West HAC t-stat / 块自助 95% 下界）；④ 体制分拆表（`US_RTH` vs 盘前盘后 vs 休市/周末）；⑤ 两腿 IS（实施缺口）拆账与 `-500ms..+30s` 成交后 Markout 衰减表；⑥ Breaker 5 项攻击摘要。
        - 产出标准 `tearsheet.json` + 自包含离线单页 HTML（无外部 CDN 依赖），供本地与未来 `dashboard/` 多实验横向对比。
   - **验收标准（DoD）**：自研 `pytest` 对合成 AR(1) 高自相关序列验证 HAC t-stat 正确收窄、对 `QuantStats` 缺失的 DSR/Markout/Underwater 字段全部对齐，且现有 `v5b` 归因结果可一键生成标准 HTML Tear-Sheet。

6. **`QS-IMP-06` · 将 `methodology_inventory.ndjson` 升级为结构化“死假设防火墙”**
   - **依据**：长文 House Rule #3（防止死路改头换面重演）+ 现状 981 行 NDJSON 无人机读。
   - **实施步骤**：
     1. 制定向后兼容的紧凑校验 Schema（强制包含 `strategy_family`、`status` ∈ `{ACTIVE, CANDIDATE, DEAD, FROZEN}`、`kill_reason`、`evidence_sha256`、`observed_utc`），编写一次性归一化脚本生成派生索引视图（不破坏历史 981 行原件追加语义）。
     2. 在研究总控入口与预登记校验器中加入前置规则：凡声明的 `strategy_family` 在账本中最新状态为 `DEAD` 或 `FROZEN`（如 `B0`、`t50_iso0`、四币横截面、`A5`、无条件 `VVV`、Track 1 领先防守、`G4 250+ tx/min`、`arcus_x_lighter`），除非显式传入 `--reopen-reason "<新结构性变化证据>"` 并记录新事件，否则直接拒绝执行（Fail-Closed）。
   - **验收标准（DoD）**：尝试以常规参数重跑已淘汰路线被门禁秒拒，退出码非零并打印原证伪记录定位。

---

#### Phase 2：回测–实盘同核收敛与稀缺配额组合优化（1–2 周 · 严格以 `W41–W43` 盲测结果为启动前提）

> **阶段触发条件**：仅当 `W41–W43` 在冻结 `fe273a9d`（及 `QS-IMP-01/02` 修正口径）下证明 Track 2 `entropy_x_lighter` 仍具有实盘经济价值时，才投入 Phase 2 Rust 核心改造；否则直接冻结节省算力。

7. **`QS-IMP-07` · `BasisReplay` 直驱实盘 `SequentialBasisEngine`（同核同码）与 429/抖动注入**
   - **依据**：`NautilusTrader` 同核同码架构 + `hftbacktest` 延迟/限流拟真 + 现状 [`basis_replay.rs`](../../src/strategy/basis_replay.rs) 与 [`sequential_basis.rs`](../../src/strategy/sequential_basis.rs) 分裂。
   - **实施步骤**：
     1. 抽离 `SequentialBasisEngine` 的时钟与执行发送接口为无副作用事件输入/Intent 输出（继承已有纯策略核边界，绝不引入 `exchanges/` 或 `transport/`），令 `basis_replay.rs` 直接喂入驱动 `SequentialBasisEngine::on_event(...)`，终结“两套 `pending_legs` 状态机”导致的回测-实盘逻辑漂移；将 [`scripts/p0_same_event_parity_harness.py`](../../scripts/p0_same_event_parity_harness.py) 的“同事件零差对拍”门禁从 Track 3 扩至 Track 2。
     2. 在 `basis_replay.rs` 引入 **交易所突发 `HTTP 429` 故障注入器**：按配置泊松/突发密度触发 `LighterStandardBudget::record_rate_limit(now_ms)`（强制模拟 `60s` 冷却期内新单拦截与未平单腿风险），并支持确定性种子驱动的异尾延迟抖动分布（替代单一固定标量延迟）。
   - **验收标准（DoD）**：Track 2 同事件回放与影子/实盘核心指令序列 100% 一致；突发 429 注入单测验证 60s 冷却期间严格拒新开仓且正常放行减仓平仓。

8. **`QS-IMP-08` · 接入 `PortfolioRisk` 收缩协方差与“单位配额期望边缘”优先级调度**
   - **依据**：`PyPortfolioOpt` / `Riskfolio-Lib` 风险平价与收缩协方差 + 现状 `cap500` 4.2 万次 FCFS 互斥拥堵。
   - **实施步骤**：
     1. 在 `entropy_lighter_basis` 多进程/多标的配置生成与运行期接入 [`src/strategy/portfolio_risk.rs`](../../src/strategy/portfolio_risk.rs) 的逆波动率与危机相关性收缩（`stress_rho_floor = 0.70`）上限配额分配，离线端可用 `Riskfolio-Lib`（HERC/CVaR）定期离线校准各标的动态风险权重上限，替换纯拍脑袋的“全标一律 `\$50 / \$100`”。
     2. 针对最稀缺的两个共享资源——**`\$500` 组合名义额**与 **`40 creates/60s` 共享 L1 配额**——在 `basis_replay.rs` 组合调度器与跨进程准入逻辑中实验 **预期净边缘 / 单位配额优先级准入（Expected Net Edge per Quota Unit & High-Water Reserve）**：当共享 L1 配额利用率超过警戒水位（如 `> 70%`）或组合可用名义额低于安全缓冲时，提高最低入场边缘门槛（或保留最后 `20%` 配额仅服务高置信/高净边缘信号与减仓对冲），消除低质边际信号对核心标的的挤出。
   - **验收标准（DoD）**：在历史开发集与 `W35–W39` 上对比原 FCFS：`40/60s` 限频拦截率与组合阻塞率显著下降，且 `Ex-NVDA` 收益及单位成交额净现金不劣化。

---

#### Phase 3：执行底座收口、死代码清理与轻量化研究底座（2–4 周 · Track 2 稳定推进后）

9. **`QS-IMP-09` · 收敛 `src/bin/` 执行孤岛并清理 `7,640` 行死策略模块**
   - **实施步骤**：
     1. 为活跃实盘二进制（优先 `entropy_lighter_basis` 与保留候选 `arcus_xyz_basis`）完成对 [`src/execution/`](../../src/execution)（`UnifiedOms`、`PreTradeRiskPipeline`、`ExecutionJournal`、`CancelLeaseSupervisor`）与 [`src/transport/`](../../src/transport) 的全量收口，逐步退役多套并存的自定义 OMS 与 Journal。
     2. 将已明确停研且全仓 0 二进制调用的 `7,640` 行死代码（`directional_alpha.rs`、`funding_basis_carry.rs`、`track_coordinator.rs`、`stat_arb.rs`、`cross_sectional.rs`）迁出主编译路径归档至 `legacy/`（或删除），同步按功能拆分 `5,000–10,000` 行单体文件，**全程不触碰冻结文件**。
   - **验收标准（DoD）**：`make fmt-check && make check && make test && make build` 全绿，活跃执行引擎共用同一套 OMS/Journal/Transport 底座。

10. **`QS-IMP-10` · 整合 `scripts/` 研究碎片，沉淀通用 `LakehouseGrid` + `PurgedKFold` + `ResearchRunner`**
    - **实施步骤**：
      1. 解除 [`scripts/lakehouse_grid.py`](../../scripts/lakehouse_grid.py) 的硬编码旧窗限制，抽象为通用的 DuckDB Silver 因果栅格加载库；
      2. 吸收 `machine-learning-for-trading` 范式，在 `scripts/` 新增纯 Python 通用 **`Purged & Embargoed K-Fold / CPCV` 切分器**，强制接入所有 `XGBoost` 毒流与短时标价预测实验（消除跨折标签时间窗口重叠泄漏）；
      3. 提供统一 `research_runner` 模板收口高频重复的 `replay_*.py` / `research_*.py` 脚手架，串联“死假设拦截 → 固定二进制回放 → Breaker 5 项攻击 → Tear-Sheet 落盘 → NDJSON 清单登记”。
    - **验收标准（DoD）**：新增特征/毒流实验可复用标准 3 件套，不再新增独立 `sys.path` 孤岛脚本。

---

### §2.4 全局工程门禁验收矩阵

每次推进上述任一阶段修改，必须通过 [Makefile](../../Makefile) 与本地合规门禁：

| 变更范围 | 必跑命令与校验门禁 | 通过标准 |
| --- | --- | --- |
| **Rust 逻辑与并发账本** | `make fmt-check`、`make check`、`make test`、`make build` | 零警告、全单测与多进程 `flock` 压测全绿 |
| **Python 统计 / Breaker / Tear-Sheet** | `make test-python` + 新增模块 `pytest` | 全等数值核对、HAC/块自助覆盖、0 网络调用依赖 |
| **端到端对拍与合成回放** | `target/release/cross_venue hedge-replay examples/hedge_replay.json` 等及 Track 2/3 同事件对拍 | 确定性零差；冻结区 `inventory_neutral_mm.rs` 与 `feeder/shm/` `git diff` 为空 |
| **安全与静态卫生** | `make dashboard-build`（涉 API 时）、`git diff --check`、密钥/敏感信息与相对链接自检 | 零尾部空白、零真实密钥/私人账号/Telegram 外链泄漏 |

---

## 第三部分（附录）：存疑项与核验边界（Unresolved & Evidence Boundaries）

为保证调研严谨性，明确标注以下**未能直接拉取原始 PDF/API 逐字复核的边界条目**：

1. **两篇 arXiv 论文原始 PDF 未直连拉取**：自动化脚本访问 `export.arxiv.org` 返回 `HTTP 403`，因此论文核心结论来自搜索引擎聚合的官方摘要与多篇一手技术解析：
   - [`arXiv:2610.30113`](https://arxiv.org/abs/2610.30113)（`Quant-Arena`，Qian et al.）：9 个前沿模型、5 轮研发、2022–2023 训练 + 2024 密封现金账户、基准 `+17.1%`（0/9 超越）、市场 `-29.6%` vs 防御最优 `-1.7%` 均获独立证实；但 X 长文所称回撤跨越 *“18 个月”* 与每轮评分相关系数表未拿到原始 PDF 逐字验证。
   - [`arXiv:2610.21846`](https://arxiv.org/abs/2610.21846)（`Six Defects`，Vidovich & Zerjal）：作者、发表时间（2026-09/10）及全部 6 项缺陷分类（3 数据 + 2 代码 + 1 配置）均获独立证实；但 X 长文中引述的细颗粒子数字（*“首分钟 1%–2% 成交量”*、*“98 支标的中 37 支偏离达 1.65%”*、*“61 笔交易中 20 笔超账户上限”*）及论文正文是否显式鸣谢 Claude，需下载原始 PDF 后再核。
2. **GitHub 星标与商业定价快照**：未认证的 GitHub API 与原始网页抓取均受速率/反爬限制（返回 403 或未渲染星标 DOM），文中星标数量为 2025–2026 公开搜索索引近似值（`polakowo/vectorbt` 确切 2026 星标仅记为数千量级），VectorBT PRO 与 QuantConnect 企业级授权报价随合同条款浮动。
3. **10 月均线长期收益数字**：X 长文引述的 SPY 1994 至今 `8.8% / 52%` vs `8.1% / 18%` 为作者口径原文转述，本次未在本地拉取 Yahoo 历史总回报序列重算税费与分红复权细节。
