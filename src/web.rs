//! 公開查詢網站（OPAC）、流通櫃檯與 JSON API。
use crate::{acq_page as acq, auth, backup, calendar, authority, authority_page as authp, catalog_page as cat, circ::{self, CircError}, db, eres_page as eres, hold, notice, serial, patron_page as pat, reader_page as reader, index::{Engine, Found, MAX_PAGE, PAGE, Params}, marc::{Heading, Marc, kind_name}, staff::{self, Guard, User}, text::heading_key, ui};
use anyhow::{Context, Result};
use axum::{
    Extension, Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use deadpool_postgres::Pool;
use maud::{Markup, PreEscaped, html};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::Semaphore;

pub struct App {
    pub pool: Pool,
    pub engine: Engine,
    pub backup: Option<backup::Settings>,
    /// 出問題時通知誰：寄信設定與收件人
    pub alert: Option<(Arc<notice::Mailer>, String)>,
    /// 查詢吃 CPU，超過核心數的同時查詢只會互相拖慢，讓它們排隊
    pub slots: Semaphore,
}
impl App {
    pub async fn alert(&self, subject: &str, body: &str) {
        if let Some((m, to)) = &self.alert && let Err(e) = m.alert(to, subject, body).await {
            tracing::error!("無法寄出警示信：{e:#}");
        }
    }
    pub fn new(pool: Pool, engine: Engine) -> Self {
        App { pool, engine, backup: None, alert: None, slots: Semaphore::new(std::thread::available_parallelism().map_or(4, |n| n.get())) }
    }
}
pub type S = State<Arc<App>>;

pub struct Fail(pub StatusCode, pub String);
impl From<CircError> for Fail {
    fn from(e: CircError) -> Self {
        match e {
            CircError::Denied(m) => Fail(StatusCode::CONFLICT, m.into()),
            CircError::NotFound(m) => Fail(StatusCode::NOT_FOUND, m.into()),
            CircError::Invalid(m) => Fail(StatusCode::UNPROCESSABLE_ENTITY, m),
            CircError::Internal(m) => m.into(),
        }
    }
}
impl<E: std::fmt::Display> From<E> for Fail {
    fn from(e: E) -> Self {
        tracing::error!("{e}");
        Fail(StatusCode::INTERNAL_SERVER_ERROR, "系統發生錯誤，請稍後再試".into())
    }
}
impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        (self.0, ui::problem(&self.1)).into_response()
    }
}

/// 選用服務的設定
#[derive(Default)]
pub struct Options {
    pub mailer: Option<notice::Mailer>,
    pub alert_to: Option<String>,
    pub sip: Option<String>,
    pub z3950: Option<String>,
    pub backup: Option<(backup::Settings, u32)>,
}

pub async fn serve(url: &str, root: &std::path::Path, listen: &str, o: Options) -> Result<()> {
    let (mailer, sip, z3950) = (o.mailer.map(Arc::new), o.sip, o.z3950);
    db::migrate(url).await?;
    let mut app = App::new(db::pool(url, 32)?, Engine::new(root)?);
    app.alert = mailer.clone().zip(o.alert_to);
    app.backup = o.backup.as_ref().map(|b| b.0.clone());
    let app = Arc::new(app);
    if let Some((s, hour)) = o.backup {
        tokio::spawn(backup::schedule(app.clone(), s, hour));
    }
    // 先載入詞典，第一位使用者才不用等
    tokio::task::spawn_blocking(|| crate::text::query_units("暖機")).await?;

    let bg = app.clone();
    tokio::spawn(async move {
        let mut writer = None;
        loop {
            let wait = match bg.engine.sync_once(&bg.pool, &mut writer).await {
                Ok(0) => 1000,
                Ok(_) => 0,
                Err(e) => {
                    tracing::error!("更新索引失敗，稍後重試：{e:#}");
                    writer = None;
                    10_000
                }
            };
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
    });
    // 到期提醒與逾期未取，每 10 分鐘檢查；寄信獨立進行，郵件主機變慢時不影響其他工作
    let bg = app.clone();
    tokio::spawn(async move {
        loop {
            if let Err(e) = serial::predict_all(&bg.pool).await {
                tracing::error!("推算期刊期數失敗：{e:?}");
            }
            if let Err(e) = notice::remind(&bg.pool).await {
                tracing::error!("產生到期通知失敗：{e:?}");
            }
            loop {
                match hold::expire(&bg.pool).await {
                    Ok(500) => continue,
                    Ok(_) => break,
                    Err(e) => {
                        tracing::error!("處理逾期預約失敗：{e:?}");
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(600)).await;
        }
    });
    if let Some(m) = mailer {
        let bg = app.clone();
        tokio::spawn(async move {
            loop {
                match m.send_one(&bg.pool).await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(e) => tracing::error!("寄送通知失敗：{e:#}"),
                }
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        });
    }
    let bg = app.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(86_400)).await;
            let r = async { { let c = bg.pool.get().await?; db::ensure_partitions(&c).await } };
            if let Err(e) = r.await {
                tracing::error!("{e:#}");
            }
            if let Err(e) = auth::purge_sessions(&bg.pool).await {
                tracing::error!("清除過期登入失敗：{e:?}");
            }
        }
    });

    // 埠先全部開好，設定有誤時啟動就會失敗，而不是少了一項服務卻沒人發現
    if let Some(at) = sip {
        let l = tokio::net::TcpListener::bind(&at).await.with_context(|| format!("無法開啟 SIP2 的 {at}"))?;
        tracing::info!("自助借還機（SIP2）：{at}");
        tokio::spawn(crate::sip::serve(app.pool.clone(), l));
    }
    if let Some(at) = z3950 {
        let l = tokio::net::TcpListener::bind(&at).await.with_context(|| format!("無法開啟 Z39.50 的 {at}"))?;
        tracing::info!("Z39.50：{at}");
        tokio::spawn(crate::z3950::serve(app.clone(), l));
    }
    let l = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!("服務啟動於 http://{listen}");
    axum::serve(l, router(app).into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(async { drop(tokio::signal::ctrl_c().await) }).await?;
    Ok(())
}

