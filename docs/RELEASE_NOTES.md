本次从 0.6.6 升级到 0.6.7，补齐 GPT-6.2 系列模型的 credit 费率，并按官方费率卡改为分模型的 Fast / Ultrafast 倍率。

**额度估算与 credit 费率**

- 新增 `gpt-6.2-sol`（50 / 2.5 / 250）、`gpt-6.2-astra`（200 / 10 / 1000）、`gpt-6.2-astra-law`（200 / 10 / 1000）与 `gpt-6-astra-law`（250 / 25 / 1250）的 Standard credit 费率（每 1M input / cached / output）。此前这些模型的请求只计入 API 价格，不计入 `credits_used` / `over_credits`，导致额度周期的容量估算偏低或缺失。
- Fast / Ultrafast 倍率改为按模型区分：旧模型保持额度 2.5× / 8×、点数 2× / 6×；GPT-6.2 Astra 与 Sol 为额度 2× / 6×，点数 2× / 3×（截至 2027-02-28 太平洋时间，之后为 2× / 6×）。GPT-6.2 Astra Law 仅有 Standard 费率。
- `codex-auto-review` 官方不计入套餐用量，仍不计 credit。

**升级说明**

本次无数据库 schema 或配置项变更，数据库仍为 schema v22，可从 0.6.6 直接平滑升级。升级后当前（未关闭）周期会按新费率重新计算；已关闭周期的估算已持久化，不会自动重算。

安装与备份方法见[部署指南](https://github.com/Seia-Yurizono/ciallopa/blob/v0.6.7/docs/DEPLOYMENT.md#image-tags-and-upgrades)。
