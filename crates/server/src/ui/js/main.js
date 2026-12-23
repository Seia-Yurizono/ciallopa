"use strict";
const NAV = [
  {url: "/ui", icon: "overview", label: "概览", view: Overview},
  {url: "/ui/requests", icon: "requests", label: "请求", view: Requests},
  {url: "/ui/accounts", icon: "layers", label: "订阅", view: Subscriptions},
  {url: "/ui/accounts?tab=keys", icon: "users", label: "用户", view: Users},
  {url: "/ui/settings", icon: "settings", label: "设置", view: Settings},
  {url: "/ui/system", icon: "activity", label: "系统", view: System},
  {url: "/ui#more", icon: "more", label: "更多", view: More},
];
// The sidebar in pairs: heading, index of its first entry.
const NAV_GROUPS = [["监控", 0], ["资源", 2], ["配置", 4]];
function currentScreen({path, query, hash}) {
  if (path === "/ui" && hash === "more") return NAV[6];
  if (path === "/ui/accounts" && query.get("tab") === "keys") return NAV[3];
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

function Login() {
  const notice = useObservable(Api.notice);
  const [err, setErr] = useState("");
  const [busy, setBusy] = useState(false);
  const submit = async e => {
    e.preventDefault();
    const key = e.currentTarget.elements.key.value.trim();
    if (!key) return setErr("请输入 API Key");
    setBusy(true);
    setErr("");
    try {
      await Api.send("POST", "/admin/v1/session/login", {key});
      Api.setAuth(true, "", true);
    } catch (x) {
      setErr(x.status === 401 ? "API Key 无效" : x.status === 403 ? "需要管理员 API Key" :
        x.status === 429 ? "登录尝试过多，请稍后重试" : x.message);
    } finally {
      setBusy(false);
    }
  };
  return html`<div class="login"><form class="login-card" onSubmit=${submit} novalidate>
    <header class="login-h"><img class="logo" src="/ui/logo.png" alt="" aria-hidden="true" />
      <h1 class="login-t">管理员登录</h1><span class="muted">ciallopa</span></header>
    ${notice && html`<div class="banner warn"><${Icon} name="alert" /><span>${notice}</span></div>`}
    <label class="field"><span class="field-l">API Key</span>
      <input class="input" name="key" type="password" placeholder="sk-…" autocomplete="current-password"
        spellcheck="false" autocapitalize="off" autofocus aria-invalid=${err ? "true" : null} aria-describedby="login-err" /></label>
    <div class="login-err" id="login-err" role="alert">${err}</div>
    <${Btn} kind="primary" type="submit" busy=${busy}>登录</${Btn}>
    <p class="muted small">跨标签页保持登录，闲置或到期后自动退出</p>
  </form></div>`;
}

// badge: {n, title, tone?}; the count stays out of the link's name and is read as its description.
function NavItem({item, nav, badge, tab, scopeQuery}) {
  const href = SCOPED.includes(item.url) ? item.url + scopeQuery : item.url;
  const active = nav === item || (tab && item.view === More && NAV.indexOf(nav) > 2);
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
    Api.setAuth(false, "", true);
  } catch (e) {
    fail(e, "退出登录");
  }
}

function More({system}) {
  const theme = useObservable(Theme);
  const auto = useObservable(AutoRefresh);
  return html`<div class="page more-page">
    <div class="group">${[3, 4, 5].map(i => html`<${LinkRow} icon=${NAV[i].icon} title=${NAV[i].label} href=${NAV[i].url}
      value=${NAV[i].view === System && system ? system.title : null} />`)}</div>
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

function Shell() {
  const route = Router.useRoute();
  const theme = useObservable(Theme);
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
  const item = (i, tab) => html`<${NavItem} item=${NAV[i]} nav=${nav} tab=${tab} badge=${badges.get(NAV[i].view)}
    scopeQuery=${lastQuery.current} />`;
  const collapse = () => {
    Store.set("ciallopa_rail", rail ? null : "1");
    setRail(!rail);
  };
  useEffect(() => { document.title = nav.label + " · ciallopa"; }, [nav]);
  return html`<div class=${cx("app", rail && "rail")} onClick=${onLink}>
    <a class="skip" href="#view">跳到正文</a>
    <aside class="side">
      <div class="brand"><img class="logo" src="/ui/logo.png" alt="" aria-hidden="true" /><span class="nav-t grow">ciallopa</span>
        <${Btn} kind="ghost" size="sm" cls="collapse" aria-label=${rail ? "展开侧栏" : "折叠侧栏"} icon="panel" onClick=${collapse} /></div>
      <nav class="side-nav" aria-label="主导航">
        ${NAV_GROUPS.map(([label, from]) => html`<span class="nav-g" aria-hidden="true"><span>${label}</span></span>${item(from)}${item(from + 1)}`)}
        <div class="side-foot">
          <button type="button" class="side-link" title=${"主题：" + THEME_LABEL[theme]}
            onClick=${() => Theme.set(THEMES[(THEMES.indexOf(theme) + 1) % THEMES.length])}>
            <${Icon} name=${THEME_ICON[theme]} /><span class="nav-t">主题：${THEME_LABEL[theme]}</span></button>
          <button type="button" class="side-link" title="退出登录" onClick=${logout}>
            <${Icon} name="logout" /><span class="nav-t">退出</span></button>
        </div>
      </nav>
    </aside>
    <div class="main">
      <${TopBar} nav=${nav} scope=${scope} accounts=${accounts} />
      <main id="view" class="view" tabindex="-1">
        <${nav.view} key=${nav.url} route=${route} acc=${acc} accounts=${accounts} config=${config} system=${system} />
      </main>
    </div>
    <nav class="tabbar" aria-label="主导航">${[0, 1, 2, 6].map(i => item(i, true))}</nav>
  </div>`;
}

function App() {
  const signedIn = useObservable(Api.auth);
  const meta = useObservable(Meta.state);
  const theme = useObservable(Theme);
  useEffect(() => {
    applyTheme(theme);
    Store.set("ciallopa_theme", theme === "system" ? null : theme);
  }, [theme]);
  useEffect(() => { Api.probe(); }, []);
  useEffect(() => {
    if (signedIn) Meta.load();
  }, [signedIn]);
  if (signedIn === null || (signedIn && !meta.loaded)) return null;
  return html`${signedIn ? html`<${Shell} />` : html`<${Login} />`}<${DialogHost} /><${ToastHost} />`;
}

// An upgraded tab can still hold the old plaintext credential. Discard it without reading it.
try {
  sessionStorage.removeItem("ciallopa_key");
} catch (_) {
  // Storage can be blocked.
}
fixUrl();
Router.onChange(fixUrl);
render(html`<${App} />`, document.getElementById("root"));
