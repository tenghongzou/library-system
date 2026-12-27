//! 共用外觀：標誌、圖示、導覽、狀態標示與確認頁。
use crate::{auth::{ACQ, ADMIN, AUDIT, CATALOG, CIRC, Me}, icons::ICONS, marc::kind_name, patron::Reader};
use axum::{http::header, response::{IntoResponse, Response}};
use maud::{DOCTYPE, Markup, PreEscaped, Render, html};
use std::{cell::RefCell, sync::Arc};

/// 這次請求的網址與登入者。版面要標示目前位置與身分，不必每個頁面都傳一次
#[derive(Default)]
pub struct Ctx {
    path: String,
    staff: Option<Arc<Me>>,
    reader: Option<Arc<Reader>>,
}
tokio::task_local! { static CTX: RefCell<Ctx>; }

pub async fn scope<F: Future>(path: &str, f: F) -> F::Output {
    CTX.scope(RefCell::new(Ctx { path: path.into(), ..Default::default() }), f).await
}
fn with<T: Default>(f: impl FnOnce(&mut Ctx) -> T) -> T {
    CTX.try_with(|c| f(&mut c.borrow_mut())).unwrap_or_default()
}
pub fn set_staff(m: Arc<Me>) {
    with(|c| c.staff = Some(m));
}
pub fn set_reader(r: Arc<Reader>) {
    with(|c| c.reader = Some(r));
}
pub fn staff() -> Option<Arc<Me>> {
    with(|c| c.staff.clone())
}

/// 圖示只是輔助，一定要和文字一起出現
pub fn icon(name: &str) -> Markup {
    let body = ICONS.iter().find(|i| i.0 == name).map_or("", |i| i.1);
    debug_assert!(!body.is_empty(), "沒有圖示 {name}");
    html! { svg.i viewBox="0 0 24 24" aria-hidden="true" { (PreEscaped(body)) } }
}
pub fn kind_icon(k: i16) -> Markup {
    icon(["file", "book", "newspaper", "map", "scroll", "music", "disc-3", "film", "image", "laptop", "archive"].get(k as usize).unwrap_or(&"file"))
}
pub fn kind_tag(k: i16) -> Markup {
    html! { span.st { (kind_icon(k)) (kind_name(k)) } }
}

/// 狀態一律是圖示加文字，不只靠顏色
fn tag(class: &str, i: &str, t: impl Render) -> Markup {
    html! { span class=(format!("st {class}")) { (icon(i)) span { (t) } } }
}
pub fn ok(t: impl Render) -> Markup {
    tag("yes", "circle-check", t)
}
pub fn warn(t: impl Render) -> Markup {
    tag("warn", "triangle-alert", t)
}
pub fn bad(t: impl Render) -> Markup {
    tag("no", "circle-x", t)
}
pub fn plain(i: &str, t: impl Render) -> Markup {
    tag("mut", i, t)
}

/// 送出後的結果訊息。游標直接落在訊息上，報讀軟體才一定會唸到
pub fn notice(msg: Option<Result<&str, &str>>) -> Markup {
    html! { @match msg {
        Some(Ok(m)) => p.note.yes #msg role="status" tabindex="-1" autofocus { (icon("circle-check")) span { (m) } },
        Some(Err(m)) => p.note.no #msg role="alert" tabindex="-1" autofocus { (icon("circle-x")) span { (m) } },
        None => {}
    } }
}

/// 不能復原的操作先給人看清楚再送出
pub fn confirm(title: &str, back: &str, facts: &[(&str, Markup)], effect: &str, form: Markup) -> Markup {
    html! {
        h1 { (title) }
        dl { @for (k, v) in facts { dt { (k) } dd { (v) } } }
        p.note.warn { (icon("triangle-alert")) span { (effect) } }
        (form)
        p { a href=(back) { "不要，回上一頁" } }
    }
}

struct Group {
    name: &'static str,
    icon: &'static str,
    /// 名稱、網址、需要的權限
    items: &'static [(&'static str, &'static str, &'static str)],
}
const GROUPS: [Group; 4] = [
    Group { name: "流通", icon: "arrow-left-right", items: &[("借還書", "/desk", CIRC), ("讀者", "/patrons", CIRC), ("預約架", "/holds", CIRC)] },
    Group { name: "編目", icon: "library", items: &[("書目", "/catalog", CATALOG), ("權威控制", "/authority", CATALOG), ("從外館抓書目", "/catalog/external", CATALOG)] },
    Group { name: "採訪", icon: "shopping-cart", items: &[("待辦", "/acq", ACQ), ("訂單", "/orders", ACQ), ("薦購", "/suggestions", ACQ), ("預算", "/funds", ACQ), ("廠商", "/vendors", ACQ), ("期刊訂閱", "/serials", ACQ), ("期刊點收", "/arrivals", ACQ), ("電子資源", "/eres", ACQ)] },
    Group { name: "管理", icon: "settings", items: &[("館員帳號", "/staff", ADMIN), ("借閱規則", "/rules", ADMIN), ("休館日曆", "/calendar", ADMIN), ("自助借還機", "/terminals", ADMIN), ("外館連線", "/targets", ADMIN), ("備份", "/backup", ADMIN), ("稽核紀錄", "/audit", AUDIT)] },
];

