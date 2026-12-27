//! 館員用的頁面：登入、改密碼、帳號管理、稽核查詢，以及檢查登入與權限的中介層。
use crate::{auth::{self, ACQ, ACTIONS, ADMIN, AUDIT, Account, CATALOG, CIRC, Me, ROLES}, circ::CircError, ui, web::{App, Fail, S, encode, page as public}};
use axum::{
    Extension, Form, Json,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Redirect, Response},
};
use maud::{Markup, html};
use serde::Deserialize;
use std::{net::{IpAddr, SocketAddr}, sync::Arc};

/// `__Host-` 前綴讓瀏覽器強制要求 HTTPS（本機位址除外），也不接受子網域設定的同名 cookie
pub const COOKIE: &str = "__Host-session";
const COOKIE_ATTR: &str = "Path=/; Secure; HttpOnly; SameSite=Strict";

#[derive(Clone, Copy)]
pub struct Ip(pub Option<IpAddr>);

/// 反向代理在本機時，採用它附加在最後面的來源位址；前面幾段可由使用者偽造，不採用
fn client_ip(peer: Option<IpAddr>, h: &HeaderMap) -> Option<IpAddr> {
    let peer = peer.map(|p| p.to_canonical());
    if peer.is_some_and(|p| p.is_loopback()) {
        let last = h.get_all("x-forwarded-for").iter().next_back().and_then(|v| v.to_str().ok()?.rsplit(',').next()?.trim().parse().ok());
        return last.or(peer);
    }
    peer
}

/// 擋下其他網站冒用館員登入狀態送出的請求
fn same_origin(h: &HeaderMap) -> bool {
    let get = |k| h.get(k).map(|v: &header::HeaderValue| v.to_str().unwrap_or("?"));
    if let Some(s) = get("sec-fetch-site") {
        return s == "same-origin";
    }
    match (get("origin"), get("host")) {
        (None, _) => true, // 不是瀏覽器送的，不會自動帶 cookie
        (Some(o), Some(host)) => o.split_once("://").is_some_and(|x| x.1 == host),
        _ => false,
    }
}

/// 所有請求都經過這裡
pub async fn gate(mut req: Request, next: Next) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD) && !same_origin(req.headers()) {
        return Fail(StatusCode::FORBIDDEN, "請求來源不符，請從本站頁面操作".into()).into_response();
    }
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip());
    let ip = Ip(client_ip(peer, req.headers()));
    req.extensions_mut().insert(ip);
    let path = req.uri().path().to_string();
    ui::scope(&path, next.run(req)).await
}

pub fn cookie<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    h.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|c| c.trim().strip_prefix(name)?.strip_prefix('='))
}

#[derive(Clone)]
pub struct Guard {
    pub app: Arc<App>,
    /// None 表示只要登入即可
    pub role: Option<&'static str>,
    pub api: bool,
}

pub async fn guard(State(g): State<Guard>, Extension(ip): Extension<Ip>, mut req: Request, next: Next) -> Response {
    let refuse = |code: StatusCode, msg: &str, to: Option<&str>| match to {
        _ if g.api => (code, Json(serde_json::json!({ "error": msg }))).into_response(),
        Some(to) => Redirect::to(to).into_response(),
        None => Fail(code, msg.into()).into_response(),
    };
    let me = match cookie(req.headers(), COOKIE) {
        Some(t) => match auth::session(&g.app.pool, t, ip.0).await {
            Ok(m) => m,
            Err(e) => return Fail::from(e).into_response(),
        },
        None => None,
    };
    let Some(me) = me else { return refuse(StatusCode::UNAUTHORIZED, "尚未登入或登入已逾時，請重新登入", Some("/login")) };
    let me = Arc::new(me);
    ui::set_staff(me.clone());
    if let Some(role) = g.role {
        if me.must_change {
            return refuse(StatusCode::FORBIDDEN, "請先更改臨時密碼", Some("/account"));
        }
        if me.must_totp {
            return refuse(StatusCode::FORBIDDEN, "請先啟用兩步驟驗證", Some("/account/2fa"));
        }
        if !me.has(role) {
            let what = ROLES.iter().find(|r| r.0 == role).map_or(role, |r| r.1);
            let r = async { auth::log(&g.app.pool.get().await?, &me.by, "denied", what, "").await?; Ok::<_, CircError>(()) }.await;
            return match r {
                Ok(()) => refuse(StatusCode::FORBIDDEN, "你的帳號沒有這項權限", None),
                Err(e) => Fail::from(e).into_response(),
            };
        }
    }
    req.extensions_mut().insert(me);
    let mut r = next.run(req).await;
    // 登出後按上一頁不應再看到讀者或帳號資料
    r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    r
}

pub type User = Extension<Arc<Me>>;

