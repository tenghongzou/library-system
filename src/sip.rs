//! SIP2：自助借還機。每行一個訊息，前兩碼是訊息代碼，接著固定長度欄位，再接「兩碼代號＋內容＋|」。
//! 協定本身沒有加密，只能走內部網路或加密通道。
use crate::{auth::{self, By}, circ::{self, CircError}, hold::{self, Next}, marc::taipei_now, patron};
use anyhow::Result;
use argon2::{Argon2, PasswordVerifier, password_hash::phc::PasswordHash};
use deadpool_postgres::Pool;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader}, net::{TcpListener, TcpStream}, sync::Semaphore};

const LIBRARY: &str = "LIBRARY";
/// 98 回應裡的支援清單，順序由標準規定：讀者狀態、借、還、停卡、機器狀態、重送、登入、讀者資訊、結束、繳費、館藏資訊、館藏狀態更新、啟用讀者、預約、續借、全部續借
const SUPPORTED: &str = "YYYNYYYYYYYNNYYY";

struct Terminal {
    id: i16,
    by: By,
}

/// 解析後的請求：固定欄位與可變欄位
struct Msg<'a> {
    code: &'a str,
    fixed: &'a str,
    vars: Vec<(&'a str, &'a str)>,
}
impl<'a> Msg<'a> {
    fn parse(s: &'a str) -> Option<Msg<'a>> {
        let code = s.get(..2)?;
        let n = match code { "93" => 2, "99" => 8, "23" => 21, "63" => 31, "11" => 38, "09" => 37, "17" | "35" | "65" => 18, "29" => 38, "37" => 25, "15" => 19, _ => 0 };
        let (fixed, rest) = (s.get(2..2 + n)?, s.get(2 + n..)?);
        Some(Msg { code, fixed, vars: rest.split('|').filter_map(|f| Some((f.get(..2)?, f.get(2..)?))).collect() })
    }
    fn get(&self, k: &str) -> &'a str {
        self.vars.iter().find(|v| v.0 == k).map_or("", |v| v.1.trim())
    }
}

fn now() -> String {
    taipei_now().format("%Y%m%d    %H%M%S").to_string()
}

/// 回應的可變欄位。內容中的分隔符號換成空白，書名含「|」時才不會讓機器誤讀
#[derive(Default)]
struct Out(String);
impl Out {
    fn add(mut self, k: &str, v: impl AsRef<str>) -> Out {
        self.0 += k;
        self.0.extend(v.as_ref().chars().map(|c| if c == '|' || c.is_control() { ' ' } else { c }));
        self.0.push('|');
        self
    }
    fn msg(self, v: impl AsRef<str>) -> Out {
        if v.as_ref().is_empty() { self } else { self.add("AF", v) }
    }
}

fn checksum(s: &[u8]) -> String {
    let sum: u32 = s.iter().map(|b| *b as u32).sum();
    format!("{:04X}", (sum as u16).wrapping_neg())
}

/// 尾端有錯誤檢查時驗證並拆開，回傳（內容, 序號）
fn verify(line: &str) -> Result<(&str, Option<char>), ()> {
    let Some(at) = line.rfind("AZ").filter(|a| line.len() == a + 6 && *a >= 3 && line.get(a - 3..a - 1) == Some("AY")) else { return Ok((line, None)) };
    if !checksum(&line.as_bytes()[..at + 2]).eq_ignore_ascii_case(&line[at + 2..]) {
        return Err(());
    }
    Ok((&line[..at - 3], line[at - 1..at].chars().next()))
}

fn seal(body: String, seq: Option<char>) -> String {
    let mut s = body;
    if let Some(n) = seq {
        s += &format!("AY{n}AZ");
        s += &checksum(s.as_bytes());
    }
    s + "\r"
}

fn why(e: CircError) -> String {
    match e {
        CircError::Denied(m) | CircError::NotFound(m) => m.into(),
        CircError::Invalid(m) => m,
        CircError::Internal(m) => {
            tracing::error!("SIP2 處理失敗：{m}");
            "系統發生錯誤，請洽櫃檯".into()
        }
    }
}

