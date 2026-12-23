"use strict";
// Navigation is item metadata: `group` places an item in the desktop sidebar, `tab` on the phone tab
// bar, `more` on the phone 更多 page.
const NAV = [
  {url: "/ui", icon: "overview", label: "概览", view: Overview, group: "监控", tab: true},
  {url: "/ui/requests", icon: "requests", label: "请求", view: Requests, group: "监控", tab: true},
  {url: "/ui/accounts", icon: "layers", label: "订阅", view: Subscriptions, group: "资源", tab: true},
  {url: "/ui/keys", icon: "key", label: "API Key", view: ApiKeys, group: "资源", more: true},
  {url: "/ui/users", icon: "users", label: "用户", view: Users, group: "配置", more: true},
  {url: "/ui/settings", icon: "settings", label: "设置", view: Settings, group: "配置", more: true},
  {url: "/ui/system", icon: "activity", label: "系统", view: System, group: "配置", more: true},
  {url: "/ui#more", icon: "more", label: "更多", view: More, tab: true},
];
const NAV_GROUPS = [...new Set(NAV.map(i => i.group).filter(Boolean))];
function currentScreen({path, hash}) {
  if (path === "/ui" && hash === "more") return NAV.find(i => i.view === More);
  return NAV.find(n => n.url === path) || NAV[0];
}
const SCOPED = ["/ui", "/ui/requests"];
const TIME_OPTIONS = [["24h", "24 小时"], ["7d", "7 天"], ["30d", "30 天"]]
  .map(([value, ariaLabel]) => ({value, label: Scope.RANGE_LABEL[value], ariaLabel}));

// URL fixups before a render: legacy paths, and a time range for pages that use the scope.
function fixUrl() {
  Router.normalize();
  const c = Router.cur();
  if (!SCOPED.includes(c.path)) return;
  const q = c.query;
  if (Scope.RANGES[q.get("range")] || (/^\d+$/.test(q.get("from") || "") && /^\d+$/.test(q.get("to") || ""))) return;
  const stored = Store.get("ciallopa_range");
  q.set("range", Scope.RANGES[stored] ? stored : "24h");
  history.replaceState(null, "", c.path + "?" + q.toString() + location.hash);
}

const THEMES = ["system", "light", "dark"];
const THEME_LABEL = {system: "跟随系统", light: "浅色", dark: "深色"};
const THEME_ICON = {system: "theme-system", light: "sun", dark: "moon"};
const Theme = observable(THEMES.includes(Store.get("ciallopa_theme")) ? Store.get("ciallopa_theme") : "system");
function applyTheme(t) {
  if (t === "system") delete document.documentElement.dataset.theme;
  else document.documentElement.dataset.theme = t;
}

// ---------- sign-in forms ----------
// Real <form>s with standard autocomplete tokens, so password managers offer, save and update the
// right credential. A form stays mounted while it shows an error and unmounts only on success.
// Passwords are sent exactly as typed (never trimmed).
// `.`/`..` are URL dot-segments (the server rejects them too).
const USERNAME_RE = /^(?!\.\.?$)[a-z0-9._-]{1,32}$/;
const USERNAME_HELP = "1–32 位小写字母、数字或 . _ -";
const PASSWORD_RULES = "minlength: 12; maxlength: 256; required: lower; required: upper; required: digit; required: special;";
const PASSWORD_CLASSES = [["小写字母 a-z", c => c >= "a" && c <= "z"], ["大写字母 A-Z", c => c >= "A" && c <= "Z"],
  ["数字 0-9", c => c >= "0" && c <= "9"], ["符号或其他字符", c => !/^[A-Za-z0-9]$/.test(c)]];
// The same rule as the server: length in Unicode scalar values, and enough character classes.
function passwordCheck(pw, policy) {
  const chars = [...pw];
  const classes = PASSWORD_CLASSES.map(([label, test]) => [label, chars.some(test)]);
  const length = chars.length >= policy.min_length && chars.length <= policy.max_length;
  return {n: chars.length, length, classes, ok: length && classes.filter(c => c[1]).length >= policy.min_classes};
}

function RuleItem({ok, children}) {
  return html`<li class=${ok ? "t-ok" : "muted"}><${Icon} name=${ok ? "check" : "info"} /><span>${children}</span>
    <span class="sr-only">${ok ? "（已满足）" : "（未满足）"}</span></li>`;
}

