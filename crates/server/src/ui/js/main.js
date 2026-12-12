"use strict";
// App shell: login, navigation (sidebar ≥ 1024 px, icon rail 768–1023 px, bottom tab bar below),
// top bar (title, refresh, auto refresh, theme), the four views and the global layers.

const NAV = [
  {path: "/ui", icon: "overview", label: "概览", view: () => Overview},
  {path: "/ui/requests", icon: "requests", label: "请求", view: () => Requests},
  {path: "/ui/accounts", icon: "layers", label: "订阅与用户", short: "订阅", view: () => Accounts},
  {path: "/ui/settings", icon: "settings", label: "设置", view: () => Settings},
];
const SCOPED = ["/ui", "/ui/requests"];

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
      const m = await Api.get("/admin/v1/meta", {key});
      Meta.state.set({errors: new Map((m.errors || []).map(x => [x.code, x])), schema: m.settings_schema || [], loaded: true});
      Api.notice.set("");
      Api.setKey(key);
    } catch (x) {
      setErr(x.status === 401 ? "API Key 无效" : x.status === 403 ? "该 API Key 不是管理员 Key，无法使用管理页" : x.message);
    } finally {
      setBusy(false);
    }
  };
  return html`<div class="login"><form class="login-card" onSubmit=${submit} novalidate>
    <div class="brand"><svg class="logo" aria-hidden="true"><use href="#logo" /></svg>ciallopa</div>
    <h1 class="login-t">管理页登录</h1>
    <p class="muted">输入配置文件中 admin = true 的 API Key。Key 只保存在当前标签页。</p>
    ${notice && html`<div class="banner warn">${notice}</div>`}
    <input class="input" name="key" type="password" aria-label="API Key" placeholder="sk-…" autocomplete="current-password"
      spellcheck="false" autocapitalize="off" autofocus />
    <${Btn} kind="primary" type="submit" busy=${busy}>登录</${Btn}>
    <div class="login-err" role="alert">${err}</div>
  </form></div>`;
}

function NavLinks({path, cls}) {
  return NAV.map(n => html`<a key=${n.path} class=${cls} href=${n.path} aria-current=${path === n.path ? "page" : null}
    title=${n.label}><${Icon} name=${n.icon} /><span class="nav-t">${cls === "tab-link" ? n.short || n.label : n.label}</span></a>`);
}

function TopBar({title}) {
  const auto = useObservable(AutoRefresh);
  const theme = useObservable(Theme);
  const nextTheme = () => Theme.set(THEMES[(THEMES.indexOf(theme) + 1) % THEMES.length]);
  return html`<header class="topbar">
    <h1 class="page-t">${title}</h1>
    <div class="top-end">
      <${Btn} size="sm" kind="ghost" cls="auto" aria-pressed=${auto ? "true" : "false"} title="每 30 秒自动刷新"
        onClick=${() => {
          AutoRefresh.set(!auto);
          Store.set("ciallopa_auto", auto ? "0" : "1");
        }}><span class=${cx("dot", auto && "on")} />自动</${Btn}>
      <${Btn} size="sm" icon="refresh" aria-label="刷新" title="刷新" onClick=${() => refreshNow(true)} />
      <${Btn} size="sm" kind="ghost" icon=${THEME_ICON[theme]} cls="phone-only" aria-label=${"主题：" + THEME_LABEL[theme]}
        onClick=${nextTheme} />
      <${Btn} size="sm" kind="ghost" icon="logout" cls="phone-only" aria-label="退出登录" onClick=${logout} />
    </div></header>`;
}

async function logout() {
  if (await ask({title: "退出登录？", body: "将清除当前标签页保存的 API Key。", ok: "退出"})) Api.setKey("");
}

function Shell() {
  const route = Router.useRoute();
  const theme = useObservable(Theme);
  const nav = NAV.find(n => n.path === route.path) || NAV[0];
  const View = nav.view();
  useEffect(() => {
    document.title = nav.label + " · ciallopa";
  }, [nav]);
  return html`<div class="app" onClick=${onLink}>
    <a class="skip" href="#view">跳到正文</a>
    <aside class="side">
      <div class="brand"><svg class="logo" aria-hidden="true"><use href="#logo" /></svg><span class="nav-t">ciallopa</span></div>
      <nav class="side-nav" aria-label="主导航"><${NavLinks} path=${nav.path} cls="side-link" /></nav>
      <div class="side-foot">
        <button type="button" class="side-link" title=${"主题：" + THEME_LABEL[theme]}
          onClick=${() => Theme.set(THEMES[(THEMES.indexOf(theme) + 1) % THEMES.length])}>
          <${Icon} name=${THEME_ICON[theme]} /><span class="nav-t">${THEME_LABEL[theme]}</span></button>
        <button type="button" class="side-link" title="退出登录" onClick=${logout}><${Icon} name="logout" /><span class="nav-t">退出登录</span></button>
      </div>
    </aside>
    <div class="main">
      <${TopBar} title=${nav.label} />
      <main id="view" class="view" tabindex="-1"><${View} key=${nav.path} route=${route} /></main>
    </div>
    <nav class="tabbar" aria-label="主导航"><${NavLinks} path=${nav.path} cls="tab-link" /></nav>
  </div>`;
}

function App() {
  const key = useObservable(Api.auth);
  const meta = useObservable(Meta.state);
  const theme = useObservable(Theme);
  useEffect(() => {
    applyTheme(theme);
    Store.set("ciallopa_theme", theme === "system" ? null : theme);
  }, [theme]);
  useEffect(() => {
    if (key && !meta.loaded) Meta.load();
  }, [key]);
  return html`${key ? html`<${Shell} />` : html`<${Login} />`}<${DialogHost} /><${ToastHost} />`;
}

fixUrl();
Router.onChange(fixUrl);
render(html`<${App} />`, document.getElementById("root"));
