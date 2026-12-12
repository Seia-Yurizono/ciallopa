本次从 0.7.0 升级到 0.8.0，新增按 API Key 的长周期额度份额限制、独立 `/ui/keys` 管理页面，并修复单模型 `ModelUnsupported` 冷却将整号标为冷却中的展示与巡检误报。

**API Key 长周期份额限制**

- `[[api_keys]]` 新增可选字段 `quota_share_percent`（`1..=100`，省略表示不限；`100` 仅限用满账号套餐自带长周期额度，禁止消耗购买点数），覆盖 Plus/Pro 7d 与 Free 30d 等长周期窗口（`window_minutes > 1440` 且未过期），未知或过期窗口按 fail-open 处理。
- 按周期起点剩余可分配额度计算预算（新周期/重置卡基线 `0%`，半途开启按首次观测锚定基线，下次重置自动恢复满额），并通过 `credits` 费率（未知模型按等量纲加权回退）分摊多 Key 的窗口增量消耗。
- 单号触达某 Key 的份额上限后自动切换至池内其他可用账号并重绑会话；全池无号时在 HTTP/Images 与 WebSocket 上返回 `429 api_key_spend_limit_exceeded`（无 `Retry-After`、不冷却账号，内部诊断码 `local / key_account_cap` 纳入配额类统计）。
- 重置卡确认消耗后立即同锁失效旧快照、清除 `UsageLimit` 冷却并重置周期基线，同时防迟到响应与旧 WebSocket 握手时间回滚状态；周期基线利用现有 `usage.db` 的 `kv` 表保存并在启动时回放请求权重恢复，`usage.enabled = false` 时平滑降级为纯内存追踪。

**独立 API Key 管理页与接口**

- 侧栏「配置 → API Key」升级为独立页面 `/ui/keys`（快捷键 `g k`，旧地址 `/ui/settings#keys` 自动重定向），支持查看可用号池、行内编辑份额上限（实时号池预览、`If-Match` 412 冲突刷新与 ETag 绑定撤销）、各账号周期消耗与半途基线进度条、被拦次数钻取及创建/删除保护；Accounts 抽屉同步展示本周期各 Key 贡献占比。
- 新增 `PUT /admin/v1/config/keys/{label}` 限额热更新（支持 Plain key 原地转换为内联表并保留派生标签，审计动作 `admin:key-limit`），扩展 `POST /admin/v1/config/keys` 支持创建时指定份额，扩展 `GET /admin/v1/accounts` 输出 `cycle_share` 与 `model_cooldowns`。

**单模型冷却展示修复**

- `Router::cooling_until()` 与 `cooling_reason()` 收敛为仅反映账号级健康冷却，单模型 `ModelUnsupported` 改为通过 `model_cooldowns` 独立输出并在 Accounts 列表/抽屉以温和提示展示受限模型明细，避免 Free 账号因不支持部分模型在页面与 `ciallopa doctor` 中被误标为整号冷却。

**升级说明**

本次无数据库 schema 变更（数据库仍为 schema v23，基线数据复用既有 `kv` 表），现有配置与 Plain key 均完全向后兼容，可从 0.7.0 直接平滑升级。

安装与备份方法见[部署指南](https://github.com/Seia-Yurizono/ciallopa/blob/v0.8.0/docs/DEPLOYMENT.md#image-tags-and-upgrades)。