// Live checklist of the server's password policy, plus the confirmation match.
function PasswordRules({policy, value, confirm}) {
  const c = passwordCheck(value, policy);
  const met = c.classes.filter(x => x[1]).length;
  return html`<ul class="pw-rules small" aria-label="密码要求">
    <${RuleItem} ok=${c.length}>长度 ${policy.min_length}–${policy.max_length} 个字符（当前 <span class="num">${c.n}</span>）</${RuleItem}>
    <${RuleItem} ok=${met >= policy.min_classes}>至少包含以下 ${policy.min_classes} 类字符</${RuleItem}>
    <li><ul class="pw-classes">${c.classes.map(([label, ok]) => html`<${RuleItem} key=${label} ok=${ok}>${label}</${RuleItem}>`)}</ul></li>
    <${RuleItem} ok=${!!value && value === confirm}>两次输入的密码一致</${RuleItem}>
  </ul>`;
}

// New password and its confirmation, with the rules (Setup and 修改密码).
function NewPassword({policy, value, confirm, onValue, onConfirm, label = "密码"}) {
  return html`<label class="field"><span class="field-l">${label}</span>
      <input class="input" name="new-password" type="password" autocomplete="new-password" required
        minlength=${policy.min_length} maxlength=${policy.max_length} passwordrules=${PASSWORD_RULES}
        value=${value} onInput=${e => onValue(e.currentTarget.value)} /></label>
    <label class="field"><span class="field-l">确认${label}</span>
      <input class="input" name="confirm-password" type="password" autocomplete="new-password" required
        value=${confirm} onInput=${e => onConfirm(e.currentTarget.value)} /></label>
    <${PasswordRules} policy=${policy} value=${value} confirm=${confirm} />`;
}

function AuthCard({title, sub, onSubmit, children}) {
  const notice = useObservable(Api.notice);
  return html`<div class="login"><form class="login-card" onSubmit=${onSubmit} novalidate>
    <header class="login-h"><img class="logo" src="/ui/logo.png" alt="" aria-hidden="true" />
      <h1 class="login-t">${title}</h1><span class="muted">ciallopa</span></header>
    ${notice && html`<div class="banner warn"><${Icon} name="alert" /><span>${notice}</span></div>`}
    ${sub && html`<p class="muted small">${sub}</p>`}
    ${children}
  </form></div>`;
}

// First run: create the root user. The reply carries the session, so the form unmounts into the app.
function Setup({policy}) {
  const [name, setName] = useState("");
  const [pw, setPw] = useState("");
  const [confirm, setConfirm] = useState("");
  const [err, setErr] = useState("");
  const [busy, setBusy] = useState(false);
  const username = name.trim().toLowerCase();
  const badName = !!username && !USERNAME_RE.test(username);
  const ready = USERNAME_RE.test(username) && passwordCheck(pw, policy).ok && pw === confirm;
  const submit = async e => {
    e.preventDefault();
    if (!ready || busy) return;
    setBusy(true);
    setErr("");
    try {
      const session = await Api.send("POST", "/admin/v1/session/setup", {username, password: pw});
      Api.setAuth(session, "", true);
    } catch (x) {
      setBusy(false);
      if (x.status === 409) {
        toast("管理员已由其他窗口创建，请直接登录", "info");
        Api.probe();
        return;
      }
      setErr(x.message);
    }
  };
  return html`<${AuthCard} title="创建管理员" onSubmit=${submit}
      sub="首次使用：创建拥有全部权限的 root 用户。之后可在「用户」页添加其他用户。">
    <label class="field"><span class="field-l">用户名</span>
      <input class="input" name="username" type="text" autocomplete="username" autocapitalize="off" spellcheck=${false}
        required maxlength="64" value=${name} onInput=${e => setName(e.currentTarget.value)} autofocus
        aria-invalid=${badName ? "true" : null} />
      <span class=${badName ? "field-e" : "field-h"}>${USERNAME_HELP}</span></label>
    <${NewPassword} policy=${policy} value=${pw} confirm=${confirm} onValue=${setPw} onConfirm=${setConfirm} />
    <div class="login-err" role="alert">${err}</div>
    <${Btn} kind="primary" type="submit" busy=${busy} disabled=${!ready}>创建并登录</${Btn}>
  </${AuthCard}>`;
}

