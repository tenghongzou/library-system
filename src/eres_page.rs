//! 電子資源的公開頁、連線與管理頁。
use crate::{
    acq_page::{F, Msg, date, vendor_select, vendors_of}, auth::{self, Me}, catalog_page::user_error, circ::CircError, eres::{self, LIVE, Resource}, marc::{Marc, normalize_id}, patron, reader_page,
    staff::{self, Ip, User, cookie, notice, page}, text::heading_key, ui, web::{App, Fail, S, comma, encode, page as public},
};
use axum::{Extension, Form, extract::{Multipart, Path, Query, State}, http::{HeaderMap, StatusCode, header}, response::{IntoResponse, Redirect, Response}};
use chrono::{Days, NaiveDate};
use maud::{Markup, html};
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Deserialize)]
pub struct Search {
    #[serde(default)]
    q: String,
}
pub async fn index(State(a): S, Query(s): Query<Search>) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let list = c.query(&format!("SELECT e.id, e.name, e.about, e.login, e.max_users FROM eresource e WHERE {LIVE} ORDER BY e.name"), &[]).await?;
    let (key, id) = (heading_key(&s.q), normalize_id(&s.q));
    let id = Some(id).filter(|i| matches!(i.len(), 8 | 10 | 13) && !i.is_empty());
    let found = if key.is_empty() { vec![] } else {
        c.query(&format!("SELECT h.id, h.title, h.coverage, e.name FROM eholding h JOIN eresource e ON e.id = h.resource_id WHERE {LIVE} AND (h.key LIKE $1 || '%' OR h.issn = $2 OR h.eissn = $2) ORDER BY h.key, e.name LIMIT 100"), &[&key, &id]).await?
    };
    Ok(public("電子資源", html! {
        h1 { "電子資源" }
        form.search action="/eresources" role="search" { label for="q" { "電子期刊或電子書：名稱開頭，或 ISSN、ISBN" } div.row { input #q type="search" name="q" value=(s.q) maxlength="200"; button { "查詢" } } }
        @if !key.is_empty() {
            @if found.is_empty() { p { "找不到這個開頭的刊物。" } } @else { ul.plainlist { @for r in &found { li { a.title href=(format!("/e/title/{}", r.get::<_, i64>(0))) { (r.get::<_, String>(1)) } p.meta { (r.get::<_, String>(3)) @if !r.get::<_, String>(2).is_empty() { " · " (r.get::<_, String>(2)) } } } } } }
            @if found.len() == 100 { p { "只列出前 100 筆，請多輸入幾個字。" } }
        }
        h2 { "資料庫" }
        @if list.is_empty() { p { "目前沒有電子資源。" } }
        ul.plainlist { @for r in &list { li { a.title href=(format!("/e/{}", r.get::<_, i32>(0))) { (r.get::<_, String>(1)) } p.meta { (r.get::<_, String>(2)) @if r.get(3) { " · " (ui::plain("lock", "需登入")) } @if let Some(n) = r.get::<_, Option<i32>>(4) { " · 同時限 " (n) " 人" } } } } }
    }))
}

/// 連到廠商網站：需要時先登入，並累計次數
async fn go(a: &App, h: &HeaderMap, ip: Ip, here: &str, r: Option<tokio_postgres::Row>) -> Result<Response, Fail> {
    let r = r.ok_or(Fail(StatusCode::NOT_FOUND, "這項電子資源目前無法使用".into()))?;
    if r.get(3) {
        let reader = match cookie(h, reader_page::COOKIE) { Some(t) => patron::session(&a.pool, t, ip.0).await?, None => None };
        let staff = match cookie(h, staff::COOKIE) { Some(t) if reader.is_none() => auth::session(&a.pool, t, ip.0).await?, _ => None };
        if reader.is_none() && staff.is_none() {
            return Ok(Redirect::to(&format!("/my/login?next={}", encode(here))).into_response());
        }
        if reader.is_some_and(|r| r.must_change) {
            return Ok(Redirect::to("/my/account").into_response());
        }
        // 停權或過期的讀者不在授權範圍內
        if let (Some(t), None) = (cookie(h, reader_page::COOKIE), &staff) && !patron::active(&a.pool, t).await? {
            return Err(Fail(StatusCode::FORBIDDEN, "借書證已停權或過期，不能使用電子資源".into()));
        }
    }
    eres::count(&a.pool, r.get(0)).await?;
    Ok((StatusCode::SEE_OTHER, [(header::LOCATION, eres::location(r.get(2), r.get(1))), (header::CACHE_CONTROL, "no-store".into()), (header::REFERRER_POLICY, "origin".into())]).into_response())
}
pub async fn open(State(a): S, Extension(ip): Extension<Ip>, h: HeaderMap, Path(id): Path<i32>) -> Result<Response, Fail> {
    let r = a.pool.get().await?.query_opt(&format!("SELECT e.id, e.url, e.proxy, e.login FROM eresource e WHERE e.id = $1 AND {LIVE}"), &[&id]).await?;
    go(&a, &h, ip, &format!("/e/{id}"), r).await
}
pub async fn open_title(State(a): S, Extension(ip): Extension<Ip>, h: HeaderMap, Path(id): Path<i64>) -> Result<Response, Fail> {
    let r = a.pool.get().await?.query_opt(&format!("SELECT e.id, h.url, e.proxy, e.login FROM eholding h JOIN eresource e ON e.id = h.resource_id WHERE h.id = $1 AND {LIVE}"), &[&id]).await?;
    go(&a, &h, ip, &format!("/e/title/{id}"), r).await
}

/// 公開書目頁的線上全文：以 ISSN、ISBN 對應期刊清單，加上書目自帶的 856 連結
pub async fn full_text(a: &App, m: &Marc) -> Result<Markup, Fail> {
    let ids: Vec<String> = m.all(&["020", "022"]).flat_map(|f| f.subs.iter().filter(|s| matches!(s.0, 'a' | 'l')).filter_map(|s| s.1.split_whitespace().next()).map(normalize_id)).filter(|s| matches!(s.len(), 8 | 10 | 13)).collect();
    let rows = if ids.is_empty() { vec![] } else {
        let c = a.pool.get().await?;
        let s = c.prepare_cached(&format!("SELECT h.id, e.name, h.coverage FROM eholding h JOIN eresource e ON e.id = h.resource_id WHERE (h.issn = ANY($1) OR h.eissn = ANY($1)) AND {LIVE} ORDER BY e.name LIMIT 20")).await?;
        c.query(&s, &[&ids]).await?
    };
    let links: Vec<(String, String)> = m.all(&["856"]).filter_map(|f| { let u = f.get('u')?.trim(); eres::web_url(u).then(|| (eres::location("", u), f.get('3').or(f.get('y')).or(f.get('z')).unwrap_or(u).to_string())) }).take(20).collect();
    Ok(html! { @if !rows.is_empty() || !links.is_empty() { section { h2 { "線上閱讀" } ul {
        @for r in &rows { li { a href=(format!("/e/title/{}", r.get::<_, i64>(0))) { (r.get::<_, String>(1)) } " " small { (r.get::<_, String>(2)) } } }
        @for (u, t) in &links { li { a href=(u) rel="noopener noreferrer" { (t) } } }
    } } } })
}

// ---- 管理 ----

pub async fn list(State(a): S, Extension(me): User, Query(d): Query<HashMap<String, String>>) -> Result<Markup, Fail> {
    let d = F(d);
    let ending = d.on("ending");
    let rows = a.pool.get().await?.query("SELECT e.id, e.name, coalesce(v.name, ''), e.ends_on, e.public, (SELECT count(*) FROM eholding h WHERE h.resource_id = e.id), (SELECT coalesce(sum(n), 0)::bigint FROM eusage u WHERE u.resource_id = e.id AND month > now() - interval '12 months') FROM eresource e LEFT JOIN vendor v ON v.id = e.vendor_id WHERE NOT $1 OR e.ends_on BETWEEN (now() AT TIME ZONE 'Asia/Taipei')::date AND (now() AT TIME ZONE 'Asia/Taipei')::date + 60 ORDER BY e.ends_on NULLS LAST, e.name", &[&ending]).await?;
    let today = crate::marc::taipei_now().date_naive();
    Ok(page(&me, "電子資源", html! {
        h1 { "電子資源" } (notice(if d.on("done") { Some(Ok("已完成。")) } else { None })) @if ending { p { "只列出 60 天內到期的電子資源。" a href="/eres" { "看全部" } } }
        p { a.button href="/eres/new" { "新增電子資源" } }
        @if !rows.is_empty() { div.scroll { table {
            thead { tr { th { "名稱" } th { "廠商" } th { "授權到期" } th.n { "收錄刊物" } th.n { "近一年連線" } } }
            tbody { @for r in &rows { @let e: Option<NaiveDate> = r.get(3); tr {
                td { a href=(format!("/eres/{}", r.get::<_, i32>(0))) { (r.get::<_, String>(1)) } @if !r.get::<_, bool>(4) { " " small { "未公開" } } } td { (r.get::<_, String>(2)) }
                td.time { @match e { Some(d) if d < today => { (ui::bad(format!("{d} 已過期"))) } Some(d) if d < today + Days::new(60) => { (ui::warn(format!("{d} 即將到期"))) } d => { (date(d)) } } } td.n { (comma(r.get(5))) } td.n { (comma(r.get(6))) }
            } } }
        } } }
    }))
}

async fn form_page(a: &App, me: &Me, id: Option<i32>, f: Option<&F>, msg: Msg<'_>) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let (mut e, mut n, mut usage) = (Resource { login: true, public: true, ..Default::default() }, 0i64, vec![]);
    if let Some(id) = id {
        let r = c.query_opt("SELECT name, url, proxy, vendor_id, starts_on, ends_on, login, public, max_users, about, terms, (SELECT count(*) FROM eholding WHERE resource_id = $1) FROM eresource WHERE id = $1", &[&id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此電子資源".into()))?;
        e = Resource { name: r.get(0), url: r.get(1), proxy: r.get(2), vendor: r.get(3), starts: r.get(4), ends: r.get(5), login: r.get(6), public: r.get(7), max_users: r.get(8), about: r.get(9), terms: r.get(10) };
        n = r.get(11);
        usage = c.query("SELECT to_char(month, 'YYYY-MM'), n FROM eusage WHERE resource_id = $1 ORDER BY month DESC LIMIT 12", &[&id]).await?;
    }
    drop(c);
    if let Some(f) = f {
        e = Resource { name: f.s("name").into(), url: f.s("url").into(), proxy: f.s("proxy").into(), vendor: f.s("vendor").parse().ok(), starts: f.s("starts").parse().ok(), ends: f.s("ends").parse().ok(), login: f.on("login"), public: f.on("public"), max_users: f.s("max_users").parse().ok(), about: f.s("about").into(), terms: f.s("terms").into() };
    }
    let title = if id.is_some() && !e.name.is_empty() { e.name.clone() } else { "新增電子資源".into() };
    Ok(page(me, &title, html! {
        p { a href="/eres" { "回電子資源" } } h1 { (title) } (notice(msg))
        form.narrow method="post" action=(id.map_or("/eres/new".to_string(), |i| format!("/eres/{i}"))) autocomplete="off" {
            label for="name" { "名稱" } input #name name="name" value=(e.name) required maxlength="200";
            label for="url" { "網址" } input #url type="url" name="url" value=(e.url) required maxlength="2000";
            label for="about" { "給讀者看的說明" } textarea #about name="about" rows="2" maxlength="2000" { "\n" (e.about) }
            (vendor_select(&vendors_of(a).await?, e.vendor, true))
            label for="starts" { "授權開始" } input #starts type="date" name="starts" value=(date(e.starts)); label for="ends" { "授權到期（過期後讀者看不到）" } input #ends type="date" name="ends" value=(date(e.ends));
            label for="max_users" { "同時使用人數上限（沒有限制就留空；只供顯示，由廠商控管）" } input #max_users name="max_users" value=(e.max_users.map(|n| n.to_string()).unwrap_or_default()) inputmode="numeric";
            label for="proxy" { "校外連線代理前綴（例如 https://ezproxy.example.edu/login?url=，沒有就留空）" } input #proxy name="proxy" value=(e.proxy) maxlength="2000";
            label for="terms" { "授權條款重點（只有館員看得到）" } textarea #terms name="terms" rows="4" maxlength="5000" { "\n" (e.terms) }
            label { input type="checkbox" name="login" checked[e.login]; " 讀者要先登入才能連線" } label { input type="checkbox" name="public" checked[e.public]; " 公開顯示" }
            button { "儲存" }
        }
        @if let Some(id) = id {
            h2 { "收錄的期刊與書 " (comma(n)) " 筆" }
            p { "上傳廠商提供的 KBART 清單（Tab 分隔、UTF-8），會取代目前的清單。讀者就能依刊名或 ISSN 找到全文。" }
            form.narrow method="post" action=(format!("/eres/{id}/list")) enctype="multipart/form-data" { label for="file" { "KBART 檔案" } input #file type="file" name="file" accept=".txt,.tsv" required; button { "上傳並取代" } }
            @if !usage.is_empty() { h2 { "每月連線次數" } table { thead { tr { th { "月份" } th.n { "次數" } } } tbody { @for u in &usage { tr { td { (u.get::<_, String>(0)) } td.n { (comma(u.get(1))) } } } } } }
            details { summary { "刪除" } p { "會一併刪除期刊清單與連線統計，無法還原。只是停用的話，取消勾選「公開顯示」即可。" } form method="post" action=(format!("/eres/{id}/delete")) { button.danger { "刪除電子資源" } } }
        }
    }))
}
pub async fn new_form(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    form_page(&a, &me, None, None, None).await
}
pub async fn edit_form(State(a): S, Extension(me): User, Path(id): Path<i32>, Query(q): Query<HashMap<String, String>>) -> Result<Markup, Fail> {
    let m = match (q.get("rows"), q.get("skipped")) { (Some(n), Some(s)) => Some(format!("已匯入 {n} 筆，略過 {s} 筆（缺少刊名或網址不正確）。")), _ => q.get("done").map(|_| "已儲存。".to_string()) };
    form_page(&a, &me, Some(id), None, m.as_deref().map(Ok)).await
}
async fn save(a: &App, me: &Me, id: Option<i32>, f: HashMap<String, String>) -> Result<Response, Fail> {
    let f = F(f);
    let r = async {
        let e = Resource { name: f.s("name").into(), url: f.s("url").into(), proxy: f.s("proxy").into(), vendor: f.opt("vendor", "廠商")?, starts: f.opt("starts", "開始日")?, ends: f.opt("ends", "到期日")?, login: f.on("login"), public: f.on("public"), max_users: f.opt("max_users", "人數")?, about: f.s("about").into(), terms: f.s("terms").into() };
        eres::save(&a.pool, &me.by, id, &e).await
    }.await;
    match r {
        Ok(id) => Ok(Redirect::to(&format!("/eres/{id}?done=1")).into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, form_page(a, me, id, Some(&f), Some(Err(&user_error(e)?))).await?).into_response()),
    }
}
pub async fn create(State(a): S, Extension(me): User, Form(f): Form<HashMap<String, String>>) -> Result<Response, Fail> {
    save(&a, &me, None, f).await
}
pub async fn edit(State(a): S, Extension(me): User, Path(id): Path<i32>, Form(f): Form<HashMap<String, String>>) -> Result<Response, Fail> {
    save(&a, &me, Some(id), f).await
}
pub async fn upload(State(a): S, Extension(me): User, Path(id): Path<i32>, mut m: Multipart) -> Result<Response, Fail> {
    let data = async {
        while let Some(f) = m.next_field().await.map_err(|_| CircError::Denied("檔案上傳失敗"))? {
            if f.name() == Some("file") {
                return f.bytes().await.map_err(|_| CircError::Denied("檔案上傳失敗，或超過 64 MB"));
            }
        }
        Err(CircError::Denied("沒有選擇檔案"))
    }.await;
    let r = match data { Ok(d) => eres::load_kbart(&a.pool, &me.by, id, d.to_vec()).await, Err(e) => Err(e) };
    match r {
        Ok((n, s)) => Ok(Redirect::to(&format!("/eres/{id}?rows={n}&skipped={s}")).into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, form_page(&a, &me, Some(id), None, Some(Err(&user_error(e)?))).await?).into_response()),
    }
}
pub async fn delete(State(a): S, Extension(me): User, Path(id): Path<i32>) -> Result<Redirect, Fail> {
    let mut c = a.pool.get().await?;
    let tx = c.transaction().await?;
    let r = tx.query_opt("DELETE FROM eresource WHERE id = $1 RETURNING name", &[&id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此電子資源".into()))?;
    auth::log(&tx, &me.by, "eres_delete", r.get(0), "").await?;
    tx.commit().await?;
    Ok(Redirect::to("/eres?done=1"))
}
