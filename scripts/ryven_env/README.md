# 冻结执行环境的隔离复核

只读本机已有的开发观察和合成测试。脚本核对登记的 62 项源码清单、前次隔离演练固定的 708 个输入，以及限定的四组旧输入。接收数据与证据仅留在本机忽略目录。该工具不执行生产程序，不登记或评估新样本。不得将隔离项目用于交易。

在仓库根目录运行已有证据复核与合成单测。查看本机结果需要搭配原有取证目录。没有原件时验证失败。

~~~sh
python3 -BS scripts/ryven_env/test_verify.py -q
python3 -IBS scripts/ryven_env/verify.py --verify .agent-state/ryven_acceptance_20261227/freeze
~~~

如需重建，在原任务的本地目录选择全新、以 freeze 开头的子目录。仅适用于相同的 Apple Silicon 主机工具链，离线缓存须包含指定目标的 Cargo 包。脚本将创建隔离测试树与两个仅用于反例的子树。每个反例仅替换未登记的组合停机调用模块，其余输入按相同清单验证。构建期间约需数 GiB 空间。不会覆盖既有结果。

~~~sh
python3 -IBS scripts/ryven_env/verify.py --rebuild .agent-state/ryven_acceptance_20261227/freeze-repeat
~~~

重建使用 cargo test --offline --locked，设置独立目标目录并将构建来源明确标为 isolated-rehearsal。测试只运行 ryven_readiness 单元测试和指定的两项显式测试。四组输入为先前两份周日公开探测、合成跨日与 2026 年 12 月 24 日已消费开发片段。每组同时核对两个队列下的 A/B 轨迹。Cargo 主机依赖检查只接触 metadata 指向的公共包和锁文件绑定的本地归档，按字节比对所选目标的归档与展开源码，不联网、不处理账户或用户配置。

验收范围仅限指定的离线演练。组合停机模块中有一处遇调用即终止的保护，测试通过不代表原始依赖已兼容或停机逻辑通过。强制保留 live_authorized=false、scorable=false 和 INCOMPLETE_EVIDENCE。构建摘要、日志及新旧轨迹对照留作本机一致性核验，不代替外部环境签收。只读验证模式不会重编译或访问被封存样本。