function Login() {
  const [err, setErr] = useState("");
  const [busy, setBusy] = useState(false);
  const submit = async e => {
    e.preventDefault();
    const f = e.currentTarget.elements;
    const username = f.username.value.trim(), password = f.password.value;
    if (!username || !password) return setErr("请输入用户名和密码");
    setBusy(true);
    setErr("");
    try {
      const session = await Api.send("POST", "/admin/v1/session/login", {username, password});
      Api.setAuth(session, "", true);
    } catch (x) {
      setBusy(false);
      setErr(x.status === 401 ? "用户名或密码错误" : x.status === 429 ? "登录尝试过多，请稍后重试" : x.message);
    }
  };
  return html`<${AuthCard} title="登录" onSubmit=${submit}>
    <label class="field"><span class="field-l">用户名</span>
      <input class="input" name="username" type="text" autocomplete="username" autocapitalize="off" spellcheck=${false}
        required autofocus aria-describedby="login-err" /></label>
    <label class="field"><span class="field-l">密码</span>
      <input class="input" name="password" type="password" autocomplete="current-password" required
        aria-invalid=${err ? "true" : null} aria-describedby="login-err" /></label>
    <div class="login-err" id="login-err" role="alert">${err}</div>
    <${Btn} kind="primary" type="submit" busy=${busy}>登录</${Btn}>
    <p class="muted small">跨标签页保持登录，闲置或到期后自动退出</p>
  </${AuthCard}>`;
}

