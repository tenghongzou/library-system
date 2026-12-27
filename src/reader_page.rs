//! 讀者自助：借閱、續借、預約、費用與通知。
use crate::{
    circ::{self, CircError}, catalog_page::user_error, hold, marc::kind_name, patron::{self, FEE_KINDS, Reader},
    staff::{Ip, branches, cookie, field_error, notice}, ui, web::{App, Fail, S, comma, encode, page as public},
};
use axum::{Extension, Form, extract::{Path, Query, Request, State}, http::{StatusCode, header}, middleware::Next, response::{IntoResponse, Redirect, Response}};
use maud::{Markup, html};
use serde::Deserialize;
use std::sync::Arc;

pub const COOKIE: &str = "__Host-reader";
const COOKIE_ATTR: &str = "Path=/; Secure; HttpOnly; SameSite=Strict";
type Me = Extension<Arc<Reader>>;

/// 登入後要回到的頁面。只接受本站的預約頁與電子資源，不能被用來轉址到別的網站
fn safe_next(s: &str) -> &str {
    let digits = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    let ok = ["/my/hold?record=", "/e/title/", "/e/"].iter().any(|p| s.strip_prefix(p).is_some_and(digits));
    if ok { s } else { "/my" }
}

pub async fn guard(State(a): S, Extension(ip): Extension<Ip>, mut req: Request, next: Next) -> Response {
    let me = match cookie(req.headers(), COOKIE) {
        Some(t) => match patron::session(&a.pool, t, ip.0).await {
            Ok(m) => m,
            Err(e) => return Fail::from(e).into_response(),
        },
        None => None,
    };
    let path = req.uri().path_and_query().map_or("", |p| p.as_str());
    let Some(me) = me else { return Redirect::to(&format!("/my/login?next={}", encode(safe_next(path)))).into_response() };
    if me.must_change && !matches!(req.uri().path(), "/my/account" | "/my/logout") {
        return Redirect::to("/my/account").into_response();
    }
    let me = Arc::new(me);
    ui::set_reader(me.clone());
    req.extensions_mut().insert(me);
    let mut r = next.run(req).await;
    r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    r
}

fn page(me: &Reader, title: &str, body: Markup) -> Markup {
    // 剛改完密碼時，傳進來的狀態比登入時查到的新
    ui::set_reader(Arc::new(me.clone()));
    public(title, body)
}

fn login_page(next: &str, error: Option<&str>) -> Markup {
    public("讀者登入", html! {
        h1 { "讀者登入" }
        form.narrow method="post" action="/my/login" {
            (field_error(error))
            input type="hidden" name="next" value=(next);
            label for="card" { "借書證號" } input #card name="card" required autofocus aria-invalid=[error.map(|_| "true")] aria-describedby=[error.map(|_| "err")] autocomplete="username" autocapitalize="none";
            label for="password" { "密碼" } input #password type="password" name="password" required autocomplete="current-password";
            button { "登入" }
        }
        p { "還沒有密碼或忘記密碼，請帶借書證到櫃檯辦理。" }
    })
}

#[derive(Deserialize)]
pub struct Login {
    #[serde(default)]
    next: String,
    #[serde(default)]
    card: String,
    #[serde(default)]
    password: String,
}
pub async fn login_form(Query(q): Query<Login>) -> Markup {
    login_page(safe_next(&q.next), None)
}
pub async fn login(State(a): S, Extension(ip): Extension<Ip>, Form(f): Form<Login>) -> Result<Response, Fail> {
    let next = safe_next(&f.next);
    match patron::login(&a.pool, &f.card, f.password, ip.0).await? {
        Some(t) => Ok(([(header::SET_COOKIE, format!("{COOKIE}={t}; {COOKIE_ATTR}"))], Redirect::to(next)).into_response()),
        None => Ok((StatusCode::UNAUTHORIZED, login_page(next, Some("借書證號或密碼錯誤。連續錯誤 10 次會暫停登入 15 分鐘。"))).into_response()),
    }
}
pub async fn logout(State(a): S, Extension(me): Me) -> Result<Response, Fail> {
    patron::logout(&a.pool, &me).await?;
    Ok(([(header::SET_COOKIE, format!("{COOKIE}=; Max-Age=0; {COOKIE_ATTR}"))], Redirect::to("/")).into_response())
}