/// 目前網址屬於哪一組的哪一項；詳細頁算在它的清單底下
fn locate(path: &str) -> Option<(usize, &'static str)> {
    let path = if path.starts_with("/items/") { "/catalog" } else if path.starts_with("/issues/") { "/serials" } else { path };
    let hit = |p: &str| path.strip_prefix(p).is_some_and(|r| r.is_empty() || r.starts_with('/'));
    GROUPS.iter().enumerate().flat_map(|(g, x)| x.items.iter().map(move |i| (g, i.1))).filter(|x| hit(x.1)).max_by_key(|x| x.1.len())
}

const MARK: &str = include_str!("../assets/brand/favicon.svg");

struct Shell<'a> {
    class: &'a str,
    brand: &'a str,
    home: &'a str,
    nav: Markup,
    account: Markup,
    sub: Option<(&'a str, Markup)>,
    footer: Markup,
}

fn shell(title: &str, s: Shell<'_>, body: Markup) -> Markup {
    let nav = s.nav.into_string();
    html! {
        (DOCTYPE)
        html lang="zh-Hant-TW" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " · " (s.brand) }
                link rel="icon" href="/favicon.ico" sizes="48x48";
                link rel="icon" href="/favicon.svg" type="image/svg+xml" sizes="any";
                link rel="apple-touch-icon" href="/apple-touch-icon.png";
                style { (PreEscaped(include_str!("style.css"))) }
            }
            body class=(s.class) {
                a.skip href="#main" { "跳至主要內容" }
                header {
                    div.wrap.top {
                        a.brand href=(s.home) { (PreEscaped(MARK.replace("<svg ", "<svg aria-hidden=\"true\" "))) (s.brand) }
                        @if !nav.is_empty() { nav.main aria-label="主選單" { (PreEscaped(nav)) } }
                        div.account { (s.account) }
                    }
                    @if let Some((name, items)) = &s.sub { nav.second aria-label=(format!("{name}功能")) { div.wrap { (items) } } }
                }
                main.wrap #main tabindex="-1" { (body) }
                footer { div.wrap { (s.footer) } }
            }
        }
    }
}

fn link(path: &str, to: &str, body: impl Render) -> Markup {
    html! { a href=(to) aria-current=[(path == to).then_some("page")] { (body) } }
}

/// 公開頁。已登入的讀者與館員看得到自己的身分
pub fn public(title: &str, body: Markup) -> Markup {
    let (path, staff, reader) = with(|c| (c.path.clone(), c.staff.clone(), c.reader.clone()));
    let locked = reader.as_ref().is_some_and(|r| r.must_change);
    shell(title, Shell {
        class: "public", brand: "館藏查詢", home: "/", sub: None,
        nav: html! { @if !locked {
            (link(&path, "/", "查詢館藏")) (link(&path, "/eresources", "電子資源")) (link(&path, "/my", "我的借閱"))
            @if reader.is_some() { (link(&path, "/my/suggest", "推薦購書")) }
        } },
        account: html! {
            @if let Some(m) = &staff { a href="/login" { (icon("arrow-left-right")) "回館員介面（" (m.name) "）" } }
            @if let Some(r) = &reader { a href="/my/account" aria-current=[(path == "/my/account").then_some("page")] { (icon("user")) (r.name) } form method="post" action="/my/logout" { button.plain { "登出" } } }
        },
        footer: html! { @if staff.is_none() { a href="/login" { "館員登入" } } },
    }, body)
}

/// 館員頁：第一層是工作類別，第二層是該類別的功能，只列出有權限的
pub fn staff_page(me: &Me, title: &str, body: Markup) -> Markup {
    let path = with(|c| c.path.clone());
    let here = locate(&path);
    let can = |g: &'static Group| g.items.iter().filter(|i| me.has(i.2)).collect::<Vec<_>>();
    let open = !me.must_change && !me.must_totp;
    let shown: Vec<_> = GROUPS.iter().enumerate().map(|(n, g)| (n, g, can(g))).filter(|x| open && !x.2.is_empty()).collect();
    let current = shown.iter().find(|x| here.is_some_and(|h| h.0 == x.0)).or(shown.first().filter(|_| shown.len() == 1));
    shell(title, Shell {
        class: "staff", brand: "館員介面", home: if open { "/login" } else { "/account" },
        nav: html! { @if shown.len() > 1 { @for (n, g, items) in &shown {
            a href=(items[0].1) aria-current=[here.is_some_and(|h| h.0 == *n).then_some("true")] { (icon(g.icon)) (g.name) }
        } } },
        account: html! {
            a href="/account" aria-current=[path.starts_with("/account").then_some("page")] { (icon("user")) (me.branch) "・" (me.name) }
            a href="/" { "公開目錄" }
            form method="post" action="/logout" { button.plain { "登出" } }
        },
        sub: current.map(|(_, g, items)| (g.name, html! { @for (name, to, _) in items {
            a href=(to) aria-current=[here.filter(|h| h.1 == *to).map(|_| if path == *to { "page" } else { "true" })] { (name) }
        } })),
        footer: html! {},
    }, body)
}

