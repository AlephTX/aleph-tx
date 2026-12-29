# Arcus / TradeXYZ 开窗前接收与保管手册

## 适用范围

仅处理十个登记标的的匿名公开行情、市场规则和历史资金费。开发方的探测数据、合成交易、手工补录、个人账户和研究留出集不进入独立档案。工具没有下单、撤单、部署、对外发送或签名功能。运行接收端需要独立保管方已有的主机操作授权。未签署的请求文件不能替代授权。

预登记摘要为 `37f5d6de49a07de0776d4bbd55cd777f9efe8eb3a03e2d8bbc20858e4c1ff575`。正式观察期为 2027-01-04 00:00 至 2027-10-11 00:00 UTC，右端不含。前 278 个自然日可按已登记规则开仓，末 48 小时仅跟踪与退出。2027-10-12 00:00 UTC 后才允许独立复核结果。拒绝提前评分、续窗、择日替换、补价和交易授权推断。

## 角色与权限

1. 组织的授权方通过独立可信渠道交付 Ed25519 公钥，采用 32 字节原始公钥文件。接收方与独立保管复核方各使用不同的公钥与访问身份。研究开发方不得读写正式原件或副本。签名验证只能核对承诺，实际人员独立性、审计日志、访问策略、存储保留与校时必须在外部复查。
2. 接收方保留原始投影、分卷元数据和断流证据。复核方将已关闭的卷独立保存在另一受控存储域，核对双方文件。禁止硬链接或把同一目录作为两份副本。两套目录都要有容量余量、磁盘告警、可独立恢复的版本、可核对的存储与时间审计。正式数据不交付本地提案方。
3. 开窗前核验主网真实生效的交易约束。[Arcus 公告](https://telegram.me/s/arcus_xyz)预计在 2026-12-28 22:00 UTC 更改 IOC/FOK 可撤性与非 ALO 的撮合顺序。测试网或预期日期不能证明主网状态。登记的延迟是假设，缺失、未核实或相冲突的证据不得据此补全。

## 工具与交接

接收端使用 Python 3.11 以上、websockets、certifi、curl 和支持 Ed25519 验签的 cryptography。开发环境验证了 Python 3.12、websockets 17.1 和 cryptography 44.0.3。接收包仅含九个接收和验签模块、登记摘要、未签署请求、说明和文件清单。必须从组织独立渠道核对工具清单和公钥的可信来源，随后在仅限接收方访问的新目录中检查文件。下列命令在接收包内离线运行。

~~~sh
umask 077
python3 -IBS pair_basis_custody.py --request | cmp assignment_request.json -
python3 -IB pair_basis_custody.py --assignment "$ASSIGNMENT" --anchor "$AUTHORITY_PUBLIC_KEY"
~~~

全部控制文件和卷采用私有权限，目录 0700，文件 0600。所有 JSON 文件使用 Python json.dumps 的 sort_keys=True、separators=(",", ":")、ensure_ascii=True、allow_nan=False，UTF-8 编码，末尾恰好一个换行。签名覆盖 statement 对象按该格式编码的完整字节，包含换行。对象摘要使用同一编码去掉末尾换行再做 SHA-256。文件摘要覆盖完整原始字节。签名为 128 位小写十六进制字符，公钥和摘要为 64 位小写十六进制字符。验签调用 [cryptography Ed25519](https://cryptography.io/en/latest/hazmat/primitives/asymmetric/ed25519/)，私钥不进入工具、交接包或日志。

授权文件顶层仅有 statement、signatures。statement 包含以下字段。

| 字段 | 由谁提供 |
|---|---|
| request | 接收包中的 assignment_request.json 完整对象 |
| issued_ms | 授权方的签发 UTC 毫秒，须已登记且尚未开窗 |
| receiver、reviewer | 两个不同主体的公钥，均须区别于外部授权公钥 |
| isolation_evidence | 开发方隔离及权限审计文件摘要 |
| clock_evidence | 主机 UTC 时钟来源、偏差与漂移证据摘要 |
| retention_evidence | 双份保管、容量与保留策略证据摘要 |
| source_review | 接口、数据来源和撮合语义独立核对记录摘要 |

signatures 的三个键为 authority、receiver、reviewer，各自对同一份 statement 在外部签名。四份证据必须各有独立文件，现场核对文件内容及摘要。未确认时保持未知。公钥不能从待核验的授权文件中自选为信任根。

## 接收与分卷

接收器不会自动启动。经授权的独立接收方在开窗前 24 小时内且距开窗超过 10 分钟时，才可由其自行在受控环境选择 `--receiver-output` 新目录模式，须同时提供已核实的 `--assignment` 和 `--anchor`。该模式保持公开连接并跨 UTC 零点轮换文件，保留预热段，结束后多观察 6 分钟供截止整点资金费复核。每个 UTC 日 96 个十五分钟卷，每卷含序号、前一摘要、时间范围、累计记录数和 gzip 字节摘要。失败时保留现场，不将重启伪装成连续记录。忽略目录、待写卷或全局清单缺失时禁止宣布全期完成。

- 按交易所源时刻、本机墙钟、单调钟、解码后可用时刻及统一入链时刻保留因果顺序。网络心跳只验证响应，不刷新价格。[TradeXYZ 心跳](https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/timeouts-and-heartbeats)独立于行情。不得用系统钟与交易所钟之差代替绝对同步误差。
- [Arcus](https://docs.arcus.xyz/api-reference/websocket.md)采用每标的二十档完整快照及匿名成交。接收年龄不超过 250 毫秒，源年龄不超过 1,250 毫秒。TradeXYZ 两路分别核对盘口与逐笔订阅，接收年龄不超过 500 毫秒，源年龄不超过 1,500 毫秒。优先采用源时刻最新的完整快照，重合档冲突留空。模拟只消费快速流逐笔一次。双流一致仍无法证明真实挂单排位。
- FX 按原登记使用 Kraken 与 OKX，最老输入不超过 60 秒。序号回退、同一时刻内容冲突、断线均保留。另采 [OKX books5](https://www.okx.com/docs-v5/en/#order-book-trading-market-data-ws-order-book-channel) 的首档仅作诊断，不进入正式 FX。费用在开始、整点后至少五分钟、结束后取样。重复整点只计一次，规则快照间的状态和实际资金费划转仍待核实。
- 采集原件是受限字段投影。交易者身份和订单号被剔除。每次断线、漏卷、时钟不一致、跨日缺失或歧义都应有独立异常记录。原始报文、独立复收和校时证据的充分性须另行裁定。

## 每日双份核对

仅由独立保管域运行。DAYS 为已结束 UTC 日数，从 1 顺序增加到 280。将已闭卷的两份只读目录分别传给 archive 和 copy。每日准备命令校验两个目录的全部已闭卷字节及以往签收，仅读取摘要，不计算策略收益。存档增长时需为重新读取历史卷预留 I/O 时间。

~~~sh
python3 -IB pair_basis_custody.py --assignment "$ASSIGNMENT" --anchor "$AUTHORITY_PUBLIC_KEY" \
  --archive "$ORIGINAL" --copy "$MIRROR" --receipts "$RECEIPTS" --days "$DAYS" --prepare-day
~~~

命令输出当日待签 statement，含卷清单承诺、前一次签收摘要、签收时刻和副本摘要。首日前驱为授权文件的对象摘要。接收方与复核方在外部分别对原样 statement 签名后，按 statement、receiver、reviewer 三个顶层字段封装，后两项为各自签名。文件按 001.json 至 280.json 保存。去掉 `--prepare-day` 复核至指定日的连续签收。签收只证明给定公钥与所核对字节一致，不授予评分或交易权限。

## 本地演练与审计

以下命令仅在仓库根目录对开发样本执行，接收包不含评分程序、Rust 工程、账户或开发数据。诊断模式在正式窗口开始前关闭。开发接收器只能写新目录。复核应使用先前固定的链末摘要。导出会重新核对全链，按统一可用时刻生成五档 Rust 输入。禁止用这些派生数据替代独立原件。

~~~sh
python3 -IBS scripts/pair_basis_opening.py
python3 -IBS scripts/pair_basis_continuous_check.py --verify "$SAMPLE" --root "$PIN"
python3 -IBS scripts/pair_basis_rehearsal.py --input "$SAMPLE" --root "$PIN" --output "$NEW_PROJECTION"
python3 -IBS scripts/pair_basis_cost_ledger.py --trace "$TRACE" --projection "$PROJECTION"
~~~

开窗审计仅对冻结清单及本地登记做隔离重验，额外五个导入依赖单独固定。开发工作区的漂移会列出。协调器只能在隔离测试工程演练，未部署长期作业。成本核销逐腿核对部分成交、孤腿补偿、同币种现金、跨日持仓、逐笔费与资金费证据。可观测价格、费率条件和模型估算都不能填入实际实付栏。没有连续且可独立复算的全期证据，维持 INCOMPLETE_EVIDENCE。