pub fn router(app: Arc<App>) -> Router {
    // 館員功能一律放進以下某一組，新增路由就不會漏掉權限檢查
    let need = |r: Router<Arc<App>>, role, api| r.route_layer(middleware::from_fn_with_state(Guard { app: app.clone(), role, api }, staff::guard));
    let api = need(Router::new()
        .route("/api/circ/checkout", post(checkout))
        .route("/api/circ/checkin", post(checkin))
        .route("/api/circ/renew", post(renew))
        .route("/api/circ/patrons/{card}", get(patron))
        .route("/api/circ/cards/{card}", get(standing)), Some(auth::CIRC), true);
    let names = need(Router::new().route("/api/authority", get(authp::suggest)), Some(auth::CATALOG), true);
    let desk = need(Router::new().route("/desk", get(desk)), Some(auth::CIRC), false);
    let admin = need(Router::new()
        .route("/staff", get(staff::list).post(staff::add))
        .route("/staff/{id}", get(staff::edit_form).post(staff::edit))
        .route("/staff/require-totp", post(staff::require_totp))
        .route("/staff/{id}/totp-off", post(staff::totp_reset))
        .route("/staff/{id}/reset", post(staff::reset)), Some(auth::ADMIN), false);
    let acq = need(Router::new()
        .route("/acq", get(acq::home))
        .route("/vendors", get(acq::vendors).post(acq::save_vendor))
        .route("/funds", get(acq::funds).post(acq::save_fund))
        .route("/funds/spend", post(acq::spend))
        .route("/orders", get(acq::orders).post(acq::new_order))
        .route("/orders/{id}", get(acq::order))
        .route("/orders/{id}/{what}", post(acq::order_act))
        .route("/suggestions", get(acq::suggestions))
        .route("/suggestions/{id}", post(acq::answer))
        .route("/serials", get(acq::serials))
        .route("/serials/new", get(acq::new_serial).post(acq::subscribe))
        .route("/serials/{id}", get(acq::serial).post(acq::update_serial))
        .route("/serials/{id}/extra", post(acq::extra))
        .route("/issues/{id}/{what}", post(acq::issue_act))
        .route("/arrivals", get(acq::arrivals))
        .route("/eres", get(eres::list))
        .route("/eres/new", get(eres::new_form).post(eres::create))
        .route("/eres/{id}", get(eres::edit_form).post(eres::edit))
        .route("/eres/{id}/list", post(eres::upload).layer(axum::extract::DefaultBodyLimit::max(64 << 20)))
        .route("/eres/{id}/delete", post(eres::delete)), Some(auth::ACQ), false);
    let patrons = need(Router::new()
        .route("/patrons", get(pat::list))
        .route("/patrons/new", get(pat::new_form).post(pat::create))
        .route("/patrons/{id}", get(pat::view).post(pat::save))
        .route("/patrons/{id}/{what}", get(pat::ask).post(pat::act))
        .route("/holds", get(pat::holds)), Some(auth::CIRC), false);
    let rules = need(Router::new()
        .route("/rules", get(pat::rules).post(pat::save_rules))
        .route("/terminals", get(pat::terminals).post(pat::add_terminal))
        .route("/terminals/{id}", post(pat::edit_terminal))
        .route("/targets", get(pat::targets).post(pat::edit_targets))
        .route("/calendar", get(calendar::view).post(calendar::edit))
        .route("/backup", get(backup::view).post(backup::now))
        .route("/backup/drill", post(backup::drill_now)), Some(auth::ADMIN), false);
    let my = Router::new()
        .route("/my", get(reader::home))
        .route("/my/renew", post(reader::renew))
        .route("/my/hold", get(reader::hold_form).post(reader::place))
        .route("/my/holds/{id}/cancel", get(reader::ask_cancel).post(reader::cancel))
        .route("/my/suggest", get(reader::suggest_form).post(reader::suggest))
        .route("/my/account", get(reader::account).post(reader::change))
        .route("/my/logout", post(reader::logout))
        .route_layer(middleware::from_fn_with_state(app.clone(), reader::guard));
    let catalog = need(Router::new()
        .route("/catalog", get(cat::home))
        .route("/catalog/new", get(cat::new_form).post(cat::create))
        .route("/catalog/external", get(cat::external).post(cat::adopt))
        .route("/catalog/{id}", get(cat::record).post(cat::save))
        .route("/catalog/{id}/delete", post(cat::delete))
        .route("/catalog/{id}/restore", post(cat::restore))
        .route("/catalog/{id}/items", post(cat::add_items))
        .route("/items/{id}", get(cat::item).post(cat::save_item))
        .route("/authority", get(authp::list))
        .route("/authority/new", get(authp::new_form).post(authp::create))
        .route("/authority/{id}", get(authp::edit_form).post(authp::edit))
        .route("/authority/{id}/delete", post(authp::delete)), Some(auth::CATALOG), false);
    let audit = need(Router::new().route("/audit", get(staff::audit)), Some(auth::AUDIT), false);
    let own = need(Router::new().route("/account", get(staff::account).post(staff::change)).route("/account/2fa", get(staff::totp).post(staff::totp_enable)).route("/account/2fa/off", post(staff::totp_disable)).route("/logout", post(staff::logout)), None, false);
    // 公開頁不必登入，但已登入的人要看得到自己的身分
    let open = Router::new()
        .route("/", get(home))
        .route("/record/{id}", get(record))
        .route("/eresources", get(eres::index))
        .route("/my/login", get(reader::login_form).post(reader::login))
        .route("/login/code", post(staff::login_code))
        .route("/login", get(staff::login_form).post(staff::login))
        .fallback(|| async { Fail(StatusCode::NOT_FOUND, "找不到這個網頁".into()) })
        .layer(middleware::from_fn_with_state(app.clone(), identify));
    Router::new()
        .route("/e/{id}", get(eres::open))
        .route("/e/title/{id}", get(eres::open_title))
        .route("/favicon.ico", get(ui::asset))
        .route("/favicon.svg", get(ui::asset))
        .route("/apple-touch-icon.png", get(ui::asset))
        .route("/api/search", get(api_search))
        .route("/api/record/{id}/marc", get(raw_marc))
        .route("/healthz", get(health))
        .merge(api).merge(names).merge(desk).merge(catalog).merge(admin).merge(audit).merge(own).merge(patrons).merge(acq).merge(rules).merge(my).merge(open)
        .layer(middleware::from_fn(staff::gate))
        .layer(middleware::map_response(security_headers))
        .with_state(app)
}

