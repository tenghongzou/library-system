//! 採訪館員的頁面：採購、預算、薦購與期刊。
use crate::{
    acq::{self, Line}, auth::Me, catalog, catalog_page::user_error, circ::CircError, index::{Rpn, Use}, marc::{Draft, KINDS, normalize_id, taipei_now, valid_number},
    serial::{self, FREQ, Subscription, freq_name}, staff::{User, branches, notice, page}, ui, web::{App, Fail, S, comma},
};
use axum::{Extension, Form, extract::{Path, Query, State}, http::StatusCode, response::{IntoResponse, Redirect, Response}};
use chrono::{Datelike, NaiveDate};
use maud::{Markup, html};
use serde::Deserialize;
use std::{collections::HashMap, sync::Arc};

pub type Msg<'a> = Option<Result<&'a str, &'a str>>;
type Raw = Form<HashMap<String, String>>;

/// 表單欄位的讀取與檢查
pub struct F(pub HashMap<String, String>);
impl F {
    pub fn s(&self, k: &str) -> &str {
        self.0.get(k).map_or("", |s| s.trim())
    }
    pub fn on(&self, k: &str) -> bool {
        self.0.contains_key(k)
    }
    /// 空白視為沒填
    pub fn opt<T: std::str::FromStr>(&self, k: &str, what: &str) -> Result<Option<T>, CircError> {
        let v = self.s(k).replace(',', "");
        if v.is_empty() { Ok(None) } else { v.parse().map(Some).map_err(|_| CircError::Invalid(format!("{what}格式不正確"))) }
    }
    pub fn num<T: std::str::FromStr>(&self, k: &str, what: &str) -> Result<T, CircError> {
        self.opt(k, what)?.ok_or_else(|| CircError::Invalid(format!("請填寫{what}")))
    }
    pub fn codes(&self, k: &str) -> Vec<String> {
        self.s(k).lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
    }
}

#[derive(Deserialize)]
pub struct Done {
    done: Option<String>,
}
impl Done {
    pub fn msg(&self) -> Msg<'_> {
        self.done.as_ref().map(|_| Ok("已完成。"))
    }
}

