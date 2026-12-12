本次从 0.8.0 升级到 0.8.1，修复多 API Key 共用账号时的周期份额归因，加固短窗口满额后的点数保护，并对齐重启回放、WebSocket 选号与 `/ui/keys` 统计。

**周期份额归因与短窗口防烧点数加固**

- 按窗口每次用量增量分段归属各 Key，已结算份额在本周期内只增不减。多 Key 并发时，后续请求不会稀释已耗尽的份额。HTTP 响应头或 WebSocket 额度观测先到时，待有符合条件的请求结算后再分摊这部分增量。
- 设有份额的 Key 遇到任一有效窗口满额（含 5h）时跳过该账号，防止继续消耗购买点数。无可用账号时返回 `429 api_key_spend_limit_exceeded`，账号不会因此进入冷却。`GET /admin/v1/accounts` 新增 `quota_full` 字段，标明当前是否有窗口满额。
- 同套餐的额度观测按窗口分别合并，只有短窗口的更新会保留仍有效的长窗口，重启后同时恢复有效的短窗口和长窗口。换号或 WebSocket 重拨时，额度观测仅归属实际产生它的账号与尝试。遇到 401 或上游过载而重试时重新检查限额，删除 API Key 后已有 WebSocket 的下一轮请求返回 `401 invalid_api_key`。

**实时与重启回放一致性及 WebSocket 握手优化**

- 实时归因与重启回放均排除 WebSocket 预热。HTTP SSE 与 WebSocket 的 `response.incomplete` 仅在原因为 `interrupted` 且有有效用量时计入，Images 请求须确认出图才计入。
- `usage.db` 记录毫秒级上游尝试时间（`attempt_at_ms`），并在 `cycle_share_state_v2` 持久化份额台账。重启后按尝试时间回放额度观测与符合条件的用量，升级时兼容 v0.8.0 保存的 `v1` 周期基线。
- 未知模型的归因费率按标准档校准为 `PriorityFast` ×2、`Ultrafast` ×6，仅支持标准费率的模型（`StandardOnly`）沿用各自的标准费率。WebSocket 握手未指定模型时参考会话绑定和近期模型选择账号，减少因 `ModelUnsupported` 反复重拨。

**`/ui/keys` 页面与统计修正**

- 加权轮询的号池预览自动排除权重 `≤ 0` 的账号，分别显示「额度窗口已满」和 Key 份额用尽，并对齐页面与路由的浮点预算边界。
- 被拦次数及钻取列表（`fprewarm=1`）均计入被拦截的 WebSocket 预热，普通业务请求数继续排除预热。

**升级说明**

`usage.db` 自动幂等升级至 **schema v24**，新增可空的 `attempt_at_ms` 列。历史记录缺少该字段时沿用原有时间推算，份额台账自动从 `v1` 基线过渡到 `v2`。现有配置完全向后兼容，可从 0.8.0 直接平滑升级。

安装与备份方法见[部署指南](https://github.com/Seia-Yurizono/ciallopa/blob/v0.8.1/docs/DEPLOYMENT.md#image-tags-and-upgrades)。