async fn identify(State(a): S, req: Request, next: Next) -> Response {
    let find = async |h: &HeaderMap| -> Result<bool, CircError> {
        let mut known = false;
        if let Some(t) = staff::cookie(h, staff::COOKIE) && let Some(m) = auth::session(&a.pool, t, None).await? {
            ui::set_staff(Arc::new(m));
            known = true;
        }
        if let Some(t) = staff::cookie(h, reader::COOKIE) && let Some(r) = crate::patron::session(&a.pool, t, None).await? {
            ui::set_reader(Arc::new(r));
            known = true;
        }
        Ok(known)
    };
    let known = match find(req.headers()).await {
        Ok(k) => k,
        Err(e) => return Fail::from(e).into_response(),
    };
    let mut r = next.run(req).await;
    if known {
        r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    }
    r
}

async fn security_headers(mut r: Response) -> Response {
    let h = r.headers_mut();
    h.insert(header::CONTENT_SECURITY_POLICY, "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; script-src 'self' 'unsafe-inline'; connect-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'".parse().unwrap());
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    h.insert(header::REFERRER_POLICY, "same-origin".parse().unwrap());
    r
}

async fn health(State(a): S) -> Result<Json<serde_json::Value>, Fail> {
    let r = a.pool.get().await?.query_one("SELECT count(*) FROM (SELECT 1 FROM index_queue LIMIT 100001) q", &[]).await?;
    Ok(Json(serde_json::json!({ "status": "ok", "indexed": a.engine.num_docs(), "queue": r.get::<_, i64>(0), "backup": backup::health(&a).await? })))
}

