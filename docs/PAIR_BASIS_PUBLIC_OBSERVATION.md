# Arcus / TradeXYZ 公开行情与队列观察

仅供离线研究。采集器使用固定公开接口，不接收账户参数。采集 FX 及 TradeXYZ 深度和匿名逐笔，检查窗口前后的公开市场规则。原始交易者身份和订单标识不进入数据文件。所有行情和证据保存在本机忽略目录。即使技术检查全部通过，实盘授权和可评分标志仍为 false。

## 独立复核样本

已有采集件时无需网络，替换下列目录为本机实际路径。第二条只适用于同时含普通和快速盘口的采集件。

~~~sh
sample=.agent-state/ryven_forward_20261227/joint02
python3 -IBS scripts/pair_basis_public_observation.py --verify "$sample"
python3 -IBS scripts/pair_basis_public_alignment.py --verify "$sample"
~~~

[联合检查器](../scripts/pair_basis_public_observation.py)从受限文件重建报告。检查两个来源的可用时刻夹在费率采样之间，验证各流摘要和本机墙钟与单调时钟的偏移范围。按交集起点每 100 毫秒采样一次，计入握手、断流和过期。overlap 与 fast_overlap 用完全相同的时钟网格。all_books_and_fx 要求同一检查点 FX 有效、十个标的全部有新鲜盘口并且已收到盘口与成交订阅回执。它仅衡量公开输入，实际下单、单个价格的可见排队量、确定成交、绝对校时、Arcus 原始盘口及实际成本仍需单独核对。

[跨流检查器](../scripts/pair_basis_public_alignment.py)对齐双方所有订阅确认后的共同区间，按交易标的、源时钟、主动方向、价、量和重复次数交叉核对匿名逐笔。终点排除。两路都收到同一成交只能计一次。任一流断开、缺订阅、两边均无逐笔等情况都不能确认完整。另列排除最后 500 毫秒的诊断，原始不匹配不会被删除。相同字段可能对应不同真实成交，全量一致性始终需要独立证据。

## 有界采集

本地采集需要 Python 3.11 以上、支持 asyncio 客户端和 proxy 参数的 websockets，以及系统根证书或 certifi。使用本项目已验证的 Python 3.12、websockets 17.1 即可。费用接口使用 curl。只有下列带输出目录的命令会发起公开市场数据请求。它在前后两个费率快照之间并行订阅三路行情流，指定秒数仅控制行情采集。结束后关闭连接并核对本机文件。目录须为新目录，失败时保留已有部分，不自动复用、覆盖或重启。不要在正式前向期将提案方的测试件用作独立数据。

~~~sh
umask 077
parent="$(mktemp -d "$PWD/.agent-state/public-probe-XXXXXXXX")"
python3 -IB scripts/pair_basis_public_observation.py --seconds 120 --with-fast --output "$parent/sample"
~~~

退出码 0 表示命令按约定完成。发生产物截断、摘要或时钟不符时检查失败。完整记录中也可能包含无法使用的时段和未知费用，必须逐项查阅报告。接续多段会产生握手空缺，禁止补录成连续流。单次采集不创建常驻服务、定时器或生产配置。长期归档另需有权限的独立采集方，保持连接跨越分卷、覆盖全部 UTC 日并保留时钟及断流证据。仅在两端取样不能证明中间市场规则不变，整点资金费也须逐小时另行取证。

## 时钟、成本与撮合

- [FX 捕获](../scripts/pair_basis_public_fx_capture.py)使用 [Kraken BBO](https://docs.kraken.com/exchange/api-reference/spot-websocket-v2/ticker) 的 USDG/USD、USDC/USD 和 [OKX 公开盘口](https://www.okx.com/docs-v5/en/#order-book-trading-market-data-ws-order-book-channel)的 USDG/USDT、USDC/USDT、USDT/USD。保存交易所时间、应用收到完整消息的本地墙钟与单调时钟、解码后可用时钟。接收时间不等于网卡时戳，时钟差不能独立识别网络延迟。
- [FX 解析器](../scripts/pair_basis_public_fx.py)先把 OKX 各资产的买价乘 USDT 买价，卖价乘卖价，再与 Kraken 分侧等权。保留原始数量。两源均值与合成价不能当作可执行数量承诺。最老原生输入最多 60 秒，原始或交叉点差最多 25 bp，最坏兑换边偏离美元最多 30 bp。消费 iter_fx 时须读完并核验，asof 按可用时间回查，更新或失效事件优先于旧值。缺口不能填面值。
- [费用](../scripts/pair_basis_public_fees.py)核对 Arcus 公开市场表与费用表、TradeXYZ 合约状态和部署费系数，检查上一个至少已经过五分钟的整点公开资金费率。两次记录一致只能支持对应快照，未来变化不能用于此前决策。实际档位、折扣、执行角色、实付费用、结算价与资金费过账保持未知。详见 [Hyperliquid 费率](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/fees)和[资金费](https://hyperliquid.gitbook.io/hyperliquid-docs/trading/funding)。
- [队列](../scripts/pair_basis_public_queue.py)分别订阅 [TradeXYZ 原生盘口和逐笔](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/subscriptions)。单流 queue_at 在委托到达时检查接收年龄 500 毫秒和源年龄 1,500 毫秒。双流 arrival 要求两个状态均已按可用时间推进到同一个到达截面，取最新源时间，相同源时间时重合档一致才可采用普通全档。禁止将更早深档拼到较新浅档。超出可见档位时该档量未知。零排前只作假设。audit_window 另检查挂单区间、同毫秒歧义、迟到和撤单边界。打印量不能直接记成成交。
- [前向登记与裁决](PAIR_BASIS_OFFLINE_EVIDENCE.md)另有独立证据要求。联合报告没有真实排位、账户现金或连续前向双臂结果，不能直接送入正式裁决。

## 离线测试

~~~sh
cd scripts
python3 -BS -m unittest -q test_pair_basis_public_fx test_pair_basis_public_fees test_pair_basis_public_queue test_pair_basis_public_observation test_pair_basis_public_alignment
~~~