async fn home_page(a: &App, me: &Reader, msg: Option<Result<&str, &str>>) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let loans = c.query(
        "SELECT i.barcode, r.id, r.title, to_char(l.due_at AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD'), l.due_at < now(), i.call_no, r.lang FROM loan l JOIN item i ON i.id = l.item_id JOIN record r ON r.id = i.record_id WHERE l.patron_id = $1 ORDER BY l.due_at", &[&me.id]).await?;
    let holds = c.query(
        "SELECT h.id, r.id, r.title, h.status, b.name, to_char(h.ready_until AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD'), (SELECT count(*) FROM hold x WHERE x.record_id = h.record_id AND x.id < h.id AND x.status = 0), r.lang
         FROM hold h JOIN record r ON r.id = h.record_id JOIN branch b ON b.id = h.branch_id WHERE h.patron_id = $1 ORDER BY h.status = 2 DESC, h.id", &[&me.id]).await?;
    let fees = c.query("SELECT f.kind, f.balance, f.note, r.title, to_char(f.created_at AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD') FROM fee f LEFT JOIN item i ON i.id = f.item_id LEFT JOIN record r ON r.id = i.record_id WHERE f.patron_id = $1 AND f.balance > 0 ORDER BY f.id", &[&me.id]).await?;
    let notes = c.query("SELECT subject, body, to_char(created_at AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD HH24:MI') FROM notice WHERE patron_id = $1 ORDER BY id DESC LIMIT 10", &[&me.id]).await?;
    let owed: i64 = fees.iter().map(|f| f.get::<_, i32>(1) as i64).sum();
    Ok(page(me, "我的借閱", html! {
        h1 { "我的借閱" }
        (notice(msg))
        h2 { "借閱中 " (loans.len()) " 件" }
        @if loans.is_empty() { p { "目前沒有借閱中的資料。" } } @else { table.stack {
            thead { tr { th { "題名" } th { "到期日" } th { "操作" } } }
            tbody { @for l in &loans { @let title: String = l.get(2); tr {
                th scope="row" { a href=(format!("/record/{}", l.get::<_, i64>(1))) lang=[ui::lang(l.get(6), &title)] dir="auto" { (title) } }
                td.time { @if l.get(4) { (ui::warn(format!("{} 已逾期，請盡快歸還", l.get::<_, String>(3)))) } @else { (l.get::<_, String>(3)) " 到期" } }
                td { @if !l.get::<_, bool>(4) { form method="post" action="/my/renew" { input type="hidden" name="barcode" value=(l.get::<_, String>(0)); button.plain aria-label=(format!("續借「{title}」")) { "續借" } } } }
            } } }
        } }
        h2 { "預約 " (holds.len()) " 筆" }
        @if holds.is_empty() { p { "目前沒有預約。" } } @else { table.stack {
            thead { tr { th { "題名" } th { "狀態" } th { "取書館" } th { "操作" } } }
            tbody { @for h in &holds { @let title: String = h.get(2); @let ahead: i64 = h.get(6); tr {
                th scope="row" { a href=(format!("/record/{}", h.get::<_, i64>(1))) lang=[ui::lang(h.get(7), &title)] dir="auto" { (title) } }
                td { @match h.get::<_, i16>(3) { 2 => { (ui::ok(format!("可以取書，保留到 {}", h.get::<_, String>(5)))) } 1 => { (ui::plain("truck", "正在送往取書館")) } _ => { (ui::plain("clock", if ahead == 0 { "等候中，下一位就是你".to_string() } else { format!("等候中，前面還有 {ahead} 人") })) } } }
                td data-l="取書館" { (h.get::<_, String>(4)) }
                td { a href=(format!("/my/holds/{}/cancel", h.get::<_, i64>(0))) aria-label=(format!("取消預約「{title}」")) { "取消預約…" } }
            } } }
        } }
        @if owed > 0 {
            h2 { "未繳費用 " (comma(owed)) " 元" }
            ul { @for f in &fees { li { (FEE_KINDS[f.get::<_, i16>(0) as usize]) " " (f.get::<_, i32>(1)) " 元" @if let Some(t) = f.get::<_, Option<String>>(3) { "，" (t) } @if !f.get::<_, String>(2).is_empty() { "，" (f.get::<_, String>(2)) } "（" (f.get::<_, String>(4)) "）" } } }
            p { "請到櫃檯繳費。" }
        }
        @if !notes.is_empty() {
            h2 { "最近通知" }
            @for n in &notes { details { summary { (n.get::<_, String>(0)) " " small { (n.get::<_, String>(2)) } } p.pre { (n.get::<_, String>(1)) } } }
        }
    }))
}

