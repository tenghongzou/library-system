//! 權威控制的館員頁面。
use crate::{
    auth::{AUDIT, Me}, authority::{self, Authority}, catalog_page::user_error, circ::CircError, index::Params, marc::{HEADINGS, heading_name},
    staff::{User, notice, page}, text::heading_key, web::{App, Fail, S, comma, count},
};
use axum::{Extension, Form, Json, extract::{Path, Query, State}, http::StatusCode, response::{IntoResponse, Redirect, Response}};
use maud::{Markup, html};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
pub struct Search {
    #[serde(default)]
    q: String,
    #[serde(default)]
    deleted: bool,
}

pub async fn list(State(a): S, Extension(me): User, Query(s): Query<Search>) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let key = heading_key(&s.q);
    // heading_key 只含文字、數字與空格，不會有 LIKE 的萬用字元
    let rows = if key.is_empty() {
        c.query("SELECT a.id, a.kind, n.text, n.text FROM authority a JOIN authority_name n ON n.authority_id = a.id AND n.preferred ORDER BY a.id DESC LIMIT 50", &[]).await?
    } else {
        c.query("SELECT m.authority_id, m.kind, p.text, m.text FROM (SELECT * FROM authority_name WHERE key LIKE $1 || '%' ORDER BY key LIMIT 50) m
                 JOIN authority_name p ON p.authority_id = m.authority_id AND p.preferred ORDER BY m.key", &[&key]).await?
    };
    Ok(page(&me, "權威控制", html! {
        h1 { "權威控制" }
        p { "把同一個人、團體或主題的不同寫法歸在一起。讀者用任何一種寫法都查得到，書目一律顯示首選名稱。" }
        p { a.button href="/authority/new" { "新增權威" } }
        @if s.deleted { (notice(Some(Ok("已刪除，相關書目會恢復原本的寫法。")))) }
        form.search action="/authority" {
            label for="q" { "名稱開頭（任何一種寫法）" }
            div.row { input #q type="search" name="q" value=(s.q) maxlength="200" autofocus; button { "查詢" } }
        }
        @if rows.is_empty() { p { @if key.is_empty() { "還沒有任何權威紀錄。" } @else { "找不到這個開頭的名稱。" } } } @else {
            @if key.is_empty() { h2 { "最近新增" } }
            ul.plainlist { @for r in &rows { @let (p, t): (String, String) = (r.get(2), r.get(3)); li {
                a href=(format!("/authority/{}", r.get::<_, i64>(0))) { (p) } " " small { (heading_name(r.get(1))) @if p != t { " · 又作 " (t) } }
            } } }
            @if rows.len() == 50 { p { "只列出前 50 筆，請多輸入幾個字縮小範圍。" } }
        }
    }))
}

#[derive(Deserialize)]
pub struct Suggest {
    #[serde(default)]
    q: String,
    #[serde(default, rename = "use")]
    usage: String,
}
/// 簡易編目表單的名稱建議
pub async fn suggest(State(a): S, Query(s): Query<Suggest>) -> Result<Json<Vec<serde_json::Value>>, Fail> {
    let key = heading_key(&s.q);
    if key.is_empty() {
        return Ok(Json(vec![]));
    }
    let kinds: &[i16] = if s.usage == "author" { &crate::catalog::AUTHOR_KINDS } else { &crate::catalog::SUBJECT_KINDS };
    let c = a.pool.get().await?;
    // 完全相同的寫法一定排在最前面
    let q = c.prepare_cached(
        "SELECT m.kind, m.text, p.text FROM (SELECT * FROM authority_name WHERE key LIKE $1 || '%' AND kind = ANY($2) ORDER BY key LIMIT 12) m
         JOIN authority_name p ON p.authority_id = m.authority_id AND p.preferred ORDER BY m.key").await?;
    let rows = c.query(&q, &[&key, &kinds]).await?;
    Ok(Json(rows.iter().map(|r| serde_json::json!({ "kind": r.get::<_, i16>(0), "label": heading_name(r.get(0)), "match": r.get::<_, String>(1), "name": r.get::<_, String>(2) })).collect()))
}

fn form(a: &Authority, conflict: bool) -> Markup {
    html! {
        @if conflict { label { input type="checkbox" name="merge"; " 確認是同一對象，把上面提到的權威整筆合併進來" } }
        @if a.id == 0 {
            label for="kind" { "類別" } select #kind name="kind" { @for (k, n) in HEADINGS { option value=(k) selected[k == a.kind] { (n) } } }
        } @else {
            input type="hidden" name="kind" value=(a.kind); input type="hidden" name="stamp" value=(a.stamp);
        }
        label for="preferred" { "首選名稱（顯示給讀者看的）" } input #preferred name="preferred" value=(a.preferred) required maxlength="300";
        label for="variants" { "其他寫法（一行一個）" } textarea #variants name="variants" rows=(a.variants.len().clamp(4, 20)) { "\n" (a.variants.join("\n")) }
        p.meta { "要和書目裡的寫法一致，包括生卒年，例如「魯迅, 1881-1936」。繁簡、大小寫和標點不同會自動視為相同，不必重複輸入。" }
        label for="note" { "附註（只有館員看得到）" } textarea #note name="note" rows="3" maxlength="2000" { "\n" (a.note) }
    }
}

fn from(raw: Vec<(String, String)>, id: i64) -> (Authority, bool) {
    let (mut a, mut merge) = (Authority { id, ..Default::default() }, false);
    for (k, v) in raw {
        match k.as_str() {
            "kind" => a.kind = v.parse().unwrap_or(0),
            "preferred" => a.preferred = v.trim().into(),
            "variants" => a.variants = v.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect(),
            "note" => a.note = v.trim().replace("\r\n", "\n"),
            "stamp" => a.stamp = v,
            "merge" => merge = true,
            _ => {}
        }
    }
    (a, merge)
}

fn new_page(me: &Me, a: &Authority, error: Option<&str>, conflict: bool) -> Markup {
    page(me, "新增權威", html! {
        p { a href="/authority" { "回權威控制" } }
        h1 { "新增權威" }
        (notice(error.map(Err)))
        form.narrow method="post" action="/authority/new" autocomplete="off" { (form(a, conflict)) button { "建立" } }
    })
}

#[derive(Deserialize)]
pub struct Prefill {
    #[serde(default)]
    name: String,
    kind: Option<i16>,
}
pub async fn new_form(Extension(me): User, Query(p): Query<Prefill>) -> Markup {
    new_page(&me, &Authority { kind: p.kind.unwrap_or(1), preferred: p.name, ..Default::default() }, None, false)
}

pub async fn create(State(s): S, Extension(me): User, Form(raw): Form<Vec<(String, String)>>) -> Result<Response, Fail> {
    let (a, merge) = from(raw, 0);
    match authority::save(&s.pool, &me.by, &a, merge).await {
        Ok(id) => Ok(Redirect::to(&format!("/authority/{id}?done=1")).into_response()),
        Err(e) => {
            let conflict = matches!(&e, CircError::Invalid(m) if m.contains("合併"));
            Ok((StatusCode::UNPROCESSABLE_ENTITY, new_page(&me, &a, Some(&user_error(e)?), conflict)).into_response())
        }
    }
}

async fn edit_page(s: &Arc<App>, me: &Me, id: i64, typed: Option<&Authority>, msg: Option<Result<&str, &str>>, conflict: bool) -> Result<Markup, Fail> {
    let now = authority::load(&**s.pool.get().await?, id).await?;
    let n = count(s, &Params { auth: Some(id), ..Default::default() }).await?;
    Ok(page(me, &now.preferred, html! {
        p { a href="/authority" { "回權威控制" } }
        h1 { (now.preferred) }
        p.meta { (heading_name(now.kind)) @if let Some((s, n)) = &now.origin { " · 來源 " (s) " " (n) } " · " a href=(format!("/?auth={id}")) { "相關書目 " (comma(n as i64)) " 筆" }
            @if me.has(AUDIT) { " · " a href=(format!("/audit?target=a{id}")) { "操作紀錄" } } }
        (notice(msg))
        form.narrow method="post" action=(format!("/authority/{id}")) autocomplete="off" { (form(typed.unwrap_or(&now), conflict)) button { "儲存" } }
        details {
            summary { "刪除權威" }
            p { "書目不會被刪除，只是恢復原本的寫法。刪除後無法還原，但可以從操作紀錄查到原有的寫法。" }
            form method="post" action=(format!("/authority/{id}/delete")) { button.danger { "刪除權威" } }
        }
    }))
}

#[derive(Deserialize)]
pub struct Done {
    done: Option<u8>,
}
pub async fn edit_form(State(s): S, Extension(me): User, Path(id): Path<i64>, Query(d): Query<Done>) -> Result<Markup, Fail> {
    edit_page(&s, &me, id, None, d.done.map(|_| Ok("已儲存。名稱立即生效，搜尋結果會在幾秒內更新，相關書目很多時需要較久。")), false).await
}

pub async fn edit(State(s): S, Extension(me): User, Path(id): Path<i64>, Form(raw): Form<Vec<(String, String)>>) -> Result<Response, Fail> {
    let (a, merge) = from(raw, id);
    match authority::save(&s.pool, &me.by, &a, merge).await {
        Ok(_) => Ok(Redirect::to(&format!("/authority/{id}?done=1")).into_response()),
        Err(e) => {
            let conflict = matches!(&e, CircError::Invalid(m) if m.contains("合併"));
            Ok((StatusCode::UNPROCESSABLE_ENTITY, edit_page(&s, &me, id, Some(&a), Some(Err(&user_error(e)?)), conflict).await?).into_response())
        }
    }
}

pub async fn delete(State(s): S, Extension(me): User, Path(id): Path<i64>) -> Result<Redirect, Fail> {
    authority::delete(&s.pool, &me.by, id).await?;
    Ok(Redirect::to("/authority?deleted=true"))
}
