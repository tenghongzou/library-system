//! 流通：借書、還書、續借。每個動作與它的稽核紀錄在同一個資料庫交易。
use crate::auth::{self, By};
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
    pub due_at: DateTime<Utc>,
    pub renewed: i16,
}
#[derive(Debug, Serialize)]
pub struct Returned {
    pub barcode: String,
    pub title: String,
    pub overdue: bool,
    /// 該送回的分館
    pub home_branch: String,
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

/// 到期時間一律是台灣時間當天的最後一秒
const DUE: &str = "((now() AT TIME ZONE 'Asia/Taipei')::date + $1::int + 1)::timestamp AT TIME ZONE 'Asia/Taipei' - interval '1 second'";

pub async fn checkout(pool: &Pool, by: &By, card: &str, barcode: &str) -> Res<Loan> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    // 鎖住讀者，同一張證同時借多件時才不會一起通過冊數檢查
    let s = tx.prepare_cached(
        "SELECT p.id, p.type_id, p.blocked, p.expires < (now() AT TIME ZONE 'Asia/Taipei')::date, t.max_loans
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
        "SELECT i.id, i.status, r.title, l.loan_days FROM item i JOIN record r ON r.id = i.record_id
         LEFT JOIN loan_rule l ON l.type_id = $2 AND l.kind = i.kind WHERE i.barcode = $1 FOR SHARE OF i").await?;
    let i = tx.query_opt(&s, &[&barcode, &ptype]).await?.ok_or(NotFound("查無此條碼"))?;
    match i.get::<_, i16>(1) {
        0 => {}
        1 => return Err(Denied("此資料限館內使用")),
        2 => return Err(Denied("此資料修復中")),
        3 => return Err(Denied("此資料登記為遺失，請交由館員處理")),
        _ => return Err(Denied("此資料已註銷")),
    }
    let days: i32 = i.get::<_, Option<i32>>(3).ok_or(Denied("此類資料不外借"))?;
    let s = tx.prepare_cached("SELECT count(*), coalesce(min(due_at) < now(), false) FROM loan WHERE patron_id = $1").await?;
    let n = tx.query_one(&s, &[&patron]).await?;
    if n.get(1) {
        return Err(Denied("有逾期未還的資料，歸還後才能再借"));
    }
    if n.get::<_, i64>(0) >= p.get::<_, i32>(4) as i64 {
        return Err(Denied("已達借閱上限"));
    }
    let s = tx.prepare_cached(&format!("INSERT INTO loan (due_at, item_id, patron_id) VALUES ({DUE}, $2, $3) ON CONFLICT DO NOTHING RETURNING due_at")).await?;
    let l = tx.query_opt(&s, &[&days, &i.get::<_, i64>(0), &patron]).await?.ok_or(Denied("此資料已借出"))?;
    auth::log(&tx, by, "checkout", barcode, "").await?;
    tx.commit().await?;
    Ok(Loan { barcode: barcode.into(), title: i.get(2), due_at: l.get(0), renewed: 0 })
}

pub async fn checkin(pool: &Pool, by: &By, barcode: &str) -> Res<Returned> {
    let c = pool.get().await?;
    let s = c.prepare_cached(
        "WITH i AS (SELECT i.id, r.title, b.name FROM item i JOIN record r ON r.id = i.record_id JOIN branch b ON b.id = i.branch_id WHERE barcode = $1),
              d AS (DELETE FROM loan WHERE item_id = (SELECT id FROM i) RETURNING *),
              h AS (INSERT INTO loan_history (item_id, patron_id, loaned_at, due_at, returned_at, renewed)
                    SELECT item_id, patron_id, loaned_at, due_at, now(), renewed FROM d),
              a AS (INSERT INTO audit (staff_id, ip, action, target) SELECT $2, $3, 'checkin', $1 FROM d)
         SELECT i.title, i.name, (SELECT due_at < now() FROM d) FROM i").await?;
    let r = c.query_opt(&s, &[&barcode, &by.staff, &by.ip]).await?.ok_or(NotFound("查無此條碼"))?;
    let overdue: Option<bool> = r.get(2);
    Ok(Returned { barcode: barcode.into(), title: r.get(0), home_branch: r.get(1), overdue: overdue.ok_or(Denied("此資料目前沒有借出紀錄"))? })
}

pub async fn renew(pool: &Pool, by: &By, barcode: &str) -> Res<Loan> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let s = tx.prepare_cached(
        "SELECT l.item_id, l.renewed, l.due_at < now(), r.title, u.loan_days, u.max_renew,
                p.blocked OR p.expires < (now() AT TIME ZONE 'Asia/Taipei')::date
         FROM item i JOIN loan l ON l.item_id = i.id JOIN patron p ON p.id = l.patron_id JOIN record r ON r.id = i.record_id
         LEFT JOIN loan_rule u ON u.type_id = p.type_id AND u.kind = i.kind WHERE i.barcode = $1 FOR UPDATE OF l").await?;
    let r = tx.query_opt(&s, &[&barcode]).await?.ok_or(NotFound("此資料目前沒有借出紀錄"))?;
    if r.get(6) {
        return Err(Denied("借書證已停權或過期"));
    }
    if r.get(2) {
        return Err(Denied("已逾期，不能續借"));
    }
    let days: i32 = r.get::<_, Option<i32>>(4).ok_or(Denied("此類資料不外借"))?;
    if r.get::<_, i16>(1) >= r.get::<_, i16>(5) {
        return Err(Denied("已達續借次數上限"));
    }
    let s = tx.prepare_cached(&format!("UPDATE loan SET due_at = {DUE}, renewed = renewed + 1 WHERE item_id = $2 RETURNING due_at, renewed")).await?;
    let l = tx.query_one(&s, &[&days, &r.get::<_, i64>(0)]).await?;
    auth::log(&tx, by, "renew", barcode, "").await?;
    tx.commit().await?;
    Ok(Loan { barcode: barcode.into(), title: r.get(3), due_at: l.get(0), renewed: l.get(1) })
}

pub async fn patron(pool: &Pool, by: &By, card: &str) -> Res<Patron> {
    let c = pool.get().await?;
    let s = c.prepare_cached(
        "SELECT p.id, p.name, t.name, t.max_loans, p.blocked, p.expires < (now() AT TIME ZONE 'Asia/Taipei')::date
         FROM patron p JOIN patron_type t ON t.id = p.type_id WHERE card_no = $1").await?;
    let p = c.query_opt(&s, &[&card]).await?.ok_or(NotFound("查無此借書證"))?;
    auth::log(&c, by, "patron_view", card, "").await?;
    let s = c.prepare_cached(
        "SELECT i.barcode, r.title, l.due_at, l.renewed FROM loan l JOIN item i ON i.id = l.item_id JOIN record r ON r.id = i.record_id
         WHERE l.patron_id = $1 ORDER BY l.due_at").await?;
    let loans = c.query(&s, &[&p.get::<_, i64>(0)]).await?;
    let loans = loans.iter().map(|l| Loan { barcode: l.get(0), title: l.get(1), due_at: l.get(2), renewed: l.get(3) }).collect();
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

        assert_eq!(renew(&p, &By::default(), "B1").await.unwrap().renewed, 1);
        assert_eq!(renew(&p, &By::default(), "B1").await.unwrap().renewed, 2);
        assert_eq!(renew(&p, &By::default(), "B1").await.unwrap_err(), Denied("已達續借次數上限"));
        assert_eq!(patron(&p, &By::default(), "P1").await.unwrap().loans.len(), 1);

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
        assert_eq!(renew(&p, &By::default(), "B1").await.unwrap_err(), Denied("已逾期，不能續借"));
        let by = By { staff: Some(7), ip: Some("192.0.2.1".parse().unwrap()) };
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