#[derive(Deserialize)]
pub struct Done {
    done: Option<String>,
}
pub async fn home(State(a): S, Extension(me): Me, Query(d): Query<Done>) -> Result<Markup, Fail> {
    let m = match d.done.as_deref() { Some("renew") => Some(Ok("已續借，請看新的到期日。")), Some("hold") => Some(Ok("已預約，可以取書時會通知你。")), Some("cancel") => Some(Ok("預約已取消。")), _ => None };
    home_page(&a, &me, m).await
}

async fn finish(a: &App, me: &Reader, r: Result<(), CircError>, done: &str) -> Result<Response, Fail> {
    match r {
        Ok(()) => Ok(Redirect::to(&format!("/my?done={done}")).into_response()),
        Err(e) => Ok((StatusCode::CONFLICT, home_page(a, me, Some(Err(&user_error(e)?))).await?).into_response()),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Suggest {
    title: String,
    author: String,
    number: String,
    reason: String,
}
async fn suggest_page(a: &App, me: &Reader, f: &Suggest, msg: Option<Result<&str, &str>>) -> Result<Markup, Fail> {
    let rows = a.pool.get().await?.query("SELECT title, status, reply FROM suggestion WHERE patron_id = $1 ORDER BY id DESC LIMIT 20", &[&me.id]).await?;
    Ok(page(me, "推薦購書", html! {
        h1 { "推薦購書" } p { "找不到想看的書嗎？可以推薦給圖書館，審核結果會通知你。" } (notice(msg))
        form.narrow method="post" action="/my/suggest" autocomplete="off" {
            label for="title" { "題名" } input #title name="title" value=(f.title) required maxlength="300"; label for="author" { "作者" } input #author name="author" value=(f.author) maxlength="200";
            label for="number" { "ISBN 或 ISSN（可不填）" } input #number name="number" value=(f.number) maxlength="30"; label for="reason" { "推薦理由（可不填）" } textarea #reason name="reason" rows="3" maxlength="500" { "\n" (f.reason) } button { "送出" }
        }
        @if !rows.is_empty() { h2 { "我的推薦" } ul { @for r in &rows { li { (r.get::<_, String>(0)) "：" @match r.get::<_, i16>(1) { 1 => { (ui::ok("同意採購")) } 2 => { (ui::plain("circle-x", "這次沒有採購")) } _ => { (ui::plain("clock", "審核中")) } } @if !r.get::<_, String>(2).is_empty() { "，" (r.get::<_, String>(2)) } } } } }
    }))
}
pub async fn suggest_form(State(a): S, Extension(me): Me) -> Result<Markup, Fail> {
    suggest_page(&a, &me, &Suggest::default(), None).await
}
pub async fn suggest(State(a): S, Extension(me): Me, Form(f): Form<Suggest>) -> Result<Response, Fail> {
    match crate::acq::suggest(&a.pool, &me.by, me.id, &f.title, &f.author, &f.number, &f.reason).await {
        Ok(()) => Ok(suggest_page(&a, &me, &Suggest::default(), Some(Ok("已送出，謝謝推薦。"))).await?.into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, suggest_page(&a, &me, &f, Some(Err(&user_error(e)?))).await?).into_response()),
    }
}

#[derive(Deserialize)]
pub struct Code {
    barcode: String,
}
pub async fn renew(State(a): S, Extension(me): Me, Form(f): Form<Code>) -> Result<Response, Fail> {
    let r = circ::renew(&a.pool, &me.by, &f.barcode, Some(me.id)).await.map(drop);
    finish(&a, &me, r, "renew").await
}
/// 取消後會失去順位，先請讀者確認
pub async fn ask_cancel(State(a): S, Extension(me): Me, Path(id): Path<i64>) -> Result<Markup, Fail> {
    let r = a.pool.get().await?.query_opt("SELECT r.title, b.name, r.lang FROM hold h JOIN record r ON r.id = h.record_id JOIN branch b ON b.id = h.branch_id WHERE h.id = $1 AND h.patron_id = $2", &[&id, &me.id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此預約，可能已經取消或領取".into()))?;
    Ok(page(&me, "取消預約", ui::confirm("取消預約", "/my", &[("題名", ui::title(r.get(2), r.get(0))), ("取書館", html! { (r.get::<_, String>(1)) })], "取消後會失去目前的順位，再預約要重新排隊。", html! { form method="post" action=(format!("/my/holds/{id}/cancel")) { button.danger { "確認取消預約" } } })))
}
pub async fn cancel(State(a): S, Extension(me): Me, Path(id): Path<i64>) -> Result<Response, Fail> {
    let r = hold::cancel(&a.pool, &me.by, id, Some(me.id)).await;
    finish(&a, &me, r, "cancel").await
}

#[derive(Deserialize)]
pub struct HoldForm {
    record: i64,
    #[serde(default)]
    branch: i16,
    #[serde(default)]
    item: i64,
}
/// 預約哪一筆，以及取書館與冊次的欄位。讀者自助與館員代辦共用
pub struct HoldFields {
    pub title: Markup,
    pub about: Markup,
    pub inputs: Markup,
}
pub async fn hold_fields(a: &App, record: i64, branch: i16, item: i64) -> Result<HoldFields, Fail> {
    let c = a.pool.get().await?;
    let r = c.query_opt("SELECT title, kind, (SELECT count(*) FROM hold WHERE record_id = $1 AND status = 0), lang, creator, year FROM record WHERE id = $1 AND NOT deleted", &[&record]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此書目".into()))?;
    // 指定的那件排最前面，冊數超過上限時也一定在清單裡
    let items = c.query("SELECT i.id, i.barcode, i.call_no, b.name FROM item i JOIN branch b ON b.id = i.branch_id WHERE i.record_id = $1 AND i.status IN (0, 2) ORDER BY i.id = $2 DESC, i.id LIMIT 200", &[&record, &item]).await?;
    drop(c);
    Ok(HoldFields {
        title: ui::title(r.get(3), r.get(0)),
        about: html! { p.meta { (kind_name(r.get(1))) @if let Some(x) = r.get::<_, Option<String>>(4) { " · " (x) } @if let Some(x) = r.get::<_, Option<i16>>(5) { " · " (x) } " · 目前 " (r.get::<_, i64>(2)) " 人等候" } },
        inputs: html! {
            input type="hidden" name="record" value=(record);
            label for="branch" { "取書館" } select #branch name="branch" { @for (id, n) in branches(a).await? { option value=(id) selected[id == branch] { (n) } } }
            @if items.len() > 1 {
                label for="item" { "要哪一件（套書或期刊請指定冊次）" }
                select #item name="item" { option value="0" { "任何一件都可以" } @for i in &items { @let id: i64 = i.get(0); option value=(id) selected[id == item] { (i.get::<_, Option<String>>(2).unwrap_or_default()) " " (i.get::<_, String>(1)) "（" (i.get::<_, String>(3)) "）" } } }
            }
        },
    })
}

async fn hold_page(a: &App, me: &Reader, f: &HoldForm, error: Option<&str>) -> Result<Markup, Fail> {
    let h = hold_fields(a, f.record, f.branch, f.item).await?;
    Ok(page(me, "預約", html! {
        p { a href=(format!("/record/{}", f.record)) { "回書目" } }
        h1 { "預約「" (h.title) "」" }
        (h.about)
        (notice(error.map(Err)))
        form.narrow method="post" action="/my/hold" { (h.inputs) button { "預約" } }
        p { "可以取書時會通知你，並保留 " (hold::PICKUP_DAYS) " 天。" }
    }))
}
pub async fn hold_form(State(a): S, Extension(me): Me, Query(f): Query<HoldForm>) -> Result<Markup, Fail> {
    hold_page(&a, &me, &f, None).await
}
pub async fn place(State(a): S, Extension(me): Me, Form(f): Form<HoldForm>) -> Result<Response, Fail> {
    match hold::place(&a.pool, &me.by, me.id, f.record, Some(f.item).filter(|i| *i > 0), f.branch).await {
        Ok(_) => Ok(Redirect::to("/my?done=hold").into_response()),
        Err(e) => Ok((StatusCode::CONFLICT, hold_page(&a, &me, &f, Some(&user_error(e)?)).await?).into_response()),
    }
}

async fn account_page(a: &App, me: &Reader, msg: Option<Result<&str, &str>>) -> Result<Markup, Fail> {
    let r = a.pool.get().await?.query_one("SELECT email, to_char(expires, 'YYYY-MM-DD'), t.name FROM patron p JOIN patron_type t ON t.id = p.type_id WHERE p.id = $1", &[&me.id]).await?;
    Ok(page(me, "我的帳號", html! {
        h1 { (me.name) }
        dl { dt { "借書證號" } dd { (me.card) } dt { "類型" } dd { (r.get::<_, String>(2)) } dt { "有效期限" } dd { (r.get::<_, String>(1)) } }
        @if me.must_change { p { "你目前使用臨時密碼，更改後才能開始使用。" } }
        (notice(msg))
        @if !me.must_change {
            h2 { "通知信箱" }
            form.narrow method="post" action="/my/account" {
                input type="hidden" name="what" value="email";
                label for="email" { "Email（留空就不寄信，只在網站顯示通知）" } input #email type="email" name="email" value=(r.get::<_, Option<String>>(0).unwrap_or_default()) maxlength="254" autocomplete="email";
                button { "儲存" }
            }
        }
        h2 { "更改密碼" }
        form.narrow method="post" action="/my/account" {
            input type="hidden" name="username" value=(me.card) autocomplete="username";
            label for="old" { "目前的密碼" } input #old type="password" name="old" required autocomplete="current-password";
            label for="new" { "新密碼（至少 8 個字元）" } input #new type="password" name="new" required minlength="8" maxlength="128" autocomplete="new-password";
            label for="again" { "再輸入一次新密碼" } input #again type="password" name="again" required autocomplete="new-password";
            button { "更改密碼" }
        }
    }))
}
pub async fn account(State(a): S, Extension(me): Me) -> Result<Markup, Fail> {
    account_page(&a, &me, None).await
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Change {
    what: String,
    email: String,
    old: String,
    new: String,
    again: String,
}
pub async fn change(State(a): S, Extension(me): Me, Form(f): Form<Change>) -> Result<Response, Fail> {
    if f.what == "email" && !me.must_change {
        let e = match patron::check_email(&f.email) {
            Ok(e) => e,
            Err(e) => return Ok((StatusCode::UNPROCESSABLE_ENTITY, account_page(&a, &me, Some(Err(&user_error(e)?))).await?).into_response()),
        };
        a.pool.get().await?.execute("UPDATE patron SET email = $2 WHERE id = $1", &[&me.id, &e]).await?;
        return Ok(account_page(&a, &me, Some(Ok("通知信箱已更新。"))).await?.into_response());
    }
    let r = if f.new != f.again { Err(CircError::Denied("兩次輸入的新密碼不同")) } else { patron::change_password(&a.pool, &me, f.old, f.new).await };
    match r {
        Ok(()) => Ok(account_page(&a, &Reader { must_change: false, ..(*me).clone() }, Some(Ok("密碼已更改，其他裝置已登出。"))).await?.into_response()),
        Err(e) => Ok((StatusCode::CONFLICT, account_page(&a, &me, Some(Err(&user_error(e)?))).await?).into_response()),
    }
}