pub type Vendors = Vec<(i32, String)>;
pub async fn vendors_of(a: &App) -> Result<Vendors, Fail> {
    Ok(a.pool.get().await?.query("SELECT id, name FROM vendor WHERE NOT disabled ORDER BY name", &[]).await?.iter().map(|r| (r.get(0), r.get(1))).collect())
}
pub fn vendor_select(v: &Vendors, now: Option<i32>, optional: bool) -> Markup {
    html! { label for="vendor" { "廠商" } select #vendor name="vendor" { @if optional { option value="" { "未指定" } } @for (id, n) in v { option value=(id) selected[Some(*id) == now] { (n) } } } }
}
pub fn date(d: Option<NaiveDate>) -> String {
    d.map(|d| d.to_string()).unwrap_or_default()
}

pub async fn home(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    let r = a.pool.get().await?.query_one(
        "WITH t AS (SELECT (now() AT TIME ZONE 'Asia/Taipei')::date AS d)
         SELECT (SELECT count(*) FROM suggestion WHERE status = 0), (SELECT count(*) FROM purchase WHERE status = 0), (SELECT count(*) FROM purchase p, t WHERE status = 1 AND expected_on < d AND EXISTS (SELECT 1 FROM purchase_line l WHERE l.purchase_id = p.id AND received + cancelled < qty)),
                (SELECT count(*) FROM issue i JOIN subscription s ON s.id = i.subscription_id, t WHERE i.status = 0 AND i.expected_on <= d AND s.branch_id = $1),
                (SELECT count(*) FROM issue i JOIN subscription s ON s.id = i.subscription_id, t WHERE i.status = 0 AND i.expected_on + s.claim_days < d AND (claimed_on IS NULL OR claimed_on + s.claim_days < d)),
                (SELECT count(*) FROM subscription, t WHERE NOT disabled AND ends_on < d + 60), (SELECT count(*) FROM eresource, t WHERE ends_on BETWEEN d AND d + 60)", &[&me.by.branch.unwrap_or(0)]).await?;
    let todo = [
        ("/suggestions", "讀者薦購待審"), ("/orders?status=0", "訂單草稿"), ("/orders?late=1", "訂單逾期未到齊"), ("/arrivals", "本館待點收期刊"), ("/arrivals?late=1", "全館應催缺期刊"),
        ("/serials?ending=1", "60 天內到期或已到期的訂閱"), ("/eres?ending=1", "60 天內到期的電子資源"),
    ].into_iter().enumerate().map(|(i, (to, what))| (to, what, r.get::<_, i64>(i)));
    let (some, none): (Vec<_>, Vec<_>) = todo.partition(|x| x.2 > 0);
    Ok(page(&me, "採訪待辦", html! {
        h1 { "採訪待辦" }
        @if some.is_empty() { p { (ui::ok("目前沒有待辦事項。")) } } @else { table { thead { tr { th { "項目" } th.n { "筆數" } } } tbody { @for (to, what, n) in &some { tr { td { a href=(to) { (what) } } td.n { strong { (comma(*n)) } } } } } } }
        @if !some.is_empty() && !none.is_empty() { p.mut { "目前沒有：" (none.iter().map(|x| x.1).collect::<Vec<_>>().join("、")) "。" } }
    }))
}

// ---- 廠商與預算 ----

async fn vendor_page(a: &App, me: &Me, msg: Msg<'_>, typed: Option<&F>) -> Result<Markup, Fail> {
    let rows = a.pool.get().await?.query("SELECT id, name, contact, note, disabled FROM vendor ORDER BY disabled, name", &[]).await?;
    let mine = |id: Option<i32>| typed.filter(|f| f.s("id").parse().ok() == id);
    let form = |id: Option<i32>, v: [&str; 3], off: bool| { let (v, off) = mine(id).map_or((v, off), |f| ([f.s("name"), f.s("contact"), f.s("note")], f.on("disabled"))); html! { form.narrow method="post" action="/vendors" autocomplete="off" {
        @if let Some(id) = id { input type="hidden" name="id" value=(id); }
        label { "名稱" input name="name" value=(v[0]) required maxlength="100"; } label { "聯絡方式" input name="contact" value=(v[1]) maxlength="500"; } label { "附註" textarea name="note" rows="2" maxlength="2000" { (v[2]) } }
        @if id.is_some() { label { input type="checkbox" name="disabled" checked[off]; " 停用" } }
        button { @if id.is_some() { "儲存" } @else { "新增" } }
    } } };
    Ok(page(me, "廠商", html! {
        h1 { "廠商" } (notice(msg))
        @for r in &rows { details open[mine(Some(r.get(0))).is_some()] { summary { (r.get::<_, String>(1)) @if r.get(4) { " " (ui::plain("ban", "停用")) } " " small { (r.get::<_, String>(2)) } } (form(Some(r.get(0)), [r.get(1), r.get(2), r.get(3)], r.get(4))) } }
        h2 { "新增廠商" } (form(None, ["", "", ""], false))
    }))
}
pub async fn vendors(State(a): S, Extension(me): User, Query(d): Query<Done>) -> Result<Markup, Fail> {
    vendor_page(&a, &me, d.msg(), None).await
}
pub async fn save_vendor(State(a): S, Extension(me): User, Form(f): Raw) -> Result<Response, Fail> {
    let f = F(f);
    let r = async { acq::save_vendor(&a.pool, &me.by, f.opt("id", "編號")?, f.s("name"), f.s("contact"), f.s("note"), f.on("disabled")).await }.await;
    match r {
        Ok(()) => Ok(Redirect::to("/vendors?done=1").into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, vendor_page(&a, &me, Some(Err(&user_error(e)?)), Some(&f)).await?).into_response()),
    }
}

async fn fund_page(a: &App, me: &Me, msg: Msg<'_>, typed: Option<&F>) -> Result<Markup, Fail> {
    let list = acq::funds(&a.pool.get().await?, None).await?;
    let recent = a.pool.get().await?.query("SELECT i.on_date, v.name, i.number, f.name, l.amount, l.note, l.line_id IS NULL FROM invoice_line l JOIN invoice i ON i.id = l.invoice_id JOIN vendor v ON v.id = i.vendor_id JOIN fund f ON f.id = l.fund_id ORDER BY l.id DESC LIMIT 30", &[]).await?;
    let (today, v) = (taipei_now().date_naive(), vendors_of(a).await?);
    // 三種表單各自留住剛才送出的內容：調整預算有編號，登記支出有單據號碼，其餘是新增
    let adding = typed.filter(|f| !f.on("id") && !f.on("number"));
    let spending = typed.filter(|f| f.on("number"));
    let t = |f: Option<&F>, k: &str, d: String| f.map_or(d, |f| f.s(k).to_string());
    Ok(page(me, "預算", html! {
        h1 { "預算" } (notice(msg))
        @if !list.is_empty() { div.scroll { table {
            thead { tr { th { "年度" } th { "名稱" } th.n { "預算" } th.n { "已訂未核銷" } th.n { "已支出" } th.n { "可用" } th { "調整預算" } } }
            tbody { @for f in &list { tr {
                td { (f.year) } td { (f.name) } td.n { (comma(f.amount)) } td.n { (comma(f.committed)) } td.n { (money(f.spent)) } td.n { @if f.left() < 0 { (ui::warn(format!("超支 {}", money(f.left())))) } @else { (comma(f.left())) } }
                td { form.inline method="post" action="/funds" { input type="hidden" name="id" value=(f.id); input type="hidden" name="year" value=(f.year); input type="hidden" name="name" value=(f.name); input name="amount" value=(t(typed.filter(|x| x.s("id") == f.id.to_string()), "amount", f.amount.to_string())) inputmode="numeric" required aria-label=(format!("{} {} 的預算金額", f.year, f.name)); button.plain aria-label=(format!("儲存 {} {} 的預算金額", f.year, f.name)) { "儲存" } } }
            } } }
        } } }
        details open[list.is_empty() || adding.is_some()] { summary { "新增預算" } form.narrow method="post" action="/funds" {
            label { "年度（西元）" input name="year" value=(t(adding, "year", today.year().to_string())) inputmode="numeric" required; } label { "名稱" input name="name" value=(t(adding, "name", String::new())) required maxlength="50"; } label { "金額" input name="amount" value=(t(adding, "amount", String::new())) inputmode="numeric" required; } button { "新增" }
        } }
        @if !list.is_empty() && !v.is_empty() { details open[spending.is_some()] { summary { "登記沒有訂單的支出（期刊訂費、資料庫授權等）" } form.narrow method="post" action="/funds/spend" {
            label for="fund" { "預算" } select #fund name="fund" { @for f in &list { option value=(f.id) selected[t(spending, "fund", String::new()) == f.id.to_string()] { (f.year) " " (f.name) } } } (vendor_select(&v, t(spending, "vendor", String::new()).parse().ok(), false))
            label { "單據號碼" input name="number" value=(t(spending, "number", String::new())) required maxlength="50"; } label { "單據日期" input type="date" name="on" value=(t(spending, "on", today.to_string())) required; } label { "金額（退款填負數）" input name="amount" value=(t(spending, "amount", String::new())) required; } label { "用途" input name="note" value=(t(spending, "note", String::new())) required maxlength="200"; } button { "登記" }
        } } }
        @if !recent.is_empty() { h2 { "最近支出" } div.scroll { table {
            thead { tr { th { "日期" } th { "廠商" } th { "單據" } th { "預算" } th { "用途" } th.n { "金額" } } }
            tbody { @for r in &recent { tr { td.time { (r.get::<_, NaiveDate>(0)) } td { (r.get::<_, String>(1)) } td { (r.get::<_, String>(2)) } td { (r.get::<_, String>(3)) } td { @if r.get(6) { (r.get::<_, String>(5)) } @else { "訂單核銷" } } td.n { (money(r.get(4))) } } } }
        } } }
    }))
}
/// 可為負數的金額
fn money(n: i64) -> String {
    if n < 0 { format!("-{}", comma(-n)) } else { comma(n) }
}
pub async fn funds(State(a): S, Extension(me): User, Query(d): Query<Done>) -> Result<Markup, Fail> {
    fund_page(&a, &me, d.msg(), None).await
}
async fn fund_done(a: &App, me: &Me, r: Result<(), CircError>, f: &F) -> Result<Response, Fail> {
    match r {
        Ok(()) => Ok(Redirect::to("/funds?done=1").into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, fund_page(a, me, Some(Err(&user_error(e)?)), Some(f)).await?).into_response()),
    }
}
pub async fn save_fund(State(a): S, Extension(me): User, Form(f): Raw) -> Result<Response, Fail> {
    let f = F(f);
    let r = async { acq::save_fund(&a.pool, &me.by, f.opt("id", "編號")?, f.num("year", "年度")?, f.s("name"), f.num("amount", "金額")?).await }.await;
    fund_done(&a, &me, r, &f).await
}
pub async fn spend(State(a): S, Extension(me): User, Form(f): Raw) -> Result<Response, Fail> {
    let f = F(f);
    let r = async { acq::spend(&a.pool, &me.by, f.num("fund", "預算")?, f.num("vendor", "廠商")?, f.s("number"), f.num("on", "日期")?, f.num("amount", "金額")?, f.s("note")).await }.await;
    fund_done(&a, &me, r, &f).await
}

