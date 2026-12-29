# 如何复核一次策略筛选

一次复核需要回答三个问题。报告展示的现金流属于哪条策略？研究者已经从多少个候选中作过选择？这份报告生成后，又看过多少新结果？下述工具只处理离线研究，所有送审结果均无交易权限。

## 先看清单，再看分数

[研究入口](../scripts/quant_research_runner.py)在 `run_manifest.json`、报告与结果登记中将工程状态和统计判断分开。自动读取结果时优先核对以下字段。

| 字段 | 用法 |
|---|---|
| `selection_binding` | `SINGLE` 表示单序列，`BOUND` 表示指定臂与逐窗现金流匹配。多臂未指定、比较矩阵不完整或仅有不可核验的预计算分数时，`UNBOUND` 限制为诊断。 |
| `recommended_status` | `CANDIDATE` 只表示通过当前覆盖、执行和压力检查。检查范围依采集到的证据与运行参数而定。 |
| `statistical_verdict.status` | 查看统计筛选及 `reasons`。结果登记将该状态存为字符串。DSR 不能解释为赚钱概率。 |
| `research_review` | `DIAGNOSTIC_ONLY` 时看 `review_limits`。严格开发评估使用同一账本、登记成功且臂可核对时，工程和统计均通过才返回 `REVIEW_REQUIRED`，其他情况为 `NOT_READY`。收到复核请求后仍需核对下方的账本和来源。 |
| `live_authorized` | 固定为 `false`。上述字段均不能授权交易、部署或调整限额。 |

[评分器](../scripts/quant_tearsheet.py)用报告展示的逐窗现金流计算被选策略的分数。比较组中的最高分策略单列为 `best_trial`。例如，六个合成窗口中 A 重复三轮 `[1, 9]`，B 重复三轮 `[2, 8]`。两者总额相等。在累计试验数为 20 的回归样例中，A 得到 92.05% 和 `NOT_PROVEN`。以 A 的现金流指定 B 或不存在的名字会被拒绝。省略多臂选择仅能做诊断。独立调用评分器也不会完成研究登记。

## 用临时目录复验

在仓库根目录使用 Python 3.11 或更高版本。下例只用合成数据。两次提交同一批候选后，再修改第二列，最后检查第一份报告是否需要重算。两个入口显式指向同一本临时账。

```sh
python3 -I -B -S - <<'PY'
import json, sys
from pathlib import Path
from tempfile import TemporaryDirectory
sys.path.insert(0, str(Path("scripts").resolve()))
from _research_test_fixtures import healthy_metrics
from quant_breaker_suite import BreakerThresholds
from quant_research_runner import run_research_pipeline
from quant_trial_ledger import audit_budget

with TemporaryDirectory() as tmp:
    root = Path(tmp)
    book = root / "inventory.ndjson"
    data = healthy_metrics(with_duration=True)
    data["trials"] = {"a": [4, 5, 6] * 2, "b": [2, 1, 4] * 2}
    for name in ("first", "repeat", "changed"):
        if name == "changed":
            data["trials"]["b"][0] += 1
        source = root / (name + ".json")
        source.write_text(json.dumps(data))
        run = run_research_pipeline(
            family="demo", input_path=source, out_dir=root / name, arm="a",
            inventory_path=book, record_inventory_path=book, env={},
            thresholds=BreakerThresholds(strict=True), bootstrap_n=16,
        )
        receipt = run["trial_accounting"]
        print(name, receipt["new_trials"], receipt["cumulative_trials"])
        assert run["live_authorized"] is False
    check = audit_budget(book, root / "first" / "run_manifest.json")
    assert check["needs_rescore"] and check["min_m_cum_trials"] == 4
    print(check)
PY
```

预期新增次数依次为 2、0、2，累计次数为 2、2、4。这里用很少的重采样次数加快测试。不要把测试参数带入策略研究。

## 账本与重算

