//! 編目館員用的頁面。
use crate::{
    auth::{AUDIT, Me}, authority, catalog::{self, Edit, Item, STATUS}, circ::CircError, index::Params, marc::{Draft, KINDS, Marc, heading_name, kind_name, normalize_id},
    text::heading_key, ui, staff::{Branches, User, branches, notice, page}, web::{App, Fail, S, comma, encode, find, lang_name},
};
use axum::{Extension, Form, extract::{Path, Query, State}, http::StatusCode, response::{IntoResponse, Redirect, Response}};
use maud::{Markup, html};
use serde::Deserialize;
use std::sync::Arc;

const LANGS: [&str; 20] = ["chi", "eng", "jpn", "kor", "fre", "ger", "spa", "ita", "por", "rus", "lat", "vie", "tha", "ind", "may", "ara", "san", "mul", "zxx", "und"];

type Raw = Form<Vec<(String, String)>>;
type Msg<'a> = Option<Result<&'a str, &'a str>>;

/// 內容錯誤時留在原頁並保留輸入；系統錯誤才換成錯誤頁
pub fn user_error(e: CircError) -> Result<String, Fail> {
    match e {
        CircError::Denied(m) | CircError::NotFound(m) => Ok(m.into()),
        CircError::Invalid(m) => Ok(m),
        e => Err(e.into()),
    }
}

fn number<T: std::str::FromStr>(s: &str, why: &'static str) -> Result<Option<T>, CircError> {
    let s = s.trim().replace(',', "");
    if s.is_empty() { Ok(None) } else { s.parse().map(Some).map_err(|_| CircError::Denied(why)) }
}
const BAD_PARENT: &str = "上層書目編號要是數字";
const BAD_UNITS: &str = "整批數量要是數字";

fn kind_options(now: i16) -> Markup {
    html! { @for (k, n) in KINDS { @if k as i16 != 0 || now == 0 { option value=(k as i16) selected[k as i16 == now] { (n) } } } @if now != 0 { option value="0" { "其他" } } }
}

#[derive(Deserialize)]
pub struct Search {
    #[serde(default)]
    q: String,
}