// The signed-in user's own password. The hidden username tells password managers whose entry to
// update. A wrong current password is shown here and keeps the session.
function ChangePassword({onClose}) {
  const auth = useSession();
  const policy = auth.password_policy;
  const [cur, setCur] = useState("");
  const [pw, setPw] = useState("");
  const [confirm, setConfirm] = useState("");
  const [err, setErr] = useState("");
  const ready = !!cur && passwordCheck(pw, policy).ok && pw === confirm;
  const [save, busy] = useAction(async () => {
    if (!ready) return;
    setErr("");
    try {
      await Api.send("POST", "/admin/v1/session/password", {current_password: cur, new_password: pw});
    } catch (e) {
      if (e.status === 400 && e.code === "invalid_current_password") return setErr("当前密码不正确");
      if (e.status === 422) return setErr("新密码不符合要求：" + e.message);
      if (e.status === 429) return setErr("尝试过多，请稍后重试");
      throw e;
    }
    toast("密码已修改，其他设备的登录已失效");
    onClose();
  }, "修改密码");
  return html`<${Layer} title="修改密码" cls="password-dialog" dirty=${!!(cur || pw || confirm)} dismissible=${!busy} onClose=${onClose}
    foot=${html`<${Btn} disabled=${busy} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" type="submit" form="change-password" busy=${busy} disabled=${!ready}>修改密码</${Btn}>`}>
    <form id="change-password" class="stack" onSubmit=${e => { e.preventDefault(); save(); }}>
      <input type="text" name="username" autocomplete="username" value=${auth.user?.username || ""} readonly tabindex="-1"
        class="sr-only" aria-hidden="true" />
      <label class="field"><span class="field-l">当前密码</span>
        <input class="input" name="current-password" type="password" autocomplete="current-password" required data-autofocus
          value=${cur} aria-invalid=${err === "当前密码不正确" ? "true" : null}
          onInput=${e => { setCur(e.currentTarget.value); setErr(""); }} /></label>
      <${NewPassword} label="新密码" policy=${policy} value=${pw} confirm=${confirm} onValue=${setPw} onConfirm=${setConfirm} />
      ${err && html`<span class="field-e" role="alert">${err}</span>`}
      <p class="small muted">修改后其他设备上的登录会失效，当前窗口保持登录。</p>
    </form>
  </${Layer}>`;
}
const PasswordDialog = observable(false);
const changePassword = () => PasswordDialog.set(true);

// badge: {n, title, tone?}; the count stays out of the link's name and is read as its description.
function NavItem({item, nav, badge, tab, scopeQuery}) {
  const href = SCOPED.includes(item.url) ? item.url + scopeQuery : item.url;
  const active = nav === item || (tab && item.view === More && !!nav.more);
  return html`<a class=${tab ? "tab-link" : "side-link"} href=${href} aria-current=${active ? "page" : null}
    aria-label=${item.label} title=${badge ? item.label + "：" + badge.title : item.label}><${Icon} name=${item.icon} />
    <span class="nav-t">${item.label}</span>${badge && html`<${Badge} ...${badge} />`}</a>`;
}

const Badge = ({n, tone}) => html`<span class=${cx("badge num", tone)}>${n}</span>`;

function TopBar({nav, scope, accounts}) {
  const auto = useObservable(AutoRefresh);
  const refresh = useObservable(Refresh);
  const [scrolled, setScrolled] = useState(false);
  useEffect(() => {
    const fn = () => setScrolled(scrollY > 0);
    fn();
    addEventListener("scroll", fn);
    return () => removeEventListener("scroll", fn);
  }, []);
  const toggle = () => {
    AutoRefresh.set(!auto);
    Store.set("ciallopa_auto", auto ? "0" : "1");
  };
  return html`<header class=${cx("topbar", scrolled && "scrolled")}>
    ${refresh.n > 0 && html`<div class="progress" key=${refresh.n} />`}
    <h1 class="page-t grow">${nav.label}</h1>
    ${scope && html`<${Seg} cls="time-range" label="时间范围" value=${scope.from === null ? scope.range : ""}
      onChange=${Scope.setRange} options=${TIME_OPTIONS} />`}
    ${scope && html`<${MultiFilter} key=${nav.url} s=${scope} accounts=${accounts} />`}
    <div class="refresh-group">
      <button type="button" class="auto-btn desktop" aria-pressed=${String(auto)}
        title=${auto ? "每 30 秒自动刷新，点击暂停" : "自动刷新已暂停，点击恢复"} onClick=${toggle}>
        <i class=${cx("dot", auto && "ok")} />${auto ? "自动刷新" : "已暂停"}</button>
      <${Btn} kind="ghost" size="sm" icon="refresh" title="刷新" aria-label="刷新" onClick=${() => refreshNow(true)} />
    </div>
  </header>`;
}

async function logout() {
  if (Router.guard() && !(await Router.guard()())) return;
  if (!(await ask({title: "退出登录？", body: "所有标签页将退出登录。", ok: "退出登录", danger: true}))) return;
  try {
    await Api.send("POST", "/admin/v1/session/logout");
    Api.setAuth(Api.signedOut(), "", true);
  } catch (e) {
    fail(e, "退出登录");
  }
}

function More({system, auth}) {
  const theme = useObservable(Theme);
  const auto = useObservable(AutoRefresh);
  return html`<div class="page more-page">
    <div class="group">${NAV.filter(i => i.more).map(i => html`<${LinkRow} key=${i.url} icon=${i.icon} title=${i.label} href=${i.url}
      value=${i.view === System && system ? system.title : null} />`)}</div>
    <${Section} title="当前用户">
      <div class="cell me-row"><${Icon} name="users" /><b class="grow trunc">${auth.user.username}</b><${RoleTag} role=${auth.user.role} /></div>
      <${LinkRow} icon="key" title="修改密码" onClick=${changePassword} />
    </${Section}>
    <${Section} title="外观与刷新">
      <div class="cell"><span class="grow">主题</span><${Seg} label="主题" value=${theme} onChange=${Theme.set}
        options=${THEMES.map(value => ({value, label: value === "system" ? "系统" : THEME_LABEL[value], ariaLabel: THEME_LABEL[value]}))} /></div>
      <div class="cell"><${Switch} row checked=${auto} label="每 30 秒自动刷新" onChange=${v => {
        AutoRefresh.set(v);
        Store.set("ciallopa_auto", v ? "1" : "0");
      }} /></div>
    </${Section}>
    <div class="group"><button type="button" class="cell cell-link t-err" onClick=${logout}><${Icon} name="logout" />退出登录</button></div>
  </div>`;
}

function Shell({auth}) {
  const route = Router.useRoute();
  const theme = useObservable(Theme);
  const changing = useObservable(PasswordDialog);
  const nav = currentScreen(route);
  const scope = SCOPED.includes(nav.url) ? Scope.read(route.query) : null;
  const lastQuery = useRef("");
  if (scope) {
    const time = scope.from === null ? {range: scope.range} : {from: scope.from, to: scope.to};
    lastQuery.current = Api.qs({...time, ...Scope.filters(scope)});
  }
  const [rail, setRail] = useState(Store.get("ciallopa_rail") === "1");
  const acc = useFetch(opts => Api.get("/admin/v1/accounts", opts), []);
  const accounts = acc.data?.accounts || [];
  // Shared by 系统 and the badge; 设置 reads its own copy when it opens and hands every reply back here.
  const config = useFetch(opts => Api.get("/admin/v1/config", opts), []);
  const relogin = accounts.filter(a => a.status === "token_invalid").length;
  const pending = config.data?.pending_restart?.length || 0, broken = config.data?.file_error ? 1 : 0;
  const system = pending + broken > 0 ? {n: pending + broken, tone: broken ? "" : "warn",
    title: [broken && "配置文件有错误", pending && pending + " 项待重启"].filter(Boolean).join("，")} : null;
  const badges = new Map([[Subscriptions, relogin > 0 ? {n: relogin, title: relogin + " 个需重新登录"} : null],
    [System, system], [More, system]]);
  const item = (it, tab) => html`<${NavItem} key=${it.url} item=${it} nav=${nav} tab=${tab} badge=${badges.get(it.view)}
    scopeQuery=${lastQuery.current} />`;
  const collapse = () => {
    Store.set("ciallopa_rail", rail ? null : "1");
    setRail(!rail);
  };
  const user = auth.user;
  useEffect(() => { document.title = nav.label + " · ciallopa"; }, [nav]);
  useEffect(() => () => PasswordDialog.set(false), []);
  return html`<div class=${cx("app", rail && "rail")} onClick=${onLink}>
    <a class="skip" href="#view">跳到正文</a>
    <aside class="side">
      <div class="brand"><img class="logo" src="/ui/logo.png" alt="" aria-hidden="true" /><span class="nav-t grow">ciallopa</span>
        <${Btn} kind="ghost" size="sm" cls="collapse" aria-label=${rail ? "展开侧栏" : "折叠侧栏"} icon="panel" onClick=${collapse} /></div>
      <nav class="side-nav" aria-label="主导航">
        ${NAV_GROUPS.map(g => html`<span class="nav-g" aria-hidden="true"><span>${g}</span></span>${NAV.filter(i => i.group === g).map(i => item(i))}`)}
        <div class="side-foot">
          <div class="side-user" title=${user.username + " · " + ROLE[user.role][0]}><${Icon} name="users" />
            <span class="nav-t row nowrap"><b class="trunc">${user.username}</b><${RoleTag} role=${user.role} /></span></div>
          <button type="button" class="side-link" title="修改密码" onClick=${changePassword}>
            <${Icon} name="key" /><span class="nav-t">修改密码</span></button>
          <button type="button" class="side-link" title=${"主题：" + THEME_LABEL[theme]}
            onClick=${() => Theme.set(THEMES[(THEMES.indexOf(theme) + 1) % THEMES.length])}>
            <${Icon} name=${THEME_ICON[theme]} /><span class="nav-t">主题：${THEME_LABEL[theme]}</span></button>
          <button type="button" class="side-link" title="退出登录" onClick=${logout}>
            <${Icon} name="logout" /><span class="nav-t">退出登录</span></button>
        </div>
      </nav>
    </aside>
    <div class="main">
      <${TopBar} nav=${nav} scope=${scope} accounts=${accounts} />
      <main id="view" class="view" tabindex="-1">
        <${nav.view} key=${nav.url} route=${route} acc=${acc} accounts=${accounts} config=${config} system=${system} auth=${auth} />
      </main>
    </div>
    <nav class="tabbar" aria-label="主导航">${NAV.filter(i => i.tab).map(i => item(i, true))}</nav>
    ${changing && html`<${ChangePassword} onClose=${() => PasswordDialog.set(false)} />`}
  </div>`;
}

function App() {
  const auth = useObservable(Api.auth);
  const meta = useObservable(Meta.state);
  const theme = useObservable(Theme);
  const ready = auth?.state === "ready";
  useEffect(() => {
    applyTheme(theme);
    Store.set("ciallopa_theme", theme === "system" ? null : theme);
  }, [theme]);
  useEffect(() => { Api.probe(); }, []);
  useEffect(() => {
    if (ready) Meta.load();
  }, [ready]);
  if (!auth || (ready && !meta.loaded)) return null;
  const screen = auth.state === "setup" ? html`<${Setup} policy=${auth.password_policy} />` :
    // Keyed by principal: a switched identity (e.g. root → viewer through another tab) remounts the whole
    // shell, so no page state, open Layer or SecretReveal of the previous identity survives.
    ready ? html`<${Shell} key=${Api.principal(auth)} auth=${auth} />` : html`<${Login} />`;
  return html`${screen}<${DialogHost} /><${ToastHost} />`;
}

fixUrl();
Router.onChange(fixUrl);
render(html`<${App} />`, document.getElementById("root"));
