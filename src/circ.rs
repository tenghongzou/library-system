//! 流通：借書、還書、續借。每個動作與它的稽核紀錄在同一個資料庫交易。
use crate::{auth::{self, By}, hold::{self, Next}, patron::charge};
use crate::ui;
use chrono::{DateTime, Utc};
use deadpool_postgres::Pool;
use serde::Serialize;

#[derive(Debug, PartialEq)]
pub enum CircError {
    /// 讀者看得懂的拒絕原因
    Denied(&'static str),
    NotFound(&'static str),
    /// 輸入內容有誤，訊息含位置等細節
    Invalid(String),
    Internal(String),
}
impl From<tokio_postgres::Error> for CircError {
    fn from(e: tokio_postgres::Error) -> Self {
        Self::Internal(e.as_db_error().map_or_else(|| e.to_string(), |d| d.message().to_string()))
    }
}
impl From<deadpool_postgres::PoolError> for CircError {
    fn from(e: deadpool_postgres::PoolError) -> Self {
        Self::Internal(e.to_string())
    }
}
use CircError::{Denied, NotFound};
pub type Res<T> = Result<T, CircError>;

#[derive(Debug, Serialize)]
pub struct Loan {
    pub barcode: String,
    pub title: String,
    /// 題名的語言（BCP 47），與網頁上的標記相同
    pub lang: Option<String>,
    pub due_at: DateTime<Utc>,
    pub renewed: i16,
}
#[derive(Debug, Serialize)]
pub struct Returned {
    pub barcode: String,
    pub title: String,
    pub lang: Option<String>,
    pub overdue: bool,
    /// 該送回的分館
    pub home_branch: String,
    /// 這次產生的逾期費用（元）
    pub fine: i32,
    /// 有預約時該怎麼處理
    pub next: Option<Next>,
}
#[derive(Debug, Serialize)]
pub struct Patron {
    pub card_no: String,
    pub name: String,
    pub kind: String,
    pub max_loans: i32,
    pub blocked: bool,
    pub expired: bool,
    pub loans: Vec<Loan>,
}

/// 到期時間一律是台灣時間當天的最後一秒；遇到館藏所屬館休館就順延
const DUE: &str = "(next_open((SELECT branch_id FROM item WHERE id = $2), (now() AT TIME ZONE 'Asia/Taipei')::date + $1::int) + 1)::timestamp AT TIME ZONE 'Asia/Taipei' - interval '1 second'";

pub async fn checkout(pool: &Pool, by: &By, card: &str, barcode: &str) -> Res<Loan> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    // 鎖住讀者，同一張證同時借多件時才不會一起通過冊數檢查
    let s = tx.prepare_cached(
        "SELECT p.id, p.type_id, p.blocked, p.expires < (now() AT TIME ZONE 'Asia/Taipei')::date, t.max_loans, t.debt_limit
         FROM patron p JOIN patron_type t ON t.id = p.type_id WHERE card_no = $1 FOR UPDATE OF p").await?;
    let p = tx.query_opt(&s, &[&card]).await?.ok_or(NotFound("查無此借書證"))?;
    let (patron, ptype): (i64, i16) = (p.get(0), p.get(1));
    if p.get(2) {
        return Err(Denied("借書證已停權"));
    }
    if p.get(3) {
        return Err(Denied("借書證已過期"));
    }
    let s = tx.prepare_cached(
        "SELECT i.id, i.status, r.title, l.loan_days, i.record_id, r.lang FROM item i JOIN record r ON r.id = i.record_id
         LEFT JOIN loan_rule l ON l.type_id = $2 AND l.kind = i.kind WHERE i.barcode = $1 FOR NO KEY UPDATE OF i").await?;
    let i = tx.query_opt(&s, &[&barcode, &ptype]).await?.ok_or(NotFound("查無此條碼"))?;
    match i.get::<_, i16>(1) {
        0 => {}
        1 => return Err(Denied("此資料限館內使用")),
        2 => return Err(Denied("此資料修復中")),
        3 => return Err(Denied("此資料登記為遺失，請交由館員處理")),
        _ => return Err(Denied("此資料已註銷")),
    }
    let days: i32 = i.get::<_, Option<i32>>(3).ok_or(Denied("此類資料不外借"))?;
    let s = tx.prepare_cached("SELECT count(*), coalesce(min(due_at) < now(), false), (SELECT coalesce(sum(balance), 0) FROM fee WHERE patron_id = $1 AND balance > 0) FROM loan WHERE patron_id = $1").await?;
    let n = tx.query_one(&s, &[&patron]).await?;
    if n.get(1) {
        return Err(Denied("有逾期未還的資料，歸還後才能再借"));
    }
    if n.get::<_, i64>(2) >= p.get::<_, i32>(5) as i64 {
        return Err(Denied("未繳費用已達上限，請先繳清"));
    }
    if n.get::<_, i64>(0) >= p.get::<_, i32>(4) as i64 {
        return Err(Denied("已達借閱上限"));
    }
    let s = tx.prepare_cached(&format!("INSERT INTO loan (due_at, item_id, patron_id) VALUES ({DUE}, $2, $3) ON CONFLICT DO NOTHING RETURNING due_at")).await?;
    let l = tx.query_opt(&s, &[&days, &i.get::<_, i64>(0), &patron]).await?.ok_or(Denied("此資料已借出"))?;
    hold::on_checkout(&tx, patron, i.get(0), i.get(4)).await?;
    auth::log(&tx, by, "checkout", barcode, "").await?;
    tx.commit().await?;
    Ok(Loan { barcode: barcode.into(), title: i.get(2), lang: ui::lang(i.get(5), i.get(2)), due_at: l.get(0), renewed: 0 })
}

/// 還書，也用來掃描調撥到館或從預約架取下的資料
pub async fn checkin(pool: &Pool, by: &By, barcode: &str) -> Res<Returned> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let s = tx.prepare_cached(
        "SELECT i.id, r.title, b.name, i.record_id, i.kind, i.status, EXISTS (SELECT 1 FROM hold h WHERE h.record_id = i.record_id), i.branch_id, r.lang
         FROM item i JOIN record r ON r.id = i.record_id JOIN branch b ON b.id = i.branch_id WHERE i.barcode = $1 FOR NO KEY UPDATE OF i").await?;
    let i = tx.query_opt(&s, &[&barcode]).await?.ok_or(NotFound("查無此條碼"))?;
    let item: i64 = i.get(0);
    let s = tx.prepare_cached(
        "WITH d AS (DELETE FROM loan WHERE item_id = $1 RETURNING *),
              h AS (INSERT INTO loan_history (item_id, patron_id, loaned_at, due_at, returned_at, renewed)
                    SELECT item_id, patron_id, loaned_at, due_at, now(), renewed FROM d)
         SELECT d.patron_id, d.due_at < now(), coalesce(least(u.fine_cap, u.fine_per_day * greatest(open_days($3, (d.due_at AT TIME ZONE 'Asia/Taipei')::date, (now() AT TIME ZONE 'Asia/Taipei')::date), 0)), 0)
         FROM d JOIN patron p ON p.id = d.patron_id LEFT JOIN loan_rule u ON u.type_id = p.type_id AND u.kind = $2").await?;
    let l = tx.query_opt(&s, &[&item, &i.get::<_, i16>(4), &i.get::<_, i16>(7)]).await?;
    let (overdue, fine) = l.as_ref().map_or((false, 0), |l| (l.get(1), l.get::<_, i32>(2)));
    if let Some(l) = l.as_ref().filter(|_| fine > 0) {
        charge(&tx, l.get(0), Some(item), 1, fine, "").await?;
    }
    // 限館內、修復中等狀態的資料不能外借，不拿來滿足預約
    let next = if i.get(6) && i.get::<_, i16>(5) == 0 { hold::trap(&tx, by, item, i.get(3), i.get(4)).await? } else { None };
    if l.is_none() && next.is_none() {
        return Err(Denied("此資料目前沒有借出紀錄"));
    }
    auth::log(&tx, by, "checkin", barcode, "").await?;
    tx.commit().await?;
    Ok(Returned { barcode: barcode.into(), title: i.get(1), lang: ui::lang(i.get(8), i.get(1)), home_branch: i.get(2), overdue, fine, next })
}

/// 讀者弄丟借出的資料：結束借閱、館藏改為遺失，並收取賠償
pub async fn lost(pool: &Pool, by: &By, barcode: &str, amount: i32) -> Res<()> {
    if !(0..=1_000_000).contains(&amount) {
        return Err(Denied("賠償金額要在 0 到 1,000,000 元之間"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let i = tx.query_opt("SELECT id FROM item WHERE barcode = $1 FOR NO KEY UPDATE", &[&barcode]).await?.ok_or(NotFound("查無此條碼"))?;
    let item: i64 = i.get(0);
    let l = tx.query_opt(
        "WITH d AS (DELETE FROM loan WHERE item_id = $1 RETURNING *), h AS (INSERT INTO loan_history (item_id, patron_id, loaned_at, due_at, returned_at, renewed) SELECT item_id, patron_id, loaned_at, due_at, now(), renewed FROM d)
         SELECT patron_id FROM d", &[&item]).await?.ok_or(Denied("此資料目前沒有借出紀錄"))?;
    tx.execute("UPDATE item SET status = 3 WHERE id = $1", &[&item]).await?;
    if amount > 0 {
        charge(&tx, l.get(0), Some(item), 2, amount, "").await?;
    }
    auth::log(&tx, by, "lost", barcode, &format!("賠償 {amount} 元")).await?;
    Ok(tx.commit().await?)
}

/// own 有值時只能續借這位讀者自己的
pub async fn renew(pool: &Pool, by: &By, barcode: &str, own: Option<i64>) -> Res<Loan> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let s = tx.prepare_cached(
        "SELECT l.item_id, l.renewed, l.due_at < now(), r.title, u.loan_days, u.max_renew,
                p.blocked OR p.expires < (now() AT TIME ZONE 'Asia/Taipei')::date,
                EXISTS (SELECT 1 FROM hold h WHERE h.record_id = i.record_id AND h.status = 0 AND (h.want_item IS NULL OR h.want_item = i.id)), r.lang
         FROM item i JOIN loan l ON l.item_id = i.id JOIN patron p ON p.id = l.patron_id JOIN record r ON r.id = i.record_id
         LEFT JOIN loan_rule u ON u.type_id = p.type_id AND u.kind = i.kind WHERE i.barcode = $1 AND ($2::bigint IS NULL OR l.patron_id = $2) FOR UPDATE OF l").await?;
    let r = tx.query_opt(&s, &[&barcode, &own]).await?.ok_or(NotFound("此資料目前沒有借出紀錄"))?;
    if r.get(6) {
        return Err(Denied("借書證已停權或過期"));
    }
    if r.get(2) {
        return Err(Denied("已逾期，不能續借"));
    }
    if r.get(7) {
        return Err(Denied("有其他讀者預約，不能續借"));
    }
    let days: i32 = r.get::<_, Option<i32>>(4).ok_or(Denied("此類資料不外借"))?;
    if r.get::<_, i16>(1) >= r.get::<_, i16>(5) {
        return Err(Denied("已達續借次數上限"));
    }
    let s = tx.prepare_cached(&format!("UPDATE loan SET due_at = {DUE}, renewed = renewed + 1, noticed = 0 WHERE item_id = $2 RETURNING due_at, renewed")).await?;
    let l = tx.query_one(&s, &[&days, &r.get::<_, i64>(0)]).await?;
    auth::log(&tx, by, "renew", barcode, "").await?;
    tx.commit().await?;
    Ok(Loan { barcode: barcode.into(), title: r.get(3), lang: ui::lang(r.get(8), r.get(3)), due_at: l.get(0), renewed: l.get(1) })
}

#[derive(Debug, Serialize)]
pub struct Standing {
    pub card_no: String,
    pub name: String,
    pub kind: String,
    pub max_loans: i32,
    pub loans: i64,
    pub overdue: i64,
    pub owed: i64,
    /// 可以領取的預約
    pub ready: i64,
    pub blocked: bool,
    pub expired: bool,
}

/// 櫃檯確認「現在是誰在借」用的摘要。不含借了什麼，也不寫稽核：
/// 緊接著的借書紀錄會和它時間相連，等於從稽核就能查出誰借了什麼
pub async fn standing(pool: &Pool, card: &str) -> Res<Standing> {
    let c = pool.get().await?;
    let s = c.prepare_cached(
        "SELECT p.name, t.name, t.max_loans, count(l.item_id), count(*) FILTER (WHERE l.due_at < now()), (SELECT coalesce(sum(balance), 0) FROM fee f WHERE f.patron_id = p.id AND balance > 0),
                (SELECT count(*) FROM hold h WHERE h.patron_id = p.id AND h.status = 2), p.blocked, p.expires < (now() AT TIME ZONE 'Asia/Taipei')::date
         FROM patron p JOIN patron_type t ON t.id = p.type_id LEFT JOIN loan l ON l.patron_id = p.id WHERE p.card_no = $1 GROUP BY p.id, t.id").await?;
    let r = c.query_opt(&s, &[&card]).await?.ok_or(NotFound("查無此借書證"))?;
    Ok(Standing { card_no: card.into(), name: r.get(0), kind: r.get(1), max_loans: r.get(2), loans: r.get(3), overdue: r.get(4), owed: r.get(5), ready: r.get(6), blocked: r.get(7), expired: r.get(8) })
}

pub async fn patron(pool: &Pool, by: &By, card: &str) -> Res<Patron> {
    let c = pool.get().await?;
    let s = c.prepare_cached(
        "SELECT p.id, p.name, t.name, t.max_loans, p.blocked, p.expires < (now() AT TIME ZONE 'Asia/Taipei')::date
         FROM patron p JOIN patron_type t ON t.id = p.type_id WHERE card_no = $1").await?;
    let p = c.query_opt(&s, &[&card]).await?.ok_or(NotFound("查無此借書證"))?;
    auth::log(&c, by, "patron_view", card, "").await?;
    let s = c.prepare_cached(
        "SELECT i.barcode, r.title, l.due_at, l.renewed, r.lang FROM loan l JOIN item i ON i.id = l.item_id JOIN record r ON r.id = i.record_id
         WHERE l.patron_id = $1 ORDER BY l.due_at").await?;
    let loans = c.query(&s, &[&p.get::<_, i64>(0)]).await?;
    let loans = loans.iter().map(|l| Loan { barcode: l.get(0), title: l.get(1), lang: ui::lang(l.get(4), l.get(1)), due_at: l.get(2), renewed: l.get(3) }).collect();
    Ok(Patron { card_no: card.into(), name: p.get(1), kind: p.get(2), max_loans: p.get(3), blocked: p.get(4), expired: p.get(5), loans })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::db;

    /// 每個測試用自己的資料庫，可以同時執行
    pub(crate) async fn setup(name: &str) -> Pool {
        dotenvy::dotenv().ok();
        let url = std::env::var("DATABASE_URL").expect("測試需要 DATABASE_URL");
        let name = format!("library_test_{name}");
        let admin = db::connect(&url).await.unwrap();
        admin.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")).await.unwrap();
        admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
        let url = format!("{}/{name}", url.rsplit_once('/').unwrap().0);
        db::migrate(&url).await.unwrap();
        let pool = db::pool(&url, 16).unwrap();
        pool.get().await.unwrap().batch_execute(
            "INSERT INTO record (id, kind, title, source, control_no) VALUES (1, 1, '紅樓夢', 't', '1'), (2, 4, '某手稿', 't', '2');
             SELECT setval(pg_get_serial_sequence('record', 'id'), 2);
             INSERT INTO item (record_id, branch_id, kind, status, barcode) SELECT 1, 1, 1, 0, 'B' || g FROM generate_series(1, 40) g;
             INSERT INTO item (record_id, branch_id, kind, status, barcode) VALUES (2, 4, 4, 0, 'M1'), (1, 1, 1, 1, 'R1'), (1, 1, 1, 4, 'X1');
             INSERT INTO patron (type_id, blocked, expires, card_no, name) SELECT 1, false, '2999-01-01', 'P' || g, '讀者' FROM generate_series(1, 40) g;
             INSERT INTO patron (type_id, blocked, expires, card_no, name) VALUES (1, true, '2999-01-01', 'BLOCKED', 'x'), (1, false, '2000-01-01', 'OLD', 'x');").await.unwrap();
        pool
    }

    #[tokio::test]
    async fn 借還續借與各種拒絕() {
        let p = setup("basic").await;
        let l = checkout(&p, &By::default(), "P1", "B1").await.unwrap();
        let days = (l.due_at - Utc::now()).num_days();
        assert!((27..=28).contains(&days), "{days}");
        assert_eq!(checkout(&p, &By::default(), "P2", "B1").await.unwrap_err(), Denied("此資料已借出"));
        assert_eq!(checkout(&p, &By::default(), "P2", "M1").await.unwrap_err(), Denied("此類資料不外借"));
        assert_eq!(checkout(&p, &By::default(), "P2", "R1").await.unwrap_err(), Denied("此資料限館內使用"));
        assert_eq!(checkout(&p, &By::default(), "P2", "X1").await.unwrap_err(), Denied("此資料已註銷"));
        assert_eq!(checkout(&p, &By::default(), "BLOCKED", "B2").await.unwrap_err(), Denied("借書證已停權"));
        assert_eq!(checkout(&p, &By::default(), "OLD", "B2").await.unwrap_err(), Denied("借書證已過期"));
        assert_eq!(checkout(&p, &By::default(), "P1", "nope").await.unwrap_err(), NotFound("查無此條碼"));

        assert_eq!(renew(&p, &By::default(), "B1", None).await.unwrap().renewed, 1);
        assert_eq!(renew(&p, &By::default(), "B1", None).await.unwrap().renewed, 2);
        assert_eq!(renew(&p, &By::default(), "B1", None).await.unwrap_err(), Denied("已達續借次數上限"));
        assert_eq!(patron(&p, &By::default(), "P1").await.unwrap().loans.len(), 1);
        let s = standing(&p, "P1").await.unwrap();
        assert_eq!((s.loans, s.overdue, s.owed, s.blocked), (1, 0, 0, false));
        assert!(standing(&p, "BLOCKED").await.unwrap().blocked && standing(&p, "OLD").await.unwrap().expired);

        let r = checkin(&p, &By::default(), "B1").await.unwrap();
        assert!(!r.overdue);
        assert_eq!(checkin(&p, &By::default(), "B1").await.unwrap_err(), Denied("此資料目前沒有借出紀錄"));
        let c = p.get().await.unwrap();
        let h = c.query_one("SELECT count(*), min(tableoid::regclass::text) FROM loan_history", &[]).await.unwrap();
        assert_eq!(h.get::<_, i64>(0), 1);
        assert_ne!(h.get::<_, &str>(1), "loan_history_default", "應寫入當月分割");

        checkout(&p, &By::default(), "P1", "B1").await.unwrap();
        c.batch_execute("UPDATE loan SET due_at = now() - interval '1 day'").await.unwrap();
        assert_eq!(checkout(&p, &By::default(), "P1", "B2").await.unwrap_err(), Denied("有逾期未還的資料，歸還後才能再借"));
        assert_eq!(renew(&p, &By::default(), "B1", None).await.unwrap_err(), Denied("已逾期，不能續借"));
        let by = By { staff: Some(7), ip: Some("192.0.2.1".parse().unwrap()), ..Default::default() };
        assert!(checkin(&p, &by, "B1").await.unwrap().overdue);

        // 成功的才有紀錄，被拒絕的整筆交易取消；還書也要記到人
        let n = |a: &'static str| { let c = &c; async move { c.query_one("SELECT count(*) FROM audit WHERE action = $1", &[&a]).await.unwrap().get::<_, i64>(0) } };
        assert_eq!((n("checkout").await, n("renew").await, n("checkin").await, n("patron_view").await), (2, 2, 2, 1));
        let r = c.query_one("SELECT staff_id, host(ip), target FROM audit ORDER BY id DESC LIMIT 1", &[]).await.unwrap();
        assert_eq!((r.get(0), r.get(1), r.get(2)), (Some(7i64), Some("192.0.2.1"), "B1"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 四十人同時借同一件只有一人成功() {
        let p = setup("race_item").await;
        let r = futures_util::future::join_all((1..=40).map(|n| {
            let p = p.clone();
            tokio::spawn(async move { checkout(&p, &By::default(), &format!("P{n}"), "B1").await })
        })).await;
        let r: Vec<_> = r.into_iter().map(|x| x.unwrap()).collect();
        assert_eq!(r.iter().filter(|x| x.is_ok()).count(), 1);
        assert!(r.iter().filter_map(|x| x.as_ref().err()).all(|e| *e == Denied("此資料已借出")), "{r:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 同一人同時借四十件不會超過上限() {
        let p = setup("race_patron").await;
        let r = futures_util::future::join_all((1..=40).map(|n| {
            let p = p.clone();
            tokio::spawn(async move { checkout(&p, &By::default(), "P1", &format!("B{n}")).await })
        })).await;
        assert_eq!(r.iter().filter(|x| x.as_ref().unwrap().is_ok()).count(), 20);
    }
}