fn circ_reply<T: Serialize>(r: Result<T, CircError>) -> Response {
    let (code, msg) = match r {
        Ok(v) => return Json(v).into_response(),
        Err(CircError::Denied(m)) => (StatusCode::CONFLICT, m),
        Err(CircError::NotFound(m)) => (StatusCode::NOT_FOUND, m),
        Err(CircError::Invalid(m)) => return (StatusCode::UNPROCESSABLE_ENTITY, Json(serde_json::json!({ "error": m }))).into_response(),
        Err(CircError::Internal(e)) => {
            tracing::error!("流通失敗：{e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "系統發生錯誤，本次操作沒有完成")
        }
    };
    (code, Json(serde_json::json!({ "error": msg }))).into_response()
}

#[derive(Deserialize)]
struct Out {
    card: String,
    barcode: String,
}
#[derive(Deserialize)]
struct Code {
    barcode: String,
}
async fn checkout(State(a): S, Extension(me): User, Json(b): Json<Out>) -> Response {
    circ_reply(circ::checkout(&a.pool, &me.by, b.card.trim(), b.barcode.trim()).await)
}
async fn checkin(State(a): S, Extension(me): User, Json(b): Json<Code>) -> Response {
    circ_reply(circ::checkin(&a.pool, &me.by, b.barcode.trim()).await)
}
async fn renew(State(a): S, Extension(me): User, Json(b): Json<Code>) -> Response {
    circ_reply(circ::renew(&a.pool, &me.by, b.barcode.trim(), None).await)
}
async fn patron(State(a): S, Extension(me): User, Path(card): Path<String>) -> Response {
    circ_reply(circ::patron(&a.pool, &me.by, card.trim()).await)
}

/// 櫃檯換讀者時顯示的摘要
async fn standing(State(a): S, Path(card): Path<String>) -> Response {
    circ_reply(circ::standing(&a.pool, card.trim()).await)
}

#[derive(Serialize)]
pub struct Hit {
    pub id: i64,
    pub kind: &'static str,
    pub title: String,
    pub creator: Option<String>,
    pub year: Option<i16>,
    class_no: Option<String>,
    unit_count: i64,
    /// 最多數到 100
    items: i64,
    available: bool,
    /// 其中一個有在架館藏的館
    pub branch: Option<String>,
    #[serde(skip)]
    pub kind_no: i16,
    #[serde(skip)]
    pub lang: Option<String>,
}

pub async fn count(a: &Arc<App>, p: &Params) -> Result<u64, Fail> {
    let (b, p) = (a.clone(), p.clone());
    let _slot = a.slots.acquire().await?;
    Ok(tokio::task::spawn_blocking(move || b.engine.search(&p)).await??.total)
}

pub async fn find(a: &Arc<App>, p: &Params) -> Result<(Arc<Found>, Vec<Hit>), Fail> {
    let (b, q) = (a.clone(), Params { q: p.q.chars().take(200).collect(), ..p.clone() });
    let found = {
        let _slot = a.slots.acquire().await?;
        tokio::task::spawn_blocking(move || b.engine.search(&q)).await??
    };
    let c = a.pool.get().await?;
    let s = c.prepare_cached(
        "SELECT r.id, r.kind, r.title, r.creator, r.year, r.class_no, r.unit_count,
                (SELECT count(*) FROM (SELECT 1 FROM item i WHERE i.record_id = r.id AND i.status <> 4 LIMIT 100) x),
                (SELECT (SELECT name FROM branch b WHERE b.id = i.branch_id) FROM item i WHERE i.record_id = r.id AND i.status = 0 AND NOT EXISTS (SELECT 1 FROM loan l WHERE l.item_id = i.id) AND NOT EXISTS (SELECT 1 FROM hold h WHERE h.item_id = i.id) LIMIT 1), r.marc, r.lang
         FROM unnest($1::bigint[]) WITH ORDINALITY o(id, n) JOIN record r ON r.id = o.id WHERE NOT r.deleted ORDER BY o.n").await?;
    let rows = c.query(&s, &[&found.ids]).await?;
    // 作者一律顯示權威紀錄的首選名稱
    let heads: Vec<_> = rows.iter().map(|r| headings(r.get(9), r.get(3)).into_iter().find(|h| !h.subject)).collect();
    let map = authority::resolve(&**c, heads.iter().flatten().map(|h| (h.kind, heading_key(&h.text))).collect()).await?;
    let hits = rows.iter().zip(heads).map(|(r, h)| Hit {
        id: r.get(0), kind: kind_name(r.get(1)), title: r.get(2), creator: h.and_then(|h| Some(authority::of(&map, &h)?.preferred.clone())).or(r.get(3)), year: r.get(4), class_no: r.get(5), unit_count: r.get(6), items: r.get(7), available: r.get::<_, Option<&str>>(8).is_some(), branch: r.get(8), kind_no: r.get(1), lang: r.get(10),
    }).collect();
    Ok((found, hits))
}

/// 書目的作者與主題。沒有 MARC 的簡編書目只有作者
fn headings(marc: Option<&[u8]>, creator: Option<String>) -> Vec<Heading> {
    match marc.and_then(|m| Marc::parse(m).ok()) {
        Some(m) => m.headings(),
        None => creator.into_iter().map(|text| Heading { kind: 1, subject: false, text, rest: String::new() }).collect(),
    }
}

/// 表單送出的空欄位（from=&to=）視為沒填
fn params(raw: Vec<(String, String)>) -> Params {
    let mut p = Params::default();
    for (k, v) in raw.into_iter().filter(|x| !x.1.trim().is_empty()) {
        match k.as_str() {
            "q" => p.q = v,
            "kind" => p.kind = v.parse().ok().filter(|k| (0..16).contains(k)),
            "lang" => p.lang = Some(v),
            "auth" => p.auth = v.parse().ok(),
            "from" => p.from = v.parse().ok(),
            "to" => p.to = v.parse().ok(),
            "sort" => p.sort = Some(v),
            "page" => p.page = v.parse().ok(),
            _ => {}
        }
    }
    p
}

async fn api_search(State(a): S, Query(raw): Query<Vec<(String, String)>>) -> Result<Response, Fail> {
    let (f, hits) = find(&a, &params(raw)).await?;
    Ok(Json(serde_json::json!({ "total": f.total, "approximate": f.approx, "kinds": f.kinds, "langs": f.langs, "decades": f.decades, "hits": hits })).into_response())
}

pub fn comma(n: i64) -> String {
    let s = n.to_string();
    s.as_bytes().rchunks(3).rev().map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(",")
}

/// 估計值只留三位有效數字，免得看起來像精確數字
pub fn round(n: u64) -> u64 {
    let p = 10u64.pow((n.max(1).ilog10() + 1).saturating_sub(3));
    (n + p / 2) / p * p
}

pub fn lang_name(l: &str) -> &str {
    match l {
        "chi" => "中文", "eng" => "英文", "jpn" => "日文", "kor" => "韓文", "fre" => "法文", "ger" => "德文", "spa" => "西班牙文",
        "rus" => "俄文", "ita" => "義大利文", "por" => "葡萄牙文", "lat" => "拉丁文", "ara" => "阿拉伯文", "dut" => "荷蘭文", "pol" => "波蘭文",
        "hin" => "印地文", "tha" => "泰文", "urd" => "烏爾都文", "tur" => "土耳其文", "ind" => "印尼文", "per" => "波斯文", "tam" => "坦米爾文", "heb" => "希伯來文",
        "ben" => "孟加拉文", "vie" => "越南文", "swe" => "瑞典文", "dan" => "丹麥文", "nor" => "挪威文", "fin" => "芬蘭文", "cze" => "捷克文", "hun" => "匈牙利文",
        "gre" => "希臘文", "ukr" => "烏克蘭文", "rum" => "羅馬尼亞文", "san" => "梵文", "tib" => "藏文", "may" => "馬來文", "bul" => "保加利亞文",
        "zxx" => "無語言內容", "und" => "未定", "mul" => "多種語言", _ => l,
    }
}

pub fn encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn link(p: &Params) -> String {
    let mut v = vec![];
    let mut add = |k: &str, x: Option<String>| v.extend(x.filter(|x| !x.is_empty()).map(|x| format!("{k}={}", encode(&x))));
    add("q", Some(p.q.clone()));
    add("kind", p.kind.map(|x| x.to_string()));
    add("lang", p.lang.clone());
    add("auth", p.auth.map(|x| x.to_string()));
    add("from", p.from.map(|x| x.to_string()));
    add("to", p.to.map(|x| x.to_string()));
    add("sort", p.sort.clone());
    add("page", p.page.filter(|n| *n > 1).map(|x| x.to_string()));
    format!("/?{}", v.join("&"))
}

pub fn page(title: &str, body: Markup) -> Markup {
    ui::public(title, body)
}

fn search_box(p: &Params) -> Markup {
    let hidden = |k: &str, v: Option<String>| html! { @if let Some(v) = v { input type="hidden" name=(k) value=(v); } };
    html! {
        form.search action="/" role="search" {
            label for="q" { "書名、作者、主題或 ISBN" }
            div.row {
                input #q type="search" name="q" value=(p.q) maxlength="200";
                button { "查詢" }
            }
            (hidden("kind", p.kind.map(|x| x.to_string()))) (hidden("lang", p.lang.clone())) (hidden("auth", p.auth.map(|x| x.to_string())))
            (hidden("from", p.from.map(|x| x.to_string()))) (hidden("to", p.to.map(|x| x.to_string()))) (hidden("sort", p.sort.clone()))
        }
    }
}

async fn home(State(a): S, Query(raw): Query<Vec<(String, String)>>) -> Result<Markup, Fail> {
    if raw.is_empty() {
        let c = a.pool.get().await?;
        let rows = c.query("SELECT kind, records, items, units FROM stat ORDER BY items + units DESC, records DESC", &[]).await?;
        let total: i64 = rows.iter().map(|r| r.get::<_, i64>(2) + r.get::<_, i64>(3)).sum();
        return Ok(page("首頁", html! {
            div.hero { h1 { "查詢館藏" } (search_box(&Params::default())) }
            @if !rows.is_empty() {
                section {
                    h2 { "全館 " (comma(total)) " 件館藏" }
                    table.kinds {
                        thead { tr { th { "類型" } th.n { "書目" } th.n { "館藏件數" } } }
                        tbody { @for r in &rows { @let k: i16 = r.get(0);
                            tr { td { a href=(format!("/?kind={k}")) { (ui::kind_icon(k)) (kind_name(k)) } } td.n { (comma(r.get(1))) } td.n { (comma(r.get::<_, i64>(2) + r.get::<_, i64>(3))) } }
                        } }
                    }
                }
            }
        }));
    }
    let p = params(raw);
    let (f, hits) = find(&a, &p).await?;
    let first = |q: Params| link(&Params { page: None, ..q });
    let n = p.page.unwrap_or(1).clamp(1, MAX_PAGE);
    let pages = (f.total as usize).div_ceil(PAGE).min(MAX_PAGE);
    // 權威剛被刪除時當作一般的空結果
    let auth = match p.auth {
        Some(id) => authority::load(&**a.pool.get().await?, id).await.ok(),
        None => None,
    };
    let n_of = |c: u64| comma(if f.approx { round(c) } else { c } as i64);
    let title = if let (Some(x), true) = (&auth, p.q.is_empty()) { x.preferred.clone() } else if p.q.is_empty() { "瀏覽館藏".to_string() } else { p.q.clone() };
    let mut chips: Vec<(String, String)> = vec![];
    if let Some(k) = p.kind { chips.push((kind_name(k).into(), first(Params { kind: None, ..p.clone() }))); }
    if p.auth.is_some() { chips.push((auth.as_ref().map_or("名稱".into(), |x| x.preferred.clone()), first(Params { auth: None, ..p.clone() }))); }
    if let Some(l) = &p.lang { chips.push((lang_name(l).into(), first(Params { lang: None, ..p.clone() }))); }
    if p.from.is_some() || p.to.is_some() {
        let y = |y: Option<i16>| y.map(|y| y.to_string()).unwrap_or_default();
        chips.push((format!("{}–{} 年", y(p.from), y(p.to)), first(Params { from: None, to: None, ..p.clone() })));
    }
    let facets = html! {
        @if p.kind.is_none() && f.kinds.len() > 1 { h2 { "類型" } ul { @for (k, c) in &f.kinds { li { a href=(first(Params { kind: Some(*k), ..p.clone() })) { (kind_name(*k)) } span { (n_of(*c)) } } } } }
        @if p.lang.is_none() && f.langs.len() > 1 { h2 { "語言" } ul { @for (l, c) in &f.langs { li { a href=(first(Params { lang: Some(l.clone()), ..p.clone() })) { (lang_name(l)) } span { (n_of(*c)) } } } } }
        @if p.from.is_none() && p.to.is_none() && f.decades.len() > 1 { h2 { "年代" } ul { @for (d, c) in &f.decades { li { a href=(first(Params { from: Some(*d), to: Some(d + 9), ..p.clone() })) { (d) "–" (d + 9) } span { (n_of(*c)) } } } } }
    }.into_string();
    let narrow = !hits.is_empty() && !facets.is_empty();
    let sort = |now: bool, s: Option<&str>, name: &str| html! { a href=(first(Params { sort: s.map(Into::into), ..p.clone() })) aria-current=[now.then_some("true")] { (name) } };
    Ok(page(&title, html! {
        (search_box(&p))
        div.cols {
            section.results {
                @if let Some(x) = &auth { p { "與「" (x.preferred) "」相關的館藏" @if !x.variants.is_empty() { "。又作：" (x.variants.iter().take(10).map(String::as_str).collect::<Vec<_>>().join("、")) } } }
                div.bar {
                    @if hits.is_empty() { h1 { @if p.q.is_empty() { "沒有符合的館藏" } @else { "找不到「" (p.q) "」" } } }
                    @else {
                        h1 { @if f.approx { "約 " (comma(round(f.total) as i64)) } @else { "共 " (comma(f.total as i64)) } " 筆書目" }
                        @if !p.q.is_empty() { div.sort { span.mut { "排序" } (sort(p.sort.is_none(), None, "相關度")) (sort(p.sort.is_some(), Some("new"), "年份")) } }
                    }
                }
                @if !chips.is_empty() { div.chips {
                    @for (name, to) in &chips { a href=(to) aria-label=(format!("取消篩選：{name}")) { (name) (ui::icon("x")) } }
                    @if chips.len() > 1 { a.clear href=(link(&Params { q: p.q.clone(), sort: p.sort.clone(), ..Default::default() })) { "清除全部條件" } }
                } }
                @if hits.is_empty() {
                    p { @if chips.is_empty() { "可以減少字詞，或換一種寫法再試。" } @else { "目前有篩選條件，取消後可能就查得到。也可以減少字詞再試。" } }
                    p { "其他找法：" a href=(format!("/eresources?q={}", encode(&p.q))) { "查電子資源" } "、" a href="/my/suggest" { "推薦圖書館購買" } }
                }
                @if narrow { a.jump href="#filters" { "依類型、語言、年代篩選" } }
                ol start=((n - 1) * PAGE + 1) {
                    @for h in &hits { li {
                        a.title href=(format!("/record/{}", h.id)) lang=[ui::lang(h.lang.as_deref(), &h.title)] dir="auto" { (h.title) }
                        p.meta { (ui::kind_tag(h.kind_no)) @if let Some(c) = &h.creator { " · " (c) } @if let Some(y) = h.year { " · " (y) } }
                        p.stock {
                            @if h.items > 0 {
                                @if let Some(b) = &h.branch { (ui::ok(format!("在架：{b}{}", if h.items > 1 { "等" } else { "" }))) } @else { (ui::plain("clock", "目前無在架館藏")) }
                                @if h.items >= 100 { "，共 100 件以上" } @else if h.items > 1 { "，共 " (h.items) " 件" }
                                @if let Some(c) = &h.class_no { " " span.call { (c) } }
                            }
                            @if h.unit_count > 0 { " 整批館藏 " (comma(h.unit_count)) " 件" }
                        }
                    } }
                }
                @if pages > 1 { nav.pages aria-label="分頁" {
                    @if n > 1 { a href=(link(&Params { page: Some(n - 1), ..p.clone() })) { "上一頁" } }
                    span { "第 " (n) " / " (pages) " 頁" }
                    @if n < pages { a href=(link(&Params { page: Some(n + 1), ..p.clone() })) { "下一頁" } }
                } }
                @if f.total as usize > MAX_PAGE * PAGE { p.meta { "只列出最前面的 " (comma((MAX_PAGE * PAGE) as i64)) " 筆。請加上關鍵字，或用類型、語言、年代縮小範圍。" } }
            }
            @if narrow { aside #filters aria-label="篩選條件" { (PreEscaped(facets)) } }
        }
    }))
}

#[derive(Deserialize)]
struct After {
    /// 從哪個編號之後開始列。用編號而不是頁數，期刊有上萬冊時翻頁一樣快
    #[serde(default)]
    item: i64,
    #[serde(default)]
    child: i64,
}

/// 原文欄位（880）優先；LC 的紀錄把漢字、阿拉伯文等原文放在那裡
fn original(m: &Marc, tags: &[&str], subs: &str) -> Option<String> {
    let linked = m.all(&["880"]).find(|f| f.get('6').is_some_and(|s| tags.iter().any(|t| s.starts_with(t))));
    let f = linked.or_else(|| m.all(tags).next())?;
    let s = f.subs.iter().filter(|s| subs.contains(s.0)).map(|s| s.1.trim()).collect::<Vec<_>>().join(" ");
    Some(crate::marc::trim(&s)).filter(|s| !s.is_empty())
}

async fn record(State(a): S, Path(id): Path<i64>, Query(after): Query<After>) -> Result<Markup, Fail> {
    let editor = ui::staff().is_some_and(|m| !m.must_change && !m.must_totp && m.has(auth::CATALOG));
    let c = a.pool.get().await?;
    let s = c.prepare_cached("SELECT r.kind, r.title, r.creator, r.year, r.lang, r.class_no, r.unit_count, r.marc, p.id, p.title FROM record r LEFT JOIN record p ON p.id = r.parent_id WHERE r.id = $1 AND NOT r.deleted").await?;
    let r = c.query_opt(&s, &[&id]).await?.ok_or(Fail(StatusCode::NOT_FOUND, "查無此書目".into()))?;
    let s = c.prepare_cached(
        "SELECT i.id, i.barcode, b.name, i.status, i.call_no, l.due_at AT TIME ZONE 'Asia/Taipei', EXISTS (SELECT 1 FROM hold h WHERE h.item_id = i.id), l.due_at < now() FROM item i JOIN branch b ON b.id = i.branch_id LEFT JOIN loan l ON l.item_id = i.id
         WHERE i.record_id = $1 AND i.id > $2 AND i.status <> 4 ORDER BY i.id LIMIT 51").await?;
    let items = c.query(&s, &[&id, &after.item]).await?;
    // 有幾種讀者類型借得走。沒有就不該讓人登入後才被拒絕
    let s = c.prepare_cached(
        "SELECT count(*), count(*) FILTER (WHERE EXISTS (SELECT 1 FROM item i JOIN loan_rule u ON u.kind = i.kind AND u.type_id = t.id WHERE i.record_id = $1 AND i.status IN (0, 2))), (SELECT count(*) FROM hold h WHERE h.record_id = $1 AND h.status = 0) FROM patron_type t").await?;
    let lend = c.query_one(&s, &[&id]).await?;
    let (types, lendable, waiting): (i64, i64, i64) = (lend.get(0), lend.get(1), lend.get(2));
    let s = c.prepare_cached("SELECT id, title, kind, lang FROM record WHERE parent_id = $1 AND id > $2 AND NOT deleted ORDER BY id LIMIT 51").await?;
    let kids = c.query(&s, &[&id, &after.child]).await?;
    let title: String = r.get(1);
    let heads = headings(r.get(7), r.get(2));
    let map = authority::resolve(&**c, heads.iter().map(|h| (h.kind, heading_key(&h.text))).collect()).await?;
    // 有權威的顯示首選名稱並列出全部相關館藏，沒有的用文字搜尋；同一對象的多種寫法只列一次
    let names = |subject: bool| {
        let mut v: Vec<(String, String, String)> = vec![];
        for h in heads.iter().filter(|h| h.subject == subject) {
            let x = match authority::of(&map, h) {
                Some(a) => (a.preferred.clone(), format!("/?auth={}", a.id), h.rest.clone()),
                None => (h.text.clone(), format!("/?q={}", encode(&h.text)), h.rest.clone()),
            };
            if !v.contains(&x) {
                v.push(x);
            }
        }
        v
    };
    let (who, about) = (names(false), names(true));
    drop(c);
    let status = acq::public_status(&a, id).await?;
    let (class, m): (Option<String>, _) = (r.get(5), r.get::<_, Option<&[u8]>>(7).and_then(|m| Marc::parse(m).ok()));
    let part = |tags: &[&str], subs: &str| m.as_ref().and_then(|m| original(m, tags, subs));
    let published = part(&["264", "260"], "abc");
    let ids: Vec<&str> = m.iter().flat_map(|m| m.all(&["020", "022"])).filter_map(|f| f.get('a')).take(5).collect();
    Ok(page(&title, html! {
        @if let Some(p) = r.get::<_, Option<i64>>(8) { p { "收錄於 " a href=(format!("/record/{p}")) { (r.get::<_, String>(9)) } } }
        h1 lang=[ui::lang(r.get(4), &title)] dir="auto" { (title) }
        @if editor { p { a href=(format!("/catalog/{id}")) { "編輯這筆書目" } } }
        dl {
            dt { "類型" } dd { (ui::kind_tag(r.get(0))) }
            @if !who.is_empty() { dt { "作者" } dd { @for (i, (t, to, _)) in who.iter().enumerate() { @if i > 0 { "；" } a href=(to) { (t) } } } }
            @if let Some(x) = part(&["250"], "ab") { dt { "版本" } dd { (x) } }
            @if let Some(x) = &published { dt { "出版" } dd { (x) } }
            @else if let Some(x) = r.get::<_, Option<i16>>(3) { dt { "年份" } dd { (x) } }
            @if let Some(x) = part(&["300"], "abc") { dt { "數量與尺寸" } dd { (x) } }
            @if let Some(x) = r.get::<_, Option<&str>>(4) { dt { "語言" } dd { (lang_name(x)) } }
            @if !ids.is_empty() { dt { "ISBN／ISSN" } dd { (ids.join("、")) } }
            @if let Some(x) = &class { dt { "分類號" } dd { span.call { (x) } } }
            @if !about.is_empty() { dt { "主題" } dd { @for (t, to, rest) in &about { div { a href=(to) { (t) } @if !rest.is_empty() { " — " (rest) } } } } }
            @if let Some(x) = part(&["520"], "ab") { dt { "內容說明" } dd { (x) } }
            @if r.get::<_, i64>(6) > 0 { dt { "整批館藏" } dd { (comma(r.get(6))) " 件（未逐件登錄）" } }
        }
        (status)
        @if let Some(m) = &m { (eres::full_text(&a, m).await?) }
        @if !items.is_empty() { section {
            h2 { "館藏" }
            @if lendable == 0 { p { (ui::plain("building-2", "不外借，請到館內閱覽。")) } } @else { p {
                a.button href=(format!("/my/hold?record={id}")) { "預約" }
                @if waiting > 0 { " 目前 " (waiting) " 人等候。" } @if lendable < types { " 只開放部分讀者類型外借，登入後可以確認。" }
            } }
            table.stack {
                thead { tr { th { "狀態" } th { "館別" } th { "索書號" } th { "條碼" } } }
                tbody { @for i in items.iter().take(50) { @let due: Option<chrono::NaiveDateTime> = i.get(5); tr {
                    td { @match (due, i.get::<_, i16>(3)) {
                        (Some(_), _) if i.get::<_, Option<bool>>(7) == Some(true) => { (ui::warn("借出，已逾期未還")) }
                        (Some(d), _) => { (ui::plain("clock", format!("借出，{} 到期", d.format("%Y-%m-%d")))) }
                        (_, 0) if i.get(6) => { (ui::plain("bookmark-check", "預約保留中")) }
                        (_, 0) => { (ui::ok("在架")) } (_, 1) => { (ui::plain("building-2", "限館內使用")) } (_, 2) => { (ui::plain("wrench", "修復中")) } _ => { (ui::plain("circle-question-mark", "遺失")) }
                    } }
                    td { (i.get::<_, String>(2)) }
                    td { @if let Some(x) = i.get::<_, Option<String>>(4).or(class.clone()) { span.call { (x) } } }
                    td data-l="條碼" { span.id.mut { (i.get::<_, String>(1)) } }
                } } }
            }
            @if items.len() > 50 { p { a href=(format!("?item={}", items[49].get::<_, i64>(0))) { "後 50 件" } } }
        } }
        @if !kids.is_empty() { section {
            h2 { "本全宗的資料" }
            ul.plainlist { @for k in kids.iter().take(50) { @let t: String = k.get(1); li { a href=(format!("/record/{}", k.get::<_, i64>(0))) lang=[ui::lang(k.get(3), &t)] dir="auto" { (t) } " " small { (kind_name(k.get(2))) } } } }
            @if kids.len() > 50 { p { a href=(format!("?child={}", kids[49].get::<_, i64>(0))) { "後 50 筆" } } }
        } }
        @if let Some(m) = m { details {
            summary { "MARC 原始欄位" }
            div.scroll { table { thead { tr { th { "欄位" } th { "指標" } th { "內容" } } } tbody { @for f in &m.fields { tr { th.id scope="row" { (f.tag) } td.id { (f.ind) } td {
                @for (c, v) in &f.subs { @if *c != '\0' { b { "‡" (c) " " } } (v) " " }
            } } } } } }
            p { a href=(format!("/api/record/{id}/marc")) { "下載 ISO 2709" } }
        } }
    }))
}

async fn raw_marc(State(a): S, Path(id): Path<i64>) -> Result<Response, Fail> {
    let r = a.pool.get().await?.query_opt("SELECT marc FROM record WHERE id = $1 AND NOT deleted", &[&id]).await?;
    let m = r.and_then(|r| r.get::<_, Option<Vec<u8>>>(0)).ok_or(Fail(StatusCode::NOT_FOUND, "此書目沒有 MARC 資料".into()))?;
    Ok(([(header::CONTENT_TYPE, "application/marc".to_string()), (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{id}.mrc\""))], m).into_response())
}

async fn desk(Extension(me): User) -> Markup {
    staff::page(&me, "借還書", html! {
        h1 { "借還書" }
        div.desk {
            form #f autocomplete="off" {
                fieldset.modes { legend.skip { "作業" }
                    label { input type="radio" name="act" value="checkout" checked; "借書" }
                    label { input type="radio" name="act" value="checkin"; "還書" }
                    label { input type="radio" name="act" value="renew"; "續借" }
                }
                div #cardrow { label for="card" { "先刷借書證" } input #card autocapitalize="none" autofocus; }
                div #who hidden { strong {} div {} button.ghost #change type="button" { "換下一位（Esc）" } }
                label for="barcode" { "館藏條碼" } input #barcode autocapitalize="none";
                p.narrow { button { "送出" } }
            }
            section {
                div #latest { p { "刷條碼後，結果會顯示在這裡。" } }
                p.skip #ok role="status" {} p.skip #bad role="alert" {}
                h2 { "本次紀錄" } ol #log aria-label="本次紀錄" {}
            }
        }
        div #icons { @for i in ["circle-check", "circle-x", "triangle-alert", "bookmark-check", "truck"] { span data-i=(i) { (ui::icon(i)) } } }
        script { (PreEscaped(include_str!("desk.js"))) }
    })
}
