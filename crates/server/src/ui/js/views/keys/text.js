"use strict";
// API Keys view text: [中文, English] pairs split into the two dictionaries, so both languages always
// have the same keys. Prefix "apikeys." ("keys." is the shared shortcut dialog's). Terms per
// ui/README.md: 额度 = quota, 点数 = purchased credits.
const KeysText = (() => {
  const plural = (one, many) => v => (Number(v.n) === 1 ? one : many).replace("{n}", v.n);
  const PAIRS = {
    "apikeys.unlimited": ["不限", "Unlimited"],
    "apikeys.listSep": ["、", ", "],
    "apikeys.admin": ["管理", "Admin"],
    "apikeys.adminTip": ["admin = true：可使用管理接口", "admin = true: can use the management API"],
    "apikeys.current": ["当前", "This session"],
    "apikeys.currentTip": ["本页正在使用的 Key", "The key this page is signed in with"],
    "apikeys.keys.find": ["筛选 API Key 列表", "Filter the key list"],
    "apikeys.keys.move": ["在 Key 列表中下移 / 上移一行", "Move down / up the key list"],
    "apikeys.keys.open": ["打开当前行的 Key 详情", "Open the current key's details"],
    "apikeys.find.label": ["筛选 API Key", "Filter API Keys"],
    "apikeys.find.ph": ["按标签筛选", "Filter by label"],
    "apikeys.find.none": ["没有匹配的 API Key。", "No matching API Keys."],

    // read state
    "apikeys.err.read": ["读取 API Key 失败", "Could not read API Keys"],
    "apikeys.err.kept": ["显示的是 {time} 的数据", "showing data from {time}"],
    "apikeys.ro.title": ["配置只读", "Config is read-only"],
    "apikeys.ro.body": ["可以查看份额和用量，不能新建、修改或删除 Key。", "Shares and usage are shown; keys cannot be created, changed or deleted."],
    "apikeys.ro.how": ["在配置文件中设置 [ui] allow_config_write = true（该开关只能在配置文件中修改）。",
      "Set [ui] allow_config_write = true in the config file (that switch is file-only)."],
    "apikeys.usageOff.short": ["用量记录已关闭", "usage log off"],
    "apikeys.usageOff.body": ["用量记录已关闭（usage.enabled = false），不显示请求统计；份额仍按各账号的周期数据生效。",
      "The usage log is off (usage.enabled = false), so no request figures; shares still apply from each account's cycle data."],

    // summary
    "apikeys.sum.keys": ["个 API Key", plural("API Key", "API Keys")],
    "apikeys.sum.info": ["份额（quota_share_percent）限制一个 Key 在每个账号长重置周期（周 / 月）里最多能用的额度，5h 窗口不计入份额；" +
      "但账号任一额度窗口（含 5h）用满时，设有份额的 Key 不再使用该账号，不会动用点数。不限的 Key 不受这些限制。",
    "A share (quota_share_percent) caps how much of each account's long reset cycle (week / month) one key may use; the 5h " +
      "window does not count toward it. While any quota window of an account (5h included) is full, keys with a share skip " +
      "that account, so they never spend purchased credits. Unlimited keys are not limited by either."],
    "apikeys.sum.limited": ["设有份额 {n} 个", "{n} with a share"],
    "apikeys.sum.open": ["不限 {n} 个", "{n} unlimited"],
    "apikeys.sum.blocked": ["窗口内被份额拦截 {n} 次（含预热）", "{n} blocked by shares in this window (prewarm included)"],
    "apikeys.sum.updated": ["更新于 {time}", "updated {time}"],
    "apikeys.none": ["没有 API Key", "No API Keys"],
    "apikeys.noneBody": ["所有转发请求都会被拒绝。", "Every forwarded request is refused."],

    // columns
    "apikeys.col.share": ["份额", "Share"],
    "apikeys.col.pool": ["可用账号", "Accounts available"],
    "apikeys.col.blocked": ["被拦截", "Blocked"],
    "apikeys.pool.ok": ["可用", "available"],
    "apikeys.pool.out": ["份额用尽或额度已满", "share used up or quota full"],
    "apikeys.pool.of": ["{x} / {y} 可用", "{x} / {y} available"],
    "apikeys.siteShare": ["占 {p}", "{p} of all"],
    "apikeys.blockedTip": ["因份额用尽或账号额度窗口已满被拒绝的请求（key_account_cap，含 WS 预热），点击查看",
      "Requests refused because the share was used up or an account's quota window was full (key_account_cap, WS prewarm " +
      "included); click to list them"],

    // drawer: policy
    "apikeys.pol.title": ["份额规则", "Share policy"],
    "apikeys.pol.limited": ["这个 Key 最多使用首次观测各账号长周期时剩余额度的 {v}%。修改份额后，本周期已归属该 Key 的用量仍计入新上限。",
      "This key can use {v}% of the quota left when we first observed each account’s long cycle. Usage already attributed to " +
      "this key in that cycle counts toward the new limit."],
    "apikeys.pol.unlimited": ["不限：这个 Key 可以用完任何账号的额度。", "Unlimited: this key may use all of any account's quota."],
    "apikeys.pol.full": ["100% 表示最多用完账号包含的长周期额度，不会因此动用点数。",
      "100% means up to all of the account's included long-cycle quota, never purchased credits."],
    "apikeys.pol.info": ["首次观测账号的长周期（周 / 月）时，以已用比例为起点。若当时已用 20%，50% 份额可用本周期总额度的 40%。" +
      "之后修改份额会保留起点，该 Key 本周期已归属的用量计入新上限。没有周期数据的账号不受限制。份额允许约 5% 的超出。" +
      "另外，账号任一额度窗口（含 5h）用满时，设有份额的 Key 也不使用该账号，不会动用点数。",
    "The first observation of each account’s weekly or monthly cycle sets the baseline. At 20% used, a 50% share allows 40% " +
      "of the full quota. Editing a share keeps that baseline and counts the key’s usage in this cycle against the new limit. " +
      "Accounts without cycle data are unlimited. Shares may overshoot by about 5%. Separately, while any quota window of an " +
      "account (5h included) is full, keys with a share skip it, so they never spend purchased credits."],

    // drawer: accounts
    "apikeys.acc.title": ["各账号本周期", "This cycle per account"],
    "apikeys.acc.info": ["条形 = 这个 Key 本周期用掉的账号额度；竖线 = 它的份额上限。", "Bar: this key's use of the account's quota " +
      "this cycle; tick: its share cap."],
    "apikeys.acc.aria": ["本周期已用", "Used this cycle"],
    "apikeys.acc.cap": ["份额上限 {b}", "Share cap {b}"],
    "apikeys.acc.used": ["已用 {u} / {b}", "Used {u} / {b}"],
    "apikeys.acc.usedBase": ["已用 {u} / {b} · 起点剩 {d}", "Used {u} / {b} · {d} left at baseline"],
    "apikeys.acc.usedOnly": ["已用 {u}", "Used {u}"],
    "apikeys.acc.reset": ["{time} 重置（{d} 后）", "resets {time} (in {d})"],
    "apikeys.acc.open": ["没有进行中的长周期数据，不受份额限制。", "No live long-cycle data; the share does not limit it."],
    "apikeys.acc.full": ["账号有额度窗口（含 5h）已用满：设有份额的 Key 在重置前不使用此账号，不会动用点数。",
      "A quota window of this account (5h included) is full: keys with a share skip it until it resets, so they never " +
      "spend purchased credits."],
    "apikeys.acc.noRead": ["账号列表读取失败。", "Could not read the accounts."],
    "apikeys.acc.none": ["没有可用的账号。", "No usable accounts."],
    "apikeys.st.cooling": ["账号冷却中", "Cooling down"],
    "apikeys.st.ok": ["可用", "Available"],
    "apikeys.st.out": ["份额已用尽", "Share used up"],
    "apikeys.st.full": ["额度窗口已满", "Quota window full"],
    "apikeys.st.open": ["不受限", "Not limited"],

    // drawer: usage
    "apikeys.use.title": ["用量", "Usage"],
    "apikeys.use.info": ["按顶部选择的时间范围统计。", "For the time range chosen at the top."],
    "apikeys.use.cached": ["缓存 {n}", "{n} cached"],
    "apikeys.use.failures": ["{n} 次失败", "{n} failed"],
    "apikeys.use.all": ["查看请求", "View requests"],
    "apikeys.use.blocked": ["查看被拦截的请求", "View blocked requests"],

    // edit
    "apikeys.edit.title": ["{l} 的份额", "Share of {l}"],
    "apikeys.edit.label": ["{l} 的份额（1–100，留空为不限）", "Share of {l} (1–100, empty = unlimited)"],
    "apikeys.edit.tip": ["修改 {l} 的份额", "Change the share of {l}"],
    "apikeys.edit.err": ["请输入 1–100 的整数，或留空表示不限", "Enter a whole number 1–100, or leave it empty for unlimited"],
    "apikeys.edit.cooling": ["冷却中 {n} 个", "{n} cooling down"],
    "apikeys.edit.outList": ["份额用尽或额度已满：{names}", "share used up or quota full: {names}"],
    "apikeys.saving": ["保存中…", "Saving…"],
    "apikeys.saved": ["{l} 的份额已改为 {v}", "Share of {l} set to {v}"],
    "apikeys.restored": ["{l} 的份额已恢复为 {v}", "Share of {l} restored to {v}"],
    "apikeys.reloadFailed": ["配置已变更，重新读取失败。请刷新后再试。", "The config changed and reload failed. Refresh before retrying."],
    "apikeys.conflict": ["配置文件已被修改，已重新读取，请确认后再试", "The config file changed; it was read again, check and retry"],

    // create
    "apikeys.new": ["新建 API Key", "New API Key"],
    "apikeys.label": ["标签", "Label"],
    "apikeys.labelPh": ["如 phone", "e.g. phone"],
    "apikeys.labelHint": ["新 Key 由服务端生成，可转发请求和查看用量，没有管理权限。", "The server generates the key. It can forward " +
      "requests and read usage, without admin rights."],
    "apikeys.new.shareHint": ["1–100，留空为不限", "1–100; empty = unlimited"],
    "apikeys.create": ["生成", "Generate"],
    "apikeys.creating": ["生成中…", "Generating…"],
    "apikeys.createdTitle": ["新的 API Key", "New API Key"],
    "apikeys.once": ["只显示这一次，之后无法再次查看。请立即复制保存。", "Shown only this once and never again. Copy it now."],
    "apikeys.copied": ["已复制新 Key", "New key copied"],
    "apikeys.copyFail": ["复制失败，请手动选择复制", "Copy failed; select and copy it by hand"],
    "apikeys.savedIt": ["我已保存", "I saved it"],

    // delete
    "apikeys.maint": ["维护", "Maintenance"],
    "apikeys.del": ["删除", "Delete"],
    "apikeys.del.title": ["删除 Key {l}？", "Delete key {l}?"],
    "apikeys.del.body": ["使用它的客户端会立即无法访问，此操作会写回配置文件。要恢复只能生成新 Key 并更新客户端。",
      "Clients using it lose access at once; this writes back to the config file. The only way back is a new key and updated clients."],
    "apikeys.del.currentTip": ["这是本页正在使用的 Key，不能在这里删除。", "This page is signed in with this key; it cannot be deleted here."],
    "apikeys.deleted": ["已删除 Key {l}", "Deleted key {l}"],
  };

  const zh = {}, en = {};
  for (const k in PAIRS) {
    zh[k] = PAIRS[k][0];
    en[k] = PAIRS[k][1];
  }
  I18n.add("zh", zh);
  I18n.add("en", en);
  return {PAIRS};
})();
