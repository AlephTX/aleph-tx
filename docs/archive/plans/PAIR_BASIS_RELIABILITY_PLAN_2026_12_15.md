# AlephTX 施工计划 · 订单、排空、恢复与研究隔离

2026-12-15 制订，2026-12-16 更新 · 复核基线 `295741b34175d5d020a9c6955a7be64f81864b64` · **Carbon 施工前复审要求修改，已修订方案，A0 已复现，A1–A5 有离线候选实现。尚未通过放行审查**

**隔离回归已经复现两种订单号故障。暂停下一次 `pair_basis` 升级，直到 A 批全部通过复核，且另行取得操作授权。** 现有服务只维持已授权的只读观察。本计划不触发信号、交易、撤单、账户配置、恢复、部署或重启。Track 03 修复前暂停用有争议的窗口结果做独立验证。

## 交付顺序

| 顺序 | 范围与建议提交主题 | 完成条件 |
|---|---|---|
| A | `fix(pair-basis): isolate order identities and guard dispatch and recovery` | A0 至 A5 及四条不变量全部通过。两条恢复路线都跑兼容测试。单独送审 |
| B | `fix(research): enforce window isolation and align shadow and adapter paths` | 基于通过复核的 A，依次完成 B1 至 B3。研究、Shadow、清理各自保留证据，单独送审 |
| 另议 | 测试文件行数、撤单租约、性能优化、外部产物 | 不混入 A 或 B |

两批各按附件建议走一次 `/orbit` Carbon Task 严审，保留每个小步骤的独立差异和回归结果。提交主题供授权后使用。写代码、提交、推送以及上线分别按授权执行，不能凭测试通过自动推进到实盘。先读[交易与恢复手册](LIVE_TRADING.md)和对应路线手册。`make trade MODE=check` 只覆盖 Lighter 库存做市，不能用作本计划的验收。

沿用[上轮架构复核](ARCHITECTURE_REVIEW_PLAN_2026_12_12.md)里对 OMS、执行日志、SHM 和封存边界的分工。当前目标是共享账户上的多市场组合能安全进入、排空、停机和重启。保留单对、旧路线、减风险通道、已有价格保护和审计证据。示例的 34 槽用于回归，禁止把数量写成业务上限。

**本轮决策**　无回执 IOC 只接受逐笔、额外人工签收，单独 `--reconcile-journal` 不能代签。共用锁根定为 `/var/lib/aleph-tx/locks`，模板已补写权限，未在服务器安装。W21 仅归 holdout，旧 W18–W21 拟合物保留原件，撤销独立评估资格。下文先列实际结果，再列完整验收契约。未勾选项仍需取证。原行号以复核基线为准，文件链接指向本地工作区。

## 2026-12-16 第四轮修订 · Carbon 第 6 轮反馈

**仍暂停升级。** 用户提供的审查针对 `295741b3..d7ee9b58`，结果为 `REQUEST_CHANGES`，P0 为 0，P1 为 3，P2 为 2。本轮按授权将修复合入同一笔本地提交。复审可对比 `git diff d7ee9b58 HEAD`，完整范围为 `git diff 295741b3 HEAD`。原结果不能作为修订版的批准。未推送、外发、连接交易账户或操作生产环境。

### 逐项修复与证据