1. 事前确定研究族、对照、全部可选方向、主要终点、共同窗口、成本与停止条件。分开保存三个目标的证据。显式标成诊断的数据不能用默认的 `selection_dev` 身份送审。选择开发集时，命令行默认写入方法登记。自定义账本时同时将 `--inventory` 和 `--record-inventory` 设为同一路径。两者不同、使用 `--no-record-inventory` 或未启用 `--strict` 时，只作诊断。
2. [试验账本](../scripts/quant_trial_ledger.py)给结果文件名加上 `.trials.ndjson` 后缀。两份文件共同保管。评分前在本机排他锁内写入 `RESERVED`。计入提交的候选标签，包括参与选择的相反方向。固定的压力情景不会自动算作新策略。相同输入字节、研究族、研究组和参数下，重跑或改选同一矩阵中的另一臂保留尝试记录且不重复计数。更改输入字节、门槛、切分或统计设置等可产生新批次，重新排版 JSON 也可能增加计数。
3. 历史计数至少覆盖旧结果行数和旧记录中的最高有效次数，之后加上新候选。`ALEPH_MCUM_TRIALS` 是**已含本批**的正整数下限，不能降低既有记录。相关性估出的独立试验数与评分实际使用的次数分别保留。一个局部账本无法发现其他目录或主机的搜索。
4. 发布前写入 `DISCLOSURE`，绑定结果行、报告和清单摘要。成功后写 `PUBLISHED`，捕获到的失败写 `FAILED`。中断或发布失败仍占用次数。不能只看输出目录或一行结果来确认发布成功。账本开始于评分前，无法追溯上游已经看过的结果或生成输入前失败的回放。
5. 独立复核前暂停新增搜索，用下列命令检查最新计数。它只核验本地登记、清单和同目录的固定报告文件，含启用时的交叉验证报告。原始输入的来源、窗口重叠、数据可得时刻和计算过程仍需独立核对。

```sh
python3 -I -B -S scripts/quant_trial_ledger.py --inventory "$BOOK" --manifest "$RUN/run_manifest.json"
```

退出码 0 表示本次账本检查通过。退出码 1 表示 `needs_rescore` 或有未完成尝试。保留原件，排查中断，按最新累计数在新目录重算同一冻结输入。退出码 2 表示缺失或不一致，需要核对两份账本和发布文件。省略 `--manifest` 仅查询账本汇总。旧报告缺少可核验凭证时需要单独复查，不能追认。

如需在后续独立预登记中使用累计数，复核者将审计返回的 `min_m_cum_trials` 与账外历史核对后写入预登记。现有[隔离评估入口](../scripts/aleph_sealed_eval_gateway.py)独立读取签署的下限并和结果行计数取较大值。它不会自动同步开发账本。此次没有修改隔离入口或开放任何封存数据。

## AI 提案和双臂对照

[提案验证器](../scripts/quant_proposal.py)只读操作方指定的菜单与历史，AI 只能提交标准输入。可运行 [CLI 样例和反例](../scripts/test_quant_proposal.py)。

```sh
python3 -I -B -S scripts/quant_proposal.py --menu "$MENU" --inventory "$BOOK" < "$PROPOSAL"
```

- 菜单使用 `alephtx_quant_menu_v1`，固定 `family`、`track`、`baseline`、`arms`、`endpoint`、`code_sha256`、`config_sha256`。选项为 1 至 64 个不同于基准的标识，目标取 `track01`、`track02` 或 `track03`。代码与配置摘要由操作方核对。
- 输入使用 `alephtx_quant_proposal_v1`，包含菜单原始字节的 `menu_sha256` 与 0 至 3 条 `ideas`。每条含 `arm`、`counterparty_motive`、`persistence`、`competition`、`falsifier`，分别说明选择、对手动机、持续性、竞争及可推翻条件。每段理由为 1 至 512 个可打印字符。两份 JSON 各最多 65,536 字节。计算摘要时保留换行。
- 操作方保存原件和回执，核对假设族、唯一改动与评估清单。通过仅表示收到提案。验证器不负责发起评分、复开失败族或写账。常见凭据过滤无法识别所有自然语言秘密。文件摘要与本地锁也无法提供独立身份或阻止具有同等写权限的人删改历史。身份隔离、原件保管与复核仍由操作方负责。

Arcus/TradeXYZ 常规时段退出对照使用[双臂回放](PAIR_BASIS_REPLAY.md)与[前向签收流程](PAIR_BASIS_OFFLINE_EVIDENCE.md)。固定同一根机会，分别推进现金、持仓和后续机会。主终点按期初权益折算全成本权益变化差。缺证时隐藏全部场景的收益与方向，签收后的风险停止不可用新收据覆盖。38 槽合成例中，两个排队情景均发生路径分化，模拟结果仍是 `INCOMPLETE_EVIDENCE`。

[联合统计检验的复验说明](QUANT_SELECTION_TESTS.md)记录了 200 组市场的对照。自相关系数 0.65 的纯噪声中，逐步检验在 46 组至少误报一次。加入真实均值优势的对照中，直接按原始候选数校正的 DSR 只在 40 组超过阈值。两种结果都依赖本次构造和参数。联合检验仅作诊断，不改变策略门槛。
