"use strict";
// Management users (/ui/users): who can sign in to this page and with which role. Every role reads the
// list (the server leaves root out for everyone but root); only root (can.users) adds users, changes
// a role, resets a password or deletes a user. Generated passwords are shown once as plain text.

const ROLE = {root: ["root", "info"], admin: ["管理员", "info"], viewer: ["普通用户", "outline"]};
const RoleTag = ({role}) => html`<${Tag} tone=${ROLE[role]?.[1]}>${ROLE[role]?.[0] || role}</${Tag}>`;
const ROLE_CHOICES = [{value: "viewer", label: "普通用户（只读）"}, {value: "admin", label: "管理员"}];

function Users({auth}) {
  const can = auth.can, me = auth.user.username;
  const list = useFetch(opts => Api.get("/admin/v1/users", opts), []);
  const [adding, setAdding] = useState(false);
  const [secret, setSecret] = useState(null);
  const [menu, showMenu] = useState(null);
  const [act, busy] = useAction(async fn => {
    showMenu(null);
    await fn();
    list.reload();
  });
  if (list.error && !list.data) return html`<${Failed} error=${list.error} onRetry=${list.reload} />`;
  if (!list.data) return html`<div class="card"><${Skeleton} variant="table" rows=${4} /></div>`;
  const users = list.data.users;
  const path = u => "/admin/v1/users/" + enc(u.username);
  const setRole = u => act(async () => {
    const role = u.role === "admin" ? "viewer" : "admin";
    await Api.send("PATCH", path(u), {role});
    toast(`已将「${u.username}」设为${ROLE[role][0]}`);
  });
  const reset = async u => {
    showMenu(null);
    if (!(await ask({title: "重置密码？", body: `将为「${u.username}」生成新密码，其所有设备上的登录立即失效。`, ok: "重置密码", danger: true}))) return;
    act(async () => {
      const r = await Api.send("POST", path(u) + "/reset-password", {confirm: u.username});
      setSecret({title: `已重置「${r.username}」的密码`, secret: r.generated_password,
        warning: "新密码仅显示一次，关闭后无法再次查看；用户登录后可自行修改密码"});
    });
  };
  const remove = async u => {
    showMenu(null);
    if (!(await ask({title: "删除用户？", body: `「${u.username}」将立即退出登录，且无法再登录管理页。`, ok: "删除", danger: true,
      confirmText: u.username}))) return;
    act(async () => {
      await Api.send("DELETE", path(u), {confirm: u.username});
      toast("已删除用户 " + u.username);
    });
  };
  const cols = [
    {label: "用户", cls: "user-name", render: u => html`<div class="row"><b class="trunc" title=${u.username}>${u.username}</b>
      <${RoleTag} role=${u.role} />${u.username === me && html`<${Tag} tone="outline">当前</${Tag}>`}</div>`},
    {label: "最近登录", cls: "user-seen", render: u => html`<span class="small" title=${u.last_login_at_ms ? Fmt.full(u.last_login_at_ms) : null}>
      <span class="phone-only muted">最近登录 </span>${u.last_login_at_ms ? Fmt.rel(u.last_login_at_ms) : html`<span class="muted">从未登录</span>`}</span>`},
    {label: "创建时间", cls: "user-made", pri: 2, render: u => html`<span class="small num muted" title=${Fmt.full(u.created_at_ms)}>${Fmt.time(u.created_at_ms)}</span>`},
    can.users && {label: "", cls: "user-act", render: u => u.role === "root" ?
      html`<span class="row nowrap"><span class="small muted desktop">当前账号</span>
        <${Btn} size="sm" kind="ghost" icon="key" onClick=${changePassword}>修改密码</${Btn}></span>` :
      html`<${Btn} size="sm" kind="ghost" icon="dots" aria-label=${"操作 " + u.username} busy=${busy && menu?.u === u}
        onClick=${e => showMenu({u, anchor: e.currentTarget})} />`},
  ].filter(Boolean);
  return html`<div class="page users-page">
    ${list.error && html`<${Failed} error=${list.error} onRetry=${list.reload} />`}
    <section class="card flush directory">
      <div class="dir-h" role="region" aria-label="用户概况">
        <span class="row nowrap"><span class="dir-n"><b class="num">${users.length}</b> 个用户</span>
          <${Info} title="用户与角色" label="用户与角色说明">
            <${KV} rows=${[["管理员", "修改设置与订阅，查看全部数据"], ["普通用户", "只读，查看全部数据"],
              can.users && ["root", "另可管理 API Key 与用户"]].filter(Boolean)} />
            <p class="small">用户只用于登录管理页；客户端调用 /v1 使用「API Key」。</p>
          </${Info}></span>
        <span class="grow" />
        <div class="dir-x">${!can.users && html`<${Tag} tone="outline" title="当前角色只能查看">只读</${Tag}>`}
          ${can.users && html`<${Btn} kind="primary" icon="plus" onClick=${() => setAdding(true)}>添加用户</${Btn}>`}</div>
      </div>
      <${Table} label="用户列表" cols=${cols} rows=${users} rowKey=${u => u.username}
        empty=${html`<${Empty} title="还没有其他用户" action=${can.users ? {label: "添加用户", primary: true, onClick: () => setAdding(true)} : null} />`} />
    </section>
    ${menu && html`<${Layer} title=${menu.u.username} label="用户操作" cls="menu" kind="popup" anchor=${menu.anchor} onClose=${() => showMenu(null)}>
      <button type="button" class="menu-item" onClick=${() => setRole(menu.u)}><${Icon} name="users" />${menu.u.role === "admin" ? "设为普通用户" : "设为管理员"}</button>
      <button type="button" class="menu-item" onClick=${() => reset(menu.u)}><${Icon} name="key" />重置密码</button>
      <button type="button" class="menu-item t-err" onClick=${() => remove(menu.u)}><${Icon} name="trash" />删除用户</button>
    </${Layer}>`}
    ${adding && html`<${AddUser} onClose=${() => setAdding(false)} onMade=${r => {
      setSecret({title: "已创建用户「" + r.user.username + "」", secret: r.generated_password,
        warning: "初始密码仅显示一次，关闭后无法再次查看；用户登录后可自行修改密码"});
      list.reload();
    }} />`}
    ${secret && html`<${SecretReveal} ...${secret} copyLabel="复制密码" onDone=${() => setSecret(null)} />`}
  </div>`;
}

