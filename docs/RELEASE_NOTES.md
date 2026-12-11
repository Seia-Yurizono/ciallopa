本次从 0.6.10 升级到 0.7.0，改进多账号池下的模型目录聚合、客户端刷新稳定性与混套餐冷选路由，解决高优先级低套餐掩盖高套餐模型、单账号 `x-models-etag` 透传导致客户端反复刷新及冷选撞墙的问题。

**模型目录与缓存**

- `/v1/models` 与 `/backend-api/codex/models` 改为并发聚合全池可用账号的模型目录并集（保留 `UsageLimit` 及一般临时冷却账号，排除禁用、需重登及 `AuthFailed`/`PaymentRequired`/`WorkspaceDeactivated` 硬失效账号），单账号超时或报错时自动降级跳过，并施加单号与整轮超时上限以适配 Codex 客户端刷新时限。
- 同 `slug` 模型按账号套餐等级（`pro > team/enterprise/business > plus > go > free > unknown`，优先取最新观测套餐）确定性选定主条目，合并 `service_tiers`、`additional_speed_tiers`、`supported_reasoning_levels`、`visibility` 与 `priority`，保持 `supported_in_api` 原值，确保输出 `slug` 非空唯一且总大小严格小于 1 MiB。
- 目录缓存键纳入路径（含 `client_version`）、`originator`、账号池代数与套餐变更代数，输出确定性弱 `ETag` 并在本地直接响应 `If-None-Match`（`304 Not Modified`）；同时在 HTTP/SSE 与 WebSocket 101 下行响应头中统一剥离上游单账号 `x-models-etag`，避免多账号池下客户端频繁触发在线刷新或目录漂移。

**路由**

- 聚合拉取模型目录时同步记录各账号内存态支持的模型集合（账号遗忘、手动清冷却或套餐变更时自动清理）；冷选阶段对指定模型的请求软偏好已知支持该模型的可用账号，避免混套餐池反复命中低套餐账号。
- 当匹配子集为空（如隐藏/别名模型、尚未拉取目录或支持账号均在冷却）时无条件回退全池既有路由逻辑，完整保留 `model_not_found` 动态切号与冷却兜底，不影响已有会话绑定与无模型请求。

**升级说明**

本次无数据库 schema 或配置项变更，数据库仍为 schema v23，可从 0.6.10 直接平滑升级。

安装与备份方法见[部署指南](https://github.com/Seia-Yurizono/ciallopa/blob/v0.7.0/docs/DEPLOYMENT.md#image-tags-and-upgrades)。