pub async fn home(State(a): S, Extension(me): User, Query(s): Query<Search>) -> Result<Response, Fail> {
    let q = s.q.trim();
    if !q.is_empty() && let Some(r) = a.pool.get().await?.query_opt("SELECT record_id FROM item WHERE barcode = $1", &[&q]).await? {
        return Ok(Redirect::to(&format!("/catalog/{}", r.get::<_, i64>(0))).into_response());
    }
    let found = if q.is_empty() { None } else { Some(find(&a, &Params { q: q.into(), ..Default::default() }).await?) };
    Ok(page(&me, "編目", html! {
        h1 { "編目" }
        p { a.button href="/catalog/new" { "新增書目" } }
        form.search action="/catalog" {
            label for="q" { "條碼、書名、作者或 ISBN" }
            div.row { input #q type="search" name="q" value=(q) maxlength="200" autofocus; button { "查詢" } }
        }
        @if let Some((f, hits)) = found {
            @if hits.is_empty() { p { "找不到符合的書目。剛新增或修改的內容約 1 秒後才查得到。" } }
            @else {
                h2 { "共 " (comma(f.total as i64)) " 筆" @if f.total as usize > hits.len() { "，列出前 " (hits.len()) " 筆" } }
                ul.plainlist { @for h in &hits { li {
                    a href=(format!("/catalog/{}", h.id)) { (ui::title(h.lang.as_deref(), &h.title)) }
                    p.meta { (ui::kind_tag(h.kind_no)) @if let Some(c) = &h.creator { " · " (c) } @if let Some(y) = h.year { " · " (y) } " · 編號 " (h.id) }
                } } }
            }
        }
    }).into_response())
}

#[derive(Default)]
struct NewForm {
    d: Draft,
    parent: String,
    units: String,
    year: String,
    /// 已看過重複提醒，仍要新增
    anyway: bool,
}

/// 可逐項選類別的名稱清單
fn names(title: &str, field: &str, hint: &str, kinds: &[i16], v: &[(i16, String)], blank: usize) -> Markup {
    let rows = v.iter().filter(|x| !x.1.trim().is_empty()).cloned().chain(std::iter::repeat_n((0, String::new()), blank));
    html! { fieldset.names data-use=(field) {
        legend { (title) }
        p.meta { (hint) }
        @for (kind, text) in rows { div.name {
            select name=(format!("{field}_kind")) aria-label=(format!("{title}類別")) {
                option value="" selected[kind == 0] { "自動判斷" }
                @for k in kinds { option value=(k) selected[*k == kind] { (heading_name(*k)) } }
            }
            input name=(field) value=(text) maxlength="300" list=(format!("{field}-list")) aria-label=(title);
            small aria-live="polite" {}
        } }
        button.plain type="button" hidden { "再加一項" }
        datalist id=(format!("{field}-list")) {}
    } }
}

fn new_page(me: &Me, f: &NewForm, error: Option<&str>, dup: &[(i64, Markup)]) -> Markup {
    let d = &f.d;
    page(me, "新增書目", html! {
        p { a href="/catalog" { "回書目" } }
        h1 { "新增書目" }
        p { "填好主要欄位即可建立，其他 MARC 欄位建立後再補。" }
        (notice(error.map(Err)))
        form.narrow method="post" action="/catalog/new" autocomplete="off" {
            @if !dup.is_empty() { div role="alert" {
                p.note.warn { (ui::icon("triangle-alert")) span { "這個 ISBN 或 ISSN 可能已有書目。如果是同一版本，請直接在該書目新增館藏：" } }
                ul { @for (id, t) in dup { li { a href=(format!("/catalog/{id}")) { (t) } } } }
                label { input type="checkbox" name="anyway"; " 確認是不同版本，仍要新增" }
            } }
            label for="kind" { "類型" } select #kind name="kind" { (kind_options(d.kind)) }
            label for="title" { "題名" } input #title name="title" value=(d.title) required maxlength="1000";
            (names("作者或攝製者", "author", "第一位是主要作者。會自動對應現有的權威；沒有對應到的當作人名，機關或團體請自行選擇。", &catalog::AUTHOR_KINDS, &d.authors, if d.authors.len() > 1 { 1 } else { 2 }))
            label for="publisher" { "出版者" } input #publisher name="publisher" value=(d.publisher) maxlength="300";
            label for="year" { "年份（西元）" } input #year name="year" value=(f.year) inputmode="numeric" maxlength="4";
            label for="lang" { "語言" } select #lang name="lang" { @for l in LANGS { option value=(l) selected[l == d.lang] { (lang_name(l)) } } }
            label for="number" { "ISBN 或 ISSN" } input #number name="number" value=(d.number) maxlength="30";
            label for="class_no" { "分類號" } input #class_no name="class_no" value=(d.class_no) maxlength="100";
            label for="extent" { "頁數、尺寸或數量" } input #extent name="extent" value=(d.extent) maxlength="300" placeholder="例如：312 頁；黑白照片 24 張";
            (names("主題", "subject", "人物、團體、地名也填在這裡。沒有對應到權威的當作一般主題。複分用 -- 隔開，例如「臺灣 -- 歷史」。", &catalog::SUBJECT_KINDS, &d.subjects, if d.subjects.len() > 2 { 1 } else { 3 }))
            label for="summary" { "內容說明" } textarea #summary name="summary" rows="4" maxlength="3000" { (d.summary) }
            label for="parent" { "上層書目編號（屬於某個全宗或系列時填）" } input #parent name="parent" value=(f.parent) inputmode="numeric";
            label for="units" { "整批數量（不逐件登錄時填，例如一箱 5,000 張照片）" } input #units name="units" value=(f.units) inputmode="numeric";
            button { "建立" }
        }
        script { (maud::PreEscaped(include_str!("catalog_new.js"))) }
    })
}

#[derive(Deserialize)]
pub struct NewQuery {
    parent: Option<i64>,
}
pub async fn new_form(Extension(me): User, Query(q): Query<NewQuery>) -> Markup {
    let f = NewForm { d: Draft { kind: 1, lang: "chi".into(), ..Default::default() }, parent: q.parent.map(|p| p.to_string()).unwrap_or_default(), ..Default::default() };
    new_page(&me, &f, None, &[])
}

pub async fn create(State(a): S, Extension(me): User, Form(raw): Raw) -> Result<Response, Fail> {
    let (mut f, mut pending) = (NewForm::default(), 0i16);
    for (k, v) in raw {
        let v = v.trim().to_string();
        match k.as_str() {
            "kind" => f.d.kind = v.parse().unwrap_or(0),
            "title" => f.d.title = v,
            // 類別欄位在名稱欄位之前送出，先存著等名稱
            "author_kind" | "subject_kind" => pending = v.parse().unwrap_or(0),
            "author" => f.d.authors.push((std::mem::take(&mut pending), v)),
            "subject" => f.d.subjects.push((std::mem::take(&mut pending), v)),
            "publisher" => f.d.publisher = v,
            "year" => f.year = v,
            "lang" => f.d.lang = LANGS.iter().find(|l| **l == v).map_or("und", |l| l).into(),
            "number" => f.d.number = v,
            "class_no" => f.d.class_no = v,
            "extent" => f.d.extent = v,
            "summary" => f.d.summary = v,
            "parent" => f.parent = v,
            "units" => f.units = v,
            "anyway" => f.anyway = true,
            _ => {}
        }
    }
    f.d.authors.retain(|a| !a.1.is_empty());
    f.d.subjects.retain(|a| !a.1.is_empty());
    if f.d.authors.len() + f.d.subjects.len() > 100 {
        return Err(Fail(StatusCode::UNPROCESSABLE_ENTITY, "作者與主題合計最多 100 項".into()));
    }
    if !f.anyway && !f.d.number.is_empty() {
        let (_, hits) = find(&a, &Params { q: normalize_id(&f.d.number), ..Default::default() }).await?;
        if !hits.is_empty() {
            let dup: Vec<_> = hits.into_iter().take(5).map(|h| (h.id, ui::title(h.lang.as_deref(), &h.title))).collect();
            return Ok((StatusCode::CONFLICT, new_page(&me, &f, None, &dup)).into_response());
        }
    }
    let r = async {
        f.d.year = number(&f.year, "年份要是西元年數字")?;
        let (parent, units) = (number(&f.parent, BAD_PARENT)?, number(&f.units, BAD_UNITS)?.unwrap_or(0));
        catalog::create(&a.pool, &me.by, &f.d, parent, units).await
    }.await;
    match r {
        Ok(id) => Ok(Redirect::to(&format!("/catalog/{id}?done=created")).into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, new_page(&me, &f, Some(&user_error(e)?), &[])).into_response()),
    }
}

