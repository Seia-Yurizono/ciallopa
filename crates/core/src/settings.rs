//! Live configuration: an atomically swappable snapshot of [`Config`], the settings schema
//! (which keys apply hot and which need a restart, which the management page may edit) and
//! helpers to flatten, diff and mask configs for the admin API.
use crate::config::{ApiKey, Config};
use arc_swap::ArcSwap;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The running configuration. Each [`SharedConfig::load`] returns a complete snapshot;
/// a reload swaps the pointer atomically. Retain request-scoped options explicitly across
/// awaits; live routing/error policies may read again at their documented boundaries.
#[derive(Debug)]
pub struct SharedConfig {
    cfg: ArcSwap<Config>,
    keys: ArcSwap<Vec<ApiKey>>,
}

impl SharedConfig {
    pub fn new(cfg: Config) -> Self {
        let keys = cfg.keys();
        Self {
            cfg: ArcSwap::from_pointee(cfg),
            keys: ArcSwap::from_pointee(keys),
        }
    }
    pub fn load(&self) -> Arc<Config> {
        self.cfg.load_full()
    }
    /// Resolved client keys of the current snapshot.
    pub fn keys(&self) -> Arc<Vec<ApiKey>> {
        self.keys.load_full()
    }
    pub fn store(&self, cfg: Config) {
        self.keys.store(Arc::new(cfg.keys()));
        self.cfg.store(Arc::new(cfg));
    }
}

impl From<Config> for SharedConfig {
    fn from(c: Config) -> Self {
        Self::new(c)
    }
}

/// When a saved change reaches the running process, and which open connections it touches.
/// Wire values are `hot`, `new_connection`, `ws_after_turn` and `restart`; every value except
/// `restart` is applied by the reload itself, so a client that only needs "restart or not"
/// compares against `restart`. The page reads the finer values to say what saving will do to
/// open WebSockets (docs/SETTINGS.md, "What applies when").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Read the next time the value is used (next request, decision, poll or stop signal).
    /// Running requests and open WebSockets are not interrupted.
    Hot,
    /// Like `Hot`, but an already-open client WebSocket keeps the value it connected with;
    /// new connections (and new HTTP requests, where the setting applies to HTTP) use the new one.
    NewConnection,
    /// Changes the effective egress: a WebSocket that is idle closes at once, one running a turn
    /// closes (1000) after that turn's terminal event; Codex reconnects on its next request.
    WsAfterTurn,
    /// Recorded as pending; takes effect after a restart.
    Restart,
}

#[derive(Debug, Clone, Serialize)]
pub struct Field {
    pub key: &'static str,
    pub kind: &'static str,
    pub section: &'static str,
    /// UI unit token, independent of the localized label.
    pub unit: Option<&'static str>,
    /// Inclusive scalar bounds. Cross-field constraints still apply at validation.
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub zero_off: bool,
    pub advanced: bool,
    pub effect: Effect,
    /// May be changed from the management page (`PUT /admin/v1/config`).
    pub editable: bool,
    pub secret: bool,
    /// Allowed values for `enum` kinds.
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub options: &'static [&'static str],
    /// Short label.
    pub desc: &'static str,
    /// One-line helper shown under the label: what it does, units, ranges, `0 = …`.
    pub help: &'static str,
    /// Per-option label and description for `enum` kinds that need them (same order as `options`).
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub choices: &'static [Choice],
}

/// One option of an `enum` setting as the management page presents it.
#[derive(Debug, Clone, Serialize)]
pub struct Choice {
    pub value: &'static str,
    pub label: &'static str,
    pub help: &'static str,
}

const fn c(value: &'static str, label: &'static str, help: &'static str) -> Choice {
    Choice { value, label, help }
}

impl Field {
    const fn number(mut self, unit: Option<&'static str>, min: f64, max: Option<f64>) -> Self {
        self.unit = unit;
        self.min = Some(min);
        self.max = max;
        self
    }

    const fn zero_off(mut self) -> Self {
        self.zero_off = true;
        self
    }

    const fn advanced(mut self) -> Self {
        self.advanced = true;
        self
    }
}