/// 機器有送讀者密碼時一定要正確；沒送時以借書證為憑
async fn pin(pool: &Pool, m: &Msg<'_>) -> Result<(), CircError> {
    let pw = m.get("AD");
    if pw.is_empty() || patron::check_pin(pool, m.get("AA"), pw.into()).await? { Ok(()) } else { Err(CircError::Denied("讀者密碼錯誤")) }
}

async fn title(pool: &Pool, barcode: &str) -> String {
    let f = async { anyhow::Ok(pool.get().await?.query_opt("SELECT r.title FROM item i JOIN record r ON r.id = i.record_id WHERE i.barcode = $1", &[&barcode]).await?.map(|r| r.get(0))) };
    f.await.ok().flatten().unwrap_or_default()
}

struct Info {
    id: i64,
    name: String,
    email: String,
    valid: bool,
    blocked: bool,
    max_loans: i32,
    max_holds: i32,
    owed: i64,
    debt_limit: i32,
    loans: Vec<(String, bool)>,
    ready: Vec<String>,
    waiting: i64,
}

async fn info(pool: &Pool, by: &By, card: &str) -> Result<Info, CircError> {
    let c = pool.get().await?;
    let r = c.query_opt("SELECT p.id, p.name, coalesce(p.email, ''), p.blocked, p.expires >= (now() AT TIME ZONE 'Asia/Taipei')::date, t.max_loans, t.max_holds, t.debt_limit, (SELECT count(*) FROM hold h WHERE h.patron_id = p.id AND h.status < 2) FROM patron p JOIN patron_type t ON t.id = p.type_id WHERE p.card_no = $1", &[&card]).await?.ok_or(CircError::NotFound("查無此借書證"))?;
    let id = r.get(0);
    auth::log(&c, by, "patron_view", card, "").await?;
    let loans = c.query("SELECT i.barcode, l.due_at < now() FROM loan l JOIN item i ON i.id = l.item_id WHERE l.patron_id = $1 ORDER BY l.due_at", &[&id]).await?;
    let ready = c.query("SELECT i.barcode FROM hold h JOIN item i ON i.id = h.item_id WHERE h.patron_id = $1 AND h.status = 2 ORDER BY h.id", &[&id]).await?;
    let blocked: bool = r.get(3);
    Ok(Info { id, name: r.get(1), email: r.get(2), valid: !blocked && r.get::<_, bool>(4), blocked, max_loans: r.get(5), max_holds: r.get(6), debt_limit: r.get(7), waiting: r.get(8), owed: patron::owed(&c, id).await?,
        loans: loans.iter().map(|l| (l.get(0), l.get(1))).collect(), ready: ready.iter().map(|l| l.get(0)).collect() })
}

/// 14 碼讀者狀態，Y 表示有這項限制
fn status(i: Option<&Info>) -> String {
    let Some(i) = i else { return "YYYY          ".into() };
    let (late, debt) = (i.loans.iter().any(|l| l.1), i.owed >= i.debt_limit as i64);
    let y = |b: bool| if b { 'Y' } else { ' ' };
    // 停借、停續借、停催還、停預約、證件遺失、借太多、逾期太多、續借太多、索賠太多、遺失太多、罰款過多、費用過多、催還逾期、帳單過多
    [!i.valid || late || debt, !i.valid, false, !i.valid, false, i.loans.len() as i32 >= i.max_loans, late, false, false, false, debt, false, false, false].map(y).iter().collect()
}