/// 錯誤頁沿用原本所在的介面，使用者才知道自己還在登入中
pub fn problem(message: &str) -> Markup {
    let (path, me) = with(|c| (c.path.clone(), c.staff.clone()));
    let title = "發生問題";
    match me {
        Some(m) if locate(&path).is_some() => staff_page(&m, title, html! { h1 { (message) } p { a href="/login" { "回館員介面首頁" } } }),
        _ => public(title, html! {
            h1 { (message) }
            form.search action="/" role="search" { label for="q" { "書名、作者、主題或 ISBN" } div.row { input #q type="search" name="q" maxlength="200"; button { "查詢" } } }
            p { a href="/" { "回首頁" } }
        }),
    }
}

/// 網站圖示
pub async fn asset(axum::extract::OriginalUri(u): axum::extract::OriginalUri) -> Response {
    let (kind, body): (&str, &'static [u8]) = match u.path() {
        "/favicon.svg" => ("image/svg+xml", MARK.as_bytes()),
        "/apple-touch-icon.png" => ("image/png", include_bytes!("../assets/brand/apple-touch-icon.png")),
        _ => ("image/x-icon", include_bytes!("../assets/brand/favicon.ico")),
    };
    ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "public, max-age=604800")], body).into_response()
}

/// 題名：標上語言，並隔開文字方向，阿拉伯文旁邊的標點才不會跑位
pub fn title(code: Option<&str>, text: &str) -> Markup {
    html! { bdi lang=[lang(code, text)] { (text) } }
}

/// 題名的語言標記，讓報讀軟體用對的語音。與實際文字對不上時不標，免得更糟
pub fn lang(code: Option<&str>, text: &str) -> Option<String> {
    let (tag, latin) = match code? {
        "eng" => ("en", true), "fre" => ("fr", true), "ger" => ("de", true), "spa" => ("es", true), "ita" => ("it", true), "por" => ("pt", true), "dut" => ("nl", true), "pol" => ("pl", true),
        "lat" => ("la", true), "tur" => ("tr", true), "ind" => ("id", true), "may" => ("ms", true), "vie" => ("vi", true), "swe" => ("sv", true), "dan" => ("da", true), "nor" => ("no", true), "fin" => ("fi", true), "cze" => ("cs", true), "hun" => ("hu", true), "rum" => ("ro", true),
        "chi" => ("zh", false), "jpn" => ("ja", false), "kor" => ("ko", false), "rus" => ("ru", false), "ara" => ("ar", false), "hin" => ("hi", false), "tha" => ("th", false), "urd" => ("ur", false), "per" => ("fa", false), "tam" => ("ta", false),
        "heb" => ("he", false), "ben" => ("bn", false), "gre" => ("el", false), "ukr" => ("uk", false), "san" => ("sa", false), "tib" => ("bo", false), "bul" => ("bg", false),
        _ => return None,
    };
    let letters: Vec<char> = text.chars().filter(|c| c.is_alphabetic()).collect();
    let roman = letters.iter().filter(|c| (**c as u32) < 0x250 || (0x1E00..0x1F00).contains(&(**c as u32))).count() * 2 > letters.len();
    match (latin, roman) {
        (true, true) => Some(tag.into()),
        (false, true) => Some(format!("{tag}-Latn")),
        // 中文題名用整頁的語言即可
        (false, false) => Some(tag.into()).filter(|t| t != "zh"),
        (true, false) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 詳細頁歸在正確的導覽項目() {
        for (p, want) in [("/orders/12", "/orders"), ("/catalog/external", "/catalog/external"), ("/catalog/7", "/catalog"), ("/items/3", "/catalog"), ("/staff/1", "/staff"), ("/eres/new", "/eres")] {
            assert_eq!(locate(p).unwrap().1, want, "{p}");
        }
        assert!(locate("/eresources").is_none() && locate("/").is_none());
    }

    #[test]
    fn 題名語言與文字不符時不標() {
        assert_eq!(lang(Some("eng"), "Imaginary history").as_deref(), Some("en"));
        assert_eq!(lang(Some("jpn"), "Katei seikotsuhō").as_deref(), Some("ja-Latn"));
        assert_eq!(lang(Some("jpn"), "家庭整骨法").as_deref(), Some("ja"));
        assert_eq!(lang(Some("chi"), "紅樓夢"), None);
        assert_eq!(lang(Some("eng"), "臺灣史"), None);
        assert_eq!(lang(Some("mul"), "x"), None);
    }
}