/// 可查的欄位與 bib-1 屬性
const EXTERNAL: [(&str, i64); 4] = [("ISBN", 7), ("ISSN", 8), ("題名", 4), ("作者", 1003)];

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct External {
    target: i16,
    field: i64,
    q: String,
    text: String,
}

pub async fn external(State(a): S, Extension(me): User, Query(f): Query<External>) -> Result<Markup, Fail> {
    let targets = a.pool.get().await?.query("SELECT id, name, host, port, db FROM z_target ORDER BY id", &[]).await?;
    let t = targets.iter().find(|t| t.get::<_, i16>(0) == f.target).filter(|_| !f.q.trim().is_empty() && EXTERNAL.iter().any(|e| e.1 == f.field));
    let q = if matches!(f.field, 7 | 8) { normalize_id(&f.q) } else { f.q.trim().chars().take(200).collect() };
    let found = match t {
        Some(t) => Some(crate::z3950::fetch(&crate::z3950::Target { host: t.get(2), port: t.get::<_, i32>(3) as u16, db: t.get(4) }, f.field, &q, 20).await),
        None => None,
    };
    let mut rows = vec![];
    if let Some(Ok((_, list))) = &found {
        for m in list {
            let Some(s) = m.summary() else { continue };
            // 用 ISBN 或 ISSN 查館內有沒有同一筆
            let mut dup = None;
            for n in s.extra.ids.iter().filter(|n| crate::marc::valid_number(n)).take(3) {
                if let Some(h) = find(&a, &Params { q: n.clone(), ..Default::default() }).await?.1.into_iter().next() {
                    dup = Some((h.id, ui::title(h.lang.as_deref(), &h.title)));
                    break;
                }
            }
            rows.push((m, s, dup));
        }
    }
    Ok(page(&me, "從外館抓書目", html! {
        h1 { "從外館抓書目" }
        @if targets.is_empty() { p { "還沒有設定可查詢的外館，請管理員在「外館連線」頁新增。" } } @else {
            form.filter action="/catalog/external" {
                div { label for="target" { "外館" } select #target name="target" { @for t in &targets { @let id: i16 = t.get(0); option value=(id) selected[id == f.target] { (t.get::<_, String>(1)) } } } }
                div { label for="field" { "查詢欄位" } select #field name="field" { @for (n, v) in EXTERNAL { option value=(v) selected[v == f.field] { (n) } } } }
                div { label for="q" { "查詢內容" } input #q name="q" value=(f.q) required maxlength="200"; }
                button { "查詢" }
            }
        }
        @match &found {
            Some(Err(e)) => (notice(Some(Err(&format!("查詢失敗：{e}"))))),
            Some(Ok((n, _))) => { p { "共 " (comma(*n)) " 筆" @if *n > rows.len() as i64 { "，列出前 " (rows.len()) " 筆" } } }
            None => {}
        }
        ul.plainlist { @for (m, s, dup) in &rows { li {
            strong { (ui::title(s.lang.as_deref(), &s.title)) }
            p.meta { (kind_name(s.kind as i16)) @if let Some(c) = &s.creator { " · " (c) } @if let Some(y) = s.year { " · " (y) } }
            @if let Some((id, t)) = dup { p { (ui::warn("館內可能已有：")) " " a href=(format!("/catalog/{id}")) { (t) } } }
            details { summary { "MARC 欄位" } pre.marcview { (m.to_text()) } }
            form method="post" action="/catalog/external" { input type="hidden" name="target" value=(f.target); input type="hidden" name="text" value=(m.to_text()); button aria-label=(format!("收錄這筆「{}」", s.title)) { "收錄這筆" } }
        } } }
    }))
}

pub async fn adopt(State(a): S, Extension(me): User, Form(f): Form<External>) -> Result<Redirect, Fail> {
    let from: Option<String> = a.pool.get().await?.query_opt("SELECT name FROM z_target WHERE id = $1", &[&f.target]).await?.map(|r| r.get(0));
    let id = catalog::adopt(&a.pool, &me.by, from.as_deref().unwrap_or("外館"), &f.text).await?;
    Ok(Redirect::to(&format!("/catalog/{id}?done=created")))
}

#[derive(Deserialize, Default)]
pub struct View {
    done: Option<String>,
    /// 載入舊版內容到編輯區
    version: Option<i64>,
    #[serde(default)]
    item: i64,
}

struct ItemForm {
    i: Item,
    barcodes: String,
}

fn item_fields(i: &Item, branches: &Branches) -> Markup {
    html! {
        label for="branch" { "館別" } select #branch name="branch" { @for (id, n) in branches { option value=(id) selected[*id == i.branch] { (n) } } }
        label for="ikind" { "類型（決定能否外借與借期）" } select #ikind name="kind" { (kind_options(i.kind)) }
        label for="status" { "狀態" } select #status name="status" { @for (n, s) in STATUS.iter().enumerate().filter(|(n, _)| *n < 3 || *n as i16 == i.status) { option value=(n) selected[n as i16 == i.status] { (s) } } }
        label for="call_no" { "索書號（與書目分類號相同時留空）" } input #call_no name="call_no" value=(i.call_no) maxlength="100";
    }
}

/// form 是儲存失敗時使用者送出的內容，要原樣留在畫面上
async fn record_page(a: &App, me: &Me, id: i64, v: &View, msg: Msg<'_>, form: Option<&(Edit, String, String)>, items_form: Option<&ItemForm>, item_error: Option<&str>) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let r = catalog::load(&c, id, "").await?;
    let (mut text, mut parent, mut units) = (r.marc.to_text(), r.parent.map(|p| p.to_string()).unwrap_or_default(), r.units.to_string());
    let mut stamp = &r.stamp;
    if let Some(n) = v.version {
        let o = c.query_opt("SELECT marc, parent_id, unit_count FROM record_version WHERE id = $1 AND record_id = $2", &[&n, &id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此版本".into()))?;
        text = Marc::parse(o.get(0))?.to_text();
        parent = o.get::<_, Option<i64>>(1).map(|p| p.to_string()).unwrap_or_default();
        units = o.get::<_, i64>(2).to_string();
    }
    if let Some((e, p, u)) = form {
        (text, parent, units, stamp) = (e.text.clone(), p.clone(), u.clone(), &e.stamp);
    }
    let versions = c.query("SELECT v.id, v.at AT TIME ZONE 'Asia/Taipei', u.name FROM record_version v LEFT JOIN staff u ON u.id = v.staff_id WHERE v.record_id = $1 ORDER BY v.id DESC LIMIT 20", &[&id]).await?;
    let items = c.query(
        "SELECT i.id, i.barcode, b.name, i.kind, i.status, i.call_no, l.item_id IS NOT NULL FROM item i JOIN branch b ON b.id = i.branch_id LEFT JOIN loan l ON l.item_id = i.id
         WHERE i.record_id = $1 AND i.id > $2 ORDER BY i.id LIMIT 51", &[&id, &v.item]).await?;
    let heads = r.marc.headings();
    let map = authority::resolve(&**c, heads.iter().map(|h| (h.kind, heading_key(&h.text))).collect()).await?;
    drop(c);
    let branches = branches(a).await?;
    let blank = ItemForm { i: Item { kind: r.kind, branch: branches.iter().find(|b| b.1 == me.branch).map_or(1, |b| b.0), ..Default::default() }, barcodes: String::new() };
    let f = items_form.unwrap_or(&blank);
    let done = match v.done.as_deref() {
        Some("created") => Some(Ok("書目已建立。接著可以補充欄位，或在下方新增館藏。")),
        Some("saved") => Some(Ok("已儲存。")),
        Some("restored") => Some(Ok("書目已還原。")),
        Some("items") => Some(Ok("館藏已儲存。")),
        _ => None,
    };
    Ok(page(me, &r.title, html! {
        p { a href="/catalog" { "回書目" } }
        h1 { (ui::title(r.marc.summary().and_then(|s| s.lang).as_deref(), &r.title)) }
        p.meta { (kind_name(r.kind)) " · 編號 " (id) " · 來源 " (r.source) " " (r.control_no)
            @if !r.deleted { " · " a href=(format!("/record/{id}")) { "公開頁面" } " · " a href=(format!("/catalog/new?parent={id}")) { "新增下層書目" } }
            @if me.has(AUDIT) { " · " a href=(format!("/audit?target={id}")) { "操作紀錄" } }
        }
        (notice(msg.or(done)))
        @if r.deleted {
            p.note.warn { (ui::icon("archive-x")) span { "這筆書目已刪除，讀者查不到。" } }
            form method="post" action=(format!("/catalog/{id}/restore")) { button { "還原書目" } }
            pre.marcview { (text) }
        } @else {
            h2 { "MARC 欄位" }
            @if v.version.is_some() && form.is_none() { p.note.warn role="status" { (ui::icon("triangle-alert")) span { "這是舊版內容。按「儲存」後才會取代目前版本。" } } }
            form method="post" action=(format!("/catalog/{id}")) {
                input type="hidden" name="stamp" value=(stamp);
                label for="text" { "一行一個欄位，例如「245 10 $a書名 /$c作者」。沒有值的指標寫 #，內容中的錢字號寫 {dollar}。" }
                textarea.code #text name="text" rows=(text.lines().count().clamp(12, 32)) spellcheck="false" autocapitalize="none" { "\n" (text) }
                div.filter {
                    div { label for="parent" { "上層書目編號" } input #parent name="parent" value=(parent) inputmode="numeric"; }
                    div { label for="units" { "整批數量" } input #units name="units" value=(units) inputmode="numeric"; }
                    button { "儲存" }
                }
            }
            @if !versions.is_empty() { details {
                summary { "修改前的版本" }
                ul { @for x in &versions { li { a href=(format!("?version={}", x.get::<_, i64>(0))) { (x.get::<_, chrono::NaiveDateTime>(1).format("%Y-%m-%d %H:%M:%S")) " 以前" } "，由" (x.get::<_, Option<String>>(2).unwrap_or("主機指令".into())) "修改" } } }
            } }
        }
        @if !r.deleted && !heads.is_empty() { details open[v.done.as_deref() == Some("created")] {
            summary { "作者與主題的權威" }
            table { thead { tr { th { "書目裡的寫法" } th { "類別" } th { "權威" } } } tbody { @for h in &heads { tr {
                td { (h.text) } td { (heading_name(h.kind)) }
                td { @match authority::of(&map, h) {
                    Some(a) => { a href=(format!("/authority/{}", a.id)) { (a.preferred) } }
                    None => { a href=(format!("/authority/new?kind={}&name={}", h.kind, encode(&h.text))) { "建立權威" } }
                } }
            } } } }
        } }
        h2 #items { "館藏" }
        @if items.is_empty() { p { "還沒有逐件登錄的館藏。" } } @else {
            div.scroll { table {
                thead { tr { th { "條碼" } th { "館別" } th { "類型" } th { "索書號" } th { "狀態" } } }
                tbody { @for i in items.iter().take(50) { tr {
                    td.id { a href=(format!("/items/{}", i.get::<_, i64>(0))) { (i.get::<_, String>(1)) } } td { (i.get::<_, String>(2)) } td { (kind_name(i.get(3))) }
                    td { @if let Some(x) = i.get::<_, Option<String>>(5) { span.call { (x) } } }
                    td { (STATUS.get(i.get::<_, i16>(4) as usize).unwrap_or(&"")) @if i.get(6) { "，借出中" } }
                } } }
            } }
            @if items.len() > 50 { p { a href=(format!("?item={}#items", items[49].get::<_, i64>(0))) { "後 50 件" } } }
        }
        @if !r.deleted {
            details open[item_error.is_some() || items.is_empty()] {
                summary { "新增館藏" }
                (notice(item_error.map(Err)))
                form.narrow method="post" action=(format!("/catalog/{id}/items")) autocomplete="off" {
                    label for="barcodes" { "條碼（一行一個，可用掃描槍連續刷）" } textarea #barcodes name="barcodes" rows="4" required autocapitalize="none" { (f.barcodes) }
                    (item_fields(&f.i, &branches))
                    button { "新增館藏" }
                }
            }
            details {
                summary { "刪除書目" }
                p { "刪除後讀者查不到，但內容會保留，之後可以還原。有未註銷的館藏或下層書目時不能刪除。" }
                form method="post" action=(format!("/catalog/{id}/delete")) { button.danger { "刪除書目" } }
            }
        }
    }))
}

pub async fn record(State(a): S, Extension(me): User, Path(id): Path<i64>, Query(v): Query<View>) -> Result<Markup, Fail> {
    record_page(&a, &me, id, &v, None, None, None, None).await
}

pub async fn save(State(a): S, Extension(me): User, Path(id): Path<i64>, Form(raw): Raw) -> Result<Response, Fail> {
    let (mut e, mut parent, mut units) = (Edit::default(), String::new(), String::new());
    for (k, v) in raw {
        match k.as_str() {
            "text" => e.text = v,
            "stamp" => e.stamp = v,
            "parent" => parent = v,
            "units" => units = v,
            _ => {}
        }
    }
    let r = async {
        e.parent = number(&parent, BAD_PARENT)?;
        e.units = number(&units, BAD_UNITS)?.unwrap_or(0);
        catalog::save(&a.pool, &me.by, id, &e).await
    }.await;
    match r {
        Ok(()) => Ok(Redirect::to(&format!("/catalog/{id}?done=saved")).into_response()),
        Err(err) => {
            let m = user_error(err)?;
            Ok((StatusCode::UNPROCESSABLE_ENTITY, record_page(&a, &me, id, &View::default(), Some(Err(&m)), Some(&(e, parent, units)), None, None).await?).into_response())
        }
    }
}

async fn set_deleted(a: Arc<App>, me: Arc<Me>, id: i64, deleted: bool) -> Result<Response, Fail> {
    match catalog::set_deleted(&a.pool, &me.by, id, deleted).await {
        Ok(()) => Ok(Redirect::to(&format!("/catalog/{id}{}", if deleted { "" } else { "?done=restored" })).into_response()),
        Err(e) => Ok((StatusCode::CONFLICT, record_page(&a, &me, id, &View::default(), Some(Err(&user_error(e)?)), None, None, None).await?).into_response()),
    }
}
pub async fn delete(State(a): S, Extension(me): User, Path(id): Path<i64>) -> Result<Response, Fail> {
    set_deleted(a, me, id, true).await
}
pub async fn restore(State(a): S, Extension(me): User, Path(id): Path<i64>) -> Result<Response, Fail> {
    set_deleted(a, me, id, false).await
}

fn item_from(raw: Vec<(String, String)>) -> ItemForm {
    let mut f = ItemForm { i: Item::default(), barcodes: String::new() };
    for (k, v) in raw {
        match k.as_str() {
            "barcodes" => f.barcodes = v,
            "barcode" => f.i.barcode = v.trim().into(),
            "branch" => f.i.branch = v.parse().unwrap_or(0),
            "kind" => f.i.kind = v.parse().unwrap_or(-1),
            "status" => f.i.status = v.parse().unwrap_or(-1),
            "call_no" => f.i.call_no = v.trim().into(),
            "reason" => f.i.reason = v,
            _ => {}
        }
    }
    f
}

pub async fn add_items(State(a): S, Extension(me): User, Path(id): Path<i64>, Form(raw): Raw) -> Result<Response, Fail> {
    let f = item_from(raw);
    let codes: Vec<String> = f.barcodes.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
    match catalog::add_items(&a.pool, &me.by, id, &f.i, &codes).await {
        Ok(_) => Ok(Redirect::to(&format!("/catalog/{id}?done=items")).into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, record_page(&a, &me, id, &View::default(), None, None, Some(&f), Some(&user_error(e)?)).await?).into_response()),
    }
}

async fn item_page(a: &App, me: &Me, id: i64, form: Option<&Item>, error: Option<&str>) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let (record, now) = catalog::load_item(&c, id, "").await?;
    let r = c.query_one("SELECT r.title, l.patron_id, to_char(l.due_at AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD'), r.lang FROM item i JOIN record r ON r.id = i.record_id LEFT JOIN loan l ON l.item_id = i.id WHERE i.id = $1", &[&id]).await?;
    drop(c);
    let (loan, i) = (r.get::<_, Option<i64>>(1), form.unwrap_or(&now));
    // 遺失與註銷會讓館藏從公開目錄消失，和一般修改分開，並要求原因
    let retire = |status: i16, name: &str, effect: &str| html! { details open[form.is_some_and(|f| f.status == status && now.status != status)] { summary { "改為" (name) } form.narrow method="post" action=(format!("/items/{id}")) autocomplete="off" {
        p { (effect) }
        input type="hidden" name="barcode" value=(now.barcode); input type="hidden" name="branch" value=(now.branch); input type="hidden" name="kind" value=(now.kind); input type="hidden" name="call_no" value=(now.call_no); input type="hidden" name="status" value=(status);
        label { "原因（會記入稽核）" input name="reason" value=(i.reason) required maxlength="200"; }
        button.danger { "確認改為" (name) }
    } } };
    Ok(page(me, &now.barcode, html! {
        p { a href=(format!("/catalog/{record}")) { "回書目" } }
        h1 { (ui::title(r.get(3), r.get(0))) }
        dl { dt { "條碼" } dd.id { (now.barcode) } dt { "狀態" } dd { (STATUS.get(now.status as usize).unwrap_or(&"")) @if let Some(d) = r.get::<_, Option<String>>(2) { "，借出中，" (d) " 到期" } } }
        (notice(error.map(Err)))
        form.narrow method="post" action=(format!("/items/{id}")) autocomplete="off" {
            label for="barcode" { "條碼" } input #barcode name="barcode" value=(i.barcode) required maxlength="40" autocapitalize="none";
            (item_fields(&Item { status: if i.status > 2 { now.status } else { i.status }, ..i.clone() }, &branches(a).await?))
            button { "儲存" }
        }
        @match loan {
            Some(p) => p { "這件借出中，要登記遺失請到" @if me.has(crate::auth::CIRC) { a href=(format!("/patrons/{p}")) { "讀者頁" } } @else { "讀者頁（需要流通權限）" } "辦理，才會結束借閱並計算賠償。" },
            None => {
                @if now.status != 3 { (retire(3, "遺失", "讀者會看到「遺失」，不能再借；已保留的預約會退回等候。")) }
                @if now.status != 4 { (retire(4, "註銷", "這件會從公開目錄消失；已保留的預約會退回等候。")) }
            }
        }
        @if me.has(AUDIT) { p { a href=(format!("/audit?target={}", encode(&now.barcode))) { "查看這件的操作紀錄" } } }
    }))
}

pub async fn item(State(a): S, Extension(me): User, Path(id): Path<i64>) -> Result<Markup, Fail> {
    item_page(&a, &me, id, None, None).await
}

pub async fn save_item(State(a): S, Extension(me): User, Path(id): Path<i64>, Form(raw): Raw) -> Result<Response, Fail> {
    let i = item_from(raw).i;
    match catalog::edit_item(&a.pool, &me.by, id, &i).await {
        Ok(record) => Ok(Redirect::to(&format!("/catalog/{record}?done=items")).into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, item_page(&a, &me, id, Some(&i), Some(&user_error(e)?)).await?).into_response()),
    }
}