const fn f(
    key: &'static str,
    kind: &'static str,
    effect: Effect,
    editable: bool,
    section: &'static str,
    desc: &'static str,
    help: &'static str,
) -> Field {
    Field {
        key,
        kind,
        effect,
        editable,
        section,
        unit: None,
        min: None,
        max: None,
        zero_off: false,
        advanced: false,
        secret: false,
        options: &[],
        desc,
        help,
        choices: &[],
    }
}

use Effect::{Hot, NewConnection, Restart, WsAfterTurn};

/// Every config key, in file order.
pub const SCHEMA: &[Field] = &[
    f("listen", "string", Restart, false, "general", "监听地址", "ciallopa 接收客户端请求的监听地址和端口"),
    Field { secret: true, ..f("api_keys", "keys", Hot, false, "general", "API Key", "在「API Key」页管理客户端密钥、配额与可用订阅") },
    f("instance_id", "string", Restart, true, "general", "实例名", "写入每条用量记录；多个实例共用一个用量数据库时用于区分"),
    f("upstream", "string", Restart, true, "network", "上游地址", "ChatGPT 后端地址，通常无需修改").advanced(),
    f("auth_dir", "path", Restart, false, "general", "订阅文件目录", "每个订阅对应一个 JSON 文件；目录变化时自动重新扫描"),
    Field { secret: true, ..f("proxy_url", "string", WsAfterTurn, true, "network", "出口代理地址", "支持 http/https/socks5/socks5h（域名均由代理解析）；留空为直连") },
    f("proxy_enabled", "bool", WsAfterTurn, true, "network", "启用出口代理", "关闭后保留代理地址，改为直连"),
    f("ipv6", "bool", WsAfterTurn, true, "network", "允许 IPv6 出口", "开启后 IPv6 与 IPv4 竞速连接，关闭后只用 IPv4；直连和连接代理主机时均适用"),
    f("max_body_mb", "int", Hot, true, "forward", "请求体上限", "取值 1–4096 MiB，超过时直接拒绝；对下一个请求生效").number(Some("MiB"), 1.0, Some(4096.0)),
    f("max_buffered_body_mb", "int", Hot, true, "forward", "请求体缓冲总量", "在途 HTTP 请求体与 WebSocket 消息共享内存上限，超限等 1 秒后返回 503；0 为不限").number(Some("MiB"), 0.0, Some(65536.0)).zero_off(),
    f("max_inflight_requests", "int", Hot, true, "forward", "并发上限", "在途 HTTP 请求与活跃 WebSocket 轮次上限（空闲不计），超限返回 503；0 为不限").number(Some("count"), 0.0, None).zero_off(),
    f("ws_compression", "bool", NewConnection, true, "network", "客户端 WebSocket 压缩", "客户端请求 permessage-deflate 时启用（Codex 默认会请求）；对新连接生效").advanced(),
    f("ws_max_connections", "int", NewConnection, true, "forward", "WebSocket 连接上限", "客户端 WebSocket 并发连接上限（含空闲），超限握手返回 503 并回退 HTTP；0 为不限").number(Some("count"), 0.0, None).zero_off(),
    f("ws_max_message_mb", "int", NewConnection, true, "forward", "WebSocket 单条消息上限", "客户端单条解压消息上限（MiB），超限以 1009 关闭并让客户端改走 HTTP").number(Some("MiB"), 1.0, Some(4096.0)),
    f("shutdown_drain_secs", "int", Hot, true, "forward", "停止等待", "收到停止信号后等待在途请求完成的最长时间（秒），超时发送可重试中断").number(Some("s"), 0.0, Some(60.0)),
    Field { options: &["round-robin", "weighted-round-robin", "fill-first"], choices: &[c("round-robin", "轮询", "按名称顺序轮流分配，忽略权重"), c("weighted-round-robin", "加权轮询", "按权重比例分配，权重 0 不参与"), c("fill-first", "依次用满", "优先用排在最前的可用订阅")], ..f("routing.strategy", "enum", Hot, true, "routing", "订阅选择策略", "在最高优先级的可用订阅组中，为新会话分配订阅的方式") },
    f("routing.session_affinity", "bool", Hot, true, "routing", "会话亲和", "按会话与模型固定订阅；关闭后中途换订阅可能触发加密推理被拒"),
    f("routing.session_affinity_ttl", "duration", Hot, true, "routing", "亲和保持时长", "会话在该时长内没有新请求则解除绑定，每次请求重新计时；格式如 90s、30m、24h"),
    f("routing.session_affinity_subagents", "bool", Hot, true, "routing", "子代理沿用父会话订阅", "Codex 子代理使用父会话绑定的订阅；关闭后子代理按订阅选择策略单独选择订阅"),
    Field { options: &["quota", "any"], choices: &[c("quota", "仅额度或登录问题", "额度用尽、停用或登录失效时换绑"), c("any", "任何不可用", "原订阅不可用即换绑并保持")], ..f("routing.session_affinity_rebind_on", "enum", Hot, true, "routing", "何时换绑订阅", "绑定订阅暂时不可用时，本次请求总会改用其他订阅；此项决定是否同时更改会话绑定") },
    f("routing.quota_avoid_threshold", "float", Hot, true, "routing", "额度回避阈值", "新会话跳过任一窗口已用比例达标的订阅（如 0.8 = 80%）；0 为关闭，满额订阅仅兜底").number(None, 0.0, Some(1.0)).zero_off(),
    f("routing.cooldown_wait_secs", "int", Hot, true, "routing", "全部冷却时最长等待", "全部冷却但即将在此时间内恢复时等待（WebSocket 握手最多 10 秒）；0 为立即报错").number(Some("s"), 0.0, Some(120.0)).zero_off(),
    f("upstream_opts.stream_idle_timeout_secs", "int", NewConnection, true, "forward", "流空闲超时", "上游流无新数据超时；设得大于客户端自身超时（如 300 秒）时客户端会先断开").number(Some("s"), 0.0, None).advanced(),
    f("upstream_opts.response_header_timeout_secs", "int", Hot, true, "forward", "响应头等待上限", "单次 HTTP 尝试等待响应头超时，超时换订阅且不冷却；不限制流式生成").number(Some("s"), 1.0, Some(86400.0)).advanced(),
    f("upstream_opts.preparation_timeout_secs", "int", NewConnection, true, "forward", "准备阶段总预算", "单次请求或 WebSocket 轮次在重试、换订阅与等待上的总时间上限，耗尽返回 504").number(Some("s"), 1.0, Some(86400.0)),
    f("upstream_opts.max_attempts", "int", Hot, true, "forward", "换订阅重试次数", "首包前遇网络错误、408 或 5xx 最多换订阅次数（401–404/429 不计入）").number(Some("times"), 1.0, None),
    f("upstream_opts.transient_cooldown_secs", "int", Hot, true, "forward", "5xx 冷却", "连续 3 次 5xx 后的冷却时长（保留最后一个可用订阅）；0 为不冷却").number(Some("s"), 0.0, None).zero_off(),
    f("upstream_opts.overload_streak", "int", Hot, true, "forward", "过载冷却阈值", "同一订阅的同一模型连续过载达到该次数后冷却；保留最后一个已知支持该模型的可用订阅；0 = 不冷却").number(Some("times"), 0.0, None).zero_off(),
    f("upstream_opts.overload_cooldown_secs", "int", Hot, true, "forward", "过载冷却起始时长", "首次冷却时长，之后每次翻倍直至上限；出现正常输出后重置").number(Some("s"), 0.0, None),
    f("upstream_opts.overload_cooldown_max_secs", "int", Hot, true, "forward", "过载冷却上限", "翻倍后的最长冷却时间").number(Some("s"), 0.0, None),
    f("upstream_opts.overload_retry_wait_secs", "int", Hot, true, "forward", "过载同订阅重试等待", "没有其他可用订阅或全部 overloaded 时，等待约该时长后在同一订阅重试 1 次；0 = 不重试").number(Some("s"), 0.0, None).zero_off().advanced(),
    f("upstream_opts.deactivated_cooldown_secs", "int", Hot, true, "forward", "402 工作区停用冷却", "上游返回 402 deactivated_workspace 时换订阅，并按此时长冷却该订阅；0 = 不冷却").number(Some("s"), 0.0, None).zero_off(),
    f("upstream_opts.payment_required_cooldown_secs", "int", Hot, true, "forward", "其他 402 冷却", "付费或账单问题导致的 402：换订阅，并按此时长冷却该订阅；0 = 不冷却").number(Some("s"), 0.0, None).zero_off(),
    f("upstream_opts.not_found_cooldown_secs", "int", Hot, true, "forward", "404 模型冷却", "未明确不受支持的 404 模型冷却时长（明确不支持固定 12 小时）；0 为只换订阅").number(Some("s"), 0.0, None).zero_off(),
    f("upstream_opts.connect_timeout_secs", "int", NewConnection, true, "network", "连接超时", "连接上游或出口代理超过此时长视为网络错误").number(Some("s"), 0.0, None),
    f("upstream_opts.compress_requests", "bool", Hot, true, "network", "压缩请求体（zstd）", "以 zstd 压缩发往上游的 HTTP /responses 请求体（其他接口不压缩）").advanced(),
    f("upstream_opts.gzip_responses", "bool", Hot, true, "network", "上游响应压缩（gzip）", "HTTP /responses 向上游协商 gzip 并流式解压后返回；其他接口不变").advanced(),
    f("upstream_opts.cloudflare_cookies", "bool", Hot, true, "network", "按订阅保存 Cloudflare cookie", "在内存中按订阅保存上游基础设施 cookie，仅在该订阅的请求中回放，订阅之间不共享").advanced(),
    f("images.enabled", "bool", Hot, true, "images", "图片接口", "启用 /v1/images/* 与 /backend-api/codex/images/* 的四个原生 JSON POST 入口，关闭后立即拒绝所有图片路径"),
    f("images.default_originator", "string", Hot, true, "images", "默认来源标识", "仅在 /v1/images/* 请求缺少 originator 时补用").advanced(),
    f("images.default_user_agent", "string", Hot, true, "images", "默认 User-Agent", "仅在 /v1/images/* 请求未提供以 codex 开头的 User-Agent 时补用").advanced(),
    Field { options: &["error", "warn", "info", "debug", "trace"], ..f("log.level", "enum", Hot, true, "general", "日志级别", "设置了环境变量 RUST_LOG 时以其为准") },
    f("log.redact_emails", "bool", Hot, true, "general", "日志隐藏邮箱", "关闭后 stderr 保留邮箱原文；默认开启").advanced(),
    f("usage.enabled", "bool", Restart, true, "usage", "用量日志", "记录每个请求的订阅、模型、Token 和状态；概览页数据均来自此日志"),
    f("usage.path", "path", Restart, false, "usage", "用量数据库文件", "SQLite 文件，同目录下还有 -wal 和 -shm 文件"),
    f("usage.retention_days", "int", Hot, true, "usage", "明细保留天数", "更早的请求明细自动清除；0 = 永久保留").number(Some("days"), 0.0, None).zero_off(),
    f("usage.queue_size", "int", Restart, true, "usage", "写入队列长度", "转发路径与写入线程之间最多缓存的记录数；队列满时丢弃新记录").number(Some("count"), 1.0, None).advanced(),
    f("usage.batch_size", "int", Restart, true, "usage", "每批写入行数", "每个数据库事务最多写入的记录数").number(Some("count"), 1.0, None).advanced(),
    f("usage.flush_ms", "int", Restart, true, "usage", "写入最长等待", "不满一批时最多等待该时长后写入").number(Some("ms"), 0.0, None).advanced(),
    f("usage.prices", "path", Hot, false, "usage", "价格表文件", "用于估算参考费用，内容变化时自动重新加载"),
    f("ui.enabled", "bool", Restart, false, "ui", "管理页", "关闭后管理页面均不可用"),
    f("ui.users_path", "path", Restart, false, "ui", "用户数据库文件", "存储管理页登录用户与角色（SQLite），同目录下还有 -wal 和 -shm 文件"),
    f("ui.session_idle_ttl", "duration", Hot, true, "ui", "登录闲置时长", "至少 5m，不超过登录最长时长；自动刷新不续期"),
    f("ui.session_max_ttl", "duration", Hot, true, "ui", "登录最长时长", "自登录起计，最长 720h；时长支持 s、m、h"),
    f("ui.reset_credits_auto_lead_mins", "int", Hot, true, "ui", "自动使用提前量", "开启「快到期时自动使用」的订阅，在重置卡到期前该分钟数内自动用卡").number(Some("min"), 5.0, Some(1440.0)),
    f("ui.reset_credits_refresh_mins", "int", Hot, true, "ui", "重置卡后台刷新间隔", "后台随机轮询重置卡的最短间隔（分钟），与最长相同时为固定间隔；0 为仅手动").number(Some("min"), 0.0, Some(60.0)).zero_off(),
    f("ui.reset_credits_refresh_max_mins", "int", Hot, true, "ui", "重置卡后台刷新最长间隔", "0 = 与最短间隔相同（固定间隔）；否则不小于最短间隔，最大 60").number(Some("min"), 0.0, Some(60.0)),
    f("ui.quota_refresh_mins", "int", Hot, true, "ui", "自动查额度间隔", "对开启「自动查额度」的订阅后台随机查询的最短间隔（分钟）；0 为仅手动").number(Some("min"), 0.0, Some(60.0)).zero_off(),
    f("ui.quota_refresh_max_mins", "int", Hot, true, "ui", "自动查额度最长间隔", "0 = 与最短间隔相同（固定间隔）；否则不小于最短间隔，最大 60").number(Some("min"), 0.0, Some(60.0)),
];