pub fn page(me: &Me, title: &str, body: Markup) -> Markup {
    ui::staff_page(me, title, body)
}

fn start(me: &Me) -> &'static str {
    if me.must_change { "/account" } else if me.must_totp { "/account/2fa" } else if me.has(CIRC) { "/desk" } else if me.has(CATALOG) { "/catalog" } else if me.has(ACQ) { "/acq" } else if me.has(ADMIN) { "/staff" } else if me.has(AUDIT) { "/audit" } else { "/account" }
}

/// 登入這類短表單的錯誤。游標留在第一個欄位，欄位以 aria-describedby 指到這裡
pub fn field_error(error: Option<&str>) -> Markup {
    html! { @if let Some(e) = error { p.note.no #err role="alert" { (ui::icon("circle-x")) span { (e) } } } }
}

fn login_page(error: Option<&str>) -> Markup {
    let bad = error.is_some().then_some("true");
    public("館員登入", html! {
        h1 { "館員登入" }
        form.narrow method="post" action="/login" {
            (field_error(error))
            label for="username" { "帳號" } input #username name="username" required autofocus aria-invalid=[bad] aria-describedby=[error.map(|_| "err")] autocomplete="username" autocapitalize="none";
            label for="password" { "密碼" } input #password type="password" name="password" required autocomplete="current-password";
            button { "登入" }
        }
    })
}

#[derive(Deserialize)]
pub struct Restart {
    restart: Option<u8>,
}
pub async fn login_form(State(a): S, Extension(ip): Extension<Ip>, Query(q): Query<Restart>, h: HeaderMap) -> Result<Response, Fail> {
    if q.restart.is_some() {
        return Ok(login_page(None).into_response());
    }
    if let Some(t) = cookie(&h, COOKIE) && let Some(me) = auth::session(&a.pool, t, ip.0).await? {
        return Ok(Redirect::to(start(&me)).into_response());
    }
    if let Some(t) = cookie(&h, COOKIE) && auth::pending(&a.pool, t).await? {
        return Ok(code_page(None).into_response());
    }
    Ok(login_page(None).into_response())
}

fn code_page(error: Option<&str>) -> Markup {
    public("兩步驟驗證", html! {
        h1 { "兩步驟驗證" }
        form.narrow method="post" action="/login/code" {
            (field_error(error))
            label for="code" { "驗證器 App 顯示的 6 位數" } input #code name="code" required autofocus aria-invalid=[error.map(|_| "true")] aria-describedby=[error.map(|_| "err")] autocomplete="one-time-code" inputmode="numeric" maxlength="30";
            p.meta { "手機不在身邊時，可以輸入一組還原碼。" }
            button { "登入" }
        }
        p { a href="/login?restart=1" { "用其他帳號登入" } }
    })
}
#[derive(Deserialize)]
pub struct Code {
    #[serde(default)]
    code: String,
    #[serde(default)]
    password: String,
}
pub async fn login_code(State(a): S, Extension(ip): Extension<Ip>, h: HeaderMap, Form(f): Form<Code>) -> Result<Response, Fail> {
    let Some(t) = cookie(&h, COOKIE) else { return Ok(Redirect::to("/login").into_response()) };
    match crate::totp::confirm(&a.pool, t, &f.code, ip.0).await? {
        Some(t) => Ok(([(header::SET_COOKIE, format!("{COOKIE}={t}; {COOKIE_ATTR}"))], Redirect::to("/login")).into_response()),
        None if auth::pending(&a.pool, t).await? => Ok((StatusCode::UNAUTHORIZED, code_page(Some("驗證碼不正確或已用過，請等下一組。連續錯誤太多次會暫停登入 15 分鐘。"))).into_response()),
        None => Ok((StatusCode::UNAUTHORIZED, login_page(Some("等待太久，請重新輸入密碼。"))).into_response()),
    }
}

async fn totp_page(a: &App, me: &Me, error: Option<&str>) -> Result<Markup, Fail> {
    let required = a.pool.get().await?.query_opt("SELECT 1 FROM setting WHERE key = 'require_totp'", &[]).await?.is_some();
    if me.totp {
        let left: i64 = a.pool.get().await?.query_one("SELECT count(*) FROM staff_recovery WHERE staff_id = $1", &[&me.id]).await?.get(0);
        return Ok(page(me, "兩步驟驗證", html! {
            p { a href="/account" { "回我的帳號" } } h1 { "兩步驟驗證" } (notice(error.map(Err)))
            p { (ui::ok(format!("已啟用。還有 {left} 組還原碼可用。"))) }
            @if required { p { "館方要求所有館員啟用，不能自行關閉。換手機時請管理員協助解除，再重新設定。" } } @else {
                form.narrow method="post" action="/account/2fa/off" { label for="password" { "輸入密碼以關閉（換手機時也用這個方式重新設定）" } input #password type="password" name="password" required autocomplete="current-password"; button.danger { "關閉兩步驟驗證" } }
            }
        }));
    }
    let key = crate::totp::setup_key(&a.pool, me).await?;
    let text = crate::totp::base32(&key);
    Ok(page(me, "兩步驟驗證", html! {
        p { a href="/account" { "回我的帳號" } } h1 { "啟用兩步驟驗證" }
        @if me.must_totp { p { (ui::warn("館方要求所有館員啟用後才能使用系統。")) } }
        (notice(error.map(Err)))
        ol { li { "在手機安裝驗證器 App，例如 Google Authenticator 或 Microsoft Authenticator。" } li { "用 App 掃描下方圖碼，或手動輸入金鑰。" } li { "輸入 App 顯示的 6 位數完成設定。" } }
        div.qr { (maud::PreEscaped(crate::totp::qr(&me.username, &key)?)) }
        p { "金鑰：" code { (text.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap_or_default()).collect::<Vec<_>>().join(" ")) } }
        form.narrow method="post" action="/account/2fa" { label for="code" { "6 位數驗證碼" } input #code name="code" required autocomplete="one-time-code" inputmode="numeric" maxlength="10"; button { "啟用" } }
    }))
}
pub async fn totp(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    totp_page(&a, &me, None).await
}
pub async fn totp_enable(State(a): S, Extension(me): User, Form(f): Form<Code>) -> Result<Response, Fail> {
    if me.must_change {
        return Ok(Redirect::to("/account").into_response());
    }
    match crate::totp::enable(&a.pool, &me, &f.code).await {
        Ok(codes) => Ok(page(&Me { totp: true, must_totp: false, ..(*me).clone() }, "還原碼", html! {
            h1 { "已啟用，請保存還原碼" }
            p { "手機遺失時，每一組可以代替驗證碼使用一次。離開此頁後就無法再看到，請抄下或列印，不要存在同一支手機。" }
            ul.secret { @for c in &codes { li { (c) } } }
            p { a.button href=(start(&Me { totp: true, must_totp: false, ..(*me).clone() })) { "我已保存" } }
        }).into_response()),
        Err(CircError::Denied(m)) => Ok((StatusCode::CONFLICT, totp_page(&a, &me, Some(m)).await?).into_response()),
        Err(e) => Err(e.into()),
    }
}
pub async fn totp_disable(State(a): S, Extension(me): User, Form(f): Form<Code>) -> Result<Response, Fail> {
    let c = a.pool.get().await?;
    let required = c.query_opt("SELECT 1 FROM setting WHERE key = 'require_totp'", &[]).await?.is_some();
    drop(c);
    if required {
        return Ok((StatusCode::CONFLICT, totp_page(&a, &me, Some("館方要求啟用，不能自行關閉")).await?).into_response());
    }
    if auth::verify(&a.pool, auth::Who::Staff, &me.username, f.password).await?.is_none() {
        return Ok((StatusCode::CONFLICT, totp_page(&a, &me, Some("密碼不正確")).await?).into_response());
    }
    crate::totp::disable(&a.pool, &me.by, me.id).await?;
    Ok(Redirect::to("/account").into_response())
}
/// 管理員替遺失手機的館員解除
pub async fn totp_reset(State(a): S, Extension(me): User, Path(id): Path<i64>) -> Result<Redirect, Fail> {
    if id == me.id {
        return Err(Fail(StatusCode::CONFLICT, "請到「我的帳號」處理自己的兩步驟驗證".into()));
    }
    crate::totp::disable(&a.pool, &me.by, id).await?;
    Ok(Redirect::to(&format!("/staff/{id}")))
}
pub async fn require_totp(State(a): S, Extension(me): User, Form(raw): Form<Vec<(String, String)>>) -> Result<Redirect, Fail> {
    let on = raw.iter().any(|x| x.0 == "on");
    let mut c = a.pool.get().await?;
    let tx = c.transaction().await?;
    if on { tx.execute("INSERT INTO setting VALUES ('require_totp', 'on') ON CONFLICT DO NOTHING", &[]).await?; } else { tx.execute("DELETE FROM setting WHERE key = 'require_totp'", &[]).await?; }
    auth::log(&tx, &me.by, "setting", "要求兩步驟驗證", if on { "開啟" } else { "關閉" }).await?;
    tx.commit().await?;
    Ok(Redirect::to("/staff"))
}

#[derive(Deserialize)]
pub struct Login {
    username: String,
    password: String,
}
pub async fn login(State(a): S, Extension(ip): Extension<Ip>, Form(f): Form<Login>) -> Result<Response, Fail> {
    let Some(t) = auth::login(&a.pool, &f.username, f.password, ip.0).await? else {
        return Ok((StatusCode::UNAUTHORIZED, login_page(Some("帳號或密碼錯誤。連續錯誤 10 次會暫停登入 15 分鐘。"))).into_response());
    };
    Ok(([(header::SET_COOKIE, format!("{COOKIE}={t}; {COOKIE_ATTR}"))], Redirect::to("/login")).into_response())
}

pub async fn logout(State(a): S, Extension(me): User) -> Result<Response, Fail> {
    auth::logout(&a.pool, &me).await?;
    Ok(([(header::SET_COOKIE, format!("{COOKIE}=; Max-Age=0; {COOKIE_ATTR}"))], Redirect::to("/login")).into_response())
}

fn account_page(me: &Me, msg: Option<Result<&str, &str>>) -> Markup {
    page(me, "我的帳號", html! {
        h1 { (me.name) }
        dl { dt { "帳號" } dd { (me.username) } dt { "館別" } dd { (me.branch) } dt { "權限" } dd { (auth::role_names(&me.roles)) } }
        @if !me.must_change { p { a href="/account/2fa" { "兩步驟驗證" } "：" @if me.totp { (ui::ok("已啟用")) } @else { "未啟用" } } }
        h2 { "更改密碼" }
        @if me.must_change { p { "你目前使用臨時密碼，更改後才能開始使用。" } }
        (notice(msg))
        form.narrow method="post" action="/account" {
            input type="hidden" name="username" value=(me.username) autocomplete="username";
            label for="old" { "目前的密碼" } input #old type="password" name="old" required autocomplete="current-password";
            label for="new" { "新密碼（至少 12 個字元）" } input #new type="password" name="new" required minlength="12" maxlength="128" autocomplete="new-password";
            label for="again" { "再輸入一次新密碼" } input #again type="password" name="again" required autocomplete="new-password";
            button { "更改密碼" }
        }
    })
}

pub use ui::notice;

pub async fn account(Extension(me): User) -> Markup {
    account_page(&me, None)
}

#[derive(Deserialize)]
pub struct Change {
    old: String,
    new: String,
    again: String,
}
pub async fn change(State(a): S, Extension(me): User, Form(f): Form<Change>) -> Result<Response, Fail> {
    let r = if f.new != f.again { Err(CircError::Denied("兩次輸入的新密碼不同")) } else { auth::change_password(&a.pool, &me, f.old, f.new).await };
    match r {
        Ok(()) => Ok(account_page(&Me { must_change: false, ..(*me).clone() }, Some(Ok("密碼已更改，其他裝置已登出。"))).into_response()),
        Err(CircError::Denied(m)) => Ok((StatusCode::CONFLICT, account_page(&me, Some(Err(m)))).into_response()),
        Err(e) => Err(e.into()),
    }
}

/// 勾選的權限是重複欄位，一般的結構解不出來，所以逐項讀
fn account_from(raw: Vec<(String, String)>) -> Account {
    let mut a = Account::default();
    for (k, v) in raw {
        match k.as_str() {
            "username" => a.username = v.trim().to_lowercase(),
            "name" => a.name = v.trim().into(),
            "branch" => a.branch = v.parse().unwrap_or(0),
            "role" => a.roles.extend(ROLES.iter().find(|r| r.0 == v).map(|r| r.0.to_string())),
            "disabled" => a.disabled = true,
            _ => {}
        }
    }
    a
}

pub type Branches = Vec<(i16, String)>;
pub async fn branches(a: &App) -> Result<Branches, Fail> {
    Ok(a.pool.get().await?.query("SELECT id, name FROM branch ORDER BY id", &[]).await?.iter().map(|r| (r.get(0), r.get(1))).collect())
}

fn fields(a: &Account, branches: &Branches) -> Markup {
    html! {
        label for="name" { "姓名" } input #name name="name" value=(a.name) required maxlength="50";
        label for="branch" { "館別" }
        select #branch name="branch" { @for (id, n) in branches { option value=(id) selected[*id == a.branch] { (n) } } }
        fieldset { legend { "權限" }
            @for (k, n) in ROLES { label { input type="checkbox" name="role" value=(k) checked[a.roles.iter().any(|r| r == k)]; " " (n) } }
        }
    }
}

async fn list_page(a: &App, me: &Me, form: &Account, msg: Option<Result<&str, &str>>) -> Result<Markup, Fail> {
    let rows = a.pool.get().await?.query(
        "SELECT u.id, u.username, u.name, b.name, u.roles, u.disabled, u.locked_until > now(), u.must_change, u.totp_on
         FROM staff u JOIN branch b ON b.id = u.branch_id ORDER BY u.disabled, u.username", &[]).await?;
    let required = a.pool.get().await?.query_opt("SELECT 1 FROM setting WHERE key = 'require_totp'", &[]).await?.is_some();
    let branches = branches(a).await?;
    Ok(page(me, "館員帳號", html! {
        h1 { "館員帳號" }
        div.scroll { table {
            thead { tr { th { "帳號" } th { "姓名" } th { "館別" } th { "權限" } th { "狀態" } } }
            tbody { @for r in &rows { tr {
                td { a href=(format!("/staff/{}", r.get::<_, i64>(0))) { (r.get::<_, String>(1)) } } td { (r.get::<_, String>(2)) } td { (r.get::<_, String>(3)) }
                td { (auth::role_names(&r.get::<_, Vec<String>>(4))) }
                td { @if r.get(5) { (ui::plain("ban", "停用")) } @else if r.get::<_, Option<bool>>(6) == Some(true) { (ui::warn("暫時鎖定")) } @else if r.get(7) { "尚未更改臨時密碼" } @else { "使用中" } @if r.get(8) { " " small { "兩步驟驗證" } } }
            } } }
        } }
        form method="post" action="/staff/require-totp" { label { input type="checkbox" name="on" checked[required]; " 要求所有館員啟用兩步驟驗證" } button.plain { "儲存" } }
        h2 { "新增帳號" }
        (notice(msg))
        form.narrow method="post" action="/staff" autocomplete="off" {
            label for="username" { "帳號（小寫英文、數字和 . _ -）" } input #username name="username" value=(form.username) required maxlength="32" autocapitalize="none";
            (fields(form, &branches))
            button { "新增" }
        }
    }))
}

pub async fn list(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    list_page(&a, &me, &Account { roles: vec![CIRC.into()], ..Default::default() }, None).await
}

fn secret_page(me: &Me, username: &str, pw: &str) -> Markup {
    page(me, "臨時密碼", html! {
        h1 { "「" (username) "」的臨時密碼" }
        p.secret { (pw) }
        p { "離開此頁後就無法再看到。請當面或以其他安全方式交給本人，對方首次登入時必須更改。" }
        p { a href="/staff" { "回館員帳號" } }
    })
}

pub async fn add(State(a): S, Extension(me): User, Form(raw): Form<Vec<(String, String)>>) -> Result<Response, Fail> {
    let f = account_from(raw);
    let r = if branches(&a).await?.iter().any(|b| b.0 == f.branch) { auth::add(&a.pool, &me.by, &f).await } else { Err(CircError::Denied("請選擇館別")) };
    match r {
        Ok(pw) => Ok(secret_page(&me, &f.username, &pw).into_response()),
        Err(CircError::Denied(m)) => Ok((StatusCode::CONFLICT, list_page(&a, &me, &f, Some(Err(m))).await?).into_response()),
        Err(e) => Err(e.into()),
    }
}

async fn edit_page(a: &App, me: &Me, id: i64, form: Option<&Account>, msg: Option<Result<&str, &str>>) -> Result<Markup, Fail> {
    let r = a.pool.get().await?.query_opt("SELECT username, name, branch_id, roles, disabled, totp_on FROM staff WHERE id = $1", &[&id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此帳號".into()))?;
    let now = Account { username: r.get(0), name: r.get(1), branch: r.get(2), roles: r.get(3), disabled: r.get(4) };
    let f = form.unwrap_or(&now);
    Ok(page(me, &now.username, html! {
        p { a href="/staff" { "回館員帳號" } }
        h1 { (now.username) }
        (notice(msg))
        form.narrow method="post" action=(format!("/staff/{id}")) {
            (fields(f, &branches(a).await?))
            label { input type="checkbox" name="disabled" checked[f.disabled]; " 停用帳號（立即登出）" }
            button { "儲存" }
        }
        details { summary { "重設密碼" }
            p { "忘記密碼或帳號被鎖定時使用。會產生新的臨時密碼，並立即登出此帳號的所有裝置。" }
            form method="post" action=(format!("/staff/{id}/reset")) { button.danger { "重設密碼並登出對方" } }
        }
        @if r.get(5) { details { summary { "解除兩步驟驗證" } p { "本人遺失手機又沒有還原碼時使用。請先確認身分。" } form method="post" action=(format!("/staff/{id}/totp-off")) { button.danger { "解除兩步驟驗證" } } } }
        @if me.has(AUDIT) { p { a href=(format!("/audit?staff={}", encode(&now.username))) { "查看此帳號的操作紀錄" } } }
    }))
}

pub async fn edit_form(State(a): S, Extension(me): User, Path(id): Path<i64>) -> Result<Markup, Fail> {
    edit_page(&a, &me, id, None, None).await
}

pub async fn edit(State(a): S, Extension(me): User, Path(id): Path<i64>, Form(raw): Form<Vec<(String, String)>>) -> Result<Response, Fail> {
    let f = account_from(raw);
    match auth::edit(&a.pool, &me, id, &f).await {
        Ok(()) => Ok(edit_page(&a, &me, id, None, Some(Ok("已儲存。"))).await?.into_response()),
        Err(CircError::Denied(m)) => Ok((StatusCode::CONFLICT, edit_page(&a, &me, id, Some(&f), Some(Err(m))).await?).into_response()),
        Err(e) => Err(e.into()),
    }
}

pub async fn reset(State(a): S, Extension(me): User, Path(id): Path<i64>) -> Result<Markup, Fail> {
    if id == me.id {
        return Err(Fail(StatusCode::CONFLICT, "請到「我的帳號」更改自己的密碼".into()));
    }
    let (username, pw) = auth::reset(&a.pool, &me.by, id).await?;
    Ok(secret_page(&me, &username, &pw))
}

#[derive(Deserialize)]
pub struct Filter {
    #[serde(default)]
    staff: String,
    #[serde(default)]
    action: String,
    #[serde(default)]
    target: String,
    before: Option<i64>,
}

pub async fn audit(State(a): S, Extension(me): User, Query(f): Query<Filter>) -> Result<Markup, Fail> {
    let some = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
    let (staff, action, target) = (some(&f.staff).map(|s| s.to_lowercase()), some(&f.action), some(&f.target));
    let c = a.pool.get().await?;
    let id: Option<i64> = match &staff {
        // 查無此人時用不存在的編號，結果為空
        Some(s) => Some(c.query_opt("SELECT id FROM staff WHERE username = $1", &[s]).await?.map_or(-1, |r| r.get(0))),
        None => None,
    };
    // 不快取執行計畫：條件組合不同，該用的索引也不同
    let rows = c.query(
        "SELECT a.id, a.at AT TIME ZONE 'Asia/Taipei', u.username, host(a.ip), a.action, a.target, a.detail, a.via FROM audit a LEFT JOIN staff u ON u.id = a.staff_id
         WHERE a.id < $1 AND ($2::bigint IS NULL OR a.staff_id = $2) AND ($3::text IS NULL OR a.action = $3) AND ($4::text IS NULL OR a.target = $4) ORDER BY a.id DESC LIMIT 51",
        &[&f.before.unwrap_or(i64::MAX), &id, &action, &target]).await?;
    let name = |k: &str| ACTIONS.iter().find(|x| x.0 == k).map_or(k.to_string(), |x| x.1.to_string());
    Ok(page(&me, "稽核紀錄", html! {
        h1 { "稽核紀錄" }
        form.filter action="/audit" {
            div { label for="staff" { "館員帳號" } input #staff name="staff" value=(f.staff) autocapitalize="none"; }
            div { label for="action" { "動作" } select #action name="action" { option value="" { "全部" } @for (k, n) in ACTIONS { option value=(k) selected[f.action == k] { (n) } } } }
            div { label for="target" { "對象（條碼、書目編號、a 加權威編號、借書證號或帳號）" } input #target name="target" value=(f.target); }
            button { "查詢" }
        }
        @if rows.is_empty() { p { "沒有符合的紀錄。" } } @else {
            div.scroll tabindex="0" role="region" aria-label="紀錄" { table {
                thead { tr { th { "時間" } th { "館員" } th { "動作" } th { "對象" } th { "內容" } th { "來源位址" } } }
                tbody { @for r in rows.iter().take(50) { @let act: &str = r.get(4); tr {
                    td.time { (r.get::<_, chrono::NaiveDateTime>(1).format("%Y-%m-%d %H:%M:%S")) }
                    td { (r.get::<_, Option<String>>(2).or(r.get(7)).unwrap_or_else(|| match act { "login_fail" => "—", "hold_expire" => "系統", _ => "主機指令" }.into())) }
                    td { (name(act)) } td.id { (r.get::<_, String>(5)) } td { (r.get::<_, String>(6)) } td { (r.get::<_, Option<String>>(3).unwrap_or_default()) }
                } } }
            } }
            @if rows.len() > 50 { p { a href=(format!("/audit?staff={}&action={}&target={}&before={}", encode(&f.staff), encode(&f.action), encode(&f.target), rows[49].get::<_, i64>(0))) { "更早的 50 筆" } } }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth::By, circ::tests::setup, index::Engine, web::router};
    use axum::{Router, body::Body};
    use tower::ServiceExt;

    async fn send(r: &Router, method: &str, path: &str, token: Option<&str>, extra: &[(&str, &str)], body: &str) -> (StatusCode, HeaderMap, String) {
        let json = body.starts_with('{');
        let mut q = Request::builder().method(method).uri(path).header("host", "lib.test").header("content-type", if json { "application/json" } else { "application/x-www-form-urlencoded" });
        if let Some(t) = token {
            q = q.header("cookie", format!("a=b; {COOKIE}={t}"));
        }
        for (k, v) in extra {
            q = q.header(*k, *v);
        }
        let r = r.clone().oneshot(q.body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let (h, b) = r.into_parts();
        (h.status, h.headers, String::from_utf8(axum::body::to_bytes(b, 1 << 20).await.unwrap().to_vec()).unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 每個館員頁面都檢查登入與權限() {
        let p = setup("web").await;
        let tmp = std::env::temp_dir().join(format!("library-web-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let r = router(Arc::new(App::new(p.clone(), Engine::new(&tmp.join("index")).unwrap())));

        // 每種權限各一個帳號，外加一個什麼權限都沒有的
        let mut who = vec![];
        for role in [CIRC, CATALOG, ACQ, AUDIT, ADMIN, "none"] {
            let a = Account { username: format!("u-{role}"), name: "測試".into(), branch: 1, roles: if role == "none" { vec![] } else { vec![role.into()] }, disabled: false };
            let pw = auth::add(&p, &By::default(), &a).await.unwrap();
            who.push((role, auth::login(&p, &a.username, pw, None).await.unwrap().unwrap()));
        }
        // 條碼、帳號都不存在，因此通過權限檢查的請求不會真的改到資料
        let routes = [
            ("GET", "/desk", CIRC, ""), ("POST", "/api/circ/checkout", CIRC, r#"{"card":"-","barcode":"-"}"#), ("POST", "/api/circ/checkin", CIRC, r#"{"barcode":"-"}"#),
            ("POST", "/api/circ/renew", CIRC, r#"{"barcode":"-"}"#), ("GET", "/api/circ/patrons/-", CIRC, ""), ("GET", "/api/circ/cards/-", CIRC, ""), ("GET", "/patrons/1/lost?barcode=-", CIRC, ""), ("GET", "/patrons/1/unhold?hold=9", CIRC, ""), ("GET", "/patrons/1/hold?q=a", CIRC, ""), ("GET", "/patrons/1/hold?record=1", CIRC, ""), ("POST", "/patrons/1/hold", CIRC, "record=9"),
            ("GET", "/staff", ADMIN, ""), ("POST", "/staff", ADMIN, "username=!"), ("GET", "/staff/999", ADMIN, ""), ("POST", "/staff/999", ADMIN, "name=x&branch=1"), ("POST", "/staff/999/reset", ADMIN, ""),
            ("GET", "/audit", AUDIT, ""),
            ("GET", "/patrons", CIRC, ""), ("GET", "/patrons/new", CIRC, ""), ("POST", "/patrons/new", CIRC, "card="), ("GET", "/patrons/1", CIRC, ""), ("POST", "/patrons/1", CIRC, "card="), ("POST", "/patrons/1/settle", CIRC, "amount=x"), ("POST", "/patrons/999/reset", CIRC, ""), ("GET", "/holds", CIRC, ""),
            ("GET", "/rules", ADMIN, ""), ("POST", "/rules", ADMIN, "a=x"), ("GET", "/terminals", ADMIN, ""), ("POST", "/terminals", ADMIN, "username="), ("POST", "/terminals/99", ADMIN, "what=toggle"), ("GET", "/targets", ADMIN, ""), ("GET", "/calendar", ADMIN, ""), ("POST", "/calendar", ADMIN, "what=x"), ("GET", "/backup", ADMIN, ""), ("POST", "/staff/999/totp-off", ADMIN, ""), ("POST", "/targets", ADMIN, "name="),
            ("GET", "/acq", ACQ, ""), ("GET", "/vendors", ACQ, ""), ("POST", "/vendors", ACQ, "name="), ("GET", "/funds", ACQ, ""), ("POST", "/funds", ACQ, "name="), ("POST", "/funds/spend", ACQ, "note="), ("GET", "/orders", ACQ, ""), ("POST", "/orders", ACQ, "vendor=9"),
            ("GET", "/orders/9", ACQ, ""), ("POST", "/orders/9/place", ACQ, "a=1"), ("GET", "/suggestions", ACQ, ""), ("POST", "/suggestions/9", ACQ, "accept=1"), ("GET", "/serials", ACQ, ""), ("GET", "/serials/new", ACQ, ""), ("POST", "/serials/new", ACQ, "vol=x"), ("GET", "/serials/9", ACQ, ""), ("POST", "/serials/9", ACQ, "a=1"), ("POST", "/serials/9/extra", ACQ, "a=1"),
            ("GET", "/arrivals", ACQ, ""), ("GET", "/arrivals?late=1", ACQ, ""), ("POST", "/issues/9/receive", ACQ, "a=1"), ("GET", "/eres", ACQ, ""), ("GET", "/eres/new", ACQ, ""), ("POST", "/eres/new", ACQ, "name="), ("GET", "/eres/9", ACQ, ""), ("POST", "/eres/9", ACQ, "name="), ("POST", "/eres/9/list", ACQ, ""), ("POST", "/eres/9/delete", ACQ, ""),
            ("GET", "/catalog/external", CATALOG, ""), ("POST", "/catalog/external", CATALOG, "text=x"),
            ("GET", "/catalog", CATALOG, ""), ("GET", "/catalog/new", CATALOG, ""), ("POST", "/catalog/new", CATALOG, "title="), ("GET", "/catalog/1", CATALOG, ""), ("POST", "/catalog/1", CATALOG, "text=x"),
            ("POST", "/catalog/999/delete", CATALOG, ""), ("POST", "/catalog/999/restore", CATALOG, ""), ("POST", "/catalog/1/items", CATALOG, "barcodes="), ("GET", "/items/1", CATALOG, ""), ("POST", "/items/1", CATALOG, "barcode="),
            ("GET", "/api/authority?q=a", CATALOG, ""), ("GET", "/authority", CATALOG, ""), ("GET", "/authority/new", CATALOG, ""), ("POST", "/authority/new", CATALOG, "kind=1"), ("GET", "/authority/999", CATALOG, ""), ("POST", "/authority/999", CATALOG, "kind=1"), ("POST", "/authority/999/delete", CATALOG, ""),
        ];
        for (m, path, _, body) in routes {
            let api = path.starts_with("/api");
            for t in [None, Some("bogus")] {
                let (s, h, _) = send(&r, m, path, t, &[], body).await;
                if api { assert_eq!(s, StatusCode::UNAUTHORIZED, "{path}") } else { assert_eq!((s, h["location"].to_str().unwrap()), (StatusCode::SEE_OTHER, "/login"), "{path}") }
            }
            for (_, t) in &who {
                let (s, h, _) = send(&r, m, path, Some(t), &[], body).await;
                if api { assert_eq!(s, StatusCode::FORBIDDEN, "臨時密碼不能操作 {path}") } else { assert_eq!((s, h["location"].to_str().unwrap()), (StatusCode::SEE_OTHER, "/account"), "{path}") }
            }
        }
        p.get().await.unwrap().batch_execute("UPDATE staff SET must_change = false").await.unwrap();
        for (m, path, need, body) in routes {
            for (role, t) in &who {
                let (s, h, b) = send(&r, m, path, Some(t), &[], body).await;
                assert_eq!(s != StatusCode::FORBIDDEN, *role == need, "{role} {m} {path} → {s}");
                assert!(!s.is_server_error() && !s.is_redirection(), "{path} {s} {b}");
                if *role == need { assert_eq!(h["cache-control"], "no-store", "{path}") }
            }
        }
        let n: i64 = p.get().await.unwrap().query_one("SELECT count(*) FROM audit WHERE action = 'denied'", &[]).await.unwrap().get(0);
        assert_eq!(n as usize, routes.len() * 5, "每次權限不足都要留下紀錄");

        // 其他網站送來的請求，就算帶著有效登入也要擋下
        let t = Some(who[0].1.as_str());
        let body = r#"{"card":"P1","barcode":"B1"}"#;
        for bad in [("sec-fetch-site", "cross-site"), ("sec-fetch-site", "same-site"), ("origin", "https://evil.test"), ("origin", "null")] {
            assert_eq!(send(&r, "POST", "/api/circ/checkout", t, &[bad], body).await.0, StatusCode::FORBIDDEN, "{bad:?}");
        }
        assert_eq!(send(&r, "POST", "/api/circ/checkout", t, &[("origin", "https://lib.test"), ("sec-fetch-site", "same-origin")], body).await.0, StatusCode::OK);
        // 公開頁面不受影響
        assert_eq!(send(&r, "GET", "/", None, &[], "").await.0, StatusCode::OK);
        // 登出後同一個 cookie 不能再用
        assert_eq!(send(&r, "POST", "/logout", t, &[], "").await.0, StatusCode::SEE_OTHER);
        assert_eq!(send(&r, "GET", "/api/circ/patrons/P1", t, &[], "").await.0, StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn 來源位址不採信使用者偽造的部分() {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", "1.1.1.1, 203.0.113.9".parse().unwrap());
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        assert_eq!(client_ip(ip("127.0.0.1"), &h), ip("203.0.113.9"));
        assert_eq!(client_ip(ip("192.168.1.5"), &h), ip("192.168.1.5"));
        assert_eq!(client_ip(ip("::1"), &HeaderMap::new()), ip("::1"));
    }
}