// ---- 訂單 ----

#[derive(Deserialize)]
pub struct Orders {
    status: Option<i16>,
    /// 只列預計到貨日已過、還沒到齊的
    late: Option<u8>,
}
pub async fn orders(State(a): S, Extension(me): User, Query(q): Query<Orders>) -> Result<Markup, Fail> {
    let rows = a.pool.get().await?.query(
        "SELECT p.id, v.name, p.status, p.ordered_on, p.expected_on, coalesce(sum(l.qty - l.cancelled), 0)::bigint, coalesce(sum(l.received), 0)::bigint, coalesce(sum((l.qty - l.cancelled)::bigint * l.price), 0)::bigint, p.status = 1 AND p.expected_on < (now() AT TIME ZONE 'Asia/Taipei')::date AND coalesce(sum(l.qty - l.cancelled - l.received), 0) > 0
         FROM purchase p JOIN vendor v ON v.id = p.vendor_id LEFT JOIN purchase_line l ON l.purchase_id = p.id WHERE $1::smallint IS NULL OR p.status = $1 GROUP BY p.id, v.name
         HAVING NOT $2 OR (p.status = 1 AND p.expected_on < (now() AT TIME ZONE 'Asia/Taipei')::date AND coalesce(sum(l.qty - l.cancelled - l.received), 0) > 0) ORDER BY p.id DESC LIMIT 200", &[&q.status, &q.late.is_some()]).await?;
    let v = vendors_of(&a).await?;
    Ok(page(&me, "訂單", html! {
        h1 { "訂單" }
        nav.tabs aria-label="訂單狀態" { a href="/orders" aria-current=[(q.status.is_none() && q.late.is_none()).then_some("page")] { "全部" } @for (n, s) in acq::STATUS.iter().enumerate() { a href=(format!("/orders?status={n}")) aria-current=[(q.status == Some(n as i16)).then_some("page")] { (s) } } a href="/orders?late=1" aria-current=[q.late.map(|_| "page")] { "逾期未到齊" } }
        @if v.is_empty() { p { "請先" a href="/vendors" { "新增廠商" } "。" } } @else { form.filter method="post" action="/orders" { div { (vendor_select(&v, None, false)) } button { "開新訂單" } } }
        @if rows.is_empty() { p { "沒有訂單。" } } @else { div.scroll { table {
            thead { tr { th { "編號" } th { "廠商" } th { "狀態" } th { "下訂日" } th { "預計到貨" } th.n { "到貨" } th.n { "預估金額" } } }
            tbody { @for r in &rows { tr {
                td { a href=(format!("/orders/{}", r.get::<_, i64>(0))) { (r.get::<_, i64>(0)) } } td { (r.get::<_, String>(1)) } td { (acq::STATUS[r.get::<_, i16>(2) as usize]) } td.time { (date(r.get(3))) }
                td.time { @if r.get(8) { (ui::warn(format!("{} 逾期", date(r.get(4))))) } @else { (date(r.get(4))) } } td.n { (r.get::<_, i64>(6)) " / " (r.get::<_, i64>(5)) } td.n { (comma(r.get(7))) }
            } } }
        } } }
        @if rows.len() == 200 { p { "只列出最近 200 張。" } }
    }))
}
pub async fn new_order(State(a): S, Extension(me): User, Form(f): Raw) -> Result<Redirect, Fail> {
    let id = acq::create(&a.pool, &me.by, F(f).num("vendor", "廠商")?).await?;
    Ok(Redirect::to(&format!("/orders/{id}")))
}

async fn order_page(a: &App, me: &Me, id: i64, msg: Msg<'_>, typed: &F) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let o = c.query_opt("SELECT v.name, v.contact, p.status, p.ordered_on, p.expected_on FROM purchase p JOIN vendor v ON v.id = p.vendor_id WHERE p.id = $1", &[&id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此訂單".into()))?;
    let lines = c.query("SELECT l.id, r.id, r.title, coalesce(r.creator, ''), f.name, b.name, l.qty, l.price, l.received, l.cancelled, l.invoiced, r.lang FROM purchase_line l JOIN record r ON r.id = l.record_id JOIN fund f ON f.id = l.fund_id JOIN branch b ON b.id = l.branch_id WHERE l.purchase_id = $1 ORDER BY l.id", &[&id]).await?;
    let paid = c.query("SELECT i.number, i.on_date, sum(l.amount)::bigint FROM invoice_line l JOIN invoice i ON i.id = l.invoice_id JOIN purchase_line p ON p.id = l.line_id WHERE p.purchase_id = $1 GROUP BY i.id ORDER BY i.id", &[&id]).await?;
    let status: i16 = o.get(2);
    let n = |r: &tokio_postgres::Row, i: usize| r.get::<_, i32>(i);
    let total: i64 = lines.iter().map(|r| (n(r, 6) - n(r, 9)) as i64 * n(r, 7) as i64).sum();
    let act = |s: &str| format!("/orders/{id}/{s}");
    let funds = acq::funds(&c, None).await?;
    drop(c);
    let today = taipei_now().date_naive();
    Ok(page(me, &format!("訂單 {id}"), html! {
        p { a href="/orders" { "回訂單" } }
        h1 { "訂單 " (id) }
        dl { dt { "廠商" } dd { (o.get::<_, String>(0)) " " small { (o.get::<_, String>(1)) } } dt { "狀態" } dd { (acq::STATUS[status as usize]) } @if status > 0 { dt { "下訂日" } dd { (date(o.get(3))) } dt { "預計到貨" } dd { (date(o.get(4))) } } dt { "預估金額" } dd { (comma(total)) " 元" } }
        (notice(msg))
        @if lines.is_empty() { p { "還沒有品項。" } } @else { div.scroll { table {
            thead { tr { th { "題名" } th { "預算" } th { "館別" } th.n { "數量" } th.n { "單價" } @if status > 0 { th.n { "已到" } th.n { "已核銷" } } th { "操作" } } }
            tbody { @for r in &lines { @let lid: i64 = r.get(0); @let open = n(r, 6) - n(r, 8) - n(r, 9); tr {
                td { a href=(format!("/record/{}", r.get::<_, i64>(1))) { (ui::title(r.get(11), r.get(2))) } " " small { (r.get::<_, String>(3)) }
                    @if status == 1 && open > 0 { details { summary { "驗收到貨" } form method="post" action=(act("receive")) { input type="hidden" name="line" value=(lid); label { "條碼（一行一個，最多 " (open) " 個）" textarea name="barcodes" rows="2" required autocapitalize="none" {} } button { "驗收並建立館藏" } } } } }
                td { (r.get::<_, String>(4)) } td { (r.get::<_, String>(5)) } td.n { (n(r, 6)) @if n(r, 9) > 0 { " " small { "取消 " (n(r, 9)) } } } td.n { (comma(n(r, 7) as i64)) }
                @if status > 0 { td.n { (n(r, 8)) } td.n { (n(r, 10)) } }
                td { @if status == 0 { form method="post" action=(act("remove")) { input type="hidden" name="line" value=(lid); button.plain aria-label=(format!("移除「{}」", r.get::<_, String>(2))) { "移除" } } } @else if status == 1 && open > 0 { details { summary { "取消未到" } form method="post" action=(act("cancel")) { p { "取消後不會再等這幾件，預算也會釋回。" } input type="hidden" name="line" value=(lid); button.danger { "取消 " (open) " 件未到" } } } } }
            } } }
        } } }
        @if status == 0 {
            h2 { "加入品項" }
            @if funds.is_empty() { p { "請先" a href="/funds" { "新增預算" } "。" } } @else { form.narrow method="post" action=(act("line")) autocomplete="off" {
                label for="find" { "ISBN 或書目編號（館內已有書目時）" } input #find name="find" value=(typed.s("find")) maxlength="30";
                label for="title" { "題名（館內還沒有書目時填，會自動建立）" } input #title name="title" value=(typed.s("title")) maxlength="1000";
                label for="author" { "作者" } input #author name="author" value=(typed.s("author")) maxlength="300";
                label for="kind" { "類型" } select #kind name="kind" { @for (k, n) in KINDS.iter().skip(1) { option value=(*k as i16) selected[typed.s("kind") == (*k as i16).to_string()] { (n) } } }
                label for="fund" { "預算" } select #fund name="fund" { @for f in &funds { option value=(f.id) selected[typed.s("fund") == f.id.to_string()] { (f.year) " " (f.name) "（可用 " (money(f.left())) "）" } } }
                label for="branch" { "館別" } select #branch name="branch" { @for (b, n) in branches(a).await? { option value=(b) selected[typed.s("branch") == b.to_string()] { (n) } } }
                label for="qty" { "數量" } input #qty name="qty" value=(if typed.s("qty").is_empty() { "1" } else { typed.s("qty") }) inputmode="numeric" required;
                label for="price" { "預估單價（元）" } input #price name="price" value=(typed.s("price")) inputmode="numeric" required;
                button { "加入" }
            } }
            @if !lines.is_empty() { h2 { "下訂" } form.narrow method="post" action=(act("place")) {
                label for="expected" { "預計到貨日（用來提醒逾期，可不填）" } input #expected type="date" name="expected" value=(typed.s("expected"));
                label { input type="checkbox" name="over"; " 預算不足時同意超支" } button { "確認下訂" }
            } }
            form method="post" action=(act("void")) { p { button.plain { "作廢這張草稿" } } }
        }
        @if status == 1 && lines.iter().any(|r| n(r, 10) + n(r, 9) < n(r, 6)) { details { summary { "核銷" } form method="post" action=(act("pay")) {
            div.filter { div { label { "單據號碼" input name="number" required maxlength="50"; } } div { label { "單據日期" input type="date" name="on" value=(today) required; } } }
            table { thead { tr { th { "題名" } th { "核銷數量" } th { "實付總額" } } } tbody { @for r in lines.iter().filter(|r| n(r, 10) + n(r, 9) < n(r, 6)) { @let lid: i64 = r.get(0); tr {
                td { (ui::title(r.get(11), r.get(2))) } td { @let most = n(r, 6) - n(r, 9) - n(r, 10); input name=(format!("qty{lid}")) inputmode="numeric" aria-label=(format!("核銷數量，「{}」，最多 {most}", r.get::<_, String>(2))); small { "最多 " (most) } } td { input name=(format!("amount{lid}")) inputmode="numeric" aria-label=(format!("實付總額，「{}」", r.get::<_, String>(2))); }
            } } } }
            button { "核銷" }
        } } }
        @if !paid.is_empty() { h2 { "核銷紀錄" } ul { @for r in &paid { li { (r.get::<_, NaiveDate>(1)) "　" (r.get::<_, String>(0)) "　" (comma(r.get(2))) " 元" } } } }
    }))
}
#[derive(Deserialize)]
pub struct OrderDone {
    waiting: Option<i64>,
    done: Option<String>,
}
pub async fn order(State(a): S, Extension(me): User, Path(id): Path<i64>, Query(d): Query<OrderDone>) -> Result<Markup, Fail> {
    let m = match (d.waiting, &d.done) { (Some(n), _) => Some(format!("已驗收。有 {n} 位讀者預約，請到「借還書」選「還書」掃描，系統會保留給讀者。")), (_, Some(_)) => Some("已完成。".into()), _ => None };
    order_page(&a, &me, id, m.as_deref().map(Ok), &F(HashMap::new())).await
}

/// 找出要訂的書目；館內沒有時建立新的
async fn wanted(a: &Arc<App>, me: &Me, f: &F) -> Result<i64, CircError> {
    let (find, title) = (f.s("find"), f.s("title"));
    let isbn = valid_number(find);
    if isbn {
        let (b, n) = (a.clone(), normalize_id(find));
        let found = tokio::task::spawn_blocking(move || b.engine.rpn(&Rpn::Term(Use::Number, n), 0, 1)).await.map_err(|e| CircError::Internal(e.to_string()))?.map_err(|e| CircError::Internal(e.to_string()))?;
        if let Some(id) = found.1.first() {
            return Ok(*id);
        }
        if title.is_empty() {
            return Err(CircError::Denied("館內沒有這個 ISBN 的書目，請填寫題名來建立"));
        }
    } else if !find.is_empty() {
        return find.parse().map_err(|_| CircError::Denied("ISBN 檢查碼不正確，或書目編號不是數字"));
    }
    if title.is_empty() {
        return Err(CircError::Denied("請填寫 ISBN、書目編號或題名"));
    }
    let d = Draft { kind: f.num("kind", "類型")?, title: title.into(), authors: vec![(0, f.s("author").into())], number: if isbn { find.into() } else { String::new() }, ..Default::default() };
    catalog::create(&a.pool, &me.by, &d, None, 0).await
}

pub async fn order_act(State(a): S, Extension(me): User, Path((id, what)): Path<(i64, String)>, Form(f): Raw) -> Result<Response, Fail> {
    let (f, p, by) = (F(f), &a.pool, &me.by);
    let r: Result<Option<i64>, CircError> = async {
        match what.as_str() {
            "line" => {
                // 先檢查其他欄位，免得建立了書目才發現數量填錯
                let mut l = Line { record: 0, fund: f.num("fund", "預算")?, branch: f.num("branch", "館別")?, qty: f.num("qty", "數量")?, price: f.num("price", "單價")? };
                acq::check_line(&l)?;
                l.record = wanted(&a, &me, &f).await?;
                acq::add_line(p, id, &l).await?;
            }
            "remove" => acq::remove_line(p, id, f.num("line", "品項")?).await?,
            "place" => acq::place(p, by, id, f.opt("expected", "預計到貨日")?, f.on("over")).await?,
            "void" => acq::void(p, by, id).await?,
            "cancel" => acq::cancel_line(p, by, id, f.num("line", "品項")?).await?,
            "receive" => return acq::receive(p, by, id, f.num("line", "品項")?, &f.codes("barcodes")).await.map(|n| Some(n).filter(|n| *n > 0)),
            "pay" => {
                let mut v = vec![];
                for k in f.0.keys().filter_map(|k| k.strip_prefix("qty")) {
                    if let Some(q) = f.opt::<i32>(&format!("qty{k}"), "數量")? {
                        v.push((k.parse().map_err(|_| CircError::Denied("品項不正確"))?, q, f.num::<i64>(&format!("amount{k}"), "實付總額")?));
                    }
                }
                v.sort_unstable();
                acq::pay(p, by, id, f.s("number"), f.num("on", "日期")?, &v).await?;
            }
            _ => return Err(CircError::NotFound("沒有這項操作")),
        }
        Ok(None)
    }.await;
    match r {
        Ok(Some(n)) => Ok(Redirect::to(&format!("/orders/{id}?waiting={n}")).into_response()),
        Ok(None) => Ok(Redirect::to(&format!("/orders/{id}?done=1")).into_response()),
        Err(e) => Ok((StatusCode::CONFLICT, order_page(&a, &me, id, Some(Err(&user_error(e)?)), &f).await?).into_response()),
    }
}

// ---- 薦購 ----

async fn suggestion_page(a: &App, me: &Me, msg: Msg<'_>, typed: Option<(i64, &str)>) -> Result<Markup, Fail> {
    let rows = a.pool.get().await?.query("SELECT s.id, s.title, s.author, s.number, s.reason, s.status, s.reply, to_char(s.created_at AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD') FROM suggestion s ORDER BY s.status = 0 DESC, CASE WHEN s.status = 0 THEN s.id END, s.id DESC LIMIT 200", &[]).await?;
    Ok(page(me, "薦購", html! {
        h1 { "讀者薦購" } (notice(msg))
        @if rows.is_empty() { p { "目前沒有薦購。" } }
        ul.plainlist { @for r in &rows { @let st: i16 = r.get(5); li {
            strong { (r.get::<_, String>(1)) } " " @match st { 1 => { (ui::ok("同意採購")) } 2 => { (ui::plain("circle-x", "婉拒")) } _ => { (ui::plain("clock", "待審")) } }
            p.meta { (r.get::<_, String>(7)) @if !r.get::<_, String>(2).is_empty() { " · " (r.get::<_, String>(2)) } @if !r.get::<_, String>(3).is_empty() { " · " (r.get::<_, String>(3)) " · " a href=(format!("/?q={}", normalize_id(r.get(3)))) { "查館內有沒有" } } }
            @if !r.get::<_, String>(4).is_empty() { p { "理由：" (r.get::<_, String>(4)) } } @if !r.get::<_, String>(6).is_empty() { p { "回覆：" (r.get::<_, String>(6)) } }
            @if st == 0 {
                @let (id, title): (i64, String) = (r.get(0), r.get(1)); @let to = format!("/suggestions/{id}"); @let typed = typed.filter(|t| t.0 == id).map(|t| t.1);
                details { summary aria-label=(format!("同意採購「{title}」")) { "同意採購" } form.narrow method="post" action=(to) { input type="hidden" name="accept" value="1"; label { "回覆讀者（可不填）" input name="reply" maxlength="500"; } button { "同意採購並通知讀者" } } }
                details open[typed.is_some()] { summary aria-label=(format!("婉拒「{title}」")) { "婉拒" } form.narrow method="post" action=(to) { input type="hidden" name="accept" value="0"; label { "婉拒原因（讀者會看到）" input name="reply" value=(typed.unwrap_or("")) required maxlength="500"; } button.danger { "婉拒並通知讀者" } } }
            }
        } } }
    }))
}
pub async fn suggestions(State(a): S, Extension(me): User, Query(d): Query<Done>) -> Result<Markup, Fail> {
    suggestion_page(&a, &me, d.msg(), None).await
}
pub async fn answer(State(a): S, Extension(me): User, Path(id): Path<i64>, Form(f): Raw) -> Result<Response, Fail> {
    let f = F(f);
    match acq::answer(&a.pool, &me.by, id, f.s("accept") == "1", f.s("reply")).await {
        Ok(()) => Ok(Redirect::to("/suggestions?done=1").into_response()),
        Err(e) => Ok((StatusCode::CONFLICT, suggestion_page(&a, &me, Some(Err(&user_error(e)?)), Some((id, f.s("reply")))).await?).into_response()),
    }
}

// ---- 期刊 ----

#[derive(Deserialize)]
pub struct Serials {
    #[serde(default)]
    q: String,
    ending: Option<u8>,
}
pub async fn serials(State(a): S, Extension(me): User, Query(q): Query<Serials>) -> Result<Markup, Fail> {
    let like = format!("%{}%", q.q.trim().replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
    let rows = a.pool.get().await?.query(
        "SELECT s.id, r.title, b.name, s.freq, s.ends_on, s.disabled, (SELECT i.label FROM issue i WHERE i.subscription_id = s.id AND i.status = 1 ORDER BY i.received_on DESC, i.id DESC LIMIT 1), r.lang
         FROM subscription s JOIN record r ON r.id = s.record_id JOIN branch b ON b.id = s.branch_id WHERE r.title ILIKE $1 AND (NOT $2 OR (NOT s.disabled AND s.ends_on < (now() AT TIME ZONE 'Asia/Taipei')::date + 60)) ORDER BY s.disabled, r.title, s.id LIMIT 200", &[&like, &q.ending.is_some()]).await?;
    Ok(page(&me, "期刊訂閱", html! {
        h1 { "期刊訂閱" } @if q.ending.is_some() { p { "只列出 60 天內到期或已到期的訂閱。" } }
        p { a.button href="/serials/new" { "新增訂閱" } }
        form.search action="/serials" { label for="q" { "刊名" } div.row { input #q type="search" name="q" value=(q.q) maxlength="100"; button { "查詢" } } }
        @if rows.is_empty() { p { "沒有符合的訂閱。" } } @else { div.scroll { table {
            thead { tr { th { "刊名" } th { "館別" } th { "刊期" } th { "最近到館" } th { "訂閱到期" } } }
            tbody { @for r in &rows { tr { td { a href=(format!("/serials/{}", r.get::<_, i32>(0))) { (ui::title(r.get(7), r.get(1))) } } td { (r.get::<_, String>(2)) } td { (freq_name(r.get(3))) } td { (r.get::<_, Option<String>>(6).unwrap_or_default()) } td.time { @if r.get(5) { (ui::plain("ban", "已停訂")) } @else { (date(r.get(4))) } } } } }
        } } }
        @if rows.len() == 200 { p { "只列出前 200 筆，請輸入刊名縮小範圍。" } }
    }))
}

async fn subscribe_page(a: &App, me: &Me, f: &F, error: Option<&str>) -> Result<Markup, Fail> {
    let v = vendors_of(a).await?;
    let or = |k: &str, d: &str| if f.s(k).is_empty() { d.to_string() } else { f.s(k).to_string() };
    Ok(page(me, "新增訂閱", html! {
        p { a href="/serials" { "回期刊訂閱" } } h1 { "新增訂閱" } (notice(error.map(Err)))
        form.narrow method="post" action="/serials/new" autocomplete="off" {
            label for="find" { "ISSN 或書目編號（館內已有書目時）" } input #find name="find" value=(f.s("find")) maxlength="30";
            label for="title" { "刊名（館內還沒有書目時填，會自動建立）" } input #title name="title" value=(f.s("title")) maxlength="1000"; input type="hidden" name="kind" value="2";
            label for="branch" { "館別" } select #branch name="branch" { @for (b, n) in branches(a).await? { option value=(b) selected[or("branch", &me.by.branch.unwrap_or(1).to_string()) == b.to_string()] { (n) } } }
            (vendor_select(&v, f.s("vendor").parse().ok(), true))
            label for="freq" { "刊期" } select #freq name="freq" { @for (k, n) in FREQ { option value=(k) selected[or("freq", "5") == k.to_string()] { (n) } } }
            label for="starts" { "第一期的預定到館日" } input #starts type="date" name="starts" value=(or("starts", &taipei_now().date_naive().to_string())) required;
            label for="vol" { "第一期的卷號（沒有卷號填 0）" } input #vol name="vol" value=(or("vol", "0")) inputmode="numeric" required;
            label for="no" { "第一期的期號" } input #no name="no" value=(or("no", "1")) inputmode="numeric" required;
            label for="per_volume" { "每卷幾期（期號一直往上加時填 0）" } input #per_volume name="per_volume" value=(or("per_volume", "0")) inputmode="numeric" required;
            label for="claim_days" { "超過預定日幾天算逾期" } input #claim_days name="claim_days" value=(or("claim_days", "14")) inputmode="numeric" required;
            label for="ends" { "訂閱結束日（可不填）" } input #ends type="date" name="ends" value=(f.s("ends"));
            label for="note" { "附註" } input #note name="note" value=(f.s("note")) maxlength="500";
            button { "建立" }
        }
    }))
}
pub async fn new_serial(State(a): S, Extension(me): User, Query(q): Query<HashMap<String, String>>) -> Result<Markup, Fail> {
    subscribe_page(&a, &me, &F(q), None).await
}
pub async fn subscribe(State(a): S, Extension(me): User, Form(f): Raw) -> Result<Response, Fail> {
    let f = F(f);
    let r = async {
        let mut s = Subscription { vendor: f.opt("vendor", "廠商")?, branch: f.num("branch", "館別")?, freq: f.num("freq", "刊期")?, per_volume: f.num("per_volume", "每卷期數")?, claim_days: f.num("claim_days", "天數")?, vol: f.num("vol", "卷號")?, no: f.num("no", "期號")?, starts: f.opt("starts", "日期")?, ends: f.opt("ends", "結束日")?, note: f.s("note").into(), record: 0 };
        s.record = wanted(&a, &me, &f).await?;
        serial::subscribe(&a.pool, &me.by, &s).await
    }.await;
    match r {
        Ok(id) => Ok(Redirect::to(&format!("/serials/{id}?done=1")).into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, subscribe_page(&a, &me, &f, Some(&user_error(e)?)).await?).into_response()),
    }
}

async fn serial_page(a: &App, me: &Me, id: i32, msg: Msg<'_>) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let s = c.query_opt("SELECT r.id, r.title, b.name, s.freq, s.ends_on, s.disabled, s.claim_days, coalesce(v.name, '未指定'), s.note, r.lang FROM subscription s JOIN record r ON r.id = s.record_id JOIN branch b ON b.id = s.branch_id LEFT JOIN vendor v ON v.id = s.vendor_id WHERE s.id = $1", &[&id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此訂閱".into()))?;
    let issues = c.query("SELECT i.id, i.label, i.expected_on, i.status, i.received_on, i.claims, i.claimed_on, i.vol, i.no, i.seq IS NOT NULL, t.barcode FROM issue i LEFT JOIN item t ON t.id = i.item_id WHERE i.subscription_id = $1 ORDER BY i.expected_on DESC, i.id DESC LIMIT 120", &[&id]).await?;
    drop(c);
    let today = taipei_now().date_naive();
    Ok(page(me, s.get(1), html! {
        p { a href="/serials" { "回期刊訂閱" } }
        h1 { (ui::title(s.get(9), s.get(1))) }
        p.meta { (s.get::<_, String>(2)) " · " (freq_name(s.get(3))) " · " (s.get::<_, String>(7)) @if s.get(5) { " · " (ui::plain("ban", "已停訂")) } " · " a href=(format!("/record/{}", s.get::<_, i64>(0))) { "公開頁面" } @if !s.get::<_, String>(8).is_empty() { " · " (s.get::<_, String>(8)) } }
        (notice(msg))
        div.scroll { table {
            thead { tr { th { "卷期" } th { "預定日" } th { "狀態" } th { "處理" } } }
            tbody { @for i in &issues { @let (iid, st, on): (i64, i16, NaiveDate) = (i.get(0), i.get(3), i.get(2)); tr {
                td { (i.get::<_, String>(1)) } td.time { (on) }
                td { @if st == 1 { (ui::ok(format!("已到 {}", date(i.get(4))))) " " small { (i.get::<_, Option<String>>(10).unwrap_or_default()) } } @else if st == 0 && on <= today { (ui::warn("已過預定日，未到")) } @else { (serial::STATUS[st as usize]) } @if i.get::<_, i16>(5) > 0 { " " small { "催缺 " (i.get::<_, i16>(5)) " 次，" (date(i.get(6))) } } }
                td { @if st != 1 { (receive_form(iid, "sub", i.get(1))) }
                    details { summary aria-label=(format!("其他處理，{}", i.get::<_, &str>(1))) { "其他" }
                        form method="post" action=(format!("/issues/{iid}/mark")) { @for (n, l) in [(0, "改回未到"), (2, "缺期"), (3, "未出刊")] { @if n != st { button.plain name="status" value=(n) { (l) } " " } } }
                        @if st == 0 { form method="post" action=(format!("/issues/{iid}/claim")) { button.plain { "記錄已催缺" } } }
                        @if i.get(9) { form.inline method="post" action=(format!("/issues/{iid}/renumber")) { input name="vol" value=(i.get::<_, i32>(7)) aria-label="卷" inputmode="numeric"; input name="no" value=(i.get::<_, i32>(8)) aria-label="期" inputmode="numeric"; input.wide type="date" name="on" value=(on) aria-label="預定日"; button.plain { "改卷期並重新推算之後各期" } } }
                    }
                }
            } } }
        } }
        details { summary { "加入增刊、特刊或不定期刊" } form.narrow method="post" action=(format!("/serials/{id}/extra")) { label { "期別名稱" input name="name" required maxlength="80"; } label { "日期" input type="date" name="on" value=(today) required; } button { "加入" } } }
        details { summary { "續訂或停訂" } form.narrow method="post" action=(format!("/serials/{id}")) {
            label { "訂閱結束日" input type="date" name="ends" value=(date(s.get(4))); } label { "超過預定日幾天算逾期" input name="claim_days" value=(s.get::<_, i16>(6)) inputmode="numeric" required; } label { input type="checkbox" name="disabled" checked[s.get(5)]; " 停訂" } button { "儲存" }
        } }
    }))
}
fn receive_form(id: i64, back: &str, what: &str) -> Markup {
    html! { form.inline method="post" action=(format!("/issues/{id}/receive")) autocomplete="off" { input type="hidden" name="back" value=(back); input.wide name="barcode" maxlength="40" aria-label=(format!("條碼（可不填），{what}")) placeholder="條碼（可不填）" autocapitalize="none"; button aria-label=(format!("點收 {what}")) { "點收" } } }
}
pub async fn serial(State(a): S, Extension(me): User, Path(id): Path<i32>, Query(d): Query<Done>) -> Result<Markup, Fail> {
    serial_page(&a, &me, id, d.msg()).await
}
async fn serial_done(a: &App, me: &Me, id: i32, r: Result<(), CircError>) -> Result<Response, Fail> {
    match r {
        Ok(()) => Ok(Redirect::to(&format!("/serials/{id}?done=1")).into_response()),
        Err(e) => Ok((StatusCode::CONFLICT, serial_page(a, me, id, Some(Err(&user_error(e)?))).await?).into_response()),
    }
}
pub async fn update_serial(State(a): S, Extension(me): User, Path(id): Path<i32>, Form(f): Raw) -> Result<Response, Fail> {
    let f = F(f);
    let r = async { serial::update(&a.pool, &me.by, id, f.opt("ends", "結束日")?, f.num("claim_days", "天數")?, f.on("disabled")).await }.await;
    serial_done(&a, &me, id, r).await
}
pub async fn extra(State(a): S, Extension(me): User, Path(id): Path<i32>, Form(f): Raw) -> Result<Response, Fail> {
    let f = F(f);
    let r = async { serial::extra(&a.pool, &me.by, id, f.s("name"), f.num("on", "日期")?).await }.await;
    serial_done(&a, &me, id, r).await
}
pub async fn issue_act(State(a): S, Extension(me): User, Path((id, what)): Path<(i64, String)>, Form(f): Raw) -> Result<Response, Fail> {
    let (f, p, by) = (F(f), &a.pool, &me.by);
    let sub: i32 = p.get().await?.query_opt("SELECT subscription_id FROM issue WHERE id = $1", &[&id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此期".into()))?.get(0);
    let r = async {
        match what.as_str() {
            "receive" => serial::receive(p, by, id, f.s("barcode")).await,
            "mark" => serial::mark(p, by, id, f.num("status", "狀態")?).await,
            "claim" => serial::claim(p, by, id).await,
            "renumber" => serial::renumber(p, by, id, f.num("vol", "卷號")?, f.num("no", "期號")?, f.num("on", "日期")?).await,
            _ => Err(CircError::NotFound("沒有這項操作")),
        }
    }.await;
    let back = f.s("back");
    if matches!(back, "arrivals" | "late") {
        let late = back == "late";
        return match r {
            Ok(()) => Ok(Redirect::to(if late { "/arrivals?late=1&done=1" } else { "/arrivals?done=1" }).into_response()),
            Err(e) => Ok((StatusCode::CONFLICT, arrivals_page(&a, &me, late, Some(Err(&user_error(e)?))).await?).into_response()),
        };
    }
    serial_done(&a, &me, sub, r).await
}

/// 點收工作清單；late 時改列全館應催缺的期數，依廠商排列
async fn arrivals_page(a: &App, me: &Me, late: bool, msg: Msg<'_>) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let rows = if late {
        c.query("SELECT i.id, s.id, r.title, i.label, i.expected_on, i.claims, i.claimed_on, coalesce(v.name, '未指定廠商'), coalesce(v.contact, ''), b.name, r.lang FROM issue i JOIN subscription s ON s.id = i.subscription_id JOIN record r ON r.id = s.record_id JOIN branch b ON b.id = s.branch_id LEFT JOIN vendor v ON v.id = s.vendor_id
            WHERE i.status = 0 AND i.expected_on + s.claim_days < (now() AT TIME ZONE 'Asia/Taipei')::date AND (i.claimed_on IS NULL OR i.claimed_on + s.claim_days < (now() AT TIME ZONE 'Asia/Taipei')::date) ORDER BY 8, r.title, i.expected_on LIMIT 300", &[]).await?
    } else {
        c.query("SELECT i.id, s.id, r.title, i.label, i.expected_on, i.claims, i.claimed_on, '', '', '', r.lang FROM issue i JOIN subscription s ON s.id = i.subscription_id JOIN record r ON r.id = s.record_id
            WHERE i.status = 0 AND s.branch_id = $1 AND i.expected_on <= (now() AT TIME ZONE 'Asia/Taipei')::date + 7 ORDER BY r.title, i.expected_on LIMIT 300", &[&me.by.branch.unwrap_or(0)]).await?
    };
    drop(c);
    let today = taipei_now().date_naive();
    Ok(page(me, if late { "催缺" } else { "期刊點收" }, html! {
        h1 { @if late { "應催缺的期刊" } @else { (me.branch) "待點收的期刊" } }
        nav.tabs aria-label="點收或催缺" { a href="/arrivals" aria-current=[(!late).then_some("page")] { "點收" } a href="/arrivals?late=1" aria-current=[late.then_some("page")] { "催缺" } }
        (notice(msg))
        @if late { p { "系統不會自動聯絡廠商。聯絡後按「記錄已催缺」，同一期會等一段時間再列出來。" } } @else { p { "列出未來 7 天內與已過預定日的期數。填條碼會同時建立可借閱的館藏；不外借也不管理單冊時可以不填。" } }
        @if rows.is_empty() { p { @if late { "目前沒有應催缺的期刊。" } @else { "目前沒有待點收的期刊。" } } } @else { div.scroll { table {
            thead { tr { @if late { th { "廠商" } } th { "刊名" } th { "卷期" } th { "預定日" } th { "操作" } } }
            tbody { @for r in &rows { @let on: NaiveDate = r.get(4); tr {
                @if late { td { (r.get::<_, String>(7)) br; small { (r.get::<_, String>(8)) } } }
                td { a href=(format!("/serials/{}", r.get::<_, i32>(1))) { (ui::title(r.get(10), r.get(2))) } @if late { " " small { (r.get::<_, String>(9)) } } } td { (r.get::<_, String>(3)) @if r.get::<_, i16>(5) > 0 { " " small { "已催 " (r.get::<_, i16>(5)) " 次" } } }
                td.time { @if on < today { (ui::warn(format!("{on} 已過預定日"))) } @else { (on) } }
                td { @if late { form method="post" action=(format!("/issues/{}/claim", r.get::<_, i64>(0))) { input type="hidden" name="back" value="late"; button aria-label=(format!("記錄已催缺，{} {}", r.get::<_, &str>(2), r.get::<_, &str>(3))) { "記錄已催缺" } } } @else { (receive_form(r.get(0), "arrivals", &format!("{} {}", r.get::<_, &str>(2), r.get::<_, &str>(3)))) } }
            } } }
        } } }
        @if rows.len() == 300 { p { "只列出前 300 筆，處理後會再列出其餘的。" } }
    }))
}
#[derive(Deserialize)]
pub struct Arrivals {
    late: Option<u8>,
    done: Option<u8>,
}
pub async fn arrivals(State(a): S, Extension(me): User, Query(q): Query<Arrivals>) -> Result<Markup, Fail> {
    arrivals_page(&a, &me, q.late.is_some(), q.done.map(|_| Ok("已完成。"))).await
}

/// 公開書目頁：訂購中數量與最近到館的期數
pub async fn public_status(a: &App, record: i64) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let s = c.prepare_cached("SELECT coalesce(sum(l.qty - l.received - l.cancelled), 0)::bigint FROM purchase_line l JOIN purchase p ON p.id = l.purchase_id WHERE l.record_id = $1 AND p.status = 1").await?;
    let on_order: i64 = c.query_one(&s, &[&record]).await?.get(0);
    let s = c.prepare_cached("SELECT i.label, i.received_on, b.name FROM subscription s JOIN issue i ON i.subscription_id = s.id JOIN branch b ON b.id = s.branch_id WHERE s.record_id = $1 AND i.status = 1 ORDER BY i.received_on DESC, i.id DESC LIMIT 12").await?;
    let issues = c.query(&s, &[&record]).await?;
    Ok(html! {
        @if on_order > 0 { p { "訂購中 " (on_order) " 件。" a href=(format!("/my/hold?record={record}")) { "先預約" } } }
        @if !issues.is_empty() { section { h2 { "最近到館" } ul { @for i in &issues { li { (i.get::<_, String>(0)) " " small { (date(i.get(1))) "，" (i.get::<_, String>(2)) } } } } } }
    })
}