pub fn field(key: &str) -> Option<&'static Field> {
    SCHEMA.iter().find(|f| f.key == key)
}

/// `{ "routing.strategy": "round-robin", ... }` for every schema key (`api_keys` stays a list).
pub fn flatten(c: &Config) -> BTreeMap<String, Value> {
    let v = serde_json::to_value(c).unwrap_or(Value::Null);
    let mut out = BTreeMap::new();
    for f in SCHEMA {
        let mut cur = &v;
        for part in f.key.split('.') {
            cur = cur.get(part).unwrap_or(&Value::Null);
        }
        out.insert(f.key.to_string(), cur.clone());
    }
    out
}

/// `sk-cpa-…abcd` style hint; never more than the last 4 characters.
pub fn key_hint(key: &str) -> String {
    let tail: String = key
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let head: String = key.chars().take(3).collect();
    format!("{head}…{tail}")
}

/// Value as shown by the admin API: client keys as label + hint, proxy password hidden.
pub fn mask(key: &str, v: &Value, c: Option<&Config>) -> Value {
    match key {
        "api_keys" => match c {
            Some(c) => Value::Array(
                c.keys()
                    .iter()
                    .map(|k| {
                        serde_json::json!({
                            "label": k.label,
                            "hint": key_hint(&k.key),
                            "quota_share_percent": k.quota_share_percent,
                            "allowed_accounts_count": k.allowed_accounts.as_ref().map(|a| a.len()),
                        })
                    })
                    .collect(),
            ),
            None => Value::String("<set>".into()),
        },
        "proxy_url" => Value::String(mask_proxy(v.as_str().unwrap_or_default())),
        _ => v.clone(),
    }
}

