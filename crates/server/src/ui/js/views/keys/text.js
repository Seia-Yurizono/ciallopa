"use strict";
// Users view text (/ui/keys; one user = one API Key): [中文, English] pairs split into the two
// dictionaries, so both languages always have the same keys. Prefix "apikeys." ("keys." is the shared
// shortcut dialog's). Terms per ui/README.md: 订阅 = subscription, 订阅额度 / 额度 = included quota,
// 加购点数 = purchased credits, 份额 = share, 重置窗口 = reset window, 时段 = range.
const KeysText = (() => {
  const plural = (one, many) => v => (Number(v.n) === 1 ? one : many).replace("{n}", v.n);
  const PAIRS = {
    "apikeys.unlimited": ["不限", "Unlimited"],
    "apikeys.listSep": ["、", ", "],
    "apikeys.admin": ["管理", "Admin"],
    "apikeys.adminTip": ["管理员：admin = true，可使用管理接口", "Admin: admin = true, can use the management API"],
    "apikeys.current": ["当前", "This session"],
    "apikeys.currentTip": ["本页正在使用的 API Key", "The API Key this page is signed in with"],
    "apikeys.keys.move": ["在用户列表中下移 / 上移一行", "Move down / up the user list"],
    "apikeys.keys.open": ["打开当前行的用户详情", "Open the current user's details"],
    "apikeys.keys.find": ["筛选用户列表", "Filter the user list"],
    "apikeys.find.label": ["筛选用户", "Filter users"],
    "apikeys.find.ph": ["按标签、管理员身份或份额筛选", "Filter by label, admin status or share"],
    "apikeys.find.none": ["没有匹配的用户。", "No matching users."],

    // read state
    "apikeys.err.read": ["读取用户失败", "Could not read users"],
    "apikeys.err.kept": ["显示的是 {time} 的数据", "showing data from {time}"],
    "apikeys.ro.title": ["配置只读", "Config is read-only"],
    "apikeys.ro.body": ["可以查看份额和用量，不能新建、修改或删除用户。", "Shares and usage are shown; users cannot be created, changed or deleted."],
    "apikeys.ro.how": ["在配置文件中设置 [ui] allow_config_write = true（该开关只能在配置文件中修改）。",
      "Set [ui] allow_config_write = true in the config file (that switch is file-only)."],
    "apikeys.usageOff.short": ["用量记录已关闭", "usage log off"],
    "apikeys.usageOff.body": ["用量记录已关闭（usage.enabled = false），不显示请求统计；份额仍按各订阅的周期数据生效。",
      "The usage log is off (usage.enabled = false), so no request figures; shares still apply from each subscription's cycle data."],

    // summary
    "apikeys.sum.keys": ["个用户", plural("user", "users")],
    "apikeys.sum.info": ["每个用户对应一个 API Key。份额（quota_share_percent）限制一个用户在每个订阅的长重置周期（周 / 月）里最多能用的" +
      "订阅额度，5h 重置窗口不计入份额；但订阅任一重置窗口（含 5h）用满时，设有份额的用户不再使用该订阅，不会动用加购点数。" +
      "不限的用户不受这些限制。",
    "Each user is one API Key. A share (quota_share_percent) caps how much of each subscription's included quota one user may " +
      "use per long reset window (week / month); the 5h window does not count toward it. While any reset window of a subscription " +
      "(5h included) is full, users with a share skip it, so they never spend purchased credits. Unlimited users are not limited " +
      "by either."],
    "apikeys.sum.limited": ["设有份额 {n} 个", "{n} with a share"],
    "apikeys.sum.open": ["不限 {n} 个", "{n} unlimited"],
    "apikeys.sum.blocked": ["所选时段内超额拦截 {n} 次（含预热）", "{n} capped in this range (prewarm included)"],
    "apikeys.sum.updated": ["更新于 {time}", "updated {time}"],
    "apikeys.none": ["没有用户", "No users"],
    "apikeys.noneBody": ["没有任何 API Key，所有转发请求都会被拒绝。", "There is no API Key, so every forwarded request is refused."],

    // table
    "apikeys.note": ["份额为各订阅当前长重置周期快照 · 消耗量与请求统计所选时段",
      "Shares: snapshot of each subscription's current long reset window · spend and requests: the selected range"],
    "apikeys.lg.own": ["本人已用", "Used by this user"],
    "apikeys.lg.tick": ["可达上限", "Reachable limit"],
    "apikeys.lg.hatch": ["暂不可达", "Out of reach"],
    "apikeys.col.user": ["用户", "User"],
    "apikeys.col.share": ["份额", "Share"],
    "apikeys.col.use": ["已用份额", "Share used"],
    "apikeys.col.useInfo": ["条形 = 本人本周期已用的份额（所有可用订阅合计，按各订阅额度容量加权）；竖线 = 其他用户也在用、" +
      "订阅剩余额度不够时最多还能用到的位置，右侧斜纹部分暂时用不到。≈ 表示按估算容量加权。",
    "Bar: share used this cycle by this user (all routable subscriptions, weighted by each one's estimated capacity). Tick: the " +
      "furthest it can still get when others use the same subscriptions; the hatched rest is out of reach for now. ≈ = weighted " +
      "by estimated capacity."],
    "apikeys.col.credits": ["Credits", "Credits"],
    "apikeys.col.cost": ["参考费用", "Est. cost"],
    "apikeys.col.spend": ["消耗量", "Spend"],
    "apikeys.col.spendTip": ["消耗量：{now}（点击改为 {next}）", "Spend: {now} (click for {next})"],
    "apikeys.col.fail": ["失败", "Failed"],
    "apikeys.col.failTip": ["所选时段内失败的请求（计入失败率，含被份额拦截的）", "Failed requests in the selected range (counted in " +
      "the error rate; capped ones included)"],
    "apikeys.col.blocked": ["其中拦截", "Capped"],
    "apikeys.blockedTip": ["超额拦截：因份额用尽或订阅重置窗口已满被拒绝的请求（key_account_cap，HTTP 429，含 WS 预热），点击查看",
      "Capped: requests refused because the share was used up or a subscription's reset window was full (key_account_cap, " +
      "HTTP 429, WS prewarm included); click to list them"],

    // the share bar
    "apikeys.bar.aria": ["已用份额 {v}", "Share used {v}"],
    "apikeys.bar.own": ["本人已用 {v}", "Used by this user {v}"],
    "apikeys.bar.ownRange": ["本人已用 {lo}–{hi}（缺少订阅额度容量，无法精确合并）", "Used by this user {lo}–{hi} (subscription capacity " +
      "missing, cannot combine exactly)"],
    "apikeys.bar.weighted": ["按估算容量加权：约 {a} / {d} credits", "Weighted by estimated capacity: about {a} / {d} credits"],
    "apikeys.bar.reach": ["可达上限 {v}：其余部分因订阅额度已被他人用掉，暂时用不到", "Reachable limit {v}: the rest is out of reach " +
      "because others used the subscriptions' quota"],
    "apikeys.bar.reachRange": ["可达上限 {lo}–{hi}", "Reachable limit {lo}–{hi}"],
    "apikeys.bar.unlimited": ["不限份额：不受份额限制", "Unlimited: no share limit"],
    "apikeys.bar.attr": ["本周期归属：{list}", "This cycle: {list}"],
    "apikeys.bar.none": ["没有可用的订阅", "No routable subscription"],
    "apikeys.bar.open": ["{n} 个订阅没有进行中的长周期数据，不受份额限制，无法给出整体比例", "{n} subscriptions have no live " +
      "long-cycle data and are not limited, so there is no whole-pool figure"],
    "apikeys.bar.zero": ["所有订阅都没有可分配的额度（长周期已用满）", "No subscription has quota left to share (long cycles used up)"],
    "apikeys.bar.lock": ["所有订阅都已用尽（本人份额用完或长周期额度已满）", "Every subscription is out (own share used up or long " +
      "cycle full)"],
    "apikeys.bar.alert": ["部分订阅已用尽，或份额被他人挤占", "Some subscriptions are out, or others squeeze the share"],
    "apikeys.bar.clock": ["有订阅冷却中或 5h 重置窗口已满，恢复后自动可用", "Some subscriptions are cooling down or their 5h window is " +
      "full; they return by themselves"],
    "apikeys.bar.spent": ["本人份额已用尽", "Own share used up"],

    // spend cell
    "apikeys.sp.unknownCredits": ["{n} 个请求的 Credits 未知，未计入", "{n} requests with unknown credits are not included"],
    "apikeys.sp.unknownPrice": ["{n} 个请求未定价，未计入参考费用", "{n} requests are unpriced and not in the est. cost"],
    "apikeys.sp.tokens": ["Token {t}（输入 {i} · 缓存 {c} · 输出 {o}）", "Tokens {t} (input {i} · cached {c} · output {o})"],
    "apikeys.siteShare": ["占全站 {p}", "{p} of all"],
    "apikeys.failRate": ["失败率 {p}", "error rate {p}"],

    // drawer: policy
    "apikeys.pol.title": ["份额规则", "Share policy"],
    "apikeys.pol.limited": ["这个用户最多使用首次观测各订阅长周期时剩余额度的 {v}%。修改份额后，本周期已归属该用户的用量仍计入新上限。",
      "This user can use {v}% of the quota left when we first observed each subscription’s long cycle. Usage already " +
      "attributed to this user in that cycle counts toward the new limit."],
    "apikeys.pol.unlimited": ["不限：这个用户可以用完任何订阅的额度。", "Unlimited: this user may use all of any subscription's quota."],
    "apikeys.pol.full": ["100% 表示最多用完订阅包含的长周期额度，不会因此动用加购点数。",
      "100% means up to all of the subscription's included long-cycle quota, never purchased credits."],
    "apikeys.pol.info": ["首次观测订阅的长周期（周 / 月）时，以已用比例为起点。若当时已用 20%，50% 份额可用本周期总额度的 40%。" +
      "之后修改份额会保留起点，该用户本周期已归属的用量计入新上限。没有周期数据的订阅不受限制。份额允许约 5% 的超出。" +
      "另外，订阅任一重置窗口（含 5h）用满时，设有份额的用户也不使用该订阅，不会动用加购点数。",
    "The first observation of each subscription’s weekly or monthly cycle sets the baseline. At 20% used, a 50% share allows " +
      "40% of the full quota. Editing a share keeps that baseline and counts the user’s usage in this cycle against the new " +
      "limit. Subscriptions without cycle data are unlimited. Shares may overshoot by about 5%. Separately, while any reset " +
      "window of a subscription (5h included) is full, users with a share skip it, so they never spend purchased credits."],

    // drawer: subscriptions
    "apikeys.acc.title": ["各订阅本周期", "This cycle per subscription"],
    "apikeys.acc.info": ["条形 = 这个用户本周期用掉的订阅额度；竖线 = 它的份额上限。", "Bar: this user's use of the " +
      "subscription's quota this cycle; tick: its share cap."],
    "apikeys.acc.aria": ["本周期已用", "Used this cycle"],
    "apikeys.acc.cap": ["份额上限 {b}", "Share cap {b}"],
    "apikeys.acc.used": ["已用 {u} / {b}", "Used {u} / {b}"],
    "apikeys.acc.usedBase": ["已用 {u} / {b} · 起点剩 {d}", "Used {u} / {b} · {d} left at baseline"],
    "apikeys.acc.usedOnly": ["已用 {u}", "Used {u}"],
    "apikeys.acc.credits": ["{n} credits", "{n} credits"],
    "apikeys.acc.reset": ["{time} 重置（{d} 后）", "resets {time} (in {d})"],
    "apikeys.acc.open": ["没有进行中的长周期数据，不受份额限制。", "No live long-cycle data; the share does not limit it."],
    "apikeys.acc.full": ["订阅有重置窗口（含 5h）已用满：设有份额的用户在重置前不使用此订阅，不会动用加购点数。",
      "A reset window of this subscription (5h included) is full: users with a share skip it until it resets, so they never " +
      "spend purchased credits."],
    "apikeys.acc.noRead": ["订阅列表读取失败。", "Could not read the subscriptions."],
    "apikeys.acc.none": ["没有可用的订阅。", "No usable subscriptions."],
    "apikeys.st.cooling": ["冷却中", "Cooling down"],
    "apikeys.st.ok": ["可用", "Available"],
    "apikeys.st.out": ["份额已用尽", "Share used up"],
    "apikeys.st.full": ["重置窗口已满", "Reset window full"],
    "apikeys.st.open": ["不受限", "Not limited"],
    "apikeys.pool.of": ["{x} / {y} 可用", "{x} / {y} available"],

    // drawer: usage
    "apikeys.use.title": ["所选时段用量", "Usage in the selected range"],
    "apikeys.use.info": ["按顶部选择的时段统计。", "For the range chosen at the top."],
    "apikeys.use.unknownCredits": ["另有 {n} 个请求 Credits 未知", "plus {n} requests with unknown credits"],
    "apikeys.use.unknownPrice": ["另有 {n} 个请求未定价", "plus {n} unpriced requests"],
    "apikeys.use.tokens": ["输入 {i} · 缓存 {c} · 输出 {o}", "input {i} · cached {c} · output {o}"],
    "apikeys.use.all": ["查看请求", "View requests"],
    "apikeys.use.blocked": ["查看被拦截的请求", "View capped requests"],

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
    "apikeys.new": ["新建用户", "New user"],
    "apikeys.label": ["用户名", "Name"],
    "apikeys.labelPh": ["如 phone", "e.g. phone"],
    "apikeys.labelHint": ["即配置中的 label。服务端为该用户生成 API Key，可转发请求和查看用量，没有管理权限。", "The label in the " +
      "config. The server generates the user's API Key; it can forward requests and read usage, without admin rights."],
    "apikeys.new.shareHint": ["1–100，留空为不限", "1–100; empty = unlimited"],
    "apikeys.create": ["生成 API Key", "Generate API Key"],
    "apikeys.creating": ["生成中…", "Generating…"],
    "apikeys.createdTitle": ["新用户的 API Key", "The new user's API Key"],
    "apikeys.once": ["API Key 只显示这一次，之后无法再次查看。请立即复制保存。", "The API Key is shown only this once and never again. " +
      "Copy it now."],
    "apikeys.copied": ["已复制 API Key", "API Key copied"],
    "apikeys.copyFail": ["复制失败，请手动选择复制", "Copy failed; select and copy it by hand"],
    "apikeys.savedIt": ["我已保存", "I saved it"],

    // delete
    "apikeys.maint": ["维护", "Maintenance"],
    "apikeys.del": ["删除", "Delete"],
    "apikeys.del.title": ["删除用户 {l}？", "Delete user {l}?"],
    "apikeys.del.body": ["使用其 API Key 的客户端会立即无法访问，此操作会写回配置文件。要恢复只能新建用户并更新客户端。",
      "Clients using its API Key lose access at once; this writes back to the config file. The only way back is a new user and " +
      "updated clients."],
    "apikeys.del.currentTip": ["本页正在使用这个用户的 API Key，不能在这里删除。", "This page is signed in with this user's API Key; " +
      "it cannot be deleted here."],
    "apikeys.deleted": ["已删除用户 {l}", "Deleted user {l}"],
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