// The name field is not a login field: autocomplete off keeps a password manager from filling in the
// signed-in user's own name.
function AddUser({onClose, onMade}) {
  const [name, setName] = useState("");
  const [role, setRole] = useState("viewer");
  const username = name.trim().toLowerCase();
  const bad = !!username && !USERNAME_RE.test(username);
  const [save, busy] = useAction(async () => {
    const r = await Api.send("POST", "/admin/v1/users", {username, role});
    onClose();
    onMade(r);
  }, "添加用户");
  return html`<${Layer} kind="add" title="添加用户" dirty=${!!name} dismissible=${!busy} onClose=${onClose}
    foot=${html`<${Btn} disabled=${busy} onClick=${onClose}>取消</${Btn}>
      <${Btn} kind="primary" type="submit" form="add-user" busy=${busy} disabled=${!username || bad}>添加</${Btn}>`}>
    <form id="add-user" class="stack" onSubmit=${e => { e.preventDefault(); if (username && !bad) save(); }}>
      <${Field} label="用户名" help=${USERNAME_HELP} error=${bad ? "含不支持的字符" : null}>
        <input class="input" name="new-user" type="text" autocomplete="off" autocapitalize="off" spellcheck=${false} data-autofocus
          value=${name} onInput=${e => setName(e.currentTarget.value)} /></${Field}>
      <div class="stack-s"><span class="field-l">角色</span>
        <${Seg} label="角色" value=${role} onChange=${setRole} options=${ROLE_CHOICES} /></div>
      <p class="small muted">添加后会生成初始密码，仅显示一次。</p>
    </form>
  </${Layer}>`;
}
