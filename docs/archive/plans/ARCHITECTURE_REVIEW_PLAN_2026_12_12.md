# AlephTX 架构复核与简化执行计划

2026-12-13 · 当前基准 `91a5d51b` · Run #3 修复与 A1 第一阶段已在隔离副本验证，尚未提交或部署。

**先验收停机收敛，继续保留现有控制台。** [上轮三批](#review-1213)已依次推送 `ed86985f`、`c597dab9`、`91a5d51b`。[Linux CI 49000762773](https://github.com/AlephTX/aleph-tx/actions/runs/49000762773) 已通过，包含便携构建、RPATH、Miri 和 `cargo deny`。Go 双产物由同一 Make 目标构建，未单独下载产物核验。该 CI 只覆盖上述提交。离线通过不构成上线或恢复授权。

<a id="a1-queue"></a>

## 当前决策和验收

只在有故障、明确上线需求或重复维护成本时做定点重构。沿用 Go Feeder、SHM V2 和 Rust 执行的分工。三条业务线分资金和账本，OMS 和持久化 Journal 各自保留。封存评测只允许通过一次性网关，开发不接触 W41–W43。

### A1 停机和仓位证据

1. **时间输入。** 授权抽检仅记录字段和单位。REST `transaction_time` 非零，WS 仓位外层、成交与 REST 同为微秒。仓位行没有独立时间，沿用 [WS 外层回退](../src/exchanges/lighter/ws_session.rs#L664)。抽检不能证明每帧覆盖成交、账户长期兼容或 REST 即时收敛。预检只检查 REST。缺失、混合精度、冲突和超龄场景仍按各自原有规则拒绝。
2. **平仓后读副本滞后。** [停机](../src/runtime/runners/lighter_queue/live_ops.rs#L313)遇到同精度且新鲜但落后于水位的 REST，或在已有平仓迹象时读到非零仓位，才[有界重读](../src/runtime/runners/lighter_queue/live_reconcile.rs#L252)。仅限 IOC 后。每次取证含首读最多 2 秒，间隔 250 ms，并非停机总时限。其他错误和 WAF 阻断不进入轮询。回执按已有半档容差识别全成，只能阻止重复发送。独立终验仍须通过，成功摘要使用终验仓位。
3. **找不到年轻订单。** 从提交返回后开始计算订单年龄。已经见到空仓、权威挂单为零且私有流满足检查时，按[最晚一笔的 4 秒门槛](../src/runtime/runners/lighter_queue/live_reconcile.rs#L300)共享一次等待。丢弃先前计数和查询，重查挂单、逐笔回执、仓位与私有流。时钟不前进、重查非零、断流或证据不足时不得写入正常停机。既有最多 3 次减仓限制不变。
4. **提取已相同的部分。** `src/exchanges/lighter/position.rs` 收纳时间单位、`PositionCache` 和 WS 优先的读取函数。Arcus RH 与 Entropy × Lighter 共用读取，Arcus × Lighter 已复用后者。只有 Queue 使用该缓存。其他路线保留零成交时的位移核对、双腿结算、有效期和各自的放行条件。接入下一条路线前，先用该路线的零成交、部分成交、重连和两腿错序样例验证。不同账户和市场不共享实例。
5. **测试稳定性。** [进程锁用例](../src/runtime/app_harness.rs#L520)在持锁时仍要求第二个持有者立即失败。释放后仅对 `WouldBlock` 每 1 ms 重试，限 100 ms。生产锁无改动。短期继承文件描述符可复现类似现象，历史失败原因未确定。

| 维度 | `91a5d51b` 与当前候选的实测对照 | 代价和验收条件 |
|---|---|---|
| 复杂度 | 11 个生产路径 5,571 → 5,708 行。两份重复的 WS 优先读取逻辑合为一份，新增 1 个内部模块 | 净增 137 行。保留明确的取证状态，未把各路线的风控判断移到公共层 |
| 执行成本 | 合成旧仓位连续出现一次，模拟 IOC 2 → 1，增加 250 ms 等待。水位落后两次，500 ms 后通过。订单年龄 591 ms 时等待 0 → 3,409 ms 并重查 | 暂停时钟测试只量轮询和额外请求。持续滞后单轮用满 2 秒，普通取证错误不轮询。未测网络延迟、吞吐量或线上 p99 |
| 可靠性 | 同一筛选集 4/10 → 10/10，新增 6 个反例全部由失败变为通过。持续旧值时模拟 IOC 3 → 1，仍拒绝重启。全成回执差一个浮点单位时只发送一次，差一整档时允许按剩余量重新定量 | [停机反例](../src/runtime/runners/lighter_queue/tests_recovery.rs#L425)覆盖迟到、终验回退、断流、时钟停滞和新挂单。[适配器测试](../src/runtime/runners/lighter_queue/tests_venue.rs#L371)验证可重试错误没有扩大 |
| 维护成本 | 4 个只改测试的路径 2,110 → 2,358 行。Queue 44 → 51 项。进程锁单项 100/100 | 测试净增 248 行，实际开发工时未知。两组库测试分别通过 2,113、2,200 项，各忽略 6 项，均含 Queue 51 项，不叠加 |

**复跑。** 在没有真实账户、运行目录和数据湖的离线开发环境执行。使用缓存依赖，允许本机回环模拟服务，将 Go 1.27.5 放在 `PATH` 首位。先核对当前清单的改动归属。`before` 只移植模拟器、测试与模拟的错误类型，不改生产逻辑。两个副本不复用测试二进制。

```bash
set -euo pipefail
lab=$(mktemp -d)
q=src/runtime/runners/lighter_queue
paths=(src/exchanges/lighter/{mod,position,ws_session}.rs src/runtime/app_harness.rs
  src/runtime/runners/{arcus_rh/lighter_ws,entropy_lighter/ws_state}.rs
  "$q"/{live,live_ops,live_reconcile,preflight,tests,tests_recovery,tests_venue,venue,venue_live}.rs)
for v in before fix; do
  mkdir "$lab/$v" "$lab/home-$v" "$lab/tmp-$v"
  git archive 91a5d51b | tar -xf - -C "$lab/$v"
done
for f in "${paths[@]}"; do cp "$f" "$lab/fix/$f"; done
cp "$lab/fix/$q"/{tests,tests_recovery}.rs "$lab/before/$q/"
cat >>"$lab/before/src/exchanges/lighter/mod.rs" <<'RS'
#[cfg(test)]
pub(crate) mod position {
    #[derive(Debug, thiserror::Error)]
    #[error("simulated lag")]
    pub(crate) struct PositionBehindWatermark;
}
RS
run_lab() (
  v=$1
  shift
  cd "$lab/$v"
  env -i PATH="$PATH" HOME="$lab/home-$v" TMPDIR="$lab/tmp-$v" \
    CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}" \
    GOPATH="${GOPATH:-$HOME/go}" GOPROXY=off GOTOOLCHAIN=local GOCACHE="$lab/go-cache" \
    CARGO_NET_OFFLINE=true CARGO_TARGET_DIR="$lab/target-$v" CARGO_PROFILE_TEST_DEBUG=0 "$@"
)
if run_lab before cargo test --offline --locked -p aleph-tx --lib runtime::runners::lighter_queue::tests::recovery_tests::shutdown_ -- --test-threads=1 >"$lab/before.log" 2>&1; then
  echo '基准未复现，请核对版本和筛选器'
  exit 1
fi
grep -F '4 passed; 6 failed' "$lab/before.log"
grep '^test .*FAILED' "$lab/before.log"
run_lab fix cargo test --offline --locked -p aleph-tx --lib runtime::runners::lighter_queue::tests::recovery_tests::shutdown_ -- --test-threads=1
run_lab fix cargo test --offline --locked -p aleph-tx --lib -- --test-threads=4
run_lab fix cargo test --offline --locked -p aleph-tx --lib --features research-replay -- --test-threads=4
run_lab fix cargo clippy --offline --workspace --locked --features research-replay --all-targets -- -D warnings
run_lab fix cargo fmt --all -- --check
```

**停止与回滚。** 若未取证就重启、出现重复 IOC 或查询次数失控，禁止发布。先保全未决 Journal 和证据。仅在干净副本将上面 15 个路径作为一组还原到 `91a5d51b`（包含撤下新增的 `position.rs`），复跑对照。进程锁用例可独立撤回。回滚会恢复旧版的收敛缺陷，不能据此自动启动旧版。控制台、实盘服务和账户不属于回滚范围。

### A2 与后续触发条件

| 项目 | 触发点及最小实施范围 | 验证与回滚 |
|---|---|---|
| A2 / T1 | 本轮只做只读归因和方案。另行决定接入后，复用 [TelemetrySink](../src/telemetry_sink.rs#L238)，先补单元标识和带符号费用来源，后接 Oasis。`exchange`、`systemd_unit`、会话、市场和版本必须可区分。未知费用留空且不报净收益 | 离线同事件双读，验证重放幂等、缺费、负费、部分成交、满队列、断流和停机失败。与库存单元零串写才可切换。出现差异就停新摄取，保留旧控制台、原文件、游标和防误删保护 |
| B1 / B2 | 第二条实盘路线或停机规则变更时先比对错误路径。只有共享子账户并跑时才评估协调器。自身盘口扣除需要回放影响证据 | 分别做故障注入、进程争用与崩溃、报价及 Markout 对照。失败只撤本路线接线，继续禁止未验证并跑 |
| B3 | 修改回放语义时再抽匹配核或拆大文件。先处理 Track 02 同毫秒排序、因果覆盖和按成交价计费问题 | 固定输入，对比逐笔、终态和净额。歧义不能标为严格覆盖。保留原实现对照，候选结果不得用于准入 |
| C1 / C2 | V1 退役需仓外消费者核验、维护窗口和解冻授权。研究脚本先通过复核并确认外部调用，再决定包装层去留 | 保留 V1 兼容件和旧入口直至新旧消费者等价。失败恢复入口。D1c、D2b、D4、D5 维持冻结 |

以下为前三轮的设计依据与复现实验。历史数字及验收顺序属于对应版本，当前决策以上表为准。

| 最值得质疑的五项假设 | 复核结果与行动 |
|---|---|
| 某一刻看到零挂单和零仓位就可以重启 | 保留本轮权威终态、私有流排空及日志三重检查。主循环报错仍进入关闭流程。见 [Q1b](#q1b)、[Q2b](#q2) |
| 请求带 reduce-only 就能安全重试 | 同向在途订单也占用数量。先确认回执，再用带时间和来源的仓位重新定量。见 [Q2a](#q2a) |
| 有共享保护模块就代表各路线已使用 | [六条路线](#g1)的本机锁、请求限额、组合总敞口、保证金和盘口扣除分别核查。保留已接入保护和兼容接口 |
| 入库读到末尾就代表所有记录都可删 | [T1](#t1)发现 Queue 格式不在摄取契约内。先保护原文件和告警归属，暂不把未确认的费用补成零 |
| 文件路径、最后一条状态或统计通过足以证明候选有效 | [R1](#r1)绑定读入字节，[R2](#r2)拆分统计与准入，[R3](#r3)保留家族禁用历史并延后发布 |

## 1. 选择任务和基线

### 为什么先查停机

最初的技术规范（`3ddcb97e:README.md`）强调行情速度和代码质量。早期的全内存预处理、TypeScript 工具链和节点候选属于当时的方案。今天的[执行与恢复要求](../README.md#execution-and-recovery)和[三条研究线的独立目标](INDEPENDENT_STRATEGY_RESEARCH.md#current-research-decisions)要求每一次下单、持仓变化、退出和研究判断都能追溯到证据。低延迟仍要量，订单恢复和研究复现也要分别验收。

Queue 从 `92797a50` 引入受控执行，随后经历 `ddd33191` 的上线前修正和两轮减仓修正。最近的改动说明，单测通过后仍要沿实际调用链查验。Q1 可能影响下一次启动的依据，范围集中在一个函数和现有模拟器。本次先复现故障，再修复终态判定。Q1a 保留撤单范围、平仓次数上限和重启规则。D1a 更易删除，收益仅为移除两行不可达代码。

### 如果今天重新设计

沿用 Go 行情采集与 Rust 执行的边界。执行端以场所回执和持久化意图日志决定能否释放风险，监控从会话事件生成视图，研究从可复现的输入生成统计报告和准入结论。共享已经一致的计算方法，各路线保留自己的预检、风险限制和账本。沿用现有入口和控制台，避免要求操作者手工转换日志或核对多个相互覆盖的结论。

<a id="review-1213"></a>

### 12 月 13 日前三批验收记录（已推送）

按下方 `files` 清单划分。各批都可从 `5bf6723e` 独立检查，清单外的 4 份本地研究修改不参与。业务优先级仍以执行安全为先。

| 批次 | 范围和验收办法 | 停止与回退 |
|---|---|---|
| 1 · 13 个文件 | `scripts/` 的 12 个文件和 `.github/workflows/ci.yml`。核对 [R1](#r1)、[R2](#r2)、[R3](#r3)、[D1b、D2a、D3](#d1)。研究 91/91，前端研究页 13/13 | 如输入、准入或历史重开判断改变，按对应小节撤回。Linux 便携构建及 RPATH 已在上轮 CI 通过，回归时单独恢复 D3 |
| 2 · 2 个文件 | `deploy/oasis/` 下的存储实现和测试。[T1](#t1) 和 D1a 需同时复跑年龄、容量、截断与混合文件案例。遥测和基差 80/80 | 若损坏行之后的 Queue 事件仍会被删，立即暂停清理。撤回坏行例外，保留截断保护、文件与旧库。代码回退不能找回已经删除的文件 |
| 3 · 14 个 Rust 文件及本文 | 清单内全部 `src/` 路径。[Q1a](#q1)、[Q1b](#q1b)、[Q2b](#q2)、[Q2a](#q2a)、[META](#meta) 和 D1d。沿正常退出、主动平仓和故障退出分别验收 | 任何误判成功、无证据发送或不应允许的重启都阻止合入。保留日志和故障测试，按下表撤回有问题的行为，不自动启动旧版 |

#### 附件意见复核

| 问题 | 复现、处置和验证 | 影响及回退 |
|---|---|---|
| #1 文件上限 | 原门禁实报 `live.rs` 872 行、`venue_live.rs` 1099 行。将[对账与终态处理](../src/runtime/runners/lighter_queue/live_reconcile.rs)集中，仓位缓存移到现有 `venue.rs`，适配器测试[单列](../src/runtime/runners/lighter_queue/tests_venue.rs)。两文件降到 675、770 行，`live_ops.rs` 706 行。800 行门禁原样通过 | 调用入口保留。若模块可见性影响构建，撤回文件移动和导入，继续阻止超限版本合入 |
| #2 应急平仓 | [模拟冷启动](../src/runtime/runners/lighter_queue/tests_recovery.rs#L315)在 WS 从未就绪时复现误报。空仓、正负 0.04 仓位分别发送 0、1、1 次模拟 IOC。最后两次权威读取必须确认零挂单和容差内仓位。丢失读取、断流、冲突仓位、迟到成交或挂单均拒绝成功 | 仅 `--flatten-once` 在冷启动且无冲突时接受 REST 确认，新增返回字段 `verification`。保留 WS 撤单线索、发送限制和常规停机检查。发现误判就撤回冷启动例外。附件所述 150 ms 未实测 |
| #3A 旧帧 | `PositionCache`（现位于 `src/exchanges/lighter/position.rs`）原先会清除仍有效的 REST 证明。相同账户和市场下，REST 时间 105 后收到 WS 104，保留原证明且不延长有效期。水位 106、同时间不同仓位和缺时冲突仍拒绝。数值为同一合成时间基点上的微秒偏移 | 未就绪的仓位快照也能否定空仓。若旧帧覆盖了新成交，撤回旧帧例外，保留重新取证 |
| #3B 数据源前提 | 未证明真实 REST 会缺字段。合成缺失时，原实现进入会话。现由[只读预检](../src/runtime/runners/lighter_queue/preflight.rs#L198)和[常规启动](../src/runtime/runners/lighter_queue/live.rs#L321)拒绝缺失、未知精度或超过未来偏差的时间。时钟检查换算为毫秒，仓位排序保留原精度。可见水位一旦混用单位，本次会话阻止开仓与证明复用，重读旧 REST 也不能解锁 | 本次已只读抽检字段与单位，持续覆盖关系仍须另验。预检只检查 REST，无法证明整条流一致。异常时保持停用，先以脱敏样本修正解析。禁止通过忽略水位恢复 |
| #4 损坏遥测 | [新增回归](../deploy/oasis/test_telemetry_store.py#L183)先复现两项失败。分别用年龄和容量触发 `prune --db`。每组 7 个文件，包含普通坏行、深处 Queue、无类型混坏行、全坏、残行和两种截断。已摄取且含类型记录和完整坏行的普通文件删除数每组 0 → 1，截短到完整行或零字节的误删数每组 2 → 0 | 游标必须等于当前文件长度。保留全坏、坏行混无类型、末行不完整、超长、属性变化及含 Queue 的文件。只清理停止写入的文件，最终检查与删除之间仍有并发窗口 |

#### 本轮实测

对照为第二轮 27 个文件的本地候选版，另注明的 `5bf6723e` 基准除外。测试套件相互覆盖，不累加。

| 维度 | 结果 |
|---|---|
| 复杂度 | 拆分使最大文件降至上限内。增加冷启动判断、单位冲突状态及清理候选的内容检查。没有减少总逻辑量 |
| 性能 | 4 文件各 2000 行，预热后 11 次中位数，只测 `_verified_for_prune`。普通 920000 B 为 12.981 → 13.117 ms，含坏行 920020 B 为 0.131 → 13.261 ms，坏行后含 Queue 920088 B 为 0.129 → 12.677 ms。旧实现遇坏行提前退出，新实现继续扫描。未测交易所延迟 |
| 可靠性 | 补入 4 项含对照的回归测试，第二轮代码仅通过 1/4。再用不完整快照和混合精度回查，补丁中间版两项失败。最终 Queue 默认及 `research-replay` 各 44/44，均含本机模拟发送 1 项。Q1a 重新移植到 `5bf6723e` 为 1/6，当前 6/6。Journal 11/11，关联模块 23/23，底层发送 3/3。`make test-python` 在 `deploy/oasis` 下 184/184，研究套件单独运行 |
| 维护成本 | 本轮 11 个代码和测试文件发生变化，含新增的 2 个 Rust 文件，净增 398 行。相对 `5bf6723e` 累计 29 个代码、测试和 CI 文件，净增 2119 行，含注释和空行，本文另计。未引入新依赖，维护工时未测 |

在 `after` 副本根目录执行 `make fmt-check check` 和 `make check-repo-hygiene`。已使用缓存的 Go 1.27.5。工作区 Clippy、Go vet、Ruff 和 Pyright 通过。工作区的链接检查只覆盖已跟踪的 49 份文档和 804 个链接。另在未放入 `node_modules` 的干净副本中纳入本文，50 份文档和 928 个链接通过。下方[复跑命令](#combined)应在放入前端依赖之前检查链接。

- `research-replay` 覆盖 27 个 Rust 测试目标。初跑唯一失败目标为 `aleph-tx --lib`。其中 230 项因沙箱禁止回环端口而报错，1 项因 Go 工具链版本不符而报错。允许本机模拟服务并使用缓存的 Go 1.27.5 后，该目标 2193 通过、6 忽略。按每个目标的最后一次结果统计，全工作区 2394 通过、7 忽略。
- 默认特性覆盖 26 个 Rust 测试目标。首跑 `src/runtime/app_harness.rs:532` 释放进程锁后立即重取失败 1 次。该文件无改动。原二进制单项 100/100，保持 4 个测试线程重跑 `aleph-tx --lib` 后 2106 通过、6 忽略。按每个目标的最后一次结果统计，工作区 2307 通过、7 忽略。原因未确定，两组全仓结果均含重跑。
- `make test-research` 642 通过、1 跳过。单独复跑确认跳过的是可选 DuckDB Parquet 用例。Go 竞态测试覆盖 8 个有测试的包。共享内存的 Loom 构建 5/5。当时未在本机运行 Linux 便携发布、Miri 和 `cargo deny`，后续 CI 已通过。
- 三批补丁从同一基准独立应用、反向撤回并还原原文件。再依序应用，核对全部 30 个路径与工作区内容一致。4 份并行脚本不在补丁中。回退演练只涉及干净副本中的代码和文档，未触及运行数据。

### 按业务风险排序

| 顺序 | 本地交付 | 尚待验收 |
|---|---|---|
| P0 | [Q1a](#q1)、[Q1b](#q1b)、[Q2b](#q2)、[Q2a](#q2a)已完成合成回归，见[本轮结果](#review-1213) | 先审阅新增 REST 调用与阻止重启条件。真实账户、交易所和生产文件不在离线测试范围内 |
| P0 | [META](#meta)复用既有多日休市规则，普通对账失败后暂停入场 | 规则属于本轮采用的保守默认值。接入前确认休市时段与数据源时间单位 |
| P1 | [R3](#r3)、[R1](#r1)、[R2](#r2)已通过合成历史、替换输入及展示测试 | 跨文件崩溃恢复、下层输入快照和无 arm 的对象数组仍有限制 |
| P1 | [T1](#t1)保护未识别文件，限制库存单元的会话归属 | 暂未接通 Queue 控制台和费用。需确定是否承诺监控和如何隔离历史 |
| P2 | [G1](#g1)完成接线核对。[D1a、D1b、D1d、D2a、D3](#d1)已有本地改动 | D3 已通过 Linux CI。保留 D1c、D2b、D4、D5 和 `feeder/shm/` 冻结边界 |

### 确认版本

1. 在仓库根目录查看当前提交、差异和本地交接板的锁。不要输出私有记录。
2. 已删除代码的历史行号对应基准提交。工作区链接优先定位当前实现，分支变动时按函数名核对。若已有同类修复，先复跑反例，跳过重复实现。
3. `5bf6723e` 在两次减仓修正后又加入会话初始成交过滤和价格变化指标衰减。保留这些行为。复核时 `scripts/` 下的 `lakehouse_grid.py`、`replay_maker_hedge_basis.py`、`research_shielded_maker_hedge.py` 和 `test_track01_track02_research.py` 已有本地修改，均排除在本次补丁之外。

```bash
git rev-parse HEAD
git status --short --branch --untracked-files=no
git diff --stat
git diff --cached --stat
git diff 5bf6723e --stat -- src/runtime/runners/lighter_queue src/exchanges/lighter scripts
```

### 建立离线对照

在没有凭据、实盘目录和数据湖挂载的开发环境中执行。使用已缓存的依赖。允许本机回环模拟服务，禁止访问交易所、W41 至 W43 封存数据和真实账户日志。不得下单、撤单、部署、重启或执行恢复操作。

这一节复现历史三批。请从仓库根目录启动 Bash，固定使用 `91a5d51b` 的版本，当前候选按[停机收敛](#a1-queue)单独复跑。`before` 仅移植 Q1a 的测试，去掉旧 trait 不支持的方法和本轮新测试模块。`after` 包含完整候选补丁。两份生产代码差异已超出 Q1a，历史单项数据另见[第一轮](#q1-results)。

```bash
set -euo pipefail
base=$(git rev-parse 5bf6723e)
q=src/runtime/runners/lighter_queue
lab=$(mktemp -d)
export CARGO_NET_OFFLINE=true CARGO_PROFILE_TEST_DEBUG=0 GOPROXY=off GOTOOLCHAIN=local
for version in before after; do
  mkdir "$lab/$version"
  git archive --format=tar "$base" | tar -xf - -C "$lab/$version"
done
git archive 91a5d51b | tar -xf - -C "$lab/after"
cp "$lab/after/$q/tests_live.rs" "$lab/before/$q/"
python3 -I -B -S - "$lab/after/$q/tests.rs" "$lab/before/$q/tests.rs" <<'PY'
from pathlib import Path
import sys
src, dst = map(Path, sys.argv[1:])
text = src.read_text().split('#[path = "tests_recovery.rs"]')[0]
start = text.index("    async fn final_active_orders_count(")
end = text.index("    async fn active_orders_count(", start)
text = text[:start] + text[end:]
start = text.index("    fn confirms_flat_position(")
end = text.index("    async fn position_and_equity(", start)
dst.write_text(text[:start] + text[end:])
PY
files=(
  .github/workflows/ci.yml
  deploy/oasis/telemetry_store.py
  deploy/oasis/test_telemetry_store.py
  scripts/dead_hypothesis_gate.py
  scripts/quant_research_runner.py
  scripts/quant_tearsheet.py
  scripts/research_track02_arcus_rh_zero_fee_basis.py
  scripts/research_track03_core4_hold_ablation.py
  scripts/research_track03_full_universe_speedbump_mm.py
  scripts/research_track03_multivenue_turnover.py
  scripts/research_track03_patient_profit_frontier.py
  scripts/test_dead_hypothesis_gate.py
  scripts/test_quant_research_runner.py
  scripts/test_track03_sim_kernel.py
  scripts/track03_sim_kernel.py
  src/exchanges/lighter/trading/pre_send.rs
  src/exchanges/lighter/ws_session.rs
  $q/live.rs
  $q/live_ops.rs
  $q/live_reconcile.rs
  $q/oms_eval.rs
  $q/preflight.rs
  $q/tests.rs
  $q/tests_live.rs
  $q/tests_oms_regressions.rs
  $q/tests_recovery.rs
  $q/tests_venue.rs
  $q/venue.rs
  $q/venue_live.rs
)
for f in "${files[@]}"; do test -f "$lab/after/$f"; done
printf 'Ready %s\n' "$lab"
```

使用独立目标目录，防止切换副本时复用另一份测试二进制。将 Go 1.27.5 或兼容版本放到 `PATH` 前部。以下命令只在无凭据的离线环境运行。Python、Go 和 Rust 仅需本机已缓存的依赖。

## 2. 先验证执行与恢复

<a id="q1"></a>

### Q1a 禁止用早先的零值证明最终停机

基准 `5bf6723e` 的 [perform_clean_shutdown](../src/runtime/runners/lighter_queue/live_ops.rs#L313) 中，457 至 466 行和 486 至 502 行先取得挂单数、仓位。604、617 行仅在末次读取成功时覆盖旧值。若两项旧值都是零，625 行就可能接受过期结果。以下旧行号均对应基准。

还有一个更早的副作用。613 行把 `open_orders == 0` 传给 [resolve_tracked_cois_at_shutdown](../src/runtime/runners/lighter_queue/live_reconcile.rs#L300)。超过等待期的订单若返回 `NotFoundOnVenue`，旧零值可能使它被记为本地取消。只在写入 `CleanShutdown` 前加一道检查，无法修复这条路径。

工作区[修复后的最终验证](../src/runtime/runners/lighter_queue/live_ops.rs#L496)只在本轮挂单查询返回 `Ok(0)` 时把市场视为已排空。仓位查询失败时拒绝成功，缺失值在未验证原因中标为 `unavailable`。保留逐单真实回执的处理。最终挂单已确认清零、仓位未知时，单笔订单可以满足本地取消条件，整个会话仍拒绝通过。

1. 复用 [MockVenueApi](../src/runtime/runners/lighter_queue/tests.rs#L206)、[ManualClock 和关闭测试](../src/runtime/runners/lighter_queue/tests_live.rs#L4)。让两类查询能按调用顺序返回成功或失败。先前查询成功，故障只发生在最终验证阶段。
2. 从进入停机时开始计数。最小反例中，挂单查询依次返回 `Ok(0)`、`Err`，两次仓位查询均返回零。再单独交换失败的查询类型。使用已写入 `SessionStart` 的临时日志，开启临时遥测输出。检查返回值、会话摘要、订单终态及 [check_clean_restart](../crates/aleph-exec/src/journal/mod.rs#L172)。失败路径从遥测文件读取摘要，函数返回的是错误。若未复现，先查模拟调用顺序。
3. 把排空期间的进度和最终证明分开。末次挂单查询失败时，不得向逐单对账传递“已排空”。末次仓位缺失、非有限或超过容差时，不得通过。
4. 保留已有撤单范围、减仓次数、容差、成交回补和未决日志检查。失败时返回错误，日志可写时记录 `ShutdownUnverified`。日志不可写时保留未关闭会话，不能补写成功标志。
5. 在 [live.rs](../src/runtime/runners/lighter_queue/live.rs#L560) 验证摘要与日志一致。检查本函数只用于主循环退出后的停机流程。独立的 [单次平仓](../src/runtime/runners/lighter_queue/live_ops.rs#L603) 使用 `?`，没有相同的末次回退。

| 合成用例 | 必须观察到的结果 |
|---|---|
| 双零、无未决意图 | 仅一次 `CleanShutdown`，允许正常重启 |
| 最终挂单查询失败、最终仓位查询失败、两项同时失败 | 分成三个用例。均不写 `CleanShutdown`，重启检查拒绝 |
| 有挂单、仓位超容差、仓位非有限、日志仍未决 | 分别拒绝成功，保留对应证据 |
| 排空时零挂单，第一次逐单查询仍未终结，越过 4 秒后返回未找到，末次挂单查询失败 | 不得凭旧零值写 `IntentCancelledLocally`。没有其他终态证据时，该订单仍未决 |
| 挂单已确认清零，丢失撤单回执且超过等待期，仓位查询失败 | 允许有证据的本地取消，但禁止干净停机和正常重启 |
| Q1b，撤单途中迟到成交，最终仓位变化 | 成交只记一次，旧仓位不能覆盖新事实 |
| Q2b，未验证日志写入也失败 | 返回错误，重启检查仍拒绝 |

在同一 Bash 会话中运行。先核对 `before` 6 项中有 5 项断言失败。编译错误和零命中都不算复现。再核对 `after` 的同名 6 项和 Queue 全套。后续命令从 `after` 副本根目录执行。

```bash
filter=runtime::runners::lighter_queue::tests::live_tests::shutdown_
(
  cd "$lab/before"
  export CARGO_TARGET_DIR="$lab/target-before"
  rc=0
  cargo test --offline --locked -p aleph-tx --lib "$filter" -- --test-threads=1 || rc=$?
  test "$rc" = 101
)
cd "$lab/after"
export CARGO_TARGET_DIR="$lab/target-after"
cargo test --offline --locked -p aleph-tx --lib "$filter"
cargo test --offline --locked -p aleph-tx --lib runtime::runners::lighter_queue::
cargo test --offline --locked -p aleph-tx --features research-replay --lib runtime::runners::lighter_queue::
cargo test --offline --locked -p aleph-exec --lib journal::
```

**影响与回滚。** 失联时可能增加人工对账。单独使用 Q1a 时正常路径不增加网络调用。若正常双零也被拒绝、撤单范围扩大或对账证据丢失，停止合入。仅撤销本项实现，保留反例及全部日志。旧版仍有此风险，不能靠切回旧版证明可以重启。

<a id="q1b"></a>

### Q1b 核对最终快照与迟到成交

基准的挂单计数可来自 WS 缓存，[缓冲读取](../src/exchanges/lighter/ws_session_submit.rs#L16)又会把成交留到下一轮。最终计数和仓位查询间存在时间差。基准加 Q1a 后，四个[迟到事件测试](../src/runtime/runners/lighter_queue/tests_recovery.rs#L31)仍失败。

- 保留排空时的 WS 快速查询。[最后挂单确认](../src/runtime/runners/lighter_queue/venue_live.rs#L443)使用受 WAF 限制的 REST。未实现权威查询的适配器默认拒绝通过。原公开账户预检签名与字段保留，内部另带仓位证据。逐单查询后消费排队成交。只有最终挂单为零且没有新冲突时，才允许将超过 4 秒且未找到的意图标为本地结束。
- 末次读仓后再次消费私有事件，出现新成交、挂单、断流、未就绪或相反仓位即拒绝通过。单次平仓也检查最后读数和私有流。两次网络读取仍无交易所原子快照保证，最终检查之后的新事件不在证明范围内。
- 已测挂单查询期间成交、最后读仓期间成交、断流及同批重连、新挂单、冲突仓位、单次平仓迟到成交。逐单查询期间的所有事件组合未穷举。若误停或重复记账，退回本项的查询与排空改动，保留 Q1a 和所有冲突日志，暂停自动恢复。

<a id="q2"></a>

### Q2b 异常退出和日志写入失败

基准在 `SessionStart` 后可能经 `?` 直接退出，在 `live_ops.rs` 和 `live.rs` 中分别有 13、6 处忽略订单日志结果，另有 3 处忽略停机未验证记录。[新循环](../src/runtime/runners/lighter_queue/live.rs#L400)保留原始错误，统一执行一次关停。关闭失败时同时返回两个原因。关闭独立验证通过时，日志可以干净，调用仍返回失败，摘要标明 `exit_reason=loop_error`。二者应分别检查。

1. 在合成订单已进入日志后破坏临时共享额度文件的头部。基准模拟全撤 0 次，修复后 1 次。再使末次挂单查询失败，检查原始错误仍在、重启被拒。预检拒绝时全撤 0 次，运行中触发停止信号时 1 次。
2. [会话日志](../src/runtime/runners/lighter_queue/live.rs#L58)保存首次写失败的状态，发送前写失败拒绝该次发送，成交或回执写失败停止新开仓并继续清理。[订单终态](../src/runtime/runners/lighter_queue/live_reconcile.rs#L56)统一合并累计成交量，保留撤单回执里的订单号。
3. 只在另一份临时源码中，在 [append](../crates/aleph-exec/src/journal/mod.rs#L321) 的 `write_all` 前或写完后 `sync_all` 前按事件类型返回 I/O 错误。分别命中 PendingCreate、Accepted202、Terminal、CleanShutdown、ShutdownUnverified。10/10 均返回错误、全撤一次、拒绝正常重启。PendingCreate 失败时零发送，Accepted202 失败时仅一笔。验证未关闭记录写失败时仍返回该错误。注入器未带入工作区。
4. 这组试验未模拟断电、部分扇区写或所有后续写入同时失败。临时测试复用生产 panic 捕获及补偿代码，合成订单后触发 panic，模拟全撤 1 次且重启检查拒绝。另跑通用守卫测试。回滚时一起撤回主循环出口和会话日志封装，保留已写日志、Q1 终态检查和回归。异常会话仍需独立对账。

<a id="q2a"></a>

### Q2a 核对减仓证明

`770e440b` 的 Queue 在没有订单跟踪器时，也没有向底层传入仓位证明。[减仓检查](../src/exchanges/lighter/trading.rs#L2008) 会拒绝这种请求。`d9208516` 已为被动减仓和立即成交否则取消的减仓单传递仓位，新增了[发送前的模拟测试](../src/exchanges/lighter/trading/pre_send.rs#L495)。跳过重复接线。

`81b60aea` 加入方向和数量检查，以及[提交前拒单退避](../src/runtime/runners/lighter_queue/oms.rs#L762)。本轮保留这些检查并复用 `PositionEvidence`、账户解析、交易时间水位和已有对账间隔。仓位从请求发起时起算年龄。重复读取旧帧不会续期，断流、乱序、缺少成交时间或新成交未被仓位覆盖时需重新取证。无水位时的应急 REST 读取仍可接受缺失时间。常规 WS 会话启动必须通过时间检查。迟到旧帧和精度冲突的处置见[第三轮复验](#review-1213)。

- [同向未决订单](../src/runtime/runners/lighter_queue/oms_eval.rs#L417)保留减仓数量。撤单失败的合成闭环中，买卖两方向各自多发的 IOC 从 1 到 0，日志未决从 2 到 1，原挂单仍为 1。0.04 部分成交 0.01 后，终结后可减 0.03。
- [停机](../src/runtime/runners/lighter_queue/live_ops.rs#L313)和[单次平仓](../src/runtime/runners/lighter_queue/live_ops.rs#L603)在首笔实质减仓前确认权威挂单数。两条路径在不确定且没有终态回执时均从 3 次 IOC 降到 1 次。单次平仓未排空时从 1 到 0。明确拒绝仍保留有界重试。`flat_verified` 不清除历史日志或解除恢复要求。
- 在[真实适配器与模拟接收端](../src/runtime/runners/lighter_queue/tests_venue.rs#L176)之间复用底层检查。多空方向各两种减仓共 4 笔到达本机，12 笔无效证明在签名前拒绝，另 1 笔等待 nonce 期间过期，未调用写入回调、未发送。未证明多进程可共享同一份仓位。

```bash
cargo test --offline --locked -p aleph-tx --lib unverified_reduce_only_rejects_pre_nonce_and_pre_sign_without_http_requests
cargo test --offline --locked -p aleph-tx --lib ws_preferred_with_pos_enforces_reduce_only_proof_without_tracker
```

两个测试各须命中一个用例。另跑 Q1 的 Queue 测试，覆盖适配器取证过程。若无法证明有效请求可达，保留拒绝机制，仅撤回本次实验的改动，不放宽底层校验。

单次证明不足时会增加拒单或延后平仓。若错误拦截有效退出，停止使用该路线，分别回退 OMS 互斥、适配器取证或单次平仓重试改动。保留底层减仓限制、已记录回执与用户授权检查。

<a id="meta"></a>

### META 上线前核验

- 本轮采用已有[美股多日休市规则](../src/strategy/rwa_calendar.rs#L281)，限定 Robinhood 上的 META 及其既有符号别名。至少 36 小时的休市前两小时及休市期间阻止启动，在运行会话中触发关停。分钟级检查，普通隔夜不触发。已测周末、节假日、半日市、无效时间和作用域。日历表仅覆盖既有年份，不能推导永久有效。
- 周期 REST 对账失败或返回非有限仓位、缺失或非有限权益后暂停入场，保留减仓、估算权益止损、WAF 熔断和原调度间隔。连续两次失败时无活动入场单，成功后连续失败计数从 2 归零并恢复，累计计数仍为 2。按现有账户解析，缺失总权益时仍可用抵押额，未改变其业务口径。
- 这两项属于上线前约束。若误停或仍凭失效证据入场，暂停上线，按规则分别撤回日历接线或对账拦截，保留日损与熔断。

<a id="g1"></a>

### G1 查明每条路线真正使用的保护

[SharedAccountCoordinator](../src/runtime/account_guard.rs#L227) 和 [strip_own_resting_orders](../src/runtime/own_order_book.rs#L224) 在基准中有实现和测试。检索 Rust 引用只找到各自模块、测试和 [公开导出](../src/runtime/mod.rs)。Queue 另有[共享请求额度](../src/runtime/runners/lighter_queue/live.rs#L84)及[启动保证金检查](../src/runtime/runners/lighter_queue/preflight.rs#L149)。不能把这些检查计为运行中的跨进程保证金协调。

```bash
rg -n 'account_guard|SharedAccountCoordinator|try_reserve_margin_entry|own_order_book|strip_own_resting_orders' src crates tests
cargo test --offline --locked -p aleph-tx --lib runtime::account_guard::
cargo test --offline --locked -p aleph-tx --lib runtime::own_order_book::
```

逐条静态核对创建、预留、更新、释放与恢复路径。下表反映源码和示例配置，不能说明部署采用了哪份配置。六条路线均未接入上述共享保证金协调器与自身盘口扣除函数。两者各 4 项模块测试通过，继续保留公开接口。

| 路线 | 已接入 | 条件和恢复边界 |
|---|---|---|
| [Inventory](../src/bin/lighter_inventory_mm/session.rs) | 域与账户锁、活动日志、日损 | 对冲时另锁 HL，空仓且无挂单才归档。多配置隔离检查有单独入口 |
| [Queue](../src/runtime/runners/lighter_queue/live.rs#L605) | 域、账户、市场锁，重启检查、启动保证金、日损 | 锁与 Inventory 的覆盖范围不同。`shared_quota_dir` 可选，META 示例启用。地址排除名单仅非空时生效，META 示例未配置 |
| [Arcus XYZ](../src/runtime/runners/arcus_xyz/live.rs) | 双账户锁、重启检查、持久日损和停机状态 | 仅配置 `ledger_path` 时共享请求额度 |
| [Arcus RH](../src/runtime/runners/arcus_rh/live.rs) | 日志与日损锁、双腿预算和重启检查 | RH 请求额度共享可选。未决保留，确认终态后释放 |
| [Entropy Lighter](../src/runtime/runners/entropy_lighter/live.rs) 含 TradeXYZ | 会话锁、日损、重启检查，受控运行要求 Lighter 共享请求额度 | [组合总敞口账本](../src/runtime/runners/entropy_lighter/portfolio_slot.rs)需路径和上限同时配置。双边空仓才重置，开仓前预留，按已成交及在途同步，干净停机才做关闭同步 |
| [Arcus Lighter](../src/runtime/runners/arcus_lighter/live.rs) | 同样要求受控运行的 Lighter 共享额度，保留会话日志与日损 | 组合总敞口同样按配置启用。最终是否干净停机判定前按引擎持仓同步，不能视为无条件释放 |

后续只有确需共享账户时才做双进程争用、过期净值、崩溃残留和自动减仓模拟，记录锁等待与发送前延迟。自身盘口扣除另做回放，区分已挂、待撤、未确认和终结。无法可靠归属时保留现状。接线失败按路线撤回，保留账本及已有风险限制。

## 3. 验证已经复现的数据缺口

<a id="t1"></a>

### T1 跟踪一笔 Queue 成交直到控制台

[Queue 写入端](../src/runtime/runners/lighter_queue/live_reconcile.rs#L5)使用 `event`，而 [SQLite 摄取器](../deploy/oasis/telemetry_store.py#L436)消费 `type`。基准能把不认识的记录读到文件末尾，还会创建缺少交易所标识的会话，抢占库存单元的最新会话。[重跑合成实验](#probe-t)时核对以下结果。

| 输入 | 修改前的首次读取、会话/订单/成交、到达末尾 | 修改后 |
|---|---|---|
| 合成 Queue 成交、价格变化及摘要 | 3，1/0/0，是 | 0，0/0/0，否 |
| 真实 Rust 写入函数和合成场所，部分成交 2 笔、价格变化 2 条、摘要 1 条 | 5，1/0/0，是 | 0，0/0/0，否 |
| 标准会话、部分成交、停止记录 | 3，1/1/1，是 | 相同，停止时间仍为 2100 ms |

三组重复导入均新增 0 条。**保护文件不等于成交已展示。** 新文件或混合文件遇到第一个 Queue 事件时停在该行开头并警告。同文件后续行也暂缓，其他文件照常摄取。按原先只追加契约，相同 inode、同游标的文件不会反复读，100 次追加复查未重读被拦批次。旧库游标和历史日志均不重置。

1. [启动探测](../deploy/oasis/telemetry_store.py#L470)从首个已索引记录取约 4 KiB，并检查末记录。首条超预算仍受原单条上限约束。命中后在当前连接隔离会话和清理资格。保留旧版未标交易所的库存兼容，排除明确属于其他单元的会话。仅有 Queue 记录时不会自动生成库存服务未启动告警。
2. 探测范围外的深混合文件仍可能误归属，旧会话也可能按 SQLite 期限过期。使用 `--db` 的[删除前复核](../deploy/oasis/telemetry_store.py#L1509)只对即将删除且游标覆盖的候选逐行检查，发现 Queue、文件截短或文件属性改变时保留。含坏行时，仅在该行完整、另有非空字符串 `type`、游标等于文件长度且通过其余检查时允许清理。详见[第三轮复验](#review-1213)。年龄和容量两条路径各用独立进程连跑两次，普通过期文件正常移除，三类 Queue 源文件及游标均保留。`--allow-uningested` 显式绕过校验的行为未改。最终属性检查到删除之间仍有并发窗口，只对停止写入的文件清理。
3. 5000 组排序、年龄、容量与活跃期差分使用固定种子 20261212，原有选择顺序一致。4 文件共 920,000 B，预热 1 次，9 次中位数。非候选 0.077 → 0.090 ms，按年龄 0.218 → 16.899 ms，按容量 0.284 → 17.265 ms。920,120 B 深混合样本误删 4 → 0，耗时 0.273 → 8.637 ms。原文件有保留增长风险。回滚前暂停涉及 Queue 的清理，恢复原摄取分派、过滤和保留规则，保留文件、数据库和游标。
4. 是否承诺进入控制台留待单独决策。本轮保留现有控制台。若接入，优先复用 [TelemetrySink](../src/telemetry_sink.rs#L238) 的会话头、队列和丢弃计数，独立持久化订单恢复日志。验证跨会话、部分成交、无订单号、重复投递、未知费用、队列满和未验证停机，再测写入 p50/p95 与排空。现有费用缺值转零、剩余量缺失和[写入错误未上报](../src/runtime/runners/lighter_queue/live.rs#L106)仍未解决。

<a id="r1"></a>

### R1 让研究报告绑定实际解析的输入

基准的[研究入口](../scripts/quant_research_runner.py#L560)先解析主输入，随后两次按路径计算摘要。[复现实验](#probe-r) 用六窗口输入 A 和零窗口输入 B 做确定性替换。

| 基准替换时点 | 主输入读打开次数 | 报告窗口数 | 报告摘要 | 清单顶层摘要 | 清单输入附件摘要 |
|---|---:|---:|---|---|---|
| 不替换 | 3 | 6 | A | A | A |
| 打开 `breaker_report.json` 写入时 | 3 | 6 | B | B | B |
| 打开 `tearsheet.json` 写入时 | 3 | 6 | A | A | B |

**三个摘要相等仍可能全部指错文件。** 使用独立计算的 A 原始字节摘要作为预期值。

保留路径隔离和失败策略预检的执行顺序，按[已有模式](../scripts/track_fee_evidence.py#L135)对原始字节计算摘要、严格 UTF-8 解码并解析。修复后三组输入均只打开 1 次，6 窗口、摘要 AAA。替换实际发生。中文、CRLF、空文件、非法编码和畸形 JSON 已覆盖。1,014,690 B 合成输入，开启 `tracemalloc` 的 7 轮中位数为 14.290 → 16.009 ms，峰值 2,055,071 → 2,055,229 B。读取次数下降，没有观察到加速。

[闭环入口](../scripts/quant_research_runner.py#L873)曾在模拟子进程中出现预检 A、执行 B、清单 C。现在执行经检查的套件快照，依照 [Rust 路径优先级](../src/strategy/basis_replay.rs#L4474)先查当前工作目录，再查原清单父目录。分别记录原始与实际执行配置的摘要。预检保留两处路径检查。未冻结下层数据和二进制，单次读取不能防止原地并发写。若路径、编码或回放结果不兼容，分别撤回快照或读取改动，隔离摘要异常的报告，不改写历史。

<a id="r2"></a>

### R2 区分研究准入和统计诊断

基准将 `recommended_status` 改成准入状态，仍保留统计原因。合成六窗口数据缺少首个窗口的 `terminal_drain_verified` 时，准入为 `INCOMPLETE_EVIDENCE`，统计为 `ADMISSION_READY`。旧门槛已正确拒绝入选。

[研究入口](../scripts/quant_research_runner.py#L717)将统计结论和原因存入 `statistical_verdict`，`recommended_status`、`verdict_reasons` 和 `kill_reason` 只解释准入。独立[统计报告](../scripts/quant_tearsheet.py#L1184)仍可单独使用。完整证据、缺终态、缺结算、未执行攻击及容量违规五组均核对 JSON、HTML、CLI 格式器和 [控制台解析与判定函数](../dashboard/src/research.ts#L210)。原文报告和清单按证据摘要只计一次，同输入不同证据仍计两次，跨赛道分组独立。

未改前端，未运行浏览器端到端。基准和修复版都存在未指定 arm 的裸对象数组缺少原文字节、可能重复计数的问题，建议按独立原文导入。回滚仅恢复字段映射和展示，保留既有门槛与历史报告。

<a id="r3"></a>

### R3 明确失败策略的重开规则

[合并历史](../scripts/dead_hypothesis_gate.py#L219)继续使用原有 8 种禁用状态和 7 种许可状态。只有进入许可状态且有非空重开理由时，才能解除家族禁用。覆盖不足、缺证据、容量拒绝属于单次结果，未禁用家族可以继续补证。内置与自定义家族共 99 组历史组合，基准 93 组误放、1 组丢失原理由、5 组正确，修复后 99 组符合预期。合成历史直接写入临时文件，不代表正常入口会产生这些记录。

[发布路径](../scripts/quant_research_runner.py#L528)同时预检读取库与写入库。先在输出目录内临时渲染，持写入库锁复查、追加并刷新缓冲后再逐个替换，清单最后发布。不同库拒绝时不留下新候选。注入末次替换失败时，旧成功目录逐字节恢复，重试成功。

文件系统需支持同目录硬链接备份。追加历史不回退，可能留下没有对应已发布报告的记录。强杀、断电和多个写入者使用不同锁时不保证跨文件原子性。每次使用独立输出目录，按清单核对文件摘要。若误拦或恢复失败，分别回退状态合并或发布逻辑，保留追加记录和旧报告，隔离受影响的输出。

<a id="d1"></a>

## 4. 按证据删除与复用

D1a、D1b、D1d、D2a 已做。D3 是待 Linux 验收的本地候选。D1c、D2b、D4、D5 暂缓，`feeder/shm/` 未改。以下历史行号指向基准，已删除的实现请按函数名对照基准版本。

- D1a 保留唯一有效的停止事件分支。重复、迟到、缺会话及重导入回归通过。D1b 的 18 组费用和敞口结果一致。D1d 移除未使用参数，保留会话编号递增与重启检查。
- D2a 从四份函数改为 [一份实现](../scripts/track03_sim_kernel.py#L16)，迁移 13 个调用点。1378 组数值或异常结果一致。
- D3 每个 Go 产物的构建命令从两次到一次，7 个示例检查、默认特性测试和 RPATH 检查均保留。macOS 上用本机缓存工具链交叉编译 Linux amd64，两轮各自产物哈希一致。第二轮约 94 + 85 ms，未测整条 CI。

| 编号与位置 | 删除范围和影响 | 验收与回滚 |
|---|---|---|
| D1a [停机入库](../deploy/oasis/telemetry_store.py#L732) | 661 至 666 行已处理 `stopped` 并返回。只删 704 至 705 行不可达分支 | 比较重复、迟到、缺会话、重导入时的 `last_ms`、`stopped_ms` 和游标。差异非零则恢复后一个分支 |
| D1b [入场费中间值](../scripts/research_track02_arcus_rh_zero_fee_basis.py#L1061) | `mk_ent_fee_total` 无读取。真实费用在 957 至 964、1133、1141 行分别处理 | 比较全成交、部分成交、未对冲腿的费用与未平仓金额。差异非零恢复赋值 |
| D1c [外汇中间值](../scripts/research_track02_arcus_rh_zero_fee_basis.py#L2303) | `res_fx` 无读取，但 `float(...)` 会拒绝某些非法值。暂缓直接删除 | 对照零成本、3 基点直接模拟和派生结果。缺失与非法输入行为必须保持。若删除改变异常则保留原行 |
| D1d [停机参数](../src/runtime/runners/lighter_queue/live_ops.rs#L313) | 基准的 `perform_clean_shutdown` 接收后丢弃 `session_epoch`。移除该形参及调用实参，保留 `SessionStart` 和日志中的会话编号 | 核对会话编号与重启判定。恢复函数签名及调用即可回滚 |
| D2a Track 03 加权计算 | [core4](../scripts/research_track03_core4_hold_ablation.py#L1506)、[全市场](../scripts/research_track03_full_universe_speedbump_mm.py#L1892)、[多场所](../scripts/research_track03_multivenue_turnover.py#L1638)、[收益边界](../scripts/research_track03_patient_profit_frontier.py#L446) 各有一份相同的 `_agg_mk`。四份各 10 行，共 13 个调用点 | 向已有公共模块迁移一份。显式传入分组。核对缺值、零和负权重、舍入六位、求和顺序及撤单在途样本。按脚本恢复原调用与函数 |
| D2b 回放延迟转换 | [recorded](../src/strategy/inventory_neutral_mm/replay/recorded.rs#L428) 和 [maker_first](../src/strategy/relative_value/paper/maker_first.rs#L711) 的 `to_model` 各 26 行，逐字节相同。优先复用 [replay_queue_depth](../src/strategy/replay_queue_depth.rs#L483) | 保留公开类型、序列化、默认值和 2000 ms 上限。比较恒定延迟、插值、乱序、空样本、越界和回放成交。失败只撤回转换委托 |
| D3 [CI 构建](../.github/workflows/ci.yml#L52) | [便携构建](../Makefile#L148) 已依赖 `build-feeder`。可删除末尾独立构建。保留第 46 行默认特性的 Rust 测试 | 在干净 Linux 副本确认两个 Go 可执行文件、RPATH 和离线示例仍通过。失败恢复两行工作流 |
| D4 [V1 私有事件环](../feeder/main.go#L59) | 开启时建立映射，私有生产链路只接 V2。[旧构造参数](../feeder/exchanges/lighter.go#L29) 与 [Rust 导出](../crates/aleph-shm/src/lib.rs#L23) 仍属兼容接口 | 先核查仓外开关、读取进程、Go 与 Rust 下游。未知则保留。确认可退役后保留旧文件清理及混合测试中的 V2 断言。ABI、断流、覆盖和重启回归失败则恢复原接口与默认关闭开关 |
| D5 [Python 包装层](../alephtx_research/pipeline.py) | 仓内仅见测试和文档引用。核对外部脚本及 Notebook 后，再决定是否停止转发 | 复测导入、参数、异常与结果结构。外部依赖未知时保留。回滚时恢复原导出名与签名 |

其余相似实现先保留。两个 `_campaign_parquet_files` 的函数体相同，合并前比较路径过滤与样本隔离。`_tick_from` 位于并行修改中的研究脚本，等改动稳定后再比较。`cleanup_orphan_tmp_locked` 涉及文件删除及锁所有权，不能只凭函数文本相同合并。

D3 的五次成功构建来自 [0354f3a2](https://github.com/AlephTX/aleph-tx/actions/runs/48941096138)、[460fa2a7](https://github.com/AlephTX/aleph-tx/actions/runs/48946720461)、[195cfcc9](https://github.com/AlephTX/aleph-tx/actions/runs/48961762569)、[455505d0](https://github.com/AlephTX/aleph-tx/actions/runs/48965144787) 和 [770e440b](https://github.com/AlephTX/aleph-tx/actions/runs/48978515537)。按第二对 `Building Go feeder` 与 `Feeder binary ready` 日志时间戳计算，分别约 153、198、153、134、188 毫秒。中位数 153 毫秒，不代表删除后整条 CI 的实测节省。

## 5. 记录验收与停止条件

### 保留业务行为

- 遵循[研究契约](INDEPENDENT_STRATEGY_RESEARCH.md)和[十小时协议](TEN_HOUR_RESEARCH.md)。三条业务线独立记账。Track 01 看净收益与回撤，Track 02 看双腿现金流及残余风险，Track 03 看成本和已确认资格的成交量。未确认奖励不得计入现金。
- 保留行情时间与可决策时间的区分、连续窗口状态、终点排空及一次性封存评测。保留 [Legacy OMS 对照模型](../src/strategy/arcus_rh_turnover/legacy_maker_oms.rs)、新旧回放的[共享调度器](../src/strategy/basis_replay_portfolio.rs)和[失败研究档案](archive/README.md)。
- 保留按路线预检、独立风险预留、发送前持久化、单独授权、只读观察和紧急停止。`make trade MODE=check` 只验证库存做市路线。操作边界参见 [AGENTS.md](../AGENTS.md) 和[交易手册](LIVE_TRADING.md)。

<a id="combined"></a>

### 第二轮集成结果与复跑（历史对照）

从 `5bf6723e` 建立临时副本，使用合成数据、临时主目录与独立编译目录。Rust 1.100.0，macOS arm64，Python 3.12.4。下表的独立故障注入及对照试验与常规测试存在覆盖重叠，不能相加得到测试总量。

| 维度 | 实测与解释 |
|---|---|
| 复杂度 | 4 处订单终态合并逻辑统一为 1 处，4 份加权计算统一为 1 份，2 段按年龄或容量删除的循环合为 1 段。新增仓位来源与水位、对账失败计数、历史文件保护，状态复杂度有增加 |
| 性能 | 停机最后一次挂单计数由 WS 优先改为 REST，超出容差的仓位首次减仓前多一次权威计数，必要时重新取证。原有排空与退出尝试上限仍为 10 和 3。研究读取 3 → 1 次，耗时小幅增加。符合清理条件的文件增加全量扫描。见 [R1](#r1) 和 [T1](#t1) |
| 可靠性 | 用第二轮测试重新移植 Q1a 后，基准 1/6，集成版 6/6。第二轮关停、对账和休市最初 7 项全部复现，减仓另复现 5 项。集成版 Queue 默认和 `research-replay` 各 38/38，均含 37 项普通测试和 1 项仅监听本机的模拟发送检查。日志 11/11，账户解析、协调器、盘口、日历和 panic 守卫 共 23/23。另两项底层签名前检查各 1/1 |
| 可靠性（Python） | 研究 6 项新增回归从 0/6 到 6/6。Python 研究及兼容套件 91/91，遥测与基差 78/78。格式、Clippy、Ruff 和 Pyright 通过。未运行完整 Linux 工作流、浏览器端到端或线上交易 |
| 维护成本 | 含第一轮，共 27 个代码、测试和 CI 文件，含注释空行净增 1721 行。按差异用途分，Queue 实现约 +337，研究 +46，摄取 +72，其他清理 −31，测试和测试辅助约 +1297。未引入新依赖。净增可见，长期维护工时未测 |

按文件计数时，将 `venue_live.rs` 的测试模块拆出，`pre_send.rs` 只改测试可见性，`live.rs` 的测试导出计入实现。旧单项对照仍保留在下方。回退要按行为分离，特别是 `live_ops.rs` 和 `telemetry_store.py` 含多个任务，不能用整文件覆盖后续工作。

```bash
make fmt-check check
make check-repo-hygiene
python3 -S scripts/check_md_links.py
make test-python test-research test-go
cargo test --offline --workspace --locked --features research-replay --lib --bins --tests --no-fail-fast -- --test-threads=4
cargo test --offline --workspace --locked --tests --no-fail-fast -- --test-threads=4
RUSTFLAGS="--cfg loom" cargo test --offline --locked --release -p aleph-shm
cargo test --offline --locked -p aleph-tx --lib -- runtime::account_guard:: runtime::own_order_book:: runtime::panic_guard:: rwa_calendar:: exchanges::lighter::account:: --test-threads=1
python3 -B -S -m unittest \
  scripts.test_quant_research_runner scripts.test_quant_tearsheet scripts.test_dead_hypothesis_gate \
  scripts.test_quant_breaker_suite scripts.test_research_track02_arcus_rh_zero_fee_basis scripts.test_track03_sim_kernel scripts.test_research_track03_core4_hold_ablation \
  scripts.test_research_track03_full_universe_speedbump_mm scripts.test_research_track03_multivenue_turnover scripts.test_research_track03_patient_profit_frontier scripts.test_alephtx_research_pkg
(cd deploy/oasis && python3 -B -S -m unittest test_telemetry_store test_basis_fill_integrity test_basis_telemetry)
ruff check --no-cache
pyright
```

按改动范围选用下列命令。Rust、Go 依赖需提前缓存。前端测试需本地已安装依赖。所有构建都在离线副本进行。

```bash
cargo test --offline --locked -p aleph-tx --features research-replay --lib intp_order_latency
cargo test --offline --locked -p aleph-shm -p aleph-abi
(cd feeder && GOPROXY=off GOTOOLCHAIN=local go test -race ./...)
(cd dashboard && npm --offline test -- research.test.ts)
```

D3 单独使用有已缓存工具链的 Linux x86-64 环境。以下步骤不启动交易会话。

```bash
export CARGO_NET_OFFLINE=true GOPROXY=off GOTOOLCHAIN=local
make build-release-portable
test -x feeder/feeder-app
test -x feeder/perp-capture
readelf -d target/release/cross_venue | grep -F '$ORIGIN/../lib'
LD_LIBRARY_PATH="$PWD/src/native" make check-example-profiles
```

<a id="q1-results"></a>

### 第一轮 Q1a 单项实测

基准 `5bf6723e`，macOS arm64，Rust 1.100.0，`CARGO_PROFILE_TEST_DEBUG=0`。两份源代码都含相同的 6 个回归测试，Queue 目录仅 `live_ops.rs` 有差异。独立目标目录冷编译。使用临时主目录、临时文件夹、合成账户和手动时钟。未连接交易所。

| 验证范围 | 修改前 | 修改后 |
|---|---|---|
| 原有 Queue 测试，默认特性 | 12/12 通过 | 12/12 通过 |
| 新增 [6 项回归](../src/runtime/runners/lighter_queue/tests_live.rs#L88)，共 11 个场景 | 1/6 通过 | 6/6 通过 |
| 合并 Queue 测试，默认特性 | 13/18 通过，退出码 101 | 18/18 通过，退出码 0 |
| Queue 启用 `research-replay` | 本次未单独运行旧版 | 18/18 通过 |
| `aleph-exec` 的 `journal::` 测试 | 本次未单独运行旧版 | 11/11 通过 |

修复副本还通过了 `cargo fmt --all -- --check` 和 `cargo clippy --offline --locked -p aleph-tx --features research-replay --lib --tests -- -D warnings`。当时只同步了三个 Rust 文件。第二轮的改动另计。

两个默认特性测试二进制额外交替运行 5 轮，过滤条件为 `runtime::runners::lighter_queue::tests::live_tests::shutdown_`。每轮旧版均有相同的 5 项失败，修复版均有 6 项通过。重复运行只验证稳定性，不计作新增场景。

| 维度 | 修改前 | 修改后 | 口径与限制 |
|---|---|---|---|
| 复杂度 | 停机函数 195 行，2 个早期值可沿用 | 191 行，旧值回退 0 处 | 函数签名至结尾大括号，含注释与空行。显式 `if` 从 13 到 10，`match` 从 5 到 6。仅为源码计数 |
| 性能 | 每个场景挂单和仓位各查 3 次 | 各查 3 次 | 实测含启动各 1 次。排空最多 10 轮、平仓最多 3 轮、两处显式等待均未改。未测线上延迟 |
| 可靠性 | 5/5 末次读取故障误写 `CleanShutdown` 并通过重启检查，其中 1 次错误本地取消 | 0/5 误写，5/5 写 `ShutdownUnverified` 且拒绝重启，错误本地取消 0 次 | 核对函数返回、摘要、日志、未决数量与正常重启检查。其余 6 个对照场景两版均符合预期 |
| 维护成本 | 一个实现入口，最终挂单判定在两处使用上轮变量 | 一个实现入口，两个消费者共用本轮 `orders_empty` | 实现 1 文件 +30/−34 行，测试 2 文件 +145/−4 行。无新依赖。测试净增 141 行，尚无长期工时数据 |

五个故障场景为末次挂单读取失败、仓位读取失败、两项均失败，以及丢失撤单回执后分别遇到挂单或仓位读取失败。对照组包含正常双零、仍有挂单、超容差仓位、非有限仓位、丢失回执且挂单确认清零、丢失回执且挂单非零。这批数据不含第二轮 Q1b 快照时效和 Q2b 日志失败实验。

[5bf6723e 的 Linux CI](https://github.com/AlephTX/aleph-tx/actions/runs/48986814909/job/150672082752) 按完整名称去重后，Queue 有 12 项通过，其中 4 项名称含 `shutdown`。该记录属于原始基准。上轮修复已经过 Linux CI，本轮待提交的 A1 只做了本机离线验证。

未复现原问题时，先核对版本与用例。发现改变了安全边界、结果口径或用户操作方式时，停止该项合入。回滚只撤该项实现，保留测试、未决日志和历史数据。不得重置共享工作区。

## 6. 重跑合成实验

在隔离副本根目录分别执行以下两段。只使用标准库、临时目录和合成记录。不要把脚本指向真实文件。

<a id="probe-r"></a>

### 研究输入和状态

第一组输出依次为场景、主输入读打开次数、三个摘要标签、窗口数、研究状态、统计诊断、替换文件是否仍存在。两次替换的末列必须为 `False`。修复后四组均应是 `1 AAA 6`。若输出写法变化使注入未触发，先调整注入位置。第二组输出历史状态、新状态和是否放行，修复后四组均为 `False`。

```bash
python3 -I -B -S - <<'PY'
import hashlib, json, sys, tempfile
from pathlib import Path

sys.path.insert(0, str(Path("scripts").resolve()))
from _research_test_fixtures import healthy_metrics
from quant_research_runner import run_research_pipeline
from quant_tearsheet import _evaluate_tearsheet_verdict
from dead_hypothesis_gate import assert_hypothesis_allowed, DeadHypothesisError

def watch(event, args):
    if event != "open" or not state:
        return
    name, mode, _ = args
    if name == str(source) and mode == "r":
        state["reads"] += 1
    if (state["trigger"] and isinstance(name, str) and mode == "w"
            and Path(name).name.removesuffix(".pending") == Path(state["trigger"]).name):
        state["trigger"] = None
        other.replace(source)

state = {}
sys.addaudithook(watch)
with tempfile.TemporaryDirectory() as tmp:
    inv = Path(tmp) / "demo.ndjson"
    inv.write_text("")
    for case in ("stable", "breaker_report.json", "tearsheet.json", "no_terminal"):
        out = Path(tmp) / case
        out.mkdir()
        source, other = out / "a.json", out / "b.json"
        data = healthy_metrics(with_duration=True)
        if case == "no_terminal":
            del data["windows"][0]["terminal_drain_verified"]
        raw = json.dumps(data).encode()
        alt = b'{"windows":[]}'
        source.write_bytes(raw)
        other.write_bytes(alt)
        state.update(reads=0, trigger=str(out / case))
        m = run_research_pipeline(family="demo", input_path=source, out_dir=out,
            inventory_path=inv, record_inventory_path=None, env={}, bootstrap_n=16)
        ts = json.loads((out / "tearsheet.json").read_bytes())
        hashes = [ts["input_sha256"], m["input_sha256"], m["artifacts"]["input"]["sha256"]]
        labels = {hashlib.sha256(x).hexdigest(): tag for x, tag in [(raw, "A"), (alt, "B")]}
        print(case, state["reads"], "".join(labels.get(x, "?") for x in hashes),
              m["summary"]["window_count"], m["recommended_status"],
              _evaluate_tearsheet_verdict(ts)[0], other.exists())
        state.clear()
    for old, new in [("DEAD", "CANDIDATE"), ("FROZEN", "CANDIDATE"),
                     ("DEAD", "ACTIVE"), ("FROZEN", None)]:
        inv.write_text("".join(json.dumps(dict(strategy_family="demo", status=s)) + "\n"
                               for s in (old, new) if s))
        try:
            print(old, new, assert_hypothesis_allowed("demo", inventory_path=inv)["allowed"])
        except DeadHypothesisError:
            print(old, new, False)
PY
```

<a id="probe-t"></a>

### 遥测摄取

输出依次为格式、两次读取行数、会话及订单和成交行数、停止时间、游标是否到达文件末尾。修复后 Queue 行应为 `0 0 [0, 0, 0] None False`，标准行应为 `3 0 [1, 1, 1] 2100 True`。这段只测摄取器。

```bash
python3 -I -B -S - <<'PY'
import json, sys, tempfile
from pathlib import Path

sys.path.insert(0, str(Path("deploy/oasis").resolve()))
from telemetry_store import TelemetryStore

queue = [
    dict(event="fill", ts_ms=1000, trade_id=7, coi=9, side="bid", price=10.0,
         size=1.0, fee_usd=0.01, pos_qty=1.0, realized_pnl_usd=0.0),
    dict(event="markout", data=dict(trade_id=7, side="bid", fill_price=10.0,
         fill_qty=1.0, horizon_ms=1000, fill_ts_ms=1000, eval_ts_ms=2000,
         eval_mid=10.001, markout_bps=1.0)),
    dict(event="session_summary", data=dict(status="shutdown_unverified"))]
control = [
    dict(type="session", ts_ms=900, session_id="demo", network="synthetic", exchange="lighter"),
    dict(type="order", kind="filled", ts_ms=1000, client_order_id=9, trade_id=7,
         side="buy", fill_price=10.0, fill_size=1.0, fee=0.01, remaining=0.25),
    dict(type="stopped", ts_ms=2100)]
for name, rows in [("queue", queue), ("standard", control)]:
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "demo.jsonl"
        path.write_text("".join(json.dumps(row) + "\n" for row in rows))
        store = TelemetryStore(":memory:", tmp)
        first, replay = store.ingest(), store.ingest()
        counts = [store.db.execute("SELECT COUNT(*) FROM " + t).fetchone()[0]
                  for t in ("sessions", "orders", "fills")]
        row = store.db.execute("SELECT stopped_ms FROM sessions").fetchone()
        end = row[0] if row else None
        row = store.db.execute("SELECT offset FROM ingest_offsets").fetchone()
        offset = row[0] if row else None
        print(name, first, replay, counts, end, offset == path.stat().st_size)
        store.db.close()
PY
```
