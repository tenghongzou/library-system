//! 電子資源：授權、連線與期刊清單（KBART）。
use crate::{auth::{self, By}, circ::{CircError::{Denied, Invalid, NotFound}, Res}, marc::normalize_id, text::heading_key};
use chrono::NaiveDate;
use deadpool_postgres::Pool;
use tokio_postgres::{binary_copy::BinaryCopyInWriter, types::Type};

/// 目前有效且公開的授權
pub const LIVE: &str = "e.public AND (e.starts_on IS NULL OR e.starts_on <= (now() AT TIME ZONE 'Asia/Taipei')::date) AND (e.ends_on IS NULL OR e.ends_on >= (now() AT TIME ZONE 'Asia/Taipei')::date)";

/// 只接受一般網址。其他協定（javascript: 等）可能在讀者瀏覽器執行程式
pub fn web_url(s: &str) -> bool {
    let s = s.trim();
    let rest = s.strip_prefix("https://").or(s.strip_prefix("http://"));
    rest.is_some_and(|r| !r.is_empty() && !r.starts_with('/')) && s.len() <= 2000 && !s.contains(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '"' | '<' | '>'))
}

/// 轉址用：網址中的非 ASCII 字元要先編碼
pub fn location(proxy: &str, url: &str) -> String {
    format!("{proxy}{url}").bytes().map(|b| if b.is_ascii_graphic() { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

#[derive(Debug, Clone, Default)]
pub struct Resource {
    pub name: String,
    pub url: String,
    pub proxy: String,
    pub vendor: Option<i32>,
    pub starts: Option<NaiveDate>,
    pub ends: Option<NaiveDate>,
    pub login: bool,
    pub public: bool,
    pub max_users: Option<i32>,
    pub about: String,
    pub terms: String,
}

pub async fn save(pool: &Pool, by: &By, id: Option<i32>, e: &Resource) -> Res<i32> {
    let (name, url, proxy) = (e.name.trim(), e.url.trim(), e.proxy.trim());
    if name.is_empty() || name.chars().count() > 200 || e.about.chars().count() > 2000 || e.terms.chars().count() > 5000 {
        return Err(Denied("請填寫名稱（200 字以內）"));
    }
    if !web_url(url) || !(proxy.is_empty() || web_url(proxy)) {
        return Err(Denied("網址要以 https:// 或 http:// 開頭"));
    }
    if e.starts.zip(e.ends).is_some_and(|(a, b)| b < a) {
        return Err(Denied("到期日不能早於開始日"));
    }
    if e.max_users.is_some_and(|n| n < 1) {
        return Err(Denied("同時使用人數要大於 0"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    if tx.query_opt("SELECT 1 FROM eresource WHERE name = $1 AND id IS DISTINCT FROM $2", &[&name, &id]).await?.is_some() {
        return Err(Denied("已有同名的電子資源"));
    }
    let id: i32 = match id {
        None => tx.query_one("INSERT INTO eresource (name, url, proxy, vendor_id, starts_on, ends_on, login, public, max_users, about, terms) VALUES ($1, $2, $3, (SELECT id FROM vendor WHERE id = $4), $5, $6, $7, $8, $9, $10, $11) RETURNING id",
            &[&name, &url, &proxy, &e.vendor, &e.starts, &e.ends, &e.login, &e.public, &e.max_users, &e.about.trim(), &e.terms.trim()]).await?.get(0),
        Some(id) => tx.query_opt("UPDATE eresource SET name = $2, url = $3, proxy = $4, vendor_id = (SELECT id FROM vendor WHERE id = $5), starts_on = $6, ends_on = $7, login = $8, public = $9, max_users = $10, about = $11, terms = $12 WHERE id = $1 RETURNING id",
            &[&id, &name, &url, &proxy, &e.vendor, &e.starts, &e.ends, &e.login, &e.public, &e.max_users, &e.about.trim(), &e.terms.trim()]).await?.ok_or(NotFound("查無此電子資源"))?.get(0),
    };
    auth::log(&tx, by, "eres_save", name, &format!("到期日 {}", e.ends.map_or("未定".into(), |d| d.to_string()))).await?;
    tx.commit().await?;
    Ok(id)
}

#[derive(Debug, PartialEq)]
pub struct Holding {
    pub title: String,
    pub issn: Option<String>,
    pub eissn: Option<String>,
    pub coverage: String,
    pub url: String,
}

/// 解析 KBART（NISO RP-9）：UTF-8、以 Tab 分隔，第一行是欄位名稱。回傳（清單, 略過幾行）
pub fn parse_kbart(data: &[u8]) -> Res<(Vec<Holding>, usize)> {
    let text = std::str::from_utf8(data).map_err(|_| Denied("檔案不是 UTF-8 編碼，請另存成 UTF-8 的 Tab 分隔文字檔"))?;
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    let clean = |s: &str| { let s = s.trim(); s.strip_prefix('"').and_then(|x| x.strip_suffix('"')).map_or(s.to_string(), |x| x.replace("\"\"", "\"")) };
    let head: Vec<String> = lines.next().unwrap_or_default().split('\t').map(|h| clean(h).to_ascii_lowercase()).collect();
    let col = |n: &str| head.iter().position(|h| h == n);
    let (Some(title), Some(url)) = (col("publication_title"), col("title_url")) else {
        return Err(Denied("不是 KBART 格式：第一行要有 publication_title 和 title_url 欄位，並以 Tab 分隔"));
    };
    let cols = ["print_identifier", "online_identifier", "date_first_issue_online", "date_last_issue_online", "embargo_info", "coverage_depth"].map(col);
    let (mut v, mut skipped) = (vec![], 0);
    for l in lines.filter(|l| !l.trim().is_empty()) {
        let f: Vec<String> = l.split('\t').map(clean).collect();
        let get = |i: Option<usize>| i.and_then(|i| f.get(i)).map_or("", String::as_str);
        let (t, u) = (get(Some(title)), get(Some(url)));
        if t.is_empty() || !web_url(u) || heading_key(t).is_empty() {
            skipped += 1;
            continue;
        }
        let id = |i: Option<usize>| Some(normalize_id(get(i))).filter(|s| matches!(s.len(), 8 | 10 | 13));
        let (from, to) = (get(cols[2]), get(cols[3]));
        let mut coverage = match (from, to) { ("", "") => String::new(), (a, "") => format!("{a} 至今"), ("", b) => format!("至 {b}"), (a, b) => format!("{a} 至 {b}") };
        // P1Y＝最近一年還不能看；R1Y＝只能看最近一年
        if !get(cols[4]).is_empty() { coverage += &format!("（{}）", embargo(get(cols[4]))) }
        if get(cols[5]).eq_ignore_ascii_case("abstracts") { coverage += "（僅摘要）" }
        v.push(Holding { title: t.chars().take(500).collect(), issn: id(cols[0]), eissn: id(cols[1]), coverage, url: u.into() });
    }
    if v.is_empty() { Err(Denied("檔案裡沒有可用的資料")) } else { Ok((v, skipped)) }
}

fn embargo(s: &str) -> String {
    let one = |p: &str| {
        let (kind, n, unit) = (p.get(..1)?, p.get(1..p.len().checked_sub(1)?)?.parse::<u32>().ok()?, p.get(p.len() - 1..)?);
        let unit = match unit { "Y" => "年", "M" => "個月", "D" => "天", _ => return None };
        match kind { "P" => Some(format!("最近 {n} {unit}尚未開放")), "R" => Some(format!("只提供最近 {n} {unit}")), _ => None }
    };
    s.split(';').map(|p| one(p.trim()).unwrap_or_else(|| p.trim().to_string())).collect::<Vec<_>>().join("、")
}

/// 以新清單整批取代，回傳（筆數, 略過）
pub async fn load_kbart(pool: &Pool, by: &By, id: i32, data: Vec<u8>) -> Res<(usize, usize)> {
    let (list, skipped) = tokio::task::spawn_blocking(move || parse_kbart(&data)).await.map_err(|e| Invalid(e.to_string()))??;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let name: String = tx.query_opt("SELECT name FROM eresource WHERE id = $1 FOR UPDATE", &[&id]).await?.ok_or(NotFound("查無此電子資源"))?.get(0);
    tx.execute("DELETE FROM eholding WHERE resource_id = $1", &[&id]).await?;
    let w = BinaryCopyInWriter::new(tx.copy_in("COPY eholding (resource_id, title, key, issn, eissn, coverage, url) FROM STDIN BINARY").await?, &[Type::INT4, Type::TEXT, Type::TEXT, Type::TEXT, Type::TEXT, Type::TEXT, Type::TEXT]);
    let mut w = std::pin::pin!(w);
    for h in &list {
        w.as_mut().write(&[&id, &h.title, &heading_key(&h.title), &h.issn, &h.eissn, &h.coverage, &h.url]).await?;
    }
    w.finish().await?;
    auth::log(&tx, by, "eres_list", &name, &format!("{} 筆，略過 {skipped} 筆", list.len())).await?;
    tx.commit().await?;
    Ok((list.len(), skipped))
}

/// 記一次連線。只累計次數，不記是誰
pub async fn count(pool: &Pool, id: i32) -> Res<()> {
    pool.get().await?.execute("INSERT INTO eusage VALUES ($1, date_trunc('month', now() AT TIME ZONE 'Asia/Taipei')::date, 1) ON CONFLICT (resource_id, month) DO UPDATE SET n = eusage.n + 1", &[&id]).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 解析期刊清單() {
        let k = "\u{feff}publication_title\tprint_identifier\tonline_identifier\tdate_first_issue_online\tdate_last_issue_online\ttitle_url\tembargo_info\tcoverage_depth\r\n\
                 \"Nature \"\"weekly\"\"\"\t0028-0836\t1476-4687\t1869-11-04\t\thttps://x.test/nature\tP1Y\tfulltext\r\n\
                 臺灣文獻\t\t\t1990\t2005\thttps://x.test/tw\t\tabstracts\r\n\
                 壞網址\t\t\t\t\tjavascript:alert(1)\t\t\r\n\r\n";
        let (v, skipped) = parse_kbart(k.as_bytes()).unwrap();
        assert_eq!((v.len(), skipped), (2, 1));
        assert_eq!(v[0], Holding { title: "Nature \"weekly\"".into(), issn: Some("00280836".into()), eissn: Some("14764687".into()), coverage: "1869-11-04 至今（最近 1 年尚未開放）".into(), url: "https://x.test/nature".into() });
        assert_eq!(v[1].coverage, "1990 至 2005（僅摘要）");
        for bad in ["", "a,b,c\n1,2,3", "publication_title\ttitle_url\n"] { assert!(parse_kbart(bad.as_bytes()).is_err()); }
        assert!(parse_kbart(b"publication_title\ttitle_url\n\xA4\xA4\thttps://x.test\n").is_err(), "Big5 要拒絕，不存進亂碼");
        assert_eq!(embargo("R2Y;P6M"), "只提供最近 2 年、最近 6 個月尚未開放");
        for s in ["", "P", "書", "PxY"] { embargo(s); }
    }

    #[test]
    fn 只接受一般網址() {
        for ok in ["https://a.test/x?y=1", "http://a.test", "https://臺灣.test/書"] { assert!(web_url(ok), "{ok}"); }
        for bad in ["javascript:alert(1)", "//a.test", "https://", "https:///x", "data:text/html,x", "https://a.test/\r\nSet-Cookie: x", "https://a.test/\"onclick", ""] { assert!(!web_url(bad), "{bad}"); }
        assert_eq!(location("https://proxy.test/login?url=", "https://a.test/書"), "https://proxy.test/login?url=https://a.test/%E6%9B%B8");
    }
}