/// `socks5h://user:pass@host:1080` → `socks5h://***@host:1080` (username hidden too).
pub fn mask_proxy(u: &str) -> String {
    let Some((scheme, rest)) = u.split_once("://") else {
        return u.to_string();
    };
    match rest.rsplit_once('@') {
        Some((_cred, host)) => format!("{scheme}://***@{host}"),
        None => u.to_string(),
    }
}

/// Masked `{key: value}` map of a config.
pub fn masked_values(c: &Config) -> Map<String, Value> {
    flatten(c)
        .into_iter()
        .map(|(k, v)| {
            let m = mask(&k, &v, Some(c));
            (k, m)
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Change {
    pub key: String,
    /// Masked.
    pub old: Value,
    /// Masked.
    pub new: Value,
    pub effect: Effect,
}

/// Keys whose value differs, with masked old/new values.
pub fn diff(old: &Config, new: &Config) -> Vec<Change> {
    let (a, b) = (flatten(old), flatten(new));
    SCHEMA
        .iter()
        .filter(|f| a.get(f.key) != b.get(f.key))
        .map(|f| {
            let null = Value::Null;
            Change {
                key: f.key.to_string(),
                old: mask(f.key, a.get(f.key).unwrap_or(&null), Some(old)),
                new: mask(f.key, b.get(f.key).unwrap_or(&null), Some(new)),
                effect: effect_of(f, old, new),
            }
        })
        .collect()
}

/// The schema effect, except that an egress key which leaves the effective proxy unchanged
/// (an address edited while the proxy is off) moves no connection and stays `Hot`. `ipv6` always
/// counts as an egress change (`ClientPool::reconfigure`).
fn effect_of(field: &Field, old: &Config, new: &Config) -> Effect {
    let proxy_key = matches!(field.key, "proxy_url" | "proxy_enabled");
    if proxy_key && old.effective_proxy() == new.effective_proxy() {
        Effect::Hot
    } else {
        field.effect
    }
}

/// `new` with every restart-only key taken from `running`: what a reload can apply now.
pub fn effective(running: &Config, new: &Config) -> Config {
    let old = serde_json::to_value(running).expect("config serializes");
    let mut value = serde_json::to_value(new).expect("config serializes");
    for f in SCHEMA.iter().filter(|f| f.effect == Effect::Restart) {
        let pointer = format!("/{}", f.key.replace('.', "/"));
        *value.pointer_mut(&pointer).expect("schema path exists") =
            old.pointer(&pointer).expect("schema path exists").clone();
    }
    serde_json::from_value(value).expect("copying typed config fields preserves their types")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Labels and help are shown verbatim in the settings page: no U+FFFD from a bad edit.
    #[test]
    fn schema_text_has_no_replacement_char() {
        for f in SCHEMA {
            let mut texts = vec![f.desc, f.help];
            for c in f.choices {
                texts.extend([c.label, c.help]);
            }
            for t in texts {
                assert!(!t.contains('\u{FFFD}'), "{}: {t}", f.key);
            }
        }
    }

    #[test]
    fn schema_metadata_matches_defaults() {
        let values = flatten(&Config::default());
        for f in SCHEMA {
            assert!(matches!(
                f.section,
                "general" | "network" | "forward" | "routing" | "images" | "usage" | "ui"
            ));
            if let Some(value) = values[f.key].as_f64() {
                assert!(f.min.is_some_and(|min| min <= value), "{}", f.key);
                assert!(f.max.is_none_or(|max| value <= max), "{}", f.key);
                if f.zero_off {
                    assert_eq!(f.min, Some(0.0), "{}", f.key);
                }
            } else {
                assert!(
                    f.min.is_none() && f.max.is_none() && !f.zero_off,
                    "{}",
                    f.key
                );
            }
        }
    }

    #[test]
    fn retired_image_main_model_is_read_only_for_compatibility() {
        let old = Config::parse("[images]\nmain_model = 'legacy'").unwrap();
        assert_eq!(old.images.main_model, "legacy");
        assert!(serde_json::to_value(&old).unwrap()["images"]
            .get("main_model")
            .is_none());
        assert!(!SCHEMA.iter().any(|f| f.key == "images.main_model"));
        assert!(Config::parse("[images]\nmain_modle = 'typo'").is_err());
    }

    #[test]
    fn schema_covers_every_serialized_config_key() {
        fn leaves(v: &Value, pre: &str, out: &mut Vec<String>) {
            match v {
                Value::Object(m) => {
                    for (k, x) in m {
                        let p = if pre.is_empty() {
                            k.clone()
                        } else {
                            format!("{pre}.{k}")
                        };
                        leaves(x, &p, out);
                    }
                }
                _ => out.push(pre.to_string()),
            }
        }
        let mut l = vec![];
        leaves(
            &serde_json::to_value(Config::default()).unwrap(),
            "",
            &mut l,
        );
        let mut s: Vec<String> = SCHEMA.iter().map(|f| f.key.to_string()).collect();
        l.sort();
        s.sort();
        assert_eq!(l, s);
    }

    #[test]
    fn every_field_is_explained() {
        for f in SCHEMA {
            assert!(!f.help.is_empty(), "{} has no help", f.key);
            for t in [f.desc, f.help]
                .into_iter()
                .chain(f.choices.iter().map(|c| c.help))
            {
                // one sentence: no trailing 。; several: every one ends with 。
                let n = t.matches('。').count();
                assert!(n == 0 || (t.ends_with('。') && n >= 2), "{}: {t}", f.key);
            }
            if !f.choices.is_empty() {
                let v: Vec<&str> = f.choices.iter().map(|c| c.value).collect();
                assert_eq!(v, f.options, "{}", f.key);
            }
        }
    }

    #[test]
    fn schema_lists_users_path_after_enabled_and_drops_retired_flags() {
        let keys: Vec<&str> = SCHEMA.iter().map(|f| f.key).collect();
        let at = keys.iter().position(|k| *k == "ui.enabled").unwrap();
        assert_eq!(keys[at + 1], "ui.users_path");
        let users = field("ui.users_path").unwrap();
        assert!(!users.editable && users.effect == Effect::Restart);
        assert!(!keys.iter().any(|k| k.starts_with("ui.allow_")));
        let api = field("api_keys").unwrap();
        assert_eq!((api.desc, api.secret), ("API Key", true));
        assert_eq!(api.help, "在「API Key」页管理客户端密钥、配额与可用订阅");
    }

    #[test]
    fn key_mask_counts_the_allowlist_and_diff_still_sees_changes() {
        let parse = |allowed: &str| {
            Config::parse(&format!(
                "api_keys = ['sk-plain-0123456789abcdef', {{ label = 'r', key = 'sk-cpa-0123456789abcdef'{allowed} }}]"
            ))
            .unwrap()
        };
        let a = parse(", allowed_accounts = ['alice@example.com-plus']");
        let masked = masked_values(&a);
        let rows = masked["api_keys"].as_array().unwrap();
        let mut fields: Vec<&str> = rows[1]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort();
        assert_eq!(
            fields,
            [
                "allowed_accounts_count",
                "hint",
                "label",
                "quota_share_percent"
            ]
        );
        assert!(rows[0]["allowed_accounts_count"].is_null());
        assert_eq!(rows[1]["allowed_accounts_count"], 1);
        let b = parse(", allowed_accounts = ['bob@example.com-plus']");
        let d = diff(&a, &b);
        assert_eq!(d.len(), 1, "{d:?}");
        let text = serde_json::to_string(&d).unwrap();
        assert!(!text.contains("alice") && !text.contains("bob"), "{text}");
        assert_eq!(d[0].old[1]["allowed_accounts_count"], 1);
        assert_eq!(d[0].new[1]["allowed_accounts_count"], 1);
        let two = parse(", allowed_accounts = ['a', 'b']");
        assert_eq!(
            masked_values(&two)["api_keys"][1]["allowed_accounts_count"],
            2
        );
    }

    #[test]
    fn mask_proxy_hides_username() {
        assert_eq!(
            mask_proxy("socks5h://user:secretpw@host:1080"),
            "socks5h://***@host:1080"
        );
        assert_eq!(mask_proxy("http://onlyuser@h:1"), "http://***@h:1");
        assert_eq!(
            mask_proxy("socks5h://127.0.0.1:1080"),
            "socks5h://127.0.0.1:1080"
        );
        assert_eq!(mask_proxy(""), "");
    }

    #[test]
    fn effective_preserves_exactly_the_schema_restart_keys() {
        let running = Config::default();
        let mut new = serde_json::to_value(&running).unwrap();
        for field in SCHEMA {
            let pointer = format!("/{}", field.key.replace('.', "/"));
            if field.effect != Effect::Restart {
                continue;
            }
            let v = new.pointer_mut(&pointer).unwrap();
            *v = match &*v {
                Value::Bool(b) => Value::Bool(!b),
                Value::Number(n) => Value::from(n.as_u64().unwrap() + 1),
                Value::String(_) if field.key == "listen" => Value::from("127.0.0.1:2345"),
                Value::String(s) => Value::from(format!("{s}-changed")),
                _ => panic!(
                    "new restart field needs a non-default test value: {}",
                    field.key
                ),
            };
        }
        let new: Config = serde_json::from_value(new).unwrap();
        let copied = diff(&new, &effective(&running, &new));
        let actual: Vec<_> = copied.iter().map(|c| c.key.as_str()).collect();
        let expected: Vec<_> = SCHEMA
            .iter()
            .filter(|f| f.effect == Effect::Restart)
            .map(|f| f.key)
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn diff_masks_and_classifies() {
        let a = Config::parse("api_keys = [\"sk-cpa-0123456789abcdef\"]").unwrap();
        let mut b = a.clone();
        b.proxy_url = "socks5h://u:secretpw@h:1080".into();
        b.listen = "127.0.0.1:9999".parse().unwrap();
        let d = diff(&a, &b);
        assert_eq!(d.len(), 2);
        let s = serde_json::to_string(&d).unwrap();
        assert!(!s.contains("secretpw") && !s.contains("://u:") && s.contains("***@h"));
        assert_eq!(
            d.iter().find(|c| c.key == "listen").unwrap().effect,
            Effect::Restart
        );
        let m = serde_json::to_string(&masked_values(&a)).unwrap();
        assert!(!m.contains("0123456789abcdef") && m.contains("cdef"));
        let e = effective(&a, &b);
        assert_eq!(e.listen, a.listen);
        assert_eq!(e.proxy_url, b.proxy_url);
    }

    /// The settings page tells the operator what saving does to open WebSockets, so every
    /// connection-bound key must be classified on purpose; the effect is a required argument of
    /// every schema row, and this pins which rows are not plain `Hot`.
    /// Evidence per key: docs/SETTINGS.md "What applies when" and the code it cites.
    #[test]
    fn connection_bound_keys_are_classified() {
        let keys = |e: Effect| -> Vec<&str> {
            SCHEMA
                .iter()
                .filter(|f| f.effect == e)
                .map(|f| f.key)
                .collect()
        };
        assert_eq!(
            keys(Effect::WsAfterTurn),
            ["proxy_url", "proxy_enabled", "ipv6"]
        );
        assert_eq!(
            keys(Effect::NewConnection),
            [
                "ws_compression",
                "ws_max_connections",
                "ws_max_message_mb",
                "upstream_opts.stream_idle_timeout_secs",
                "upstream_opts.preparation_timeout_secs",
                "upstream_opts.connect_timeout_secs",
            ]
        );
    }

    #[test]
    fn effect_wire_values_stay_compatible() {
        let wire = |e: Effect| serde_json::to_value(e).unwrap();
        assert_eq!(wire(Effect::Hot), "hot");
        assert_eq!(wire(Effect::Restart), "restart");
        assert_eq!(wire(Effect::NewConnection), "new_connection");
        assert_eq!(wire(Effect::WsAfterTurn), "ws_after_turn");
    }

    #[test]
    fn egress_effect_follows_the_effective_proxy() {
        let effect = |old: &str, new: &str, key: &str| {
            let (a, b) = (Config::parse(old).unwrap(), Config::parse(new).unwrap());
            diff(&a, &b)
                .into_iter()
                .find(|c| c.key == key)
                .map(|c| c.effect)
        };
        // Address edited while the proxy is off: effective egress is still direct.
        assert_eq!(
            effect(
                "proxy_enabled = false",
                "proxy_enabled = false\nproxy_url = \"http://h:1\"",
                "proxy_url"
            ),
            Some(Effect::Hot)
        );
        // Switching an existing address on moves the egress.
        assert_eq!(
            effect(
                "proxy_url = \"http://h:1\"\nproxy_enabled = false",
                "proxy_url = \"http://h:1\"",
                "proxy_enabled"
            ),
            Some(Effect::WsAfterTurn)
        );
        assert_eq!(
            effect(
                "proxy_url = \"http://h:1\"",
                "proxy_url = \"http://h:2\"",
                "proxy_url"
            ),
            Some(Effect::WsAfterTurn)
        );
        assert_eq!(effect("", "ipv6 = true", "ipv6"), Some(Effect::WsAfterTurn));
    }

    #[test]
    fn response_compression_can_be_applied_without_restart() {
        let running = Config::parse("").unwrap();
        let changed = Config::parse("[upstream_opts]\ngzip_responses = false").unwrap();
        let changes = diff(&running, &changed);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].key, "upstream_opts.gzip_responses");
        assert_eq!(changes[0].effect, Effect::Hot);
        assert!(!effective(&running, &changed).upstream_opts.gzip_responses);
    }
}