async fn handle(pool: &Pool, t: &Terminal, m: &Msg<'_>) -> Option<String> {
    let (card, code) = (m.get("AA"), m.get("AB"));
    let inst = if m.get("AO").is_empty() { LIBRARY } else { m.get("AO") };
    let out = || Out::default().add("AO", inst);
    let lang = "000";
    Some(match m.code {
        "23" | "63" => {
            let i = info(pool, &t.by, card).await;
            // 沒送密碼就不回報密碼正確與否
            let pw = if m.get("AD").is_empty() { None } else { Some(pin(pool, m).await.is_ok()) };
            // 密碼不對時不透露借閱內容
            let (i, msg) = match i { Ok(i) if pw != Some(false) => (Some(i), String::new()), Ok(_) => (None, "讀者密碼錯誤".into()), Err(e) => (None, why(e)) };
            let tail = |mut o: Out| {
                o = o.add("AA", card).add("AE", i.as_ref().map_or("", |i| &i.name)).add("BL", if i.as_ref().is_some_and(|i| i.valid) { "Y" } else { "N" });
                if let Some(ok) = pw { o = o.add("CQ", if ok { "Y" } else { "N" }) }
                if let Some(i) = &i { o = o.add("BH", "TWD").add("BV", i.owed.to_string()) }
                o
            };
            let note = |i: &Info| if i.blocked { "借書證已停權" } else if !i.valid { "借書證已過期" } else { "" };
            let msg = if let Some(i) = &i { note(i).to_string() } else { msg };
            if m.code == "23" {
                format!("24{}{lang}{}{}", status(i.as_ref()), now(), tail(out()).msg(msg).0)
            } else {
                let n = |f: &dyn Fn(&Info) -> usize| format!("{:04}", i.as_ref().map_or(0, f).min(9999));
                let late = |i: &Info| i.loans.iter().filter(|l| l.1).count();
                let mut o = tail(out());
                if let Some(i) = &i {
                    o = o.add("BZ", format!("{:04}", i.max_holds)).add("CB", format!("{:04}", i.max_loans)).add("CC", i.debt_limit.to_string());
                    if !i.email.is_empty() { o = o.add("BE", &i.email) }
                    // 只列出機器要求的那一類明細，BP、BQ 是起訖筆數
                    let from = m.get("BP").parse::<usize>().unwrap_or(1).max(1) - 1;
                    let to = m.get("BQ").parse::<usize>().unwrap_or(usize::MAX);
                    let list: Vec<(&str, &String)> = match m.fixed.get(21..).and_then(|s| s.find('Y')) {
                        Some(0) => i.ready.iter().map(|b| ("AS", b)).collect(),
                        Some(1) => i.loans.iter().filter(|l| l.1).map(|l| ("AT", &l.0)).collect(),
                        Some(2) => i.loans.iter().map(|l| ("AU", &l.0)).collect(),
                        _ => vec![],
                    };
                    for (k, v) in list.into_iter().take(to).skip(from) { o = o.add(k, v) }
                }
                format!("64{}{lang}{}{}{}{}{}0000{}{}", status(i.as_ref()), now(), n(&|i| i.ready.len()), n(&late), n(&|i| i.loans.len()), n(&|i| (i.owed > 0) as usize), n(&|i| i.waiting as usize), o.msg(msg).0)
            }
        }
        "11" | "29" => {
            let first = match pin(pool, m).await {
                Err(e) => Err(e),
                Ok(()) if m.code == "29" => match info(pool, &t.by, card).await { Ok(i) => circ::renew(pool, &t.by, code, Some(i.id)).await.map(|l| (l, true)), Err(e) => Err(e) },
                Ok(()) => circ::checkout(pool, &t.by, card, code).await.map(|l| (l, false)),
            };
            // 機器沒收到回應而重送時，同一人已借到就當作成功；機器允許時改為續借
            let r = match first {
                Err(CircError::Denied("此資料已借出")) => match mine(pool, card, code).await {
                    Ok(Some(l)) if m.fixed.starts_with('Y') => Ok(circ::renew(pool, &t.by, code, None).await.map_or((l, false), |l| (l, true))),
                    Ok(Some(l)) => Ok((l, false)),
                    Ok(None) => Err(CircError::Denied("此資料已借出")),
                    Err(e) => Err(e),
                },
                r => r,
            };
            let reply = if m.code == "11" { "12" } else { "30" };
            match r {
                Ok((l, renewed)) => format!("{reply}1{}NY{}{}", if renewed { 'Y' } else { 'N' }, now(), out().add("AA", card).add("AB", code).add("AJ", &l.title)
                    .add("AH", l.due_at.with_timezone(&taipei_now().timezone()).format("%Y%m%d    %H%M%S").to_string()).0),
                Err(e) => format!("{reply}0NNN{}{}", now(), out().add("AA", card).add("AB", code).add("AJ", title(pool, code).await).add("AH", "").msg(why(e)).0),
            }
        }
        "09" => match circ::checkin(pool, &t.by, code).await {
            Ok(r) => {
                // 有預約或要送別館時請機器提示，並分到特別的箱子。CV：01 本館預約、02 別館預約
                let (alert, kind, dest) = match &r.next { Some(Next::Ready { .. }) => ('Y', "01", None), Some(Next::Transfer { branch }) => ('Y', "02", Some(branch.clone())), _ => ('N', "", None) };
                let mut o = out().add("AB", code).add("AQ", &r.home_branch).add("AJ", &r.title);
                if !kind.is_empty() { o = o.add("CV", kind) }
                if let Some(d) = dest { o = o.add("CT", d) }
                format!("101YN{alert}{}{}", now(), o.msg(if r.fine > 0 { format!("逾期歸還，產生費用 {} 元", r.fine) } else { String::new() }).0)
            }
            // 沒有借出紀錄的資料照收，免得機器退回給讀者
            Err(CircError::Denied(e)) => format!("101YNN{}{}", now(), out().add("AB", code).add("AQ", "").add("AJ", title(pool, code).await).msg(e).0),
            Err(e) => format!("100NNY{}{}", now(), out().add("AB", code).add("AQ", "").msg(why(e)).0),
        },
        "17" => {
            let f = async {
                let c = pool.get().await?;
                anyhow::Ok(c.query_opt("SELECT r.title, b.name, i.status, l.due_at AT TIME ZONE 'Asia/Taipei', (SELECT h.status FROM hold h WHERE h.item_id = i.id), (SELECT count(*) FROM hold h WHERE h.record_id = i.record_id AND h.status = 0)
                    FROM item i JOIN record r ON r.id = i.record_id JOIN branch b ON b.id = i.branch_id LEFT JOIN loan l ON l.item_id = i.id WHERE i.barcode = $1", &[&code]).await?)
            };
            match f.await {
                Ok(Some(r)) => {
                    let due: Option<chrono::NaiveDateTime> = r.get(3);
                    // 01 其他、03 可借、04 已借出、08 預約架、10 調撥中、12 遺失、13 找不到
                    let s = match (due, r.get::<_, i16>(2), r.get::<_, Option<i16>>(4)) { (Some(_), ..) => "04", (_, 3, _) => "12", (_, 1 | 2 | 4, _) => "01", (.., Some(2)) => "08", (.., Some(1)) => "10", _ => "03" };
                    let mut o = Out::default().add("CF", r.get::<_, i64>(5).to_string()).add("AB", code).add("AJ", r.get::<_, String>(0)).add("AQ", r.get::<_, String>(1));
                    if let Some(d) = due { o = o.add("AH", d.format("%Y%m%d    %H%M%S").to_string()) }
                    format!("18{s}0101{}{}", now(), o.0)
                }
                Ok(None) => format!("18010101{}{}", now(), Out::default().add("AB", code).add("AJ", "").msg("查無此條碼").0),
                Err(e) => format!("18010101{}{}", now(), Out::default().add("AB", code).add("AJ", "").msg(why(CircError::Internal(e.to_string()))).0),
            }
        }
        "65" => {
            let r = async { pin(pool, m).await?; info(pool, &t.by, card).await }.await;
            match r {
                Ok(i) => {
                    let (mut ok, mut bad) = (vec![], vec![]);
                    for (b, _) in &i.loans {
                        if circ::renew(pool, &t.by, b, Some(i.id)).await.is_ok() { ok.push(b) } else { bad.push(b) }
                    }
                    let mut o = out();
                    for b in &ok { o = o.add("BM", b) }
                    for b in &bad { o = o.add("BN", b) }
                    format!("661{:04}{:04}{}{}", ok.len(), bad.len(), now(), o.0)
                }
                Err(e) => format!("66000000000{}{}", now(), out().msg(why(e)).0),
            }
        }
        "35" => format!("36Y{}{}", now(), out().add("AA", card).0),
        "37" => {
            let r = async {
                pin(pool, m).await?;
                let amount = m.get("BV").trim_end_matches(".00").parse::<i32>().map_err(|_| CircError::Denied("金額要是整數元"))?;
                let i = info(pool, &t.by, card).await?;
                // 交易編號相同表示重送，不可重複入帳
                let mut by = t.by.clone();
                if !m.get("BK").is_empty() {
                    by.via = Some(format!("{} #{}", by.via.unwrap_or_default(), m.get("BK")));
                    if pool.get().await?.query_opt("SELECT 1 FROM fee_tx x JOIN fee f ON f.id = x.fee_id WHERE f.patron_id = $1 AND x.via = $2 LIMIT 1", &[&i.id, &by.via]).await?.is_some() {
                        return Ok(i.owed);
                    }
                }
                patron::settle(pool, &by, i.id, amount, None).await
            }.await;
            let o = out().add("AA", card).add("BK", m.get("BK"));
            match r { Ok(left) => format!("38Y{}{}", now(), o.msg(format!("已收款，尚欠 {left} 元")).0), Err(e) => format!("38N{}{}", now(), o.msg(why(e)).0) }
        }
        "15" => {
            let r = async {
                pin(pool, m).await?;
                let i = info(pool, &t.by, card).await?;
                let c = pool.get().await?;
                let r = c.query_opt("SELECT i.record_id FROM item i WHERE i.barcode = $1", &[&code]).await?.ok_or(CircError::NotFound("查無此條碼"))?;
                let record: i64 = r.get(0);
                if m.fixed.starts_with('-') {
                    let h = c.query_opt("SELECT id FROM hold WHERE patron_id = $1 AND record_id = $2 ORDER BY id LIMIT 1", &[&i.id, &record]).await?.ok_or(CircError::NotFound("沒有這筆預約"))?;
                    drop(c);
                    return hold::cancel(pool, &t.by, h.get(0), Some(i.id)).await.map(|_| None);
                }
                drop(c);
                hold::place(pool, &t.by, i.id, record, None, t.by.branch.unwrap_or(1)).await.map(|p| Some(p.ahead + 1))
            }.await;
            let o = out().add("AA", card).add("AB", code);
            match r { Ok(n) => format!("161N{}{}", now(), n.map_or(Out::default(), |n| Out::default().add("BR", n.to_string())).0 + &o.0), Err(e) => format!("160N{}{}", now(), o.msg(why(e)).0) }
        }
        _ => return None,
    })
}

/// 這位讀者目前借著的這一件
async fn mine(pool: &Pool, card: &str, barcode: &str) -> Result<Option<circ::Loan>, CircError> {
    let r = pool.get().await?.query_opt("SELECT r.title, l.due_at, l.renewed FROM loan l JOIN item i ON i.id = l.item_id JOIN record r ON r.id = i.record_id JOIN patron p ON p.id = l.patron_id WHERE i.barcode = $1 AND p.card_no = $2", &[&barcode, &card]).await?;
    Ok(r.map(|r| circ::Loan { barcode: barcode.into(), title: r.get(0), lang: None, due_at: r.get(1), renewed: r.get(2) }))
}

async fn login(pool: &Pool, m: &Msg<'_>, peer: SocketAddr) -> Result<Option<Terminal>> {
    let r = pool.get().await?.query_opt("SELECT id, pw_hash, branch_id, username FROM sip_terminal WHERE username = $1 AND NOT disabled", &[&m.get("CN")]).await?;
    let Some(r) = r else { return Ok(None) };
    let (h, pw): (String, String) = (r.get(1), m.get("CO").into());
    let ok = tokio::task::spawn_blocking(move || PasswordHash::new(&h).is_ok_and(|h| Argon2::default().verify_password(pw.as_bytes(), &h).is_ok())).await?;
    Ok(ok.then(|| Terminal { id: r.get(0), by: By { staff: None, ip: Some(peer.ip().to_canonical()), branch: Some(r.get(2)), via: Some(format!("自助機 {}", r.get::<_, String>(3))) } }))
}

async fn serve_one(pool: Pool, s: TcpStream, peer: SocketAddr) -> Result<()> {
    s.set_nodelay(true)?;
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    let (mut who, mut last, mut fails): (Option<Terminal>, String, u32) = (None, String::new(), 0);
    loop {
        let mut line = vec![];
        // 登入前只等 30 秒；登入後機器閒置 15 分鐘沒有任何訊息就斷線
        let wait = Duration::from_secs(if who.is_some() { 900 } else { 30 });
        let n = tokio::time::timeout(wait, (&mut r).take(8192).read_until(b'\r', &mut line)).await??;
        if n == 0 || line.last() != Some(&b'\r') {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_matches(['\r', '\n', '\0']);
        if text.is_empty() {
            continue;
        }
        let Ok((body, seq)) = verify(text) else {
            w.write_all(b"96\r").await?;
            continue;
        };
        if body.starts_with("97") {
            w.write_all(last.as_bytes()).await?;
            continue;
        }
        let Some(m) = Msg::parse(body) else { continue };
        // 每次都確認機器沒有被停用
        if let Some(t) = &who {
            let ok = pool.get().await?.query_opt("UPDATE sip_terminal SET last_seen = CASE WHEN last_seen > now() - interval '1 minute' THEN last_seen ELSE now() END WHERE id = $1 AND NOT disabled RETURNING id", &[&t.id]).await?;
            if ok.is_none() {
                return Ok(());
            }
        }
        let reply = match (m.code, &who) {
            ("93", _) => {
                who = login(&pool, &m, peer).await?;
                if who.is_none() {
                    fails += 1;
                    tracing::warn!("自助機登入失敗：{peer}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                format!("94{}", who.is_some() as u8)
            }
            ("99", _) => format!("98YYYYNN030003{}2.00{}", now(), Out::default().add("AO", LIBRARY).add("AM", "圖書館").add("BX", SUPPORTED).0),
            (_, Some(t)) => match handle(&pool, t, &m).await {
                Some(r) => r,
                None => {
                    tracing::info!("自助機送來不支援的訊息 {}", m.code);
                    continue;
                }
            },
            _ => "940".into(),
        };
        last = seal(reply, seq);
        w.write_all(last.as_bytes()).await?;
        if fails >= 3 {
            return Ok(());
        }
    }
}

pub async fn serve(pool: Pool, l: TcpListener) {
    let slots = Arc::new(Semaphore::new(500));
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else { return };
        match l.accept().await {
            Ok((s, peer)) => {
                let pool = pool.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    if let Err(e) = serve_one(pool, s, peer).await {
                        tracing::info!("自助機連線結束 {peer}：{e}");
                    }
                });
            }
            Err(e) => {
                tracing::error!("SIP2 無法接受連線：{e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circ::tests::setup;

    #[test]
    fn 錯誤檢查碼() {
        // 3M SIP2 文件中的範例
        let s = "9900302.00AY1AZFCA5";
        assert_eq!(verify(s), Ok(("9900302.00", Some('1'))));
        assert_eq!(verify("9900302.00AY1AZFCA6"), Err(()));
        assert_eq!(seal("9900302.00".into(), Some('1')), format!("{s}\r"));
        assert_eq!(verify("9900302.00"), Ok(("9900302.00", None)));
        for s in ["AZ1234", "中AY1AZ0000", "AYAZ0000", "書AZFFFF"] { let _ = verify(s); }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 自助機借還流程() {
        let p = setup("sip").await;
        let c = p.get().await.unwrap();
        let h = auth::hash("machine-pass".into()).await.unwrap();
        c.execute("INSERT INTO sip_terminal (username, branch_id, pw_hash) VALUES ('kiosk1', 1, $1)", &[&h]).await.unwrap();
        c.execute("UPDATE patron SET pw_hash = $1, must_change = false WHERE card_no = 'P1'", &[&auth::hash("1234".into()).await.unwrap()]).await.unwrap();
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = l.local_addr().unwrap();
        tokio::spawn(serve(p.clone(), l));
        let mut s = BufReader::new(TcpStream::connect(at).await.unwrap());
        let mut say = async |x: &str| { s.get_mut().write_all(format!("{x}\r").as_bytes()).await.unwrap(); let mut b = vec![]; s.read_until(b'\r', &mut b).await.unwrap(); String::from_utf8(b).unwrap().trim().to_string() };
        let d = "20260101    120000";
        let out = |card: &str, code: &str, pw: &str, renew: char| format!("11{renew}N{d}{d}AOlib|AA{card}|AB{code}|AC|AD{pw}|");

        assert_eq!(say(&out("P1", "B1", "", 'N')).await, "940", "沒登入不能借書");
        assert_eq!(say("9300CNkiosk1|COwrong|CP|").await, "940");
        assert_eq!(say("9300CNkiosk1|COmachine-pass|CP|").await, "941");
        assert!(say("9900802.00").await.contains(&format!("BX{SUPPORTED}|")));
        assert_eq!(say("9900302.00AY1AZ0000").await, "96", "檢查碼錯誤要求重送");
        let r = say("9900302.00AY1AZFCA5").await;
        assert!(verify(&r).unwrap().1 == Some('1'), "{r}");
        assert_eq!(say("97").await, r, "重送上一個回應");

        assert!(say(&out("P1", "B1", "9999", 'N')).await.contains("讀者密碼錯誤"));
        let r = say(&out("P1", "B1", "1234", 'N')).await;
        assert!(r.starts_with("121NNY") && r.contains("|AJ紅樓夢|AH2"), "{r}");
        assert!(say(&out("P1", "B1", "1234", 'N')).await.starts_with("121N"), "重送視為成功");
        assert!(say(&out("P1", "B1", "1234", 'Y')).await.starts_with("121Y"), "機器允許時改為續借");
        assert!(say(&out("P2", "B1", "", 'N')).await.starts_with("120"));
        let r = say(&format!("63000{d}  Y       AOlib|AAP1|AC|AD1234|")).await;
        assert!(r.starts_with("64  ") && r.contains("|AUB1|") && r.contains("|CQY|"), "{r}");
        let r = say(&format!("63000{d}  Y       AOlib|AAP1|AC|AD0000|")).await;
        assert!(r.contains("|CQN|") && !r.contains("AUB1") && !r.contains("讀者|"), "密碼錯誤不可透露內容：{r}");
        assert!(say(&format!("17{d}AOlib|ABB1|")).await.starts_with("1804"));

        // 逾期還書產生費用，在機器上繳清；重送同一筆交易不重複入帳
        c.batch_execute("UPDATE loan SET due_at = now() - interval '3 days'").await.unwrap();
        assert!(say(&format!("23000{d}AOlib|AAP1|AC|AD|")).await.starts_with("24Y     Y"));
        let r = say(&format!("09N{d}{d}APx|AOlib|ABB1|AC|")).await;
        assert!(r.starts_with("101YNN") && r.contains("15 元"), "{r}");
        assert!(say(&format!("09N{d}{d}APx|AOlib|ABB1|AC|")).await.starts_with("101"), "沒有借出紀錄也照收");
        assert!(say(&format!("09N{d}{d}APx|AOlib|ABnope|AC|")).await.starts_with("100"));
        let pay = |bk: &str| format!("37{d}0101TWDBV10|AOlib|AAP1|AC|AD|BK{bk}|");
        for _ in 0..2 { assert!(say(&pay("T1")).await.contains("尚欠 5 元")); }
        assert!(say(&pay("T2")).await.starts_with("38N"), "超過欠款不收");

        // 預約、到館提示
        assert!(say(&out("P2", "B2", "", 'N')).await.starts_with("121"));
        assert!(say(&format!("15+{d}AOlib|AAP3|AD|ABB2|")).await.starts_with("161N"));
        let r = say(&format!("09N{d}{d}APx|AOlib|ABB2|AC|")).await;
        assert!(r.starts_with("101YNY") && r.contains("|CV01|"), "{r}");
        assert!(say(&out("P2", "B2", "", 'N')).await.contains("已保留給預約的讀者"));
        assert!(say(&format!("35{d}AOlib|AAP1|")).await.starts_with("36Y"));
        let v: String = c.query_one("SELECT via FROM audit WHERE action = 'checkout' LIMIT 1", &[]).await.unwrap().get(0);
        assert_eq!(v, "自助機 kiosk1");
        c.batch_execute("UPDATE sip_terminal SET disabled = true").await.unwrap();
        assert_eq!(say("9900802.00").await, "", "停用後立即斷線");
    }
}
