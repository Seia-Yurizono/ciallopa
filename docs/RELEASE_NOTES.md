本次更新为管理界面带来按用户统计的 Credits 用量、多订阅份额视图和多词模糊搜索，并对齐 Codex 0.177.3。

**用户用量、订阅份额与搜索**

- 用户页按所选时段累计每位用户的 Credits 消耗量，可切换为 USD 参考费用。已用份额条汇总各订阅当前长周期的用量，显示本人已用份额、可达上限和暂不可达的部分。详情可查看每个订阅的份额、用量与重置时间。
- 管理界面统一使用「用户」「API Key」「订阅」「订阅额度」「加购点数」等术语。列表搜索和桌面、移动端的可搜索组合框支持多词与轻量模糊匹配、命中高亮和键盘导航。请求页的更多筛选可先编辑草稿，再统一应用。按 `/` 聚焦搜索或筛选，按 `J/K` 在列表中移动，按 `Enter` 打开详情。

**Codex 0.177.3 与订阅费率**

- 默认 Codex 客户端基线更新至 `0.177.3`。依赖锁同步对齐该版本的 `serde_json 1.0.157`、`zstd-sys 2.2.0+zstd.1.6.0` 等版本，核心网络栈的依赖版本与该 Codex 基线一致。
- 补齐 GPT-6.3 Astra、`gpt-5.6-sol`、`daybreak-blue` 等模型的官方订阅点数费率。GPT-6.3 Astra 每百万未缓存输入、缓存输入、输出 Token 分别为 200、10、1000 Credits，Fast 为标准档的 2 倍。
- 可在 `usage.prices` 同目录放置可选的 `credits.toml`（Docker Compose 为 `data/credits.toml`），热重载新增或覆写模型费率与别名。合并模型目录时，Enterprise 消费套餐 `hc_consumption`、`law`、`finserv` 按高优先级处理。

**账号级限流与 WebSocket 切换**

- 将 `subscription_sharing_usage_limit_exceeded` 识别为账号级订阅额度耗尽，并解析上游返回的恢复时间。错误追踪 ID 增加 `x-openai-request-id` 和 `x-ms-request-id` 回退。
- 已建立的 WebSocket 在下一轮检查绑定账号是否停用、移除或需要重新登录。可重放的轮次自动改连可用账号，依赖上一轮的增量请求以 `1012` 关闭连接，由客户端重连并重放。

**发布与升级**

- Docker `latest` 和 `主版本.次版本` 标签仅由稳定版更新，预发布版只推送精确版本标签。发布流程移除 `v0.1.0` 的历史特判，并新增 `scripts/release.py` 同步版本、创建发布提交和 annotated tag。
- 本次无 `usage.db` schema 变更，现有配置与数据兼容，可从 0.8.1 直接升级。

安装、备份与升级方法见[部署指南](https://github.com/Seia-Yurizono/ciallopa/blob/v0.8.2/docs/DEPLOYMENT.md#image-tags-and-upgrades)。
