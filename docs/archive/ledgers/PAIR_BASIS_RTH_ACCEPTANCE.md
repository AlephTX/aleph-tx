# Arcus / TradeXYZ 开窗前常规时段检查

这是针对 2026 年 12 月 28 日纽约常规交易时段的一次公开数据诊断。独立接收、窗口和保管仍按[开窗手册](PAIR_BASIS_OPENING.md)执行。下列程序不读取账户，不操作委托，不连接正式保管域，不计算双臂收益。诊断样本对正式窗口的贡献为零。

## 行情检查

[NYSE 日历](https://www.nyse.com/markets/hours-calendars)对应当日 14:30 至 21:00 UTC，左闭右开。每 100 毫秒检查一次，全天 234,000 点，分 13 个半小时区间。日界与时段已经固定。迟启或早停保留全天分母，端点未录到的检查计入缺口。完全未录、断卷、时钟检查失败及证据损坏均属于缺证，不能报为实测 0%。严禁换日或修改时钟重跑。

- [已消费开发日复算](../scripts/pair_basis_rth_history.py)只分析原开发投影。时间分桶以及首档和深度未对齐造成的信息损失无法逆推。旧数据缺同期 FX 接收，不可据此补出联合覆盖。
- [固定时段诊断](../scripts/pair_basis_rth_session.py)核对接收器模块摘要后，按事件进入统一记录的顺序读取。检查点只看当时可见的数据，按各自源时间与接收时间过滤。订阅确认、心跳和最后成交均不刷新盘口。
- recorded_grid 中的 all_pairs 表示十标的两场所都有时效合格的盘口，TradeXYZ 可使用一条合格线路。同源时刻两路价量相冲突则拒绝。all_joint 再要求同期有效的双边 FX。all_five 要求各盘口买卖两侧均至少五档。all_five_with_fx_and_acks 再要求 FX 及 Arcus、TradeXYZ 常规与快速三条连接的全部盘口和逐笔订阅均在线确认。订阅确认不能证明逐笔无漏报或真实挂单排位。
- coverage.joint_percent_of_session 以全天为分母。by_half_hour 含缺口。recorded_grid 和 per_symbol 只统计录到的时间。size_evidence 只计算时段内的十五分钟压缩卷，共应有 26 卷。需要结合录制起止与时钟间隔判断完整性，单日最大卷不能保证全期容量。

以下为复核命令，均从仓库根目录运行。首次检查不联网。仅在指定日由一次性任务执行一次采集，使用具备 websockets 与 certifi 的 Python 3.11 以上环境。预热窗口从 14:10 UTC 开始，计划 14:20 UTC 启动，20:59 UTC 后拒绝启动。采集跨越收盘后至少一分钟，输出目录固定且拒绝覆盖，已有目录时只复核。机器休眠、中断或空间不足时保留原现场。

~~~sh
python3 -IBS scripts/pair_basis_rth_session.py --check
# 仅供已安排的单次公开诊断
python3 -IB scripts/pair_basis_rth_session.py --capture
# 完成后离线重算
python3 -IBS scripts/pair_basis_rth_session.py --verify
~~~

## Arcus 主网规则

[核对工具](../scripts/pair_basis_arcus_release.py)先后读取两次[主网版本](https://api.arcus.xyz/)，中间读取[正式发布记录](https://docs.arcus.xyz/changelog.md)、[预告](https://docs.arcus.xyz/changelog/upcoming.md)及[测试网记录](https://docs.arcus.xyz/changelog/testnet.md)。保存响应原文、本机收发时间与摘要。目标升级安排在当日美股收盘后，盘中行情不能验证升级效果。不得通过发单或撤单尝试验证。

~~~sh
folder=.agent-state/ryven_arcus_recheck_20261229
# 仅供已安排的单次公开复核
python3 -IBS scripts/pair_basis_arcus_release.py --capture "$folder"
python3 -IBS scripts/pair_basis_arcus_release.py --verify "$folder"
~~~

PLANNED_NOT_LIVE 表示本次主网两次返回与当前正式说明一致，目标变更仍在预告。DOCUMENTED_AS_LIVE 仅代表两次返回及正式版本对应段落支持两项变更且未发现相反预告。UNRESOLVED、响应缺失、版本混杂、其他版本或解析失败均须逐项保留不确定性。不得将本机收到文档的时刻当作真实切换时刻，也不得将异步撤单确认视为终态。检查[订单说明](https://docs.arcus.xyz/api-reference/exchange/cancel-order.md)和独立审查记录后，再判断模拟逻辑的适用范围。

若主网只返回短构建号，工具会分别报告两次标识是否一致和正式说明是否写明撮合规则。即使两者都成立，缺少构建号与发布标签的独立对应关系时仍返回 `UNRESOLVED`。保留原冻结窗口的记录和结论，新采集另行登记。

## 其余验收

[存储工具](../scripts/pair_basis_storage_check.py)用合成挑战检查授权、原件与恢复件。禁止用开发者可以访问的目录冒充受托存储。[冻结环境说明](../scripts/ryven_env/README.md)给出离线复建与核验方法。临时保护分支进入即中止，任何依赖该分支的构建都不能代替正式冻结执行环境。正式样本须独立采集，使用原登记或另经登记的受审版本。不得修改原登记或将此前观测重新归类。
