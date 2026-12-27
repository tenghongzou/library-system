//! 館員頁面：讀者、費用、預約架、借閱規則與自助機。
use crate::{
    auth::{self, By, Me}, catalog_page::user_error, circ::{self, CircError}, hold, index::Params, reader_page::hold_fields, marc::{KINDS, kind_name}, patron::{self, FEE_KINDS, Profile},
    staff::{User, branches, notice, page}, ui, web::{App, Fail, S, comma, encode, find},
};
use axum::{Extension, Form, extract::{Path, Query, State}, http::StatusCode, response::{IntoResponse, Redirect, Response}};
use maud::{Markup, html};
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc};

type Msg<'a> = Option<Result<&'a str, &'a str>>;
type Raw = Form<Vec<(String, String)>>;

#[derive(Deserialize)]
pub struct Search {
    #[serde(default)]
    q: String,
}
pub async fn list(State(a): S, Extension(me): User, Query(s): Query<Search>) -> Result<Response, Fail> {
    let c = a.pool.get().await?;
    let q = s.q.trim();
    if !q.is_empty() && let Some(r) = c.query_opt("SELECT id FROM patron WHERE card_no = $1", &[&q]).await? {
        return Ok(Redirect::to(&format!("/patrons/{}", r.get::<_, i64>(0))).into_response());
    }
    let like = q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_") + "%";
    let rows = if q.is_empty() { vec![] } else { c.query("SELECT p.id, p.card_no, p.name, t.name FROM patron p JOIN patron_type t ON t.id = p.type_id WHERE p.name LIKE $1 ORDER BY p.name, p.id LIMIT 50", &[&like]).await? };
    Ok(page(&me, "讀者", html! {
        h1 { "讀者" }
        p { a.button href="/patrons/new" { "新增讀者" } }
        form.search action="/patrons" { label for="q" { "借書證號，或姓名開頭" } div.row { input #q type="search" name="q" value=(q) maxlength="50" autofocus; button { "查詢" } } }
        @if !q.is_empty() && rows.is_empty() { p { "找不到這位讀者。" } }
        ul.plainlist { @for r in &rows { li { a href=(format!("/patrons/{}", r.get::<_, i64>(0))) { (r.get::<_, String>(2)) } " " small { (r.get::<_, String>(1)) " · " (r.get::<_, String>(3)) } } } }
        @if rows.len() == 50 { p { "只列出前 50 位，請輸入完整姓名或證號。" } }
    }).into_response())
}

type Types = Vec<(i16, String)>;
async fn types(a: &App) -> Result<Types, Fail> {
    Ok(a.pool.get().await?.query("SELECT id, name FROM patron_type ORDER BY id", &[]).await?.iter().map(|r| (r.get(0), r.get(1))).collect())
}

fn fields(p: &Profile, types: &Types) -> Markup {
    html! {
        label for="card" { "借書證號" } input #card name="card" value=(p.card) required maxlength="40" autocapitalize="none";
        label for="name" { "姓名" } input #name name="name" value=(p.name) required maxlength="50";
        label for="kind" { "類型" } select #kind name="kind" { @for (k, n) in types { option value=(k) selected[*k == p.kind] { (n) } } }
        label for="expires" { "有效期限" } input #expires type="date" name="expires" value=(p.expires.map(|d| d.to_string()).unwrap_or_default()) required;
        label for="email" { "Email（選填）" } input #email type="email" name="email" value=(p.email) maxlength="254";
        label { input type="checkbox" name="blocked" checked[p.blocked]; " 停權" }
    }
}
fn from(raw: Vec<(String, String)>) -> Profile {
    let mut p = Profile::default();
    for (k, v) in raw {
        let v = v.trim().to_string();
        match k.as_str() {
            "card" => p.card = v,
            "name" => p.name = v,
            "kind" => p.kind = v.parse().unwrap_or(0),
            "expires" => p.expires = v.parse().ok(),
            "email" => p.email = v,
            "blocked" => p.blocked = true,
            _ => {}
        }
    }
    p
}

fn new_page(me: &Me, p: &Profile, t: &Types, error: Option<&str>) -> Markup {
    page(me, "新增讀者", html! { p { a href="/patrons" { "回讀者" } } h1 { "新增讀者" } (notice(error.map(Err))) form.narrow method="post" action="/patrons/new" autocomplete="off" { (fields(p, t)) button { "新增" } } })
}
pub async fn new_form(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    let p = Profile { expires: crate::marc::taipei_now().date_naive().checked_add_months(chrono::Months::new(36)), kind: 1, ..Default::default() };
    Ok(new_page(&me, &p, &types(&a).await?, None))
}
pub async fn create(State(a): S, Extension(me): User, Form(raw): Raw) -> Result<Response, Fail> {
    let p = from(raw);
    match patron::save(&a.pool, &me.by, None, &p).await {
        Ok(id) => Ok(Redirect::to(&format!("/patrons/{id}?done=1")).into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, new_page(&me, &p, &types(&a).await?, Some(&user_error(e)?))).into_response()),
    }
}

async fn show(a: &App, me: &Me, id: i64, msg: Msg<'_>, typed: Option<&Profile>) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let r = c.query_opt("SELECT card_no, name, type_id, expires, coalesce(email, ''), blocked, pw_hash IS NOT NULL, expires < (now() AT TIME ZONE 'Asia/Taipei')::date, (SELECT name FROM patron_type t WHERE t.id = type_id) FROM patron WHERE id = $1", &[&id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此讀者".into()))?;
    let p = Profile { card: r.get(0), name: r.get(1), kind: r.get(2), expires: r.get(3), email: r.get(4), blocked: r.get(5) };
    // 看得到借了什麼，所以要留下是誰查閱的
    auth::log(&c, &me.by, "patron_view", &p.card, "").await?;
    let loans = c.query("SELECT i.barcode, r.title, to_char(l.due_at AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD'), l.due_at < now(), l.renewed, r.lang FROM loan l JOIN item i ON i.id = l.item_id JOIN record r ON r.id = i.record_id WHERE l.patron_id = $1 ORDER BY l.due_at", &[&id]).await?;
    let holds = c.query("SELECT h.id, r.title, h.status, b.name, to_char(h.ready_until AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD'), r.lang FROM hold h JOIN record r ON r.id = h.record_id JOIN branch b ON b.id = h.branch_id WHERE h.patron_id = $1 ORDER BY h.id", &[&id]).await?;
    let fees = c.query("SELECT f.kind, f.amount, f.balance, f.note, r.title, to_char(f.created_at AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD'), r.lang FROM fee f LEFT JOIN item i ON i.id = f.item_id LEFT JOIN record r ON r.id = i.record_id WHERE f.patron_id = $1 ORDER BY f.balance > 0 DESC, f.id DESC LIMIT 30", &[&id]).await?;
    let owed = patron::owed(&c, id).await?;
    drop(c);
    let act = |s: &str| format!("/patrons/{id}/{s}");
    let late = loans.iter().filter(|l| l.get(3)).count();
    Ok(page(me, &p.name, html! {
        p { a href="/patrons" { "回讀者" } }
        h1 { (p.name) }
        dl {
            dt { "借書證號" } dd.id { (p.card) } dt { "類型" } dd { (r.get::<_, String>(8)) }
            dt { "有效期限" } dd { (p.expires.map(|d| d.to_string()).unwrap_or_default()) @if r.get(7) { " " (ui::bad("已過期")) } }
            @if p.blocked || late > 0 || owed > 0 { dt { "注意" } dd { @if p.blocked { (ui::bad("停權")) " " } @if late > 0 { (ui::warn(format!("逾期 {late} 件"))) " " } @if owed > 0 { (ui::warn(format!("未繳 {} 元", comma(owed)))) } } }
        }
        (notice(msg))
        h2 { "借閱中 " (loans.len()) " 件" }
        @if !loans.is_empty() { table.stack {
            thead { tr { th { "題名" } th { "條碼" } th { "到期日" } th { "已續借" } th { "操作" } } }
            tbody { @for l in &loans { @let (code, title): (String, String) = (l.get(0), l.get(1)); tr {
                th scope="row" { (ui::title(l.get(5), &title)) } td.id data-l="條碼" { (code) }
                td.time data-l="到期" { @if l.get(3) { (ui::warn(format!("{} 逾期", l.get::<_, String>(2)))) } @else { (l.get::<_, String>(2)) } } td data-l="已續借" { (l.get::<_, i16>(4)) " 次" }
                td { div.inline {
                    @if l.get(3) { small { "逾期不能續借" } } @else { form method="post" action=(act("renew")) { input type="hidden" name="barcode" value=(code); button.plain aria-label=(format!("續借「{title}」")) { "續借" } } }
                    a href=(format!("{}?barcode={}", act("lost"), encode(&code))) aria-label=(format!("登記遺失「{title}」")) { "登記遺失…" }
                } }
            } } }
        } }
        h2 { "預約 " (holds.len()) " 筆" }
        @if !holds.is_empty() { table.stack { thead { tr { th { "題名" } th { "取書館" } th { "狀態" } th { "操作" } } } tbody { @for h in &holds { @let title: String = h.get(1); tr {
            th scope="row" { (ui::title(h.get(5), &title)) } td data-l="取書館" { (h.get::<_, String>(3)) } td { @match h.get::<_, i16>(2) { 2 => { (ui::ok(format!("可取書，保留到 {}", h.get::<_, String>(4)))) } 1 => { (ui::plain("truck", "調撥中")) } _ => { (ui::plain("clock", "等候中")) } } }
            td { a href=(format!("{}?hold={}", act("unhold"), h.get::<_, i64>(0))) aria-label=(format!("取消預約「{title}」")) { "取消預約…" } }
        } } } } }
        (hold_search(id, ""))
        h2 { "費用" }
        @if owed > 0 {
            form.filter method="post" action=(act("settle")) {
                div { label for="amount" { "收款金額（未繳共 " (comma(owed)) " 元）" } input #amount name="amount" value=(owed) inputmode="numeric" required; }
                button { "收款" }
            }
            details { summary { "減免" } form.narrow method="post" action=(act("settle")) {
                label for="wa" { "減免金額（未繳共 " (comma(owed)) " 元）" } input #wa name="amount" inputmode="numeric" required; label for="wn" { "原因（會記入稽核）" } input #wn name="note" required maxlength="200";
                button.danger name="waive" value="1" { "減免，不收這筆錢" }
            } }
        }
        @if !fees.is_empty() { div.scroll { table {
            thead { tr { th { "日期" } th { "項目" } th.n { "金額" } th.n { "未繳" } } }
            tbody { @for f in &fees { tr { td.time { (f.get::<_, String>(5)) } td { (FEE_KINDS[f.get::<_, i16>(0) as usize]) @if let Some(t) = f.get::<_, Option<&str>>(4) { "，" (ui::title(f.get(6), t)) } @if !f.get::<_, String>(3).is_empty() { "，" (f.get::<_, String>(3)) } } td.n { (comma(f.get::<_, i32>(1) as i64)) } td.n { (comma(f.get::<_, i32>(2) as i64)) } } } }
        } } } @else { p.mut { "沒有費用紀錄。" } }
        details { summary { "加收其他費用" } form.narrow method="post" action=(act("fee")) {
            label for="fa" { "金額" } input #fa name="amount" inputmode="numeric" required; label for="fn" { "原因" } input #fn name="note" required maxlength="200"; button { "加收" }
        } }
        details open[typed.is_some()] { summary { "修改資料" } form.narrow method="post" action=(format!("/patrons/{id}")) autocomplete="off" { (fields(typed.unwrap_or(&p), &types(a).await?)) button { "儲存" } } }
        details { summary { "網站與自助機密碼" }
            p { @if r.get(6) { "已設定。忘記密碼或被鎖定時可以重設，會登出所有裝置。" } @else { "尚未設定，讀者還不能登入網站。" } }
            form method="post" action=(act("reset")) { button { "產生臨時密碼" } }
        }
    }))
}

/// 登記遺失與取消預約會立即生效、無法復原，先列出內容請館員確認
pub async fn ask(State(a): S, Extension(me): User, Path((id, what)): Path<(i64, String)>, Query(f): Query<Act>) -> Result<Response, Fail> {
    if what == "hold" {
        return hold_page(&a, &me, id, &f, None).await;
    }
    let text = |r: &tokio_postgres::Row, i: usize| html! { (r.get::<_, String>(i)) };
    let c = a.pool.get().await?;
    let back = format!("/patrons/{id}");
    let gone = || Fail(StatusCode::NOT_FOUND, "這筆資料已經處理過，或不屬於這位讀者".into());
    let (title, facts, effect, form) = match what.as_str() {
        "lost" => {
            let r = c.query_opt("SELECT r.title, i.barcode, p.name, to_char(l.due_at AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD'), r.lang FROM loan l JOIN item i ON i.id = l.item_id JOIN record r ON r.id = i.record_id JOIN patron p ON p.id = l.patron_id WHERE l.patron_id = $1 AND i.barcode = $2", &[&id, &f.barcode]).await?.ok_or_else(gone)?;
            ("登記遺失", vec![("題名", ui::title(r.get(4), r.get(0))), ("條碼", text(&r, 1)), ("讀者", text(&r, 2)), ("到期日", text(&r, 3))], "會立即結束這筆借閱、把館藏改為遺失，並把賠償金額記到讀者名下。", html! {
                input type="hidden" name="barcode" value=(f.barcode); label for="amount" { "賠償金額（元，不收費填 0）" } input #amount name="amount" inputmode="numeric" required maxlength="7";
                button.danger { "確認登記遺失" }
            })
        }
        "unhold" => {
            let r = c.query_opt("SELECT r.title, b.name, p.name, r.lang FROM hold h JOIN record r ON r.id = h.record_id JOIN branch b ON b.id = h.branch_id JOIN patron p ON p.id = h.patron_id WHERE h.id = $1 AND h.patron_id = $2", &[&f.hold, &id]).await?.ok_or_else(gone)?;
            ("取消預約", vec![("題名", ui::title(r.get(3), r.get(0))), ("取書館", text(&r, 1)), ("讀者", text(&r, 2))], "取消後會失去目前的順位，再預約要重新排隊。", html! { input type="hidden" name="hold" value=(f.hold); button.danger { "確認取消預約" } })
        }
        _ => return Err(Fail(StatusCode::NOT_FOUND, "沒有這項操作".into())),
    };
    Ok(page(&me, title, ui::confirm(title, &back, &facts, effect, html! { form.narrow method="post" action=(format!("{back}/{what}")) { (form) } })).into_response())
}

#[derive(Deserialize)]
pub struct Done {
    done: Option<String>,
    n: Option<i64>,
}
pub async fn view(State(a): S, Extension(me): User, Path(id): Path<i64>, Query(d): Query<Done>) -> Result<Markup, Fail> {
    let n = comma(d.n.unwrap_or(0));
    let m = d.done.map(|d| match d.as_str() {
        "renew" => "已續借，請看新的到期日。".into(), "lost" => "已登記遺失，借閱已結束。".into(), "pay" => format!("已收款 {n} 元。"), "waive" => format!("已減免 {n} 元。"),
        "fee" => format!("已加收 {n} 元。"), "hold" => "已預約。".into(), "unhold" => "預約已取消。".into(), _ => "已儲存。".to_string(),
    });
    show(&a, &me, id, m.as_deref().map(Ok), None).await
}
async fn finish(a: &App, me: &Me, id: i64, r: Result<(), CircError>, done: &str, typed: Option<&Profile>) -> Result<Response, Fail> {
    match r {
        Ok(()) => Ok(Redirect::to(&format!("/patrons/{id}?done={done}")).into_response()),
        Err(e) => Ok((StatusCode::CONFLICT, show(a, me, id, Some(Err(&user_error(e)?)), typed).await?).into_response()),
    }
}
pub async fn save(State(a): S, Extension(me): User, Path(id): Path<i64>, Form(raw): Raw) -> Result<Response, Fail> {
    let p = from(raw);
    let r = patron::save(&a.pool, &me.by, Some(id), &p).await.map(drop);
    finish(&a, &me, id, r, "save", Some(&p)).await
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Act {
    barcode: String,
    amount: String,
    note: String,
    waive: String,
    /// 要預約的書目與指定的那件（0 表示不指定）
    record: Option<i64>,
    item: i64,
    branch: i16,
    hold: i64,
    q: String,
}
/// 對讀者的各種操作。處理失敗時回到同一頁並顯示原因
pub async fn act(State(a): S, Extension(me): User, Path((id, what)): Path<(i64, String)>, Form(f): Form<Act>) -> Result<Response, Fail> {
    let amount = || f.amount.trim().replace(',', "").parse::<i32>().map_err(|_| CircError::Denied("金額要是整數"));
    let (p, by) = (&a.pool, &me.by);
    let r = async {
        match what.as_str() {
            "renew" => circ::renew(p, by, f.barcode.trim(), Some(id)).await.map(drop),
            "lost" => circ::lost(p, by, f.barcode.trim(), amount()?).await,
            "settle" => patron::settle(p, by, id, amount()?, (f.waive == "1").then_some(f.note.as_str())).await.map(drop),
            "fee" => patron::add_fee(p, by, id, amount()?, &f.note).await,
            "hold" => hold::place(p, by, id, f.record.ok_or(CircError::Denied("請先選擇要預約的書目"))?, Some(f.item).filter(|i| *i > 0), f.branch).await.map(drop),
            "unhold" => hold::cancel(p, by, f.hold, Some(id)).await,
            _ => Err(CircError::NotFound("沒有這項操作")),
        }
    }.await;
    if what == "reset" {
        let (card, pw) = patron::reset(p, by, id).await?;
        return Ok(page(&me, "臨時密碼", html! {
            h1 { "「" (card) "」的臨時密碼" } p.secret { (pw) }
            p { "離開此頁後就無法再看到。請當面交給讀者，首次登入時必須更改。" } p { a href=(format!("/patrons/{id}")) { "回讀者資料" } }
        }).into_response());
    }
    // 預約不成時留在同一筆書目，可以改選冊次或取書館
    let r = match r {
        Err(e) if what == "hold" => {
            let mut page = hold_page(&a, &me, id, &f, Some(&user_error(e)?)).await?;
            *page.status_mut() = StatusCode::CONFLICT;
            return Ok(page);
        }
        r => r,
    };
    let done = match what.as_str() { "settle" if f.waive == "1" => "waive", "settle" => "pay", w => w };
    let n = amount().unwrap_or(0);
    finish(&a, &me, id, r, &format!("{done}&n={n}"), None).await
}

fn hold_search(id: i64, q: &str) -> Markup {
    html! { form.search action=(format!("/patrons/{id}/hold")) role="search" { label for="hq" { "替這位讀者預約：書名、作者、ISBN，或刷館藏條碼" } div.row { input #hq type="search" name="q" value=(q) maxlength="200" required autocapitalize="none"; button.ghost { "找書" } } } }
}

/// 代讀者預約：先找書，再選取書館與冊次
async fn hold_page(a: &Arc<App>, me: &Me, id: i64, f: &Act, error: Option<&str>) -> Result<Response, Fail> {
    let c = a.pool.get().await?;
    let p = c.query_opt("SELECT name, card_no, type_id FROM patron WHERE id = $1", &[&id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此讀者".into()))?;
    let (name, kind): (String, i16) = (p.get(0), p.get(2));
    let head = html! { p { a href=(format!("/patrons/{id}")) { "回「" (name) "」" } } };
    let who = html! { p.meta { "讀者：" (name) "（" (p.get::<_, String>(1)) "）" } };
    if let Some(record) = f.record {
        drop(c);
        let h = hold_fields(a, record, if f.branch > 0 { f.branch } else { me.by.branch.unwrap_or(0) }, f.item).await?;
        return Ok(page(me, "代讀者預約", html! {
            (head) h1 { "預約「" (h.title) "」" } (who) (h.about) (notice(error.map(Err)))
            form.narrow method="post" action=(format!("/patrons/{id}/hold")) { (h.inputs) button { "替「" (name) "」預約" } }
            p { a href=(format!("/patrons/{id}/hold?q={}", encode(&f.q))) { "重新找書" } }
        }).into_response());
    }
    let q = f.q.trim();
    let pick = |record: i64, item: i64| format!("/patrons/{id}/hold?record={record}&item={item}&q={}", encode(q));
    if !q.is_empty() && let Some(r) = c.query_opt("SELECT record_id, id FROM item WHERE barcode = $1 AND status <> 4", &[&q]).await? {
        return Ok(Redirect::to(&pick(r.get(0), r.get(1))).into_response());
    }
    drop(c);
    let (total, hits) = if q.is_empty() { (0, vec![]) } else { let (f, h) = find(a, &Params { q: q.into(), ..Default::default() }).await?; (f.total as usize, h) };
    let c = a.pool.get().await?;
    // 書目編號不在搜尋索引裡，找不到書名時才當作編號
    if hits.is_empty() && let Ok(n) = q.parse::<i64>() && c.query_opt("SELECT 1 FROM record WHERE id = $1 AND NOT deleted", &[&n]).await?.is_some() {
        return Ok(Redirect::to(&pick(n, 0)).into_response());
    }
    // 先標出這類讀者借不到的，不要等選完才被拒絕
    let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
    let can: Vec<i64> = c.query(&format!("SELECT x FROM unnest($1::bigint[]) x WHERE {}", hold::obtainable("x", "$2", "NULL::bigint")), &[&ids, &kind]).await?.iter().map(|r| r.get(0)).collect();
    drop(c);
    Ok(page(me, "代讀者預約", html! {
        (head) h1 { "代讀者預約" } (who) (hold_search(id, q))
        @if q.is_empty() {} @else if hits.is_empty() { p { "找不到「" (q) "」。可以減少字詞，或換一種寫法再試。" } } @else {
            h2 { "共 " (comma(total as i64)) " 筆" @if total > hits.len() { "，列出前 " (hits.len()) " 筆" } }
            ul.plainlist { @for h in &hits { @let title = ui::title(h.lang.as_deref(), &h.title); li {
                @if can.contains(&h.id) { a.title href=(pick(h.id, 0)) { (title) } } @else { span.title { (title) } }
                p.meta { (ui::kind_tag(h.kind_no)) @if let Some(c) = &h.creator { " · " (c) } @if let Some(y) = h.year { " · " (y) } }
                p.stock { @if !can.contains(&h.id) { (ui::plain("ban", "這類讀者不能外借")) } @else if let Some(b) = &h.branch { (ui::ok(format!("在架：{b}"))) } @else { (ui::plain("clock", "目前無在架館藏")) } }
            } } }
            @if total > hits.len() { p { "沒看到要找的書，請多輸入幾個字，例如加上作者。" } }
        }
    }).into_response())
}

const LISTS: [(i16, &str); 3] = [(3, "預約已取消，從預約架取下"), (2, "等讀者來取"), (1, "從別館送來途中")];

/// 本館的預約工作清單
pub async fn holds(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let b = me.by.branch.unwrap_or(0);
    // 還在架上、可以滿足等候中預約的館藏。每件只列一次
    let pull = c.query(
        "SELECT DISTINCT ON (x.id) x.id, x.barcode, coalesce(x.call_no, r.class_no, ''), r.title, pb.name, r.lang FROM (SELECT * FROM hold WHERE status = 0 ORDER BY id LIMIT 2000) h JOIN record r ON r.id = h.record_id JOIN branch pb ON pb.id = h.branch_id JOIN patron p ON p.id = h.patron_id
         JOIN LATERAL (SELECT i.* FROM item i JOIN loan_rule u ON u.kind = i.kind AND u.type_id = p.type_id WHERE i.record_id = h.record_id AND i.status = 0 AND (h.want_item IS NULL OR h.want_item = i.id)
           AND NOT EXISTS (SELECT 1 FROM loan l WHERE l.item_id = i.id) AND NOT EXISTS (SELECT 1 FROM hold o WHERE o.item_id = i.id) ORDER BY i.branch_id = h.branch_id DESC, i.id LIMIT 1) x ON true
         WHERE x.branch_id = $1 ORDER BY x.id, h.id LIMIT 200", &[&b]).await?;
    // 照架位走一趟就拿齊
    let mut pull = pull;
    pull.sort_by_cached_key(|r| r.get::<_, String>(2));
    let shelf = c.query(
        "SELECT h.status, i.barcode, r.title, p.name, p.card_no, to_char(h.ready_until AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD'), r.lang FROM hold h JOIN item i ON i.id = h.item_id JOIN record r ON r.id = h.record_id LEFT JOIN patron p ON p.id = h.patron_id
         WHERE h.branch_id = $1 AND h.status > 0 ORDER BY h.ready_until, h.id LIMIT 500", &[&b]).await?;
    let table = |status: i16| html! { div.scroll { table { thead { tr { th { "條碼" } th { "題名" } @if status != 3 { th { "讀者" } } @if status == 2 { th { "期限" } } } } tbody { @for r in shelf.iter().filter(|r| r.get::<_, i16>(0) == status) { tr {
        td.id { (r.get::<_, String>(1)) } td { (ui::title(r.get(6), r.get(2))) }
        @if status != 3 { td { (r.get::<_, Option<String>>(3).unwrap_or_default()) " " small { (r.get::<_, Option<String>>(4).unwrap_or_default()) } } }
        @if status == 2 { td.time { "保留到 " (r.get::<_, String>(5)) } }
    } } } } } };
    let n = |s: i16| shelf.iter().filter(|r| r.get::<_, i16>(0) == s).count();
    Ok(page(&me, "預約架", html! {
        h1 { (me.branch) "的預約" }
        p { "以下各項都到「借還書」選「還書」掃描條碼，系統會告訴你下一步。" }
        p.noprint { a.button href="/desk" { "到借還書掃描" } }
        @if !pull.is_empty() {
            h2 { "從書架取下 " (pull.len()) " 件" }
            div.scroll { table { thead { tr { th { "索書號" } th { "條碼" } th { "題名" } th { "取書館" } } } tbody { @for r in &pull { tr { td { span.call { (r.get::<_, String>(2)) } } td.id { (r.get::<_, String>(1)) } td { (ui::title(r.get(5), r.get(3))) } td { (r.get::<_, String>(4)) } } } } } }
        }
        @for (s, what) in LISTS { @if n(s) > 0 { h2 { (what) " " (n(s)) " 件" } (table(s)) } }
        @let none: Vec<_> = pull.is_empty().then_some("從書架取下").into_iter().chain(LISTS.iter().filter(|l| n(l.0) == 0).map(|l| l.1)).collect();
        @if !none.is_empty() { p.mut { "目前沒有：" (none.join("、")) "。" } }
    }))
}

/// typed 是儲存失敗時送出的內容，要原樣留在畫面上並標出填錯的格子
async fn rules_page(a: &App, me: &Me, msg: Msg<'_>, typed: Option<&HashMap<String, String>>) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let types = c.query("SELECT id, name, max_loans, max_holds, debt_limit FROM patron_type ORDER BY id", &[]).await?;
    let rules = c.query("SELECT type_id, kind, loan_days, max_renew, fine_per_day, fine_cap FROM loan_rule", &[]).await?;
    let input = |name: String, v: i32, label: String| {
        let v = typed.and_then(|t| t.get(&name)).cloned().unwrap_or(v.to_string());
        let wrong = rule_number(&name, &v).is_none();
        html! { input name=(name) id=(name) value=(v) inputmode="numeric" required maxlength="6" aria-label=(label) aria-invalid=[wrong.then_some("true")]; }
    };
    Ok(page(me, "借閱規則", html! {
        h1 { "借閱規則" }
        p { "借期填 0 表示不外借。罰款只算開館日，休館日在「休館日曆」設定；改規則後，還書時依新規則計算。" }
        (notice(msg))
        form method="post" action="/rules" {
            @for t in &types { @let id: i16 = t.get(0); @let who: String = t.get(1); section {
                h2 { (who) }
                div.filter {
                    div { label for=(format!("t{id}-loans")) { "可借件數" } (input(format!("t{id}-loans"), t.get(2), format!("可借件數，{who}"))) }
                    div { label for=(format!("t{id}-holds")) { "可預約筆數" } (input(format!("t{id}-holds"), t.get(3), format!("可預約筆數，{who}"))) }
                    div { label for=(format!("t{id}-debt")) { "未繳達多少元停借" } (input(format!("t{id}-debt"), t.get(4), format!("未繳達多少元停借，{who}"))) }
                }
                div.scroll { table.rules {
                    thead { tr { th { "類型" } th { "借期（天）" } th { "可續借次數" } th { "每日罰款" } th { "罰款上限" } } }
                    tbody { @for (k, _) in KINDS { @let k = k as i16; @let r = rules.iter().find(|r| r.get::<_, i16>(0) == id && r.get::<_, i16>(1) == k); @let on = |what: &str| format!("{what}，{who}，{}", kind_name(k)); tr.off[r.is_none()] {
                        th scope="row" { (kind_name(k)) @if r.is_none() { small { "（不外借）" } } }
                        td { (input(format!("r{id}-{k}-days"), r.map_or(0, |r| r.get(2)), on("借期"))) } td { (input(format!("r{id}-{k}-renew"), r.map_or(0, |r| r.get::<_, i16>(3) as i32), on("可續借次數"))) }
                        td { (input(format!("r{id}-{k}-fine"), r.map_or(0, |r| r.get(4)), on("每日罰款"))) } td { (input(format!("r{id}-{k}-cap"), r.map_or(0, |r| r.get(5)), on("罰款上限"))) }
                    } } }
                } }
            } }
            div.save { button { "儲存全部規則" } }
        }
    }))
}
/// 規則一格的值；超出範圍時為 None
fn rule_number(name: &str, v: &str) -> Option<i32> {
    let max = if name.ends_with("-days") { 3650 } else if name.ends_with("-renew") { 100 } else { 100_000 };
    v.trim().parse().ok().filter(|n| (0..=max).contains(n))
}
pub async fn rules(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    rules_page(&a, &me, None, None).await
}
pub async fn save_rules(State(a): S, Extension(me): User, Form(raw): Raw) -> Result<Response, Fail> {
    let typed: HashMap<_, _> = raw.iter().cloned().collect();
    let r = save_rules_db(&a, &me.by, raw).await;
    match r {
        Ok(()) => Ok(rules_page(&a, &me, Some(Ok("已儲存，立即生效。")), None).await?.into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, rules_page(&a, &me, Some(Err(&user_error(e)?)), Some(&typed)).await?).into_response()),
    }
}
async fn save_rules_db(a: &App, by: &By, raw: Vec<(String, String)>) -> Result<(), CircError> {
    let mut v = HashMap::new();
    for (k, x) in raw {
        let n: i32 = rule_number(&k, &x).ok_or(CircError::Denied("有格子填得不正確（紅框）。借期最長 3,650 天，續借最多 100 次，其餘是 0 到 100,000 的整數"))?;
        v.insert(k, n);
    }
    let get = |k: String| v.get(&k).copied().ok_or(CircError::Denied("規則不完整，請重新開啟頁面"));
    let mut c = a.pool.get().await?;
    let tx = c.transaction().await?;
    let snapshot = "SELECT (SELECT string_agg(concat_ws('/', name, max_loans, max_holds, debt_limit), '，' ORDER BY id) FROM patron_type) || '；' || (SELECT coalesce(string_agg(concat_ws('/', type_id, kind, loan_days, max_renew, fine_per_day, fine_cap), '，' ORDER BY type_id, kind), '') FROM loan_rule)";
    let before: String = tx.query_one(snapshot, &[]).await?.get(0);
    for t in tx.query("SELECT id FROM patron_type ORDER BY id FOR UPDATE", &[]).await? {
        let id: i16 = t.get(0);
        tx.execute("UPDATE patron_type SET max_loans = $2, max_holds = $3, debt_limit = greatest($4, 1) WHERE id = $1", &[&id, &get(format!("t{id}-loans"))?, &get(format!("t{id}-holds"))?, &get(format!("t{id}-debt"))?]).await?;
        for (k, _) in KINDS {
            let k = k as i16;
            let days = get(format!("r{id}-{k}-days"))?;
            if days == 0 {
                tx.execute("DELETE FROM loan_rule WHERE type_id = $1 AND kind = $2", &[&id, &k]).await?;
                continue;
            }
            let renew = get(format!("r{id}-{k}-renew"))?;
            tx.execute("INSERT INTO loan_rule (type_id, kind, loan_days, max_renew, fine_per_day, fine_cap) VALUES ($1, $2, $3, $4, $5, $6)
                        ON CONFLICT (type_id, kind) DO UPDATE SET loan_days = $3, max_renew = $4, fine_per_day = $5, fine_cap = $6", &[&id, &k, &days, &(renew as i16), &get(format!("r{id}-{k}-fine"))?, &get(format!("r{id}-{k}-cap"))?]).await?;
        }
    }
    let after: String = tx.query_one(snapshot, &[]).await?.get(0);
    if before != after {
        auth::log(&tx, by, "rule_edit", "借閱規則", &format!("原本：{before}")).await?;
    }
    Ok(tx.commit().await?)
}

async fn terminals_page(a: &App, me: &Me, msg: Msg<'_>) -> Result<Markup, Fail> {
    let rows = a.pool.get().await?.query("SELECT t.id, t.username, b.name, t.disabled, to_char(t.last_seen AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD HH24:MI') FROM sip_terminal t JOIN branch b ON b.id = t.branch_id ORDER BY t.username", &[]).await?;
    Ok(page(me, "自助借還機", html! {
        h1 { "自助借還機" }
        p { "每台機器用自己的帳號以 SIP2 連線。連線內容沒有加密，只能走內部網路或加密通道。" }
        (notice(msg))
        @if !rows.is_empty() { div.scroll { table {
            thead { tr { th { "帳號" } th { "館別" } th { "狀態" } th { "最近連線" } th { "操作" } } }
            tbody { @for r in &rows { @let id: i16 = r.get(0); tr {
                td { (r.get::<_, String>(1)) } td { (r.get::<_, String>(2)) } td { @if r.get(3) { (ui::plain("ban", "停用")) } @else { "使用中" } } td.time { (r.get::<_, Option<String>>(4).unwrap_or("尚未連線".into())) }
                td { @let name: String = r.get(1); form method="post" action=(format!("/terminals/{id}")) {
                    @if r.get(3) { button.plain name="what" value="toggle" aria-label=(format!("啟用 {name}")) { "啟用" } } @else { details { summary { "停用" } p { "機器會立即不能借還。" } button.danger name="what" value="toggle" { "停用 " (name) } } }
                    details { summary { "重設密碼" } p { "舊密碼立即失效，機器要改用新密碼才能連線。" } button.danger name="what" value="reset" { "重設 " (name) " 的密碼" } }
                } }
            } } }
        } } }
        h2 { "新增機器" }
        form.narrow method="post" action="/terminals" autocomplete="off" {
            label for="username" { "帳號（小寫英文、數字和 . _ -）" } input #username name="username" required maxlength="32" autocapitalize="none";
            label for="branch" { "放在哪一館" } select #branch name="branch" { @for (b, n) in branches(a).await? { option value=(b) { (n) } } }
            button { "新增" }
        }
    }))
}
pub async fn terminals(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    terminals_page(&a, &me, None).await
}
fn terminal_secret(me: &Me, name: &str, pw: &str) -> Markup {
    page(me, "自助機密碼", html! { h1 { "「" (name) "」的密碼" } p.secret { (pw) } p { "離開此頁後就無法再看到，請直接設定到機器上。" } p { a href="/terminals" { "回自助借還機" } } })
}

#[derive(Deserialize)]
pub struct Terminal {
    #[serde(default)]
    username: String,
    #[serde(default)]
    branch: i16,
    #[serde(default)]
    what: String,
}
pub async fn add_terminal(State(a): S, Extension(me): User, Form(f): Form<Terminal>) -> Result<Response, Fail> {
    let name = f.username.trim().to_lowercase();
    let pw = auth::temp_password()?;
    let h = auth::hash(pw.clone()).await?;
    let mut c = a.pool.get().await?;
    let tx = c.transaction().await?;
    let ok = (2..=32).contains(&name.len()) && name.as_bytes()[0].is_ascii_alphanumeric() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    let n = if ok { tx.execute("INSERT INTO sip_terminal (username, branch_id, pw_hash) SELECT $1, id, $3 FROM branch WHERE id = $2 ON CONFLICT (username) DO NOTHING", &[&name, &f.branch, &h]).await? } else { 0 };
    if n == 0 {
        drop(tx);
        return Ok((StatusCode::CONFLICT, terminals_page(&a, &me, Some(Err("帳號格式不正確、已有人使用，或沒有選擇館別"))).await?).into_response());
    }
    auth::log(&tx, &me.by, "terminal_add", &name, "").await?;
    tx.commit().await?;
    Ok(terminal_secret(&me, &name, &pw).into_response())
}
pub async fn edit_terminal(State(a): S, Extension(me): User, Path(id): Path<i16>, Form(f): Form<Terminal>) -> Result<Response, Fail> {
    let pw = auth::temp_password()?;
    let h = auth::hash(pw.clone()).await?;
    let mut c = a.pool.get().await?;
    let tx = c.transaction().await?;
    let reset = f.what == "reset";
    let r = if reset { tx.query_opt("UPDATE sip_terminal SET pw_hash = $2 WHERE id = $1 RETURNING username, disabled", &[&id, &h]).await? } else { tx.query_opt("UPDATE sip_terminal SET disabled = NOT disabled WHERE id = $1 RETURNING username, disabled", &[&id]).await? };
    let r = r.ok_or(Fail(StatusCode::NOT_FOUND, "查無此機器".into()))?;
    let name: String = r.get(0);
    auth::log(&tx, &me.by, "terminal_edit", &name, if reset { "重設密碼" } else if r.get(1) { "停用" } else { "啟用" }).await?;
    tx.commit().await?;
    Ok(if reset { terminal_secret(&me, &name, &pw).into_response() } else { Redirect::to("/terminals").into_response() })
}

async fn targets_page(a: &App, me: &Me, msg: Msg<'_>) -> Result<Markup, Fail> {
    let rows = a.pool.get().await?.query("SELECT id, name, host, port, db FROM z_target ORDER BY id", &[]).await?;
    Ok(page(me, "外館連線", html! {
        h1 { "外館連線（Z39.50）" }
        p { "編目館員可以查詢這些圖書館，把書目抓回來用。" }
        (notice(msg))
        @if !rows.is_empty() { div.scroll { table {
            thead { tr { th { "名稱" } th { "主機" } th { "資料庫" } th { "操作" } } }
            tbody { @for r in &rows { tr {
                td { (r.get::<_, String>(1)) } td { (r.get::<_, String>(2)) ":" (r.get::<_, i32>(3)) } td { (r.get::<_, String>(4)) }
                td { form method="post" action="/targets" { input type="hidden" name="remove" value=(r.get::<_, i16>(0)); button.plain aria-label=(format!("移除 {}", r.get::<_, String>(1))) { "移除" } } }
            } } }
        } } }
        h2 { "新增外館" }
        form.narrow method="post" action="/targets" autocomplete="off" {
            label for="name" { "名稱" } input #name name="name" required maxlength="50";
            label for="host" { "主機" } input #host name="host" required maxlength="200" autocapitalize="none";
            label for="port" { "連接埠" } input #port name="port" value="210" required inputmode="numeric";
            label for="db" { "資料庫名稱" } input #db name="db" required maxlength="100";
            button { "新增" }
        }
    }))
}
pub async fn targets(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    targets_page(&a, &me, None).await
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TargetForm {
    name: String,
    host: String,
    port: String,
    db: String,
    remove: i16,
}
pub async fn edit_targets(State(a): S, Extension(me): User, Form(f): Form<TargetForm>) -> Result<Response, Fail> {
    let mut c = a.pool.get().await?;
    let tx = c.transaction().await?;
    let done = if f.remove > 0 {
        tx.query_opt("DELETE FROM z_target WHERE id = $1 RETURNING name", &[&f.remove]).await?.map(|r| format!("移除 {}", r.get::<_, String>(0)))
    } else {
        let (name, host, db) = (f.name.trim(), f.host.trim(), f.db.trim());
        let ok = !name.is_empty() && !db.is_empty() && !host.is_empty() && host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b));
        match f.port.trim().parse::<u16>().ok().filter(|p| ok && *p > 0) {
            Some(p) => tx.query_opt("INSERT INTO z_target (name, host, port, db) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING RETURNING name", &[&name, &host, &(p as i32), &db]).await?.map(|_| format!("新增 {name}（{host}:{p}/{db}）")),
            None => None,
        }
    };
    let Some(what) = done else {
        drop(tx);
        return Ok((StatusCode::UNPROCESSABLE_ENTITY, targets_page(&a, &me, Some(Err("資料不正確，或名稱已經存在"))).await?).into_response());
    };
    auth::log(&tx, &me.by, "target_edit", "外館", &what).await?;
    tx.commit().await?;
    Ok(Redirect::to("/targets").into_response())
}