| 项目 | 实现和回归 |
|---|---|
| P1-1　干净日志身份 | [恢复检查](../src/runtime/pair_basis_recovery.rs)和[启动检查](../src/runtime/pair_basis_portfolio_startup.rs)共用会话归属校验。对每个已配置交易对，主日志和应急日志有会话就要匹配路线、原始交易对和绑定。绑定覆盖组合、主对冲腿顺序、两边市场和有效账户。末槽账户不符时全组合零撤单、零提交。单对恢复仍拒绝缺失或未绑定主会话。干净旧主会话升级要求原场所顺序和最后一条为 `CleanShutdown`，旧日志本身无法证明账户和市场。 |
| P1-2　两种扫描与冲突意图 | [扫描器](../crates/aleph-exec/src/journal/scan.rs)的结构校验与摘要开关解耦。[写入](../crates/aleph-exec/src/journal/mod.rs)与重读共享首次 pending 和冲突标记。冲突不能由终态、本地取消或旧恢复记录消除。恢复记录经专用接口持锁校验，直接 append 被拒。新增[四组回归](../crates/aleph-exec/src/journal/tests/consistency.rs)在旧版全部失败，修复后通过。旧路线测试补全会话，明确检查未决意图阻断的原因。 |
| P1-3　Arcus 取证 | [接口文档](https://docs.arcus.xyz/api-reference/public/get-order-history.md)将 `total` 定义为当前页条数。满页返回更大数字按兼容场景测试，未确认实际服务会这样返回。[分页实现](../src/exchanges/arcus/history.rs)要求后续各窗口的去重数量兑现声明。1,000 行加 251 行、重叠 1 行时可覆盖 1,250，声称 1,251 则拒绝。无关空 CID 允许唯一正向终态，阻断负向签收。 |
| P2-1　HL 查单 | [端口](../src/runtime/venue_port_live_hl.rs)仅对无交易所订单号的 IOC 将 `unknownOid` 映射为 `NotFound`。按订单号查询或其他 TIF 均为 `Inconclusive`。回环测试覆盖 oid、cloid、成交、撤单、挂单以及身份、方向、价格和数量冲突。两家端口的 `NotFound` 都不能自动解除未决。 |
| P2-2　预检与启动 | [单对](../src/runtime/pair_basis_runner.rs)和[组合](../src/runtime/pair_basis_portfolio_startup.rs)带 `--state-dir` 的预检在读取凭据前核查本地历史，连接后按实际端口比较身份。缺省目录仍提供仅场所预检。两种模式各 7 个离线 CLI 场景验证参数与本地拒绝顺序，未创建或改写状态文件。测试以不存在的环境文件截断，不代表真实场所预检通过。 |

### 并发、成本与回退

- [启动回归](../src/runtime/pair_basis_portfolio_startup_tests.rs)另复现了仅剩损坏或耗尽的 epoch 时预检漏报，以及不同组合占用同一交易对日志的冲突。现先检查目录项类型，按文件名合并日志与 epoch。写入口按字典序去重并持有路线锁和各交易对锁，沿用原单对锁，覆盖账户读取等待期和恢复。预检不占用写锁，正式启动会重新校验。该互斥需要同一主机和状态根上所有写者运行兼容版本。
- 相对 `d7ee9b58` 涉及 24 个路径，22 份 Rust 文件 +1,184 / −335 行。其中独立测试和两个仅改测试的策略文件净增 696 行，生产及混合文件净增 153 行。按代码路径计，正常组合重启每份既存主日志从四次全读减为两次，含最终持锁复读。带目录预检只读一遍并计算摘要。代价是写入口最多多持有每对一个锁文件描述符。未测量实盘延迟或吞吐。
- 回退时先停用候选，保留原配置、两类日志、epoch 和审计证据。身份不符先复核原账户、vault 与市场。冲突、断尾或缺证据保持阻断，禁止换目录、删除文件、补造终态或放宽签收。旧版会跳过部分校验，不可单独换回。按[恢复手册](LIVE_TRADING.md#pair-basis-portfolio-recovery)取得授权，完成版本兼容和恢复核验后再决定是否切换。第三轮列出的部署、取证预算和故障演练仍待完成。

**离线耗时对照。** 在同一台 macOS arm64 主机用相同 Rust dev 配置构建 `d7ee9b58` 和修订版，核对二进制摘要与行为差异。最初复用同一产物的构建未计入测量。使用示例组合和同一份合成旧版目录，34 槽各 128 个会话，每会话两腿各写一笔 pending 和拒单终态，加起止共 6 行。总计 26,112 行、3,747,936 字节。两版各预热一次，再交替先后顺序做 12 组 `--portfolio-check CONFIG --state-dir DIR`，计入进程启动。两版每次均验过 34 槽，内容和修改时间不变。墙钟中位数从 238.99 ms 降到 141.74 ms（−40.7%），12 组均更快。用户态 CPU 中位数从 225.37 ms 降到 132.68 ms。仅代表本机热缓存下的旧版升级检查。另以耗尽的孤立 epoch 对照，两种预检在旧版均进入环境文件读取，新版均在本地历史检查时阻断。

### 第四轮离线门禁

- Linux x86_64，Rust 1.100.0，只读源码、容器无网络。执行库 74 项，跨版本与崩溃恢复、摘要校验矩阵 4 项通过。最终定向测试库 329 项、CLI 3 项通过，2,109 项未选中。基于第三轮筛选词增加 `journal_rejects_dirty_unresolved`、`stage2_fault_4_5_6` 和 `journal_enforces_restart_barrier`。旧锁数量断言在两平台均复现，更新后两平台均重跑。
- macOS arm64，Rust 1.100.0，沿用第二轮的两条工作区命令。默认特性 27 个目标 2,559 通过，研究回放特性 33 个目标 2,646 通过，各 7 忽略，均零失败。两轮分别比第三轮多 16 项。首轮曾发现旧断言只允许一个锁文件，现精确要求路线锁与交易对锁，不能创建日志或 epoch。修改后两组全量重跑。
- Loom 5 项、Miri 34 项、Oasis 192 项通过。Go vet 与 8 个包的竞态测试通过。研究脚本 737 通过、5 跳过。示例配置 8/8，合成旧版升级 6/6，另有上述 14 个 CLI 预检场景。Clippy 拒绝警告、Rust 与 Go 格式、仓库卫生、链接、Ruff 与 Pyright 通过。
- 相对 `295741b3` 按不合并重命名统计 71 个路径，其中 Rust 63 个，沿用第二轮摘要算法的 SHA-256 为 `d17d5ef517a28700e30faad415dd9f4e8d3d217488a035009a4a20d79dd41785`。工作区与隔离副本按文件核对。根清单、执行库清单、`Cargo.lock` 与 `feeder/shm/` 保持零差异。未执行 cargo-deny、托管 CI、Linux 发布包或 RPATH 验证。

## 2026-12-16 第三轮修订与交审范围

**本地候选供 Carbon 复审，继续暂停升级。** 本次只授权一笔本地提交。以父版本 `295741b3` 至候选提交的完整差异交审，包含新增文件和旧分页模块的迁移。没有推送、部署、实盘访问或 Carbon 终审结论。操作约束以[恢复手册](LIVE_TRADING.md#choosing-the-recovery-command)为准。后文保留此前两轮的历史基线。

### 两个恢复问题的处理

1. **单对恢复。** [CLI](../src/bin/pair_basis.rs)的 `--flatten-once` 使用原始单对 TOML。单对和组合共用[一次性平仓流程](../src/runtime/pair_basis_portfolio_flatten.rs)，同时复用端口连接、合法文件名、账户锁、逐腿 WAL、逐笔证据、等待和两轮验平。单对沿用原 pair 锁及 `OrderIdentityScope::single()`，拒绝 dry-run、缺失或未绑定的主日志。错路线、账户或市场在首次撤单前失败。单对启动拒绝覆盖同名组合会话。纯对账不新开应急 epoch。
2. **Arcus 无订单号。** [订单取证](../src/runtime/pair_basis_recovery.rs)把未决意图的 `journal_ns` 交给端口。[共享分页](../src/exchanges/arcus/history.rs)来自原 Arcus × Lighter 停机逻辑。按[官方订单历史接口](https://docs.arcus.xyz/api-reference/public/get-order-history.md)显式给出微秒闭区间，覆盖意图前 60 秒至取证时钟后 60 秒。查原账户、子账户和市场。每页最多 1,000 行，最多四页，首个满页后额外总预算两秒。按订单号核对并去重相邻页的重叠边界。缺标识、边界丢失、同 ID 冲突、时间异常、传输失败或预算耗尽均不得证明缺单。
3. **签收边界。** 旧逻辑连无订单号 IOC 的完整空页也返回不确定。现在只有完整查询且没有匹配时才向人工签收提供 `NotFound`。已有订单号仍需匹配终态。缺少授权参数、票据、两轮严格零仓零挂单或等待时间都不能签收。普通对账不会自动解除未决。HL 和 BULK 的查单能力边界未扩大。查询错误在统一出口脱敏。

### 复现与回退

- [单对恢复回归](../src/runtime/pair_basis_portfolio_tests.rs)在上一版仅有组合入口时两项失败。当前测试覆盖仅写 SessionStart 退出、换账户或市场、跨路线、应急 IOC 超时、重查不重发以及重复恢复不重写。另测[同名干净组合日志](../src/runtime/pair_basis_runner_tests.rs)在单对启动时不分配新 epoch。
- [Arcus 回环](../src/runtime/venue_port_live_arcus_verification_tests.rs)首轮四组中三组在旧版失败，已有订单号的对照通过。新用例区分完整空页、完整翻页无匹配、跨页唯一终态和无法证实的截断。只使用合成数据，未查询真实账户或测量交易所延迟。
- 若新路径异常，停止该路线，保留当前读取器、主日志、应急日志及全部 epoch。禁止改配置伪装另一种路线、扩大签收条件或重发未决意图。写入新格式后不能只换回旧二进制。另行授权、逐笔核清和重做版本兼容演练后再评估回退。

### 第三轮验证范围

累计相对 `295741b3` 改动 66 个路径，按不合并重命名的口径有 15 个新路径、1 个删除路径。58 个 Rust 路径共 +7,757 / −1,654，净增 6,103 行。沿用前一轮估算，独立测试约 +3,425，生产及混合约 +2,678。与第二轮相比 Rust 再增加 666 行。删除了单对重复的 SHM 构造与 ID 过滤，四处连接使用同一实现。新增成本主要是取证边界和测试，尚无实盘性能结论。

- **工作区**　macOS arm64，Rust 1.100.0，沿用第二轮两条工作区命令及按目标统计的方法。默认特性 27 个目标，2,543 通过、7 忽略。研究特性 33 个目标，2,630 通过、7 忽略。两组重叠，不能相加。按第二轮路径与摘要算法，仅计算候选仍存在的 57 份变更 Rust 文件，SHA-256 为 `3c333a1f1552388317ec92cc31adfc3a1d7bc17f3dc494700728d6b21da39061`。`Cargo.lock` 和执行库清单保持零差异。
- **Linux**　无网 x86_64 上按第二轮定向命令增加 `arcus::history` 和 `flatten_rejects`，库 315、CLI 3 通过，2,111 项未选中。用相同执行库重跑旧读者、旧写者、新写者崩溃及 SHA-256 改写矩阵，4/4 通过。Linux 定向副本与最终源码仅差下述重连测试的断言，生产源码一致。
- **重连验证**　默认特性首次触发 [Arcus × RH 旧断言](../src/runtime/runners/arcus_rh/tests/ws_reconnect.rs)，其中一条异步路径要求错误文本包含明文 CID。改为扫描日志核对精确未决 ID，同时校验报错只列数量。单例另跑三次均通过，未修改运行时逻辑。
- **其他门禁**　Loom 5 项，Miri 34 项（本机 nightly 安装清单日期 `2026-12-02`），Go vet 及 8 个有测试的包的竞态检查，Oasis 192 项均通过。脚本 737 通过、5 跳过。示例配置离线检查 8/8，升级模拟 6/6。Clippy 拒绝警告、格式、仓库卫生、Markdown 链接、Ruff 和 Pyright 通过。本机无 cargo-deny，未执行许可证及来源检查，未做 Linux 发布包和 RPATH 验证。

### 放行前仍需完成

- 对完整提交做 Orbit Carbon 对抗式复审，逐项核对发现。未取得放行结论或有未关闭执行风险时，保持升级和 B 批阻断。
- 继续验证完整行写出后同步失败、跨文件部分成功、迟到及跨来源重复成交、旧 Arcus × XYZ 逻辑意图。核实 BULK 真实撤单回执，测量 34 槽撤单、取证和核验总预算、429 退避和延迟。
- 托管 CI、双 systemd 单元与 tmpfiles、旧根迁移和回滚演练仍待完成。切换前另行授权核验原始部署的全量槽位。离线模拟不代表部署已核验。

## 2026-12-15 第二轮复核与放行判断

**保留本地候选，暂停升级。** 以 `295741b3` 为基准。本轮采用冻结文件零差异、旧版完整干净停机后才升级的方案。未访问生产账户、东京状态或封存样本，未提交、推送、部署或外发。以下为本地验证，Orbit Carbon 尚无终审结论。

### 附件六项修订

| 对象 | 实现和验证 | 不满足时的处理 |
|---|---|---|
| 执行库依赖 | [扫描器](../crates/aleph-exec/src/journal/scan.rs)逐字节喂给[应用已有 SHA-256](../src/runtime/mod.rs)。`Cargo.lock` 与执行库清单相对 HEAD 零差异。相同长度的改写也令旧证据失效。冲突的 202 后接终态仍阻断 | 保留原文件，重新取证。禁止只按长度或未决数量放行 |
| 旧版升级 | [启动核验](../src/runtime/pair_basis_portfolio_startup.rs)双向比对配置与目录，要求原来的槽、场所顺序、会话和最终 `CleanShutdown` 一致。旧脏日志的失败位置由撤单 2 次后提前到撤单 0 次。只读命令和操作顺序见[交易手册](LIVE_TRADING.md#pair-basis-portfolio-recovery) | 保留旧程序和状态，由原版本在另行授权下处理。旧日志不能证明账户和市场绑定，独立核对原清单，不能靠删配置、删文件或制造空会话过关 |
| 主机锁 | [预检](../deploy/oasis/preflight_node.py)核对服务身份、可写路径、真实目录、0700、属主和父目录可穿越。非 Linux 显式指定共享锁目录。Linux 固定路径 | [同步安装两套 unit 和 tmpfiles](../deploy/oasis/README.md#pair-basis-and-arcus--xyz-upgrades)。禁止仅换二进制，权限检查失败时停止切换 |
| 撤单与验平 | [一次性恢复](../src/runtime/pair_basis_portfolio_flatten.rs)先撤单，再读两腿。人工签收全程不发 IOC，初验平后等待 60 秒，再取两轮新证据。边界回归从开始等候时零撤单改为已撤单。故障槽旁的健康槽由 1 轮核验增加至实际所需的 2 轮，自己的应急日志可闭合 | 整体仍返回错误。保留故障日志和主日志，重查每份证据，不把部分成功当作允许重启 |
| 错误分类 | [统一错误分类](../src/runtime/venue_port.rs)处理 reqwest 状态和文本错误链，识别 429、HTTP 状态、超时、连接和 JSON 错误。[同轮读](../src/runtime/venue_port_live_verification.rs)共享失败，只返回脱敏类别 | 查单或快照失败不能充当 NotFound。完整请求预算和退避仍待实测 |
| 逐仓杠杆 | 新增 `onlyIsolated` 市场时，由获授权人员按有效账户或 vault、DEX、coin 设置逐仓且不超过 `min(2, 市场上限)`，再用只读预检核验 | 不自动写杠杆，设置不符或读取不明时拒绝开仓 |

### 本轮补充证据

- **升级门禁**　用示例生成 34 份旧格式合成日志，执行 `--portfolio-check CONFIG --state-dir DIR`。34/34 通过。空目录、33/34、最后一份未闭合、缩减配置至 33 槽、额外未闭合应急文件均拒绝。六次检查均未修改文件内容或修改时间。部署原清单应为 38/38，尚未核实。程序无法发现配置与磁盘同时缺失的槽。
- **精确验平**　[两条回归](../src/runtime/pair_basis_reliability_tests.rs)在修复前分别放行了步长调大后的 `0.04` 持仓和一次减仓后的 `-0.004` 余仓。当前单对、组合、停机和签收均要求零仓。小于减仓步长时停止，保留日志，不放宽交易约束。
- **撤单成本**　[Arcus 回环](../src/runtime/venue_port_live_arcus_verification_tests.rs)每轮 23 个端口共查一次挂单，三轮共三次查询，仅对有单市场发出一次撤单，满页轮全部拒绝。[HL 回环](../src/runtime/venue_port_live_hl_tests.rs)同账户 34 个空槽合并为一次查询，另一账户独立读取。同市场 101 笔由本地整批拒绝改成 100 + 1 分批确认，第二批异常仍失败。[BULK](../src/exchanges/bulk_trading_tests.rs)拒绝 false、rejected、混合失败及未知动作，保留明确成功的顶层响应。未据此推断实盘限频余量或所有真实回执形状。
- **Linux 隔离演练**　无网络 x86_64 容器，Rust 1.100.0，候选执行库 64 + 3 + 3 项通过。另用临时测试程序编入基线执行日志模块，链接候选执行库和相同的 SHA-256 适配器，4/4 通过。旧写者停在开始、pending、终态、停机未核实、干净停机五种状态，只有最后一种允许重启。新写者子进程在分配 epoch、开始、pending、断尾、202、终态、干净停机七处分别直接退出，只有分配 epoch 后尚未开会话和干净停机可进入下一 epoch。覆盖同长度改写失效及重新取证成功。旧读者仅查主文件会放过同目录的脏应急文件，禁止直接降级。该演练没有模拟内核掉电或真实交易所迟到成交。

### 候选范围与回归口径

相对 `295741b3`，累计 59 个工作区文件，包含 13 个未跟踪文件。51 个 Rust 文件合计 +6,808 / −1,371，净增 5,437 行。其中按独立测试文件及末尾测试模块估算，测试约 +2,952，生产及混合约 +2,485。增长包含前一轮，未按精简比例删代码。按下文相同路径与摘要算法，Rust 候选 SHA-256 为 `28d4cc98d80ac586f355c2c0ae328257de5049547873ad2c50cc51518725566b`。本机与 Linux 测试副本的这 51 份源码均逐字节复核。离线测试采用合成状态和无凭据环境。

| 检查 | 结果及边界 |
|---|---|
| 研究特性 | macOS arm64，Rust 1.100.0，`cargo test --offline --workspace --locked --features research-replay --no-fail-fast`，含文档测试的 33 个目标，2,620 通过、7 忽略 |
| Linux 定向测试 | 无网络 x86_64，`cargo test --offline --locked --features research-replay -p aleph-tx --lib --bin pair_basis -- pair_basis venue_port arcus_xyz basis_core bulk attestation_requires --test-threads=3`，库 304、CLI 2 通过，2,113 项未选中。另见上文执行库及跨版本矩阵 |
| 默认特性 | macOS arm64，Rust 1.100.0，`cargo test --offline --workspace --locked --tests --no-fail-fast`，27 个目标，2,533 通过、7 忽略 |
| 常规检查 | `cargo clippy --offline --workspace --locked --features research-replay --all-targets -- -D warnings`、Rust 和 Go 格式、Go vet、仓库卫生、Ruff、Pyright、差异空白均通过。索引内 50 份文档 938 个链接、另查 3 份候选文档 141 个链接 |
| 其他离线验证 | Loom 5 项通过，Go 竞态检测 8 个含测试的包通过。脚本测试 742 项中 737 通过、5 跳过。更新预检后单独重跑安装回滚 10/10 通过，未重复计数。Oasis 192 项通过。8 份示例配置通过本机 debug 版离线检查。前端使用本机已有依赖在临时副本构建通过 |

工作区测试按每个目标的最终结果统计，不重复加入其启动的子测试，各轮和特性之间不相加。首次全量测试发现隔离目录缺少 Go 源码和遥测夹具，补齐后重验。[旧路线回放](../src/runtime/runners/arcus_rh/tests/virtual_clock_fault_replay.rs)改用扫描结果逐个核对两笔未决意图，同时验证重启报错不含原始订单号。

未执行完整托管 CI。当轮未运行 cargo-deny 和 Miri，未做 Linux portable release、RPATH 及正式安装或 systemd 启动演练。离线结果不能代替上线检查。

### 第二轮遗留项

单对同范围恢复和 Arcus 无订单号的窗口查询已在下一轮修订，见本文开头的第三轮记录。部署、预算和放行演练继续保留。

## 2026-12-15 第一轮候选记录

**结论为继续离线验证，暂缓升级。** 本轮只实施 A 的候选改动。B1 已确定 W21 口径，脚本和历史 JSON 均未改动。未运行真实账户、恢复命令、部署或重启。未把候选代码发往外部审查服务。

| 维度 | 复核基线 | 当前工作区与证据 |
|---|---|---|
| 可靠性 | 34 个首单仅 1 个不同 ID、1 个 cloid。普通及停机共 136 个订单仅 4 个不同 ID。手动恢复 Arcus 超长 23/23，长名称换腿 88 字节 | [同组模拟提交](../src/runtime/pair_basis_reliability_tests.rs)为 34、34、136，Arcus 超长 0/23，换腿仍为 35 字节。逐槽独立驱动，未绕过实盘组合限额。旧版三条用例均先失败。没有据此推断线上发生过错单 |
| 性能 | 未测同条件旧版请求数及延迟，408 是读调用数 | [Arcus](../src/runtime/venue_port_live_arcus_verification_tests.rs) 23 路 × 6 轮实际 18 次 HTTP，[HL](../src/runtime/venue_port_live_hl_tests.rs) 34 + 11 路 × 6 轮实际 24 次。两组回环夹具合计 408 次调用、42 次核验 HTTP，含故障轮。另测 HL 统一账户 34 路一轮 5 次、[BULK](../src/runtime/venue_port_live_bulk.rs)两市场三轮 3 次。未含预热、初始撤单、下单和单笔取证。没有端到端加速或限频安全结论 |
| 复杂度 | 2 个 ID 拼接点及 2 个手写恢复扫描器 | 1 个[身份生成器](../src/strategy/pair_basis_ids.rs)、1 个[执行库扫描器](../crates/aleph-exec/src/journal/scan.rs)。48 个改动的 Rust 文件净增 4,526 行，其中生产及混合代码约 +2,018，测试约 +2,508。按测试文件及尾部独立测试模块估算。新增每对按需恢复日志及 epoch 文件，原有 800 行门禁保留。本批增加了代码和运维成本 |
| 维护成本 | 无跨路线账户互斥，平仓与对账边界不清晰 | [手册](LIVE_TRADING.md#pair-basis-portfolio-recovery)增加锁根、目录、旧会话、逐笔签收及降级检查。签收进程额外等待 60 秒。Rust 调用者需迁移 `new_for_portfolio` 的 scope、恢复选项和 `BulkOrderReceipt.order_id` 的可选类型 |

### 已落地的保护与边界

1. **A1 与 A4**　[派单](../src/strategy/pair_basis_dispatch.rs)在实际量价准备后同步写意图。37 字节 Arcus ID 本地拒绝，写入回调和 HTTP 都是 0。36 字节对照进入回调一次，注入写盘失败后 HTTP 仍为 0。[准入回归](../src/runtime/pair_basis_entry_tests.rs)覆盖等待中排空、落盘后停机、部分成交后的对冲或减仓、行情超时、跨时段和 FX 变化。初始报价只作种子，失票不能回退。
2. **A2 与 A3**　[启动](../src/runtime/pair_basis_portfolio_startup.rs)对首槽、第 17 槽及末槽写失败做了注入测试。先验平，只给已同步且从未派单的前序槽收尾。单对构造及日损检查先于会话开始。HL 按有效账户读，入场前对需要逐仓的资产只读核验杠杆，不自动改账户。两条路线共用[主机账户锁](../src/runtime/pair_basis_locks.rs)，服务和 tmpfiles 仅改仓库模板。
3. **补充修复**　换状态目录可从 epoch 1 重号，所以实际写入入口只认可现行 Oasis 的已有规范目录 `/var/lib/aleph-tx-pair-basis`。自定义部署、旧目录和多机使用者在迁移方案核准前不得切换。即使 unresolved 为空，旧账户也可能有残仓。先复现空仓误清，再用会话的 `venue` 标签附加版本化摘要绑定两腿账户与有序市场。更换任一腿账户时，新格式脏日志在首次撤单前即阻断。旧会话无充分绑定证明时拒绝自动对账。
4. **A5**　[恢复](../src/runtime/pair_basis_recovery.rs)沿用单调 epoch，写入前持锁复核取证时的文件内容及 sidecar。无终态时只能逐笔额外签收，多个待签订单各列一次 CID。漏选、重复、非权威、单轮、范围不明和查单不确定都不能清账。两笔无回执用例实际验证 HL 类 NotFound 与 BULK Unsupported 同时签收，审计数为 2，未写虚假终态。只有验平阶段不写交易所，人工签收仍会先撤单，不能当作只读命令。
5. **BULK 回执**　[回执分类](../src/exchanges/bulk_trading.rs)区分本地预测、明确交易所 ID 与无回执。完整空体或可明确识别的无订单信息 429/502 代理页只说明未获回执。截断、矛盾或疑似已有成交的无 ID 响应保留阻断标记 `bulk-local-unverified:`，该前缀不代表交易所订单号。快照缺少持仓或挂单数组时不接受验平。禁止把查询失败当作 NotFound。

### 第一轮离线基线

本轮采用本机 macOS arm64、Rust 1.100.0，两份独立源码副本和合成状态。回环测试使用空环境中的工具链和临时目录。候选 48 个 Rust 文件与最终测试副本逐字节一致。按排序后的路径、NUL 及各文件 SHA-256 二进制摘要连续计算的 SHA-256 为 `57136ffb042010b426955c2e482fa8fb15a89398b482c5a985821fac3387defb`。运行 `cargo test --offline --locked -p aleph-tx --lib --bin pair_basis -- pair_basis venue_port arcus_xyz basis_core bulk attestation_requires --test-threads=3`，库 295 项、CLI 2 项通过，另有 2,022 项库测试未选中。执行库 `cargo test --offline --locked -p aleph-exec` 通过 61 + 3 + 3 项。领域库 `cargo test --offline --locked -p aleph-domain --lib ids` 通过 4 项。以上合计 368 项，不重复计入中间轮次。定向 Clippy（拒绝警告）、格式、仓库卫生及差异空白检查通过。除索引内文档检查外，在不改 Git 索引的独立目录校验本计划和手册的 122 个链接。完整 Linux CI 仍未运行。

## A0　先固定能复现的失败

在无凭据、无外网、无运行目录或数据湖挂载的 Linux 隔离环境，用同一基线建两份源码副本。只带受控源码、示例和预热的工具链依赖。为每个用例创建独立临时状态目录和模拟交易所，禁止复制实际 journal。保留工作区已有修改。若 HEAD 已变化，先复核下面的函数和调用链，再重做基线。

| 已查到的事实 | 影响范围与证据强度 |
|---|---|
| [示例](../config.pair_basis.multivenue_portfolio.example.toml)的 23 条 Arcus 腿按[手动平仓公式 · 原 L229](../src/runtime/pair_basis_portfolio_flatten.rs)生成 40、41、42 字节，分别 1、4、18 条 | 23/23 超过[签名前的 36 字节上限](../src/exchanges/arcus.rs#L565)。仅在这条入口确需提交减仓 IOC 时触发，之前可能已撤单。[常规停机 · 原 L239](../src/strategy/pair_basis_shutdown.rs)走另一路 |
| [每槽独立 journal · 原 L236](../src/runtime/pair_basis_portfolio.rs)，新日志首个 epoch 为 1。[常规拼法 · 原 L263](../src/strategy/pair_basis_exec.rs)只含 epoch、腿、序号 | 34 槽同为 hedge 首腿且序号相同时只有 1 个不同 ID。11 个 Entropy、23 个 TradeXYZ，各组内 [HL cloid · 原 L110](../src/runtime/venue_port_live.rs) 相同。[私有缓存](../src/runtime/runners/entropy_lighter/ws_state.rs#L219)优先按 cloid 匹配，后续仍有市场与订单检查。未证明实盘已错单 |
| [组合主轮询 · 原 L324](../src/runtime/pair_basis_portfolio.rs)轮首取排空状态和时间，槽间有等待 | 示例允许被动退出等 3,500 ms。这个数是配置值，未测量线上延迟。A4 在多个不同等待点做回归 |
| 两条恢复路径对单独出现的 `IntentAccepted202` 给出不同结果 | 共享写入端还会校验未决覆盖。没有证据表明旧路线实际产生过该序列或已经错误放行 |

以下是本次已经复算的旧公式，Python 3.11+ 在仓库根目录执行。输出依次为 `34`、`1`、两组腿数、三档长度频数。它只证明输入冲突，不能用来验收新实现。

```sh
python3 -B - <<'PY'
import tomllib
from collections import Counter
from pathlib import Path
cfg = tomllib.loads(Path("config.pair_basis.multivenue_portfolio.example.toml").read_text())
b, pairs = cfg["base"], cfg["pairs"]
ids, venues, lengths = set(), Counter(), Counter()
for p in pairs:
    leg = p.get("first_leg_override", b["first_leg_override"])
    ids.add(f"pb-{1:04x}-{leg}-{1:08x}")
    venues[p.get(leg + "_venue", b[leg]["venue"])] += 1
    for role in ("primary", "hedge"):
        if p.get(role + "_venue", b[role]["venue"]) == "arcus":
            lengths[len(f"pb-flat-{p['pair_id']}-arcus-1700000000000".encode())] += 1
print(len(pairs), len(ids), dict(venues), dict(lengths))
PY
```

- [x] 在[组合测试 · 原 L387](../src/runtime/pair_basis_portfolio_tests.rs)使用真实配置展开、两个独立 journal 和完整 34 槽，控制首单触发条件，读取 `SimVenuePort::submitted_orders`。把 `--portfolio-flatten-once` 对应的函数也跑到模拟提交，接上真实 Arcus 校验器。覆盖两腿互换、常规停机和长市场名。
- [ ] 在基线副本只加同一组测试，先保存失败断言、调用次数、时间序列和未决数。用纯虚拟账户与订单。训练或测试所需的窗口只创建合成名称。第二份副本才改实现。每步回到相同输入比较，无法复现的后果标为未证实。
- [x] 开工先看行数余量。基线 `pair_basis_portfolio.rs` 770 行、`pair_basis_portfolio_tests.rs` 774 行、`pair_basis_exec.rs` 739 行。优先替换旧逻辑，测试按已有模块组织。新职责需要拆分时按完整行为拆，不先放宽 800 行门禁。预定拆分边界为 `src/strategy/pair_basis_ids.rs` 管身份与计数，`src/runtime/pair_basis_portfolio_startup.rs` 管全槽启动与失败收尾，`src/runtime/pair_basis_reliability_tests.rs` 管跨槽行为测试。按步骤移入实际代码，不预建空壳。
- [ ] 第一块只改 A1 的纯格式化、普通派单与错误分类，用已有会话或模拟 epoch 验证两个入口。A5 接通手动路径持久状态后重跑。静态长度通过后，还要看适配器收到的真实 ID、重启、回执归属和错误分类。在 A2–A5 完成前不单独发布 A1。

## A1　P0-1、P0-2 共用短订单号，区分本地失败和结果未知

**改动位置**　[常规派单 · 原 L263](../src/strategy/pair_basis_exec.rs)、[手动平仓 · 原 L200](../src/runtime/pair_basis_portfolio_flatten.rs)、[日志记录 · 原 L67](../src/strategy/pair_basis_shutdown.rs)、[Arcus 端口 · 原 L334](../src/runtime/venue_port_live_arcus.rs)和[REST 两阶段接口](../src/exchanges/arcus/rest.rs#L187)。

1. 参考[已有独立命名空间](../src/strategy/sequential_basis.rs#L2268)及[同 epoch 回归](../src/runtime/runners/entropy_lighter/clock_fee_regression_tests.rs#L692)。在 `pair_basis` 内放一个纯格式化函数。建议格式 `pb-<ns16><epoch4><leg1><op1><seq10>`，手动恢复改前缀为 `pf-`，合计 35 个 ASCII 字节。字段宽度为字符数，数字用小写十六进制。腿用 `p/h`，操作码建议依次用 `e/h/x/p/u/s/f` 表示入场首腿、配对腿、退出、被动退出、孤腿回补、停机、手动恢复。调用方显式传用途，不能仅凭 `reduce_only` 推断。
2. 把 `OrderIdentityScope` 显式传入普通和恢复入口。`ns16` 取 SHA-256 前 8 字节。按版本、实际网络、路由类型、稳定路由 ID、pair_id、primary_venue、primary_market、hedge_venue、hedge_market 逐字段加长度编码。严禁跨腿排序。`PairBasisConfig` 没有 network，当前三个 live 适配器明确选 Mainnet，使用实际端口网络而非另读未经验证的环境变量。相同范围的 pb 与 pf 共用 ns16。扩展后查重复身份及哈希碰撞。测试换腿、改网络、重排、强制碰撞和重复命名。
3. epoch 沿用 journal 的 u16 分配，序号从 1 开始，按意图单调分配，检查 40 位上限。禁止截断、饱和或绕回。手动恢复使用 A5 的持久 epoch。每次创建意图只生成一次，查询、撤销、重启和迟到回报使用原值。将组合标识由实际调用方传到 `new_for_portfolio`，单对用固定路由标识。禁止两边各自拼命名空间。保留旧日志、旧 cloid 派生和只读解析，禁止重算历史 ID。Arcus 复用 [`validate_venue_ascii`](../crates/aleph-domain/src/ids.rs#L207)，避免误用固定 19 字节的内部解析器。
4. 对成对意图提前验证两腿 ID 和已知约束，手动路径在首次撤单前验证。每次发送前先持久化实际意图。拆开 `prepare_limit` 和 `submit_limit` 的错误边界，保留[既有分类 · 原 L497](../src/runtime/venue_port_live_arcus.rs)中有确证的分支。用类型或明确的执行阶段传递原因，禁止匹配异常文本。将确定性预校验和 `prepare_limit` 前移到 pending 之前，准备结果只用一次。注意[时间戳分配](../src/exchanges/arcus/rest.rs#L390)会推进原子状态，不能假设准备是纯函数或缓存签名跨等待复用。同步重查准入 → 同步写 pending → 同步复查 → 提交，期间不等待网络或异步缓存锁。`IntentCancelledLocally` [已有定义 · 原 L89](../crates/aleph-exec/src/journal/mod.rs)，只在确知未发时使用。

| 观测 | 必须得到的状态与动作 |
|---|---|
| 格式、量化或签名前准备确定未发送 | 对应腿零发送。尚未写 pending 时不造记录，已写则同 ID 写 `IntentCancelledLocally`。本地原因可区分，日志失败停止增加风险 |
| 明确拒绝、协议确认未送达的 `TransmissionFailed` | 保留拒绝语义与真实原因。只结束该腿，不清除另一腿已成交或未决的风险 |
| HTTP 202、挂单、超时、断线、回执不完整或身份冲突 | 保留 pending 和已知交易所订单号。按真实状态记证据，不能伪造 HTTP 202。挂单继续受控跟踪，未知阻断新风险，禁止补发或宣告干净停机 |
| 匹配的终态与成交 | 按原意图记终态，部分成交只计实际量。第二腿失败时沿用[配对执行 · 原 L212](../src/strategy/pair_basis_paired.rs)和[被动退出 · 原 L27](../src/strategy/pair_basis_passive.rs)的保护及对账流程 |

**验收**　对 1/36/37 字节、非法字符、边界序号、epoch 耗尽、重排、进程重启、两组同序号、第一腿成交第二腿未发、日志写失败逐项断言。模拟 Arcus 在准备阶段失败时提交调用为 0，提交后故障仍为未决。旧 ID 保持原版查单路径，候选拒绝接管脏旧会话。新订单和恢复之间零重号，34 个首单有 34 个 ID 与 34 个不同 cloid。

**退回**　未产生新记录时撤回生成器及调用方。已有新记录时保留双格式读取与未决保护，先禁新增，按 A5 核对。禁止切回会重新生成旧碰撞 ID 的写入端。

## A2　P1 用执行库统一恢复扫描

[组合扫描 · 原 L136](../src/runtime/pair_basis_portfolio_flatten.rs)计入 `IntentAccepted202`，[Arcus × XYZ 扫描 · 原 L47](../src/runtime/runners/arcus_xyz/portfolio_flatten.rs)忽略它。常见的 pending 后接 202 仍会留下 pending。用单独的 202 和先终态后迟到的 202 才能有效检出差异。

1. 在 [`aleph-exec` 流式扫描器 · 原 L38](../crates/aleph-exec/src/journal/scan.rs)上暴露窄的只读结果，供两处调用。按 `blocking_unverified → open_epoch → 有未决时的 max_epoch` 选待恢复 epoch，稳定排序未决 ID，按需保留待核对意图及交易所订单号。无会话却有未决、epoch 回退、未配对起止和中间损坏都拒绝。区分缺文件、干净文件、有效尾行缺换行和撕裂尾行。保留调用方对必需文件的要求，读取不建文件、不分配 epoch、不自动修复。
2. 先让新旧实现并跑同一组合成日志，明确预期不同的行，再删两份 `scan_dirty_journal_state`。复用[写入端 · 原 L196](../crates/aleph-exec/src/journal/mod.rs)的加锁、重扫、覆盖校验和同步落盘。写入前对照取证时的 epoch、未决集合和日志版本，期间有变化即重新取证，不能沿用旧证明。
3. 只统一“仍欠哪些证据”。保留旧路线的[权益及成交归因 · 原 L460](../src/runtime/runners/arcus_xyz/portfolio_flatten.rs)、账户锁和[逻辑意图 ID · 原 L21](../src/runtime/runners/arcus_xyz/portfolio_recovery_tests.rs)。不能把它直接当作某一腿的交易所订单号。两路线都不得仅凭扫描返回的列表就填满 `resolved_client_ids`。
4. 取得路由锁后、配置账户及写 SessionStart 前，枚举规范状态根的全部 `*.journal.jsonl`，优先识别 `*.flatten.journal.jsonl` 并去重。单对、组合、预检和恢复共用。未配置或改名的脏日志、不可读项、路径逃逸和断尾阻断新风险。缺失目录不视为已证明清洁。恢复命令先报告归属，允许核查，禁止自动修尾、跳过或重写孤儿。

**验收**　上述边界外，加 pending→202→终态、同一 202 重复、取消于本地、未核实停机、恢复后重扫、证明缺一项、取证后追加事件。两入口对相同字节返回相同未决集合，损坏或过期证明无成功写入。完整扫描只保留必要的未决元数据。

**退回**　只退调用层有问题的迁移，保留 202 和严格校验的回归。若两个读者仍分歧，禁用自动对账并保留日志，禁止退回漏判逻辑。

## A3　P1 让连接只读，先证明账户和写入权限

[HL 连接 · 原 L344](../src/runtime/venue_port_live_hl.rs)将 vault 传给[签名请求](../src/exchanges/hyperliquid/client.rs#L654)，私有流、账户快照和查单却沿用主账户。该问题只在配置 vault 时成立，未读取任何实际账户配置。[杠杆设置 · 原 L397](../src/runtime/venue_port_live_hl.rs)则可能在进程锁前发生，失败仅告警。

- [ ] 下沉并复用 [`resolve_hl_trading_account` · 原 L397](../src/runtime/runners/arcus_xyz/mod.rs)。master 校验代理，signer 管 nonce，签名携带合法 vault。vault 缺省或空白时使用 master。余额、持仓、挂单、撤单选择、查单、私有流、账户缓存键和多 DEX 保证金校验都使用同一有效交易账户。非法或不支持的范围停止写入，不试写主账户。
- [ ] 将 `update_leverage` 移出 `connect`。`require_signer`、可解析签名器、通过 canary 确认都不能单独作为配置账户的授权。区分 `onlyIsolated` 已知为空与[读取失败 · 原 L176](../src/runtime/venue_port_live_hl.rs)或[响应缺字段 · 原 L119](../src/exchanges/hyperliquid/abstraction.rs)。保留原有保守杠杆约束。
- [ ] [单对 · 原 L156](../src/runtime/pair_basis_runner.rs)、[组合 · 原 L229](../src/runtime/pair_basis_portfolio.rs)、[一次性恢复 · 原 L302](../src/runtime/pair_basis_portfolio_flatten.rs)统一校验锁身份。现有锁只覆盖相同目录和 ID。[CLI 默认目录 · 原 L556](../src/bin/pair_basis.rs)与[服务显式目录 · 原 L27](../deploy/oasis/aleph-tx-pair-basis.service)分别核对。写模式校验规范化的唯一状态根及路由归属，错误目录拒绝。共用账户时参照[旧路线作用域锁 · 原 L22](../src/runtime/runners/arcus_xyz/risk.rs)按实际冲突资源排序持锁，避免重复取锁。无法保证同一账户、DEX、资产只有一个配置写者时禁止自动配置。不要声称一个本地文件锁能跨机互斥。
- [x] `--canary`、`--portfolio-canary`、`--flatten-once`、`--portfolio-flatten-once` 强制唯一、显式、有效的 `--state-dir`。拒绝遗漏、重复、空值、另一个选项充当目录及错误的服务根。预检同样指向实际状态目录。保留既有进程锁。主机级账户锁统一用 `/var/lib/aleph-tx/locks`，按场所和规范化有效账户标识生成不暴露地址的键，HL 族共享，Arcus/BULK 按交易账户。排序去重，非阻塞独占，整组失败释放，持有至全部核验结束。Linux 实盘固定根，非 Linux 开发显式指定规范根。两路线必须同时接入。
- [ ] [pair_basis 服务](../deploy/oasis/aleph-tx-pair-basis.service)和 [arcus_xyz 服务](../deploy/oasis/aleph-tx-arcus-xyz.service)各自使用独立 StateDirectory，当前显式可写目录是 telemetry。安装阶段创建受限锁目录并给两单元精确可写权限。离线验证权限不足、跨目录同账户竞争、异账户、锁顺序、旧二进制未接入与重启。不得回落到私有目录。
- [ ] 启动顺序固定为配置与授权校验 → 持锁 → 全槽只读发现及 `validate_live_ports_hl_safety` → 全部日志可重启、交易约束、权威空仓零挂单、权益和风险检查 → 重新检查停止信号及账户状态 → 只读核验逐仓设置，配置变更另行授权并在启动前完成 → 持久化全槽会话 → 允许派单。把[逐槽写 SessionStart · 原 L280](../src/runtime/pair_basis_portfolio.rs)移出逐槽预检。任一会话写失败，全组合零派单，保留已写记录。若槽 k 失败，保持全局零派单。对 0..k-1 逐个检查本次 SessionStart 已同步、无任何 pending、启动前空仓证明仍有效，再补写标准 CleanShutdown。该变体无 reason 字段，另记 `startup_aborted_before_dispatch`。失败槽写入结果不明、部分落盘、补写失败均保留阻断，下一轮按 A2 复查。注入首槽、第 17 槽、末槽和补写失败。
- [ ] 若现有接口只能返回 ACK，先证明能取得可信结果，再允许依赖该保护的新风险。配置部分成功或结果不明须记录已完成范围并停止，禁止自动重试和反向写入。预检、Shadow、dry-run、flatten 全部零杠杆写入。恢复另走 A5，无需先满足空仓或开仓条件。
- [ ] 空仓不依赖 assetPositions。用 [HL activeAssetData](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint/perpetuals) 按有效账户、带 DEX 的 coin 去重查询并校验返回身份及 leverage.type/value。只读校验，人工授权变更后重新读取。未知、错误范围或未生效均阻断。保留 [update_leverage · 原 L189](../src/exchanges/hyperliquid/abstraction.rs) 已有 vault 签名传递。

**验收**　在[单对模拟测试 · 原 L104](../src/runtime/pair_basis_runner_tests.rs)与[HL 端口测试 · 原 L56](../src/runtime/venue_port_live_hl_tests.rs)记录每次读写次序与目标。锁冲突、目录不一致、第二槽预检失败、未知元数据、无授权均为零配置写入。用 master 空而 vault 有仓、反过来、无 vault 三组夹具检查启动、撤单筛选和最终验平。模拟部分失败时新首腿为 0，不能把主账户空仓当成 vault 已清。

**退回**　关闭自动配置和相关新开仓，保留只读查询、必要的对冲与减仓。遇到作用域不确定只允许核查。不得用旧连接逻辑恢复配置写入。

## A4　P0-3 在最后一个可拒绝首腿的位置重验排空、时间与汇率

1. 给单对及组合的真实循环传入现有 `Clock`、停止与排空状态、当前 FX 读取能力。保留固定输入的测试入口。每槽开始、两腿取书返回后，重新取时间、交易时段、盘口年龄、FX 与准入状态。保留行情原始来源和接收时间，REST 等待计入年龄，不能把旧数据时间改成当前时间。
2. [`on_books` · 原 L396](../src/strategy/pair_basis_exec.rs)每组行情只执行一次。准备发起 `EnterPairIoc` 首腿时重查排空、shutdown、限额、冷却、日损、行情和 FX。若决策使用的 FX 或时段已改变，放弃该首腿并等下一组决策。尚未发单用 [`clear_undispatched_in_flight`](../src/strategy/basis_core.rs#L1296)，不虚构成交或持仓对账。保留独立拒绝原因。
3. 检查点放在写 pending 前，持久化或其他等待后、将首腿交给提交端前再查。若此时已禁止且能证明未发送，同 ID 写本地取消。以最后一次检查观察到的 latch 为界。已交给端口的动作视为在途，保留跟踪和对冲，不承诺从 OS 发信号那一刻起绝无在途请求。禁止取消正在提交的 future。已成交首腿的第二腿即使不是 reduce-only 也须按原风险流程继续，退出、孤腿处理、撤单、对账照常。
4. [单对 · 原 L412](../src/runtime/pair_basis_runner.rs)及[组合 · 原 L729](../src/runtime/pair_basis_portfolio.rs)在当前汇率无效时都可能回退初始快照。复用 [`pegs` · 原 L410](../src/runtime/runners/arcus_xyz/pegs.rs) 的行情源、时间戳和票数校验。当前 `start_feed` 从空快照起步。对该入口将初始探测仅作为 watch 初始值，后续失去足够来源、超龄、未来越界或脱锚均不能复活旧值。保留[现有报价折算 · 原 L414](../src/strategy/pair_basis.rs)与同币路径。其他调用者不改变默认行为。新增 `pegs::start_feed_seeded(initial, …)`，旧 start_feed 仍用空种子。只删 pair_basis 两处 initial 兜底，保留 [Slot 失票逻辑 · 原 L318](../src/runtime/runners/arcus_xyz/pegs.rs)。

**验收**　扩展[排空测试 · 原 L261](../src/runtime/pair_basis_runner_tests.rs)，用 `Notify` 或屏障和虚拟时钟，禁止靠睡眠碰运气。

| 在何处暂停 | 注入 | 必须观察到 |
|---|---|---|
| 槽 1 被动退出、槽 2 自身取书、首腿写入 pending 之后，分别暂停 | 触发 drain 或 shutdown，再释放 | 此后零新增首腿，未发状态清理，已开槽仍能退出，未决未被抹掉 |
| 首腿部分成交后、第二腿发送前 | 触发排空，再注入第二腿成功或失败 | 正常对冲或按原流程处理残仓。不能仅按 `reduce_only` 过滤 |
| 先暂停 3,500 ms，再分别推进至每个年龄上限及上限加 1 ms | 冻结盘口、跨时段、FX 足票→失票→恢复、脱锚、源时间过远 | 逐项按实际阈值判断。3,500 ms 本身不能证明所有盘口过期。非排空下恢复新鲜数据后能再次合法开仓，同币不请求 FX |

**退回**　有误拦时暂停新增，只保留减风险和证据收集。不得恢复轮首快照贯穿整轮或初始汇率兜底。

## A5　P0-1 一次性平仓可追溯，验平期间零写交易所

[基线流程 · 原 L200](../src/runtime/pair_basis_portfolio_flatten.rs)先撤单、再按持仓发一次 reduce-only IOC，随后每轮 `let _ = cancel_all()`。这些撤单也会使 [Arcus · 原 L400](../src/runtime/venue_port_live_arcus.rs) 和 [HL · 原 L611](../src/runtime/venue_port_live_hl.rs) 的账户缓存失效。删除时必须一起处理缓存，否则默认 6 轮、间隔 300 ms 的多次核验可能复用同一份约 1,500 ms 的快照。

### 写入与重启顺序

1. 持 A3 的锁。先查旧主日志和上次应急意图，再检查身份与 A1 的 ID 约束。明确授权范围内只做一次按市场限定的初始撤单并检查结果。用新鲜权威读确定需减仓的方向与数量，沿用现有手数、保护价和最小滑点约束。
2. [主日志脏时拒绝正常打开 · 原 L150](../crates/aleph-exec/src/journal/mod.rs)，这是必须保留的保护。**建议新增的持久状态仅限每对独立的恢复日志** `<safe_pair>.flatten.journal.jsonl` 及执行库自带的 epoch 文件，和主日志同目录。理由是主日志恰在需要手动恢复时可能不可写。复用 `ExecutionJournal` 的锁、单调 epoch、序列化和同步，不放宽主日志的重启条件。普通启动、预检和再次恢复都要查该文件。未出现过的文件视为无旧恢复，存在但损坏则阻断。目录内有未归属的脏恢复记录也不得因改名或撤槽被忽略。
3. 需要发单时先写恢复会话和每腿 pending，确认落盘后才发送。两腿共用一个串行日志写者，不跨网络等待持有写者互斥锁。记录交易对、真实场所和市场映射、腿、方向、实际量价、CID、观察到的订单号及状态。普通路径也补齐[固定 market_id 为 0 的缺口 · 原 L85](../src/strategy/pair_basis_shutdown.rs)。沿用已有字段，确需扩展时只加向后兼容的可选字段，并跑新旧读取测试。禁止落盘签名、密钥和请求正文。
4. 每腿每次至多一笔减仓 IOC。分离全组合初始撤单和读取、提交、只读核验三个阶段。保留每对双腿 `join!` 及局部错误后继续处理其余可安全槽。全部提交结束后每轮建立统一单调时钟栅栏，`VenuePort::fetch_account_since(now_ms, min_fresh_at: Instant)` 穿透 LiveVenuePort。只接受请求开始不早于栅栏且覆盖该范围的权威结果。每轮按有效账户与 DEX 或 Arcus 账户强制合并并发读取，失败也共享，严禁跨轮复用、失败后逐槽重试或验平期间撤单。
5. 崩溃重启遇到未决应急意图，先按原 ID 只读取证。能证明旧尝试均结束且仍有残仓时，才允许在另一次明确授权的调用中创建新意图。区分“该尝试终态已知”和“已平仓”，不能为重试方便伪造 `CleanShutdown`。尚未查清的同一意图不得自动重发，保留其他可独立证实的减风险操作。
6. **禁止重开脏 epoch 续写。** 纯核查不创建文件、不分配 epoch。先在锁内用 A2 证明收结上次恢复尝试，主日志和实际仓位仍各自阻断重启。上次尝试全部终态已知但仍有仓时，只有明确授权对账才可用标准 RecoveryReconciled 记录尝试已查清，不能写成已平仓。确有新减仓需要才经标准 open_and_check_restart 开新 u16 epoch，序号从 1 开始。旧尝试未决、断尾或 epoch 溢出不跳过。测试拒绝残仓 → 重启 → 先查清旧尝试 → 新 epoch 减仓，以及每个崩溃点。
7. **预算按端点验收。** 34×2×6 是最多 408 个逐腿核验机会。示例同账户两个 HL DEX 加一个 Arcus 账户，每轮 3 组快照，按[HL 两次读取 · 原 L190](../src/runtime/venue_port_live_hl.rs)和[Arcus 三次读取 · 原 L105](../src/runtime/venue_port_live_arcus.rs)合计 7 次基础 HTTP，六轮 42 次。附加 core/spot、分页、下单和逐笔取证另计。以上为模型。按 [HL 权重](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits)和各场所预算限速，限制并发，429 有界退避，超预算保留未决。测试记录首次/末次请求、分组数、HTTP 次数及权重，包含跨栅栏慢返回和同轮失败。

### 哪些证据允许恢复

- [x] **持仓层**　双腿都以新鲜、权威、正确范围的账户快照证明挂单为零，两腿持仓均严格为零，不使用策略步长作为验平容差。保留全槽判定。没有持仓不能证明一次超时请求永远不会成交。
- [ ] **订单层**　逐个核对旧主日志及恢复日志的未决 ID。Arcus 按订单号匹配市场、CID、方向、量价与成交。缺订单号时只能接受可唯一归属的受限订单历史和成交。HL 按有效账户、DEX、coin、cloid 与已有订单号核对。BULK [请求不携带自定义 CID · 原 L157](../src/exchanges/bulk_trading.rs)，预测订单号只能辅助关联。旧 ID 冲突、映射缺失、改名、缺终态或同 ID 内容矛盾时保留未决，不猜测。
- [ ] **例外仅为人工审计签收**。仅限能证明为 IOC、没有交易所订单号、无冲突、无迟到成交且范围可唯一还原的意图。可信已过时间 ≥ 60,000 ms，限定市场的初始撤单已成功，查单明确 NotFound，或仅 BULK 明确 Unsupported，连续至少两轮独立新鲜快照空仓零挂单。重启后时钟不可信则重建保守计时。不能把 `None`、超时、429、502、截断历史或查询错误当作 NotFound。缺少撤单能力或证明时不接受。
- [ ] 仍须 `--reconcile-journal --attest-unwitnessed-terminal CID --reason TICKET`。每个待签 ID 各给一次参数，同次只接受一张票据，绑定具体 epoch 和逐个选定的 CID，禁止整本自动签收。票据仅允许受限标识符。只写专属、版本化的签收证据，含时间、范围、核查摘要和责任来源，通过标准恢复记录落盘。与交易所终态分别统计，禁止伪造零成交。若之后出现矛盾立即阻断。覆盖无参数、缺票据、59,999/60,000 ms、只有一轮、部分成交、乱序、重复签收、写盘失败及旧读者。
- [ ] **日志层**　替换[将全部 unresolved 直接当成 resolved · 原 L384](../src/runtime/pair_basis_portfolio_flatten.rs)的行为。只有所有槽验证通过且证据逐项齐全，才可对主日志在 `--reconcile-journal` 明确开启时写对账记录。未开启时主日志字节不变。新恢复会话独立记终态，满足干净停机条件才关闭。报告分开列出仓位是否已平、仍未决数量、对账结果与是否允许重启。缺证据不得返回可重启的成功结论。
- [ ] **部分成功**　先收齐全组合证据，再在各自日志锁下按 A2 复核写入。跨文件没有原子提交，记录已成功和未完成的范围。中断重跑跳过已完成项，重新核查其余项，禁止重复提交或重复终结。存在脏日志时新风险始终被阻断。

**验收**　拆开[现有测试第 4 步 · 原 L493](../src/runtime/pair_basis_portfolio_tests.rs)。一组仅有空仓快照，旧超时意图仍未决，重启必须失败。另一组给出匹配终态后才允许成功。再覆盖缓存假零、撤单失败、单腿报错另一腿慢返回、写 pending 失败、落盘后发送前崩溃、已发未收、迟到部分成交、重复成交、第一份对账落盘后中断。每次按动作统计次数，验平阶段交易所写入为 0。

**退回**　恢复文件是新增兼容负担。上线前必须演练旧版本读不到它时的降级拦截。任何一份日志未核清时禁止直接降级、删文件或重置 epoch，保留新读者和只读取证。全部核清、归档并通过兼容演练后才能另行评估切换。若无法保证所有入口检查恢复日志，A 批不放行。

## A 批统一验收

现有定向用例可筛选 `independent_slot_journals_produce_distinct_first_orders_and_cloids`、`passive_exit_then_drain_forbids_the_next_slot_in_the_same_sweep`、`portfolio_flatten_once_recovers_dirty_journal_and_fails_closed_when_residual_remains`。跨来源重复成交仍需补齐独立回归。复用模拟端口、虚拟时钟、受控交错和表驱动测试，无需引入新的属性测试框架。Monte 的参考取自本地 `392432f2..0e712afe` 一周提交。采用以下具体断言，不能把对方的性能数字当成本项目的收益。

| 不变量 | 可复现断言 | 可借鉴的提交 |
|---|---|---|
| 身份无歧义 | 展开后各合法新意图互异、长度 ≤ 36 字节，同一意图重查 ID 不变。其他市场同 ID 回报不能记账 | 本仓同 epoch 回归与 Monte `6bfa3401` 的分项跟踪 |
| 排空后不新增敞口 | 最后准入点观察到排空后新首腿数为 0，已成交腿得到对冲或保持明确未决。非排空下新数据恢复后可入场 | `47dcd3a4` 等待后重验、`758d7a60` 不给冻结数据续鲜 |
| 未知结果不释放风险 | 无终态前不能重发、解除对应风险、写干净停机或启动新会话。检查实际未决、停机和新派单，不能只看内存 `in_flight` | `6bfa3401` 只回退确定未发部分，`a9eaa733` 保留未知 |
| 重复成交幂等 | 同一成交经 WS、REST 或日志回放重复到达，累计量、均价、仓位变化、对冲次数和终态数与只到一次相同。不同成交 ID 的同量成交必须都计入。冲突需对账 | `eec2c17a`、`59990f86`，扩展[已有成交去重测试 · 原 L580](../src/runtime/venue_port_live_arcus.rs) |

## B1　P1 研究窗口只能在合法分组内缩小

本次用 W18、W21、W23、W33 四个虚构目录名在内存中调用现有发现函数。传入 `selection_dev` 和显式 W18、W23、W33 后，多场所返回三者，全市场和收益边界都返回 W18、W23。多场所默认开发集与留出集还共享 W21。这个反例证明选择器越界，不能据此认定哪份历史研究受污染。

| 入口 | 保留或修正的窗口规则 |
|---|---|
| [多场所](../scripts/research_track03_multivenue_turnover.py#L1417) | `selection_dev` 从 W18–W21 收到 W18–W20，`full_dev` W01–W20，`holdout` W21–W25，`all` W01–W25。保留 BULK |
| [全市场](../scripts/research_track03_full_universe_speedbump_mm.py#L1769) | `selection_dev` W01–W20，`holdout` W21–W25，`w26_oos` W26，`all` W01–W26 |
| [收益边界](../scripts/research_track03_patient_profit_frontier.py#L311) | 沿用全市场分组，另允许 `w27_oos` 与 `w26_w27_oos`，`all` 截止 W27。保留 `assert_no_w28_leak` |
| Core4 [主分析](../scripts/research_track03_core4_hold_ablation.py#L2276)与[毒性分析](../scripts/research_track03_core4_hold_ablation.py#L2961) | 两条路径都沿用收益边界的规则，保留 RWA 限制 |

1. 在已有轻量模块复用[封存识别](../scripts/lakehouse_grid.py#L92)，补一个纯函数集中校验请求和实际来源。各脚本保留自己的合法分组表。先校验 split、封存与硬上限，再校验显式集合是合法分组的非空子集。CLI 和 Python 直调都走同一规则。只有省略参数即 `None` 才表示默认。空串、空白、逗号空项、归一化后重复、越界、混合合法非法项一律整次报错，禁止静默取交集。
2. 校验在目录发现、读取外部阈值、DuckDB、工作进程和写产物之前完成。开发环境不挂载 W41–W43，拒绝大小写、补零、复合后缀或来源字段中的封存标识。按允许窗口收窄发现范围，不扫全库再过滤。对最终 campaign、读入路径、窗口 ID 和来源逐一复核。缺请求窗口报错，单一数据流缺失按原语义报告。保留跨日取数和合法多流。
3. [阈值导入](../scripts/research_track03_multivenue_turnover.py#L2192)与[标的筛选导入](../scripts/research_track03_full_universe_speedbump_mm.py#L2706)校验报告版本、原始训练窗口、实际 campaign 和配置来源，数值有限且上下界有序。复用原报告记录并随再导出传递。训练集非空、全部属于开发集，并早于且不与独立评估相交。开发集内拟合或 `all` 混合分析明确标成诊断。旧报告缺可信来源或曾含 W21 时保留原件，禁止直接作为独立评估依据。必要时只用合法开发集重新生成并标注新版本。
4. 用 mock 文件系统验证前述混合请求三个入口全部报错，非法请求的目录发现与数据读调用均为 0。用临时合成目录验证合法子集、请求部分不存在、默认分组互斥、W26/W27 边界、Core4 两入口和二次导入。封存反例只传内存字符串。对照 CLI 帮助、配置默认值、输出中请求与实际窗口及阈值来源。

**退回**　保留硬拒绝，必要时禁用显式窗口与外部阈值导入。新旧产物分目录，禁止覆盖或将旧标签自动升级。W21 只归 holdout。对旧 W18–W21 阈值 JSON 按来源标为仅限历史诊断，禁止复用为独立验证输入，保留原件和哈希。

## B2　让 Shadow 和实盘使用同一套只读 FX 规则

[单对 Shadow · 原 L319](../src/bin/pair_basis.rs)和[组合 Shadow](../src/runtime/pair_basis_portfolio_shadow.rs#L64)都为跨稳定币对构造当前时间的 1∶1 汇率。

- [ ] 复用 A4 的只读源和决策时间，组合只启动一份源，同币不启动。仅可用公开行情，无私钥、无账户写入。跨币报价缺失、失票、过期、脱锚时报告拦截原因，禁止产生可执行入场信号。未传 parity 时，离线 `probe_once` 失败降级为 `missing_cross_stablecoin_fx_quote`，跨币 `signals_enter == 0`，继续采样并允许恢复。
- [ ] 确需离线诊断时新增仅限 Shadow 的显式 `--assume-fx-parity`。输出标记来源与假设，排除出就绪证明。实盘、预检和恢复拒绝该开关。在 [CLI 分派 · 原 L416](../src/bin/pair_basis.rs)增加参数组合测试，覆盖两个 Shadow 子命令与所有写模式。该参数只替代 FX，盘口仍需模拟源或离线回放。
- [ ] 同一合成快照同时喂给两种 Shadow 和实盘决策函数，对比折算值与入场阻断原因，含失票后恢复。若不能对齐，禁用跨币 Shadow 的就绪结论，保留同币和有标记的诊断。

## B3　先迁移调用者，再删确定冗余

每一行独立保存差异，逐行验证。若一项失败，只撤回对应迁移并重跑受影响测试。不得为追求净删行数删掉防护或用例。

| 顺序 | 修改与保留范围 | 验收与退回 |
|---|---|---|
| 1 | [Lighter 生产解析](../feeder/exchanges/lighter.go#L297)已走 `parseLighterBookJSON → applyParsed`。把 [book 测试及旧基准](../feeder/exchanges/lighter_book_test.go#L221)、[fuzz](../feeder/exchanges/fuzz_parse_test.go#L171) 中旧 `apply` 的 22 个调用迁到真实字节输入。频道使用 `parseLighterMarketIndexBytes` | 覆盖快照、增删、断序、重复且含坏档位、坏帧不污染健康市场、单市场恢复和时间戳。在计时循环外构造 JSON 字节帧，保留零分配断言。保留全帧与独立簿输入、私有流所需 `gjson`。验证现役路径后删 [`validBookLevel`、`apply`、`updateBookSide`](../feeder/exchanges/lighter_book.go#L209) 和 [`parseMarketIndex`](../feeder/exchanges/lighter.go#L751)，原实现约 77 行。失败时还原旧测试辅助路径。禁止修改 `feeder/shm/` |
| 2 | [BULK · 原 L212](../src/runtime/venue_port_live_bulk.rs)在 IOC 校验后直接设置 IOC，删不可达 PostOnly/GTC 两臂。保留校验、公共枚举和其他场所映射 | 非 IOC 零发送，IOC 量化、价格、reduce-only 和编码相同。出错只还原局部映射 |
| 3 | [配对配置 · 原 L310](../src/strategy/pair_basis.rs)已调用[核心校验](../src/strategy/basis_core.rs#L1011)。只删[末尾重复 · 原 L385](../src/strategy/pair_basis.rs)的价差系数与毒性校验 | 覆盖 NaN、0、5、越界、非法毒性组合和错误顺序。保留配对专属条件。如错误行为改变恢复原检查 |
| 4 | 复用[单对 · 原 L93](../src/runtime/pair_basis_runner.rs)和[组合 · 原 L55](../src/runtime/pair_basis_portfolio.rs)相同的 31 行 SHM 初始化，让 [CLI · 原 L72](../src/bin/pair_basis.rs) 也委托该函数 | 保留共享句柄、场所覆盖、无路径、仅一腿失败时的 REST 回退。逐入口比较槽号与命中、回退次数。失败入口恢复原构造 |
| 5 | [监控两处](../deploy/oasis/monitor.py#L184)的 15000 复用 [`QUOTE_STALE_MS`](../deploy/oasis/alerts.py#L26)。保留快照的另一阈值 | 两个入口分别测试 14999、15000、15001 ms 得到 live、live、stale。检查脚本直接运行和 unittest 包导入无循环。失败退回引用改动 |
| 6 | 在 [README 的执行与恢复章节](../README.md#execution-and-recovery)补齐 `pair_basis` 入口。[场所说明](../src/venues_lifecycle.rs#L94)区分 BULK 只读模式与已具备的受限 IOC 路径 | 按适配器、模式和 CLI 逐条对照。保留不支持的改单、查单和 DMS 限制，不扩大任何执行权限。发现偏差只退描述 |

## 离线验收与记录

以下为后续完整复验命令。在有本地依赖缓存和独立 Git 索引的隔离 Linux 副本，从根目录执行。A0 先列出和保存实际命中的测试名，新增测试放到对应模块。筛选结果为零、依赖缺失、测试跳过都不能填通过。涉及在线行情或私有预检的 CLI 只通过替身测试分派与权限，以下不运行任何交易入口。

```sh
set -eu
export CARGO_NET_OFFLINE=true GOPROXY=off PYTHONDONTWRITEBYTECODE=1

# A 及 B2、B3 的 Rust 回归
cargo test --locked -p aleph-tx --lib pair_basis -- --list
cargo test --locked -p aleph-tx --lib pair_basis
cargo test --locked -p aleph-tx --lib venue_port
cargo test --locked -p aleph-tx --lib arcus_xyz
cargo test --locked -p aleph-tx --lib basis_core
cargo test --locked -p aleph-exec --lib journal
cargo test --locked -p aleph-domain --lib ids
# B2 加入 CLI 参数组合测试后运行，本批已有状态目录与显式签收参数测试
cargo test --locked -p aleph-tx --bin pair_basis

# B1 和监控
python3 -B -m unittest scripts.test_lakehouse_grid scripts.test_track03_sim_kernel scripts.test_track03_causal_tick
python3 -B -m unittest discover -s scripts -p 'test_research_track03_*.py'
(cd deploy/oasis && python3 -B -m unittest test_alerts test_monitor)

# B3，前后比较只采用同一条完整帧基准
(
  cd feeder
  go test -count=1 -run '^(TestLighter.*|TestSeededFuzzParsersNoPanics|FuzzLighterOrderBookFrame)$' ./exchanges
  go test -run '^$' -bench '^BenchmarkLighterOrderBookDelta$' -benchmem -count=5 ./exchanges
  go test -run '^$' -fuzz '^FuzzLighterOrderBookFrame$' -fuzztime=30s ./exchanges
  go test -race ./...
)
```

每批提交候选都要在干净的隔离检出中跑[仓库 CI](../.github/workflows/ci.yml#L35)。下列是本地公共检查，不能替代工作流中的其他任务。保持 [Makefile](../Makefile#L62) 默认特性和带 research-replay 的覆盖。

```sh
set -eu
export CARGO_NET_OFFLINE=true GOPROXY=off PYTHONDONTWRITEBYTECODE=1
make fmt-check
make check
make check-repo-hygiene
python3 -S scripts/check_md_links.py
ruff check
pyright
make test
cargo test --workspace --locked --tests
make test-python
git diff --check
```

### 每批随审查提交的证据表

同机、同编译选项、同模拟时序、相同种子和输入摘要。记录基线、候选版本、样本量、失败测试名与原因。对性能测量先预热，再交替运行，给出离散程度。基准与候选无法同条件对比时写“未测”。只保留合成或不可逆脱敏的汇总。

| 维度 | 基线 | 候选必须报告 | 否决条件 |
|---|---|---|---|
| 复杂度 | 2 个拼 ID 点，2 份手写恢复扫描，3 处 SHM 构造 | 实际实现数、按生产和测试分列的净增删行、恢复日志与状态分支增量 | 旧实现仍被调用，或把分支藏进新的并行流程 |
| 性能 | 尚无同条件实测 | 1/34 槽模拟轮询与首腿准入 p50/p95、同步写次数、核验每轮实际请求数，Go 完整帧 ns/op、B/op、allocs/op | 现有[零分配断言](../feeder/exchanges/lighter_book_test.go#L490)失败、无限轮询，或显著退化未解释 |
| 可靠性 | 模拟提交的 34 个首单仅 1 个 ID，手动恢复 23/23 超长，详见本轮记录 | 生产函数的实际基线和候选各一列。报告重号、超长、排空后新首腿、错账/漏账、误清未决、重复提交、未授权写入、非法窗口读次数 | 任一违规计数非零，或合法对冲、退出、重启和有效窗口回归 |
| 维护成本 | Go 旧解析 4 个函数、22 个测试调用，现有两条恢复路线 | 同一规则需修改几处、迁移和留存用例数、故障恢复新增步骤、升级与降级兼容结果 | 减少源码却丢失行为测试，或新增持久状态无操作说明和退路 |

- [ ] **A 放行审查**　复核新旧日志、两条路线、作用域、账户写入顺序、四条不变量、缓存与崩溃矩阵。同步更新恢复手册，明确主日志及恢复文件、未知状态处置、降级限制。记录未通过项，任何 P0/P1 执行问题未关闭都暂停升级。
- [ ] **B 放行审查**　复核封存零访问、窗口分组及来源、两种 Shadow、Go 等价性与动作数量、监控边界、文档和权限。B 的清理不得掩盖 A 的行为变化。
- [ ] **交接**　每批记录差异、命令、结果、失败样本、保留项与退回验证。只审明确列出的文件和脱敏摘要。更新本地交接，禁止把运行日志、原始账户证据或未知产物加入 Git。即使两批通过，实际升级仍需另行授权和路线专属操作检查。

## 本轮明确不做

- **账户级定时撤单（DMS）**。`primary_lease_ok: true` 不能证明租约健康。先按交易所与账户实际作用域定义唯一所有人及“不适用、已启用且健康、需要但缺失或未知”。确认[现有租约逻辑](../crates/aleph-exec/src/dms.rs#L295)和真实挂单腿，再设计续约与全作用域退出。禁止每槽自启或解除共享账户保护。
- **改写组合调度**。逐槽汇总存在平方级扫描，未测得它在真实轮询中的占比。先量分项用时，未发现瓶颈前保留现有顺序。暂缓迁移旧 runner 和另外两处回放延迟转换。
- **豁免纯测试 Rust 文件 800 行上限**。附件提出了可选项，默认维持现状。[现有门禁](../scripts/check_repo_hygiene.py#L134)和[回归](../scripts/test_check_repo_hygiene.py#L81)包含测试。若另行同意，仅调整行数检查，须通过 Cargo 测试目标或父模块证明整文件仅用于测试。混合和未知文件仍受限，禁止连带放宽敏感信息检查。另记[旧行数额度](../scripts/file_size_ratchet.json)中的 `market_state.rs` 已降至 762 行，可单独收回 815 行额度。
- **删除对外入口或产物**。`HedgeVenue`、研究常量、分钟价差 CSV、`purged_cv.json` 等先查外部 Notebook、人工脚本和归档调用。零仓内引用不足以证明可删除。对接方未迁移前保留。
