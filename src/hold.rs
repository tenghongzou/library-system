//! 預約：排隊、還書時自動保留、調撥、逾期未取釋出。
use crate::{auth::{self, By}, circ::{CircError::{self, Denied, NotFound}, Res}, notice};
use chrono::{DateTime, Utc};
use deadpool_postgres::{Pool, Transaction};
use serde::Serialize;

/// 到館後保留幾天（含到館當日之後的整天）
pub const PICKUP_DAYS: i32 = 7;

/// 還書掃描後，這件資料接下來該怎麼處理
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Next {
    /// 放到本館預約架，等這位讀者來取
    Ready { patron: String, card: String, until: DateTime<Utc> },
    /// 有讀者在別館等，送過去
    Transfer { branch: String },
    /// 預約已取消，從預約架取下，照一般館藏上架
    Released,
}

/// 目前有效的讀者才輪得到；停權或過期的保留順位但先跳過
const ELIGIBLE: &str = "NOT p.blocked AND p.expires >= (now() AT TIME ZONE 'Asia/Taipei')::date";

/// 決定剛還回（或掃描）的這件要給誰。呼叫前必須已鎖住該館藏
pub async fn trap(tx: &Transaction<'_>, by: &By, item: i64, record: i64, kind: i16) -> Res<Option<Next>> {
    let mut released = false;
    let s = tx.prepare_cached("SELECT h.id, h.status, h.branch_id, b.name FROM hold h JOIN branch b ON b.id = h.branch_id WHERE h.item_id = $1 FOR UPDATE OF h").await?;
    if let Some(r) = tx.query_opt(&s, &[&item]).await? {
        let (id, branch): (i64, i16) = (r.get(0), r.get(2));
        match r.get::<_, i16>(1) {
            3 => {
                tx.execute("DELETE FROM hold WHERE id = $1", &[&id]).await?;
                released = true;
            }
            _ if by.branch.is_some_and(|b| b != branch) => return Ok(Some(Next::Transfer { branch: r.get(3) })),
            1 => return ready(tx, id).await.map(Some),
            _ => {
                let r = tx.query_one("SELECT p.name, p.card_no, h.ready_until FROM hold h JOIN patron p ON p.id = h.patron_id WHERE h.id = $1", &[&id]).await?;
                return Ok(Some(Next::Ready { patron: r.get(0), card: r.get(1), until: r.get(2) }));
            }
        }
    }
    // 兩件同時還回時，各自鎖住不同的預約，不會都給同一個人
    let s = tx.prepare_cached(&format!(
        "SELECT h.id, h.branch_id, b.name FROM hold h JOIN patron p ON p.id = h.patron_id JOIN branch b ON b.id = h.branch_id JOIN loan_rule u ON u.type_id = p.type_id AND u.kind = $3
         WHERE h.record_id = $1 AND h.status = 0 AND (h.want_item IS NULL OR h.want_item = $2) AND {ELIGIBLE} ORDER BY h.id LIMIT 1 FOR UPDATE OF h SKIP LOCKED")).await?;
    let Some(r) = tx.query_opt(&s, &[&record, &item, &kind]).await? else { return Ok(released.then_some(Next::Released)) };
    let id: i64 = r.get(0);
    tx.execute("UPDATE hold SET status = 1, item_id = $2 WHERE id = $1", &[&id, &item]).await?;
    if by.branch.is_none_or(|b| b == r.get::<_, i16>(1)) { ready(tx, id).await.map(Some) } else { Ok(Some(Next::Transfer { branch: r.get(2) })) }
}

async fn ready(tx: &Transaction<'_>, id: i64) -> Res<Next> {
    let r = tx.query_one(
        "UPDATE hold h SET status = 2, ready_until = (next_open(h.branch_id, (now() AT TIME ZONE 'Asia/Taipei')::date + $2::int) + 1)::timestamp AT TIME ZONE 'Asia/Taipei' - interval '1 second'
         FROM patron p, record r, branch b WHERE h.id = $1 AND p.id = h.patron_id AND r.id = h.record_id AND b.id = h.branch_id
         RETURNING p.id, p.name, p.card_no, h.ready_until, r.title, b.name, to_char(h.ready_until AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD')", &[&id, &PICKUP_DAYS]).await?;
    let body = format!("您預約的「{}」可以領取了。\n\n取書地點：{}\n保留到：{}（含當天）\n\n逾期未取會自動取消，由下一位讀者遞補。", r.get::<_, String>(4), r.get::<_, String>(5), r.get::<_, String>(6));
    notice::add(tx, r.get(0), "預約的資料可以領取了", &body).await?;
    Ok(Next::Ready { patron: r.get(1), card: r.get(2), until: r.get(3) })
}

/// 借出時結束相關預約。回傳錯誤表示這件保留給別人
pub async fn on_checkout(tx: &Transaction<'_>, patron: i64, item: i64, record: i64) -> Res<()> {
    let s = tx.prepare_cached("SELECT id, status, patron_id, item_id, want_item FROM hold WHERE item_id = $2 OR (record_id = $3 AND patron_id = $1 AND (want_item IS NULL OR want_item = $2)) FOR UPDATE").await?;
    for r in tx.query(&s, &[&patron, &item, &record]).await? {
        let (id, status, who, held): (i64, i16, Option<i64>, Option<i64>) = (r.get(0), r.get(1), r.get(2), r.get(3));
        if held == Some(item) && status != 3 && who != Some(patron) {
            return Err(Denied("此資料已保留給預約的讀者"));
        }
        if held.is_some_and(|h| h != item) {
            // 借了另一件，原本保留的那件要從預約架取下
            tx.execute("UPDATE hold SET status = 3, patron_id = NULL, ready_until = NULL WHERE id = $1", &[&id]).await?;
        } else {
            tx.execute("DELETE FROM hold WHERE id = $1", &[&id]).await?;
        }
    }
    Ok(())
}

/// SQL 條件：這類讀者借得到這筆書目（item 為 NULL 時不指定冊次），包括訂購中的。參數是 SQL 運算式，不可放使用者輸入
pub fn obtainable(record: &str, kind: &str, item: &str) -> String {
    format!(
        "(EXISTS (SELECT 1 FROM item i JOIN loan_rule u ON u.type_id = {kind} AND u.kind = i.kind WHERE i.record_id = {record} AND i.status IN (0, 2) AND ({item} IS NULL OR i.id = {item}))
          OR ({item} IS NULL AND EXISTS (SELECT 1 FROM purchase_line l JOIN purchase o ON o.id = l.purchase_id JOIN record r ON r.id = l.record_id JOIN loan_rule u ON u.type_id = {kind} AND u.kind = r.kind WHERE l.record_id = {record} AND o.status = 1 AND l.received + l.cancelled < l.qty)))")
}

#[derive(Debug, Serialize)]
pub struct Placed {
    pub id: i64,
    /// 前面還有幾人
    pub ahead: i64,
    pub title: String,
}

pub async fn place(pool: &Pool, by: &By, patron: i64, record: i64, want: Option<i64>, branch: i16) -> Res<Placed> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let p = tx.query_opt(&format!("SELECT p.type_id, {ELIGIBLE}, t.max_holds, (SELECT count(*) FROM hold WHERE patron_id = p.id) FROM patron p JOIN patron_type t ON t.id = p.type_id WHERE p.id = $1 FOR UPDATE OF p"), &[&patron]).await?.ok_or(NotFound("查無此讀者"))?;
    if !p.get::<_, bool>(1) {
        return Err(Denied("借書證已停權或過期，不能預約"));
    }
    if p.get::<_, i64>(3) >= p.get::<_, i32>(2) as i64 {
        return Err(Denied("已達預約上限"));
    }
    let r = tx.query_opt("SELECT title FROM record WHERE id = $1 AND NOT deleted FOR SHARE", &[&record]).await?.ok_or(NotFound("查無此書目"))?;
    if tx.query_opt("SELECT 1 FROM branch WHERE id = $1", &[&branch]).await?.is_none() {
        return Err(Denied("請選擇取書館"));
    }
    let q = tx.query_one(
        &format!("SELECT {}, EXISTS (SELECT 1 FROM loan l JOIN item i ON i.id = l.item_id WHERE l.patron_id = $4 AND i.record_id = $1 AND ($3::bigint IS NULL OR i.id = $3))", obtainable("$1", "$2", "$3::bigint")),
        &[&record, &p.get::<_, i16>(0), &want, &patron]).await?;
    if !q.get::<_, bool>(0) {
        return Err(Denied("沒有可以外借的館藏，不能預約"));
    }
    if q.get(1) {
        return Err(Denied("已經借了這筆資料，不必預約"));
    }
    let id: i64 = tx.query_opt("INSERT INTO hold (record_id, want_item, patron_id, branch_id) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING RETURNING id", &[&record, &want, &patron, &branch]).await?.ok_or(Denied("已經預約過這筆資料"))?.get(0);
    let ahead = tx.query_one("SELECT count(*) FROM hold WHERE record_id = $1 AND id < $2 AND status = 0", &[&record, &id]).await?.get(0);
    auth::log(&tx, by, "hold_add", &record.to_string(), "").await?;
    tx.commit().await?;
    Ok(Placed { id, ahead, title: r.get(0) })
}

/// patron 有值時只能取消自己的
pub async fn cancel(pool: &Pool, by: &By, id: i64, patron: Option<i64>) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let r = tx.query_opt("SELECT record_id FROM hold WHERE id = $1 AND status < 3 AND ($2::bigint IS NULL OR patron_id = $2) FOR UPDATE", &[&id, &patron]).await?.ok_or(NotFound("查無此預約，可能已經取消或領取"))?;
    end(&tx, id).await?;
    auth::log(&tx, by, "hold_cancel", &r.get::<_, i64>(0).to_string(), "").await?;
    Ok(tx.commit().await?)
}

async fn end(tx: &Transaction<'_>, id: i64) -> Result<(), CircError> {
    // 已經有保留的那件：留一列提醒館員取下，掃描後才會輪到下一位
    tx.execute("UPDATE hold SET status = 3, patron_id = NULL, ready_until = NULL WHERE id = $1 AND item_id IS NOT NULL", &[&id]).await?;
    tx.execute("DELETE FROM hold WHERE id = $1 AND item_id IS NULL", &[&id]).await?;
    Ok(())
}

/// 這件不能再借出（註銷、遺失、修復）時，把已保留的預約退回等候
pub async fn release_item(tx: &Transaction<'_>, item: i64) -> Res<()> {
    tx.execute("DELETE FROM hold WHERE item_id = $1 AND status = 3", &[&item]).await?;
    tx.execute("UPDATE hold SET status = 0, item_id = NULL, ready_until = NULL WHERE item_id = $1", &[&item]).await?;
    Ok(())
}

/// 逾期未取的預約自動取消並通知
pub async fn expire(pool: &Pool) -> Res<usize> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let rows = tx.query("SELECT h.id, h.patron_id, r.title, h.record_id FROM hold h JOIN record r ON r.id = h.record_id WHERE h.status = 2 AND h.ready_until < now() ORDER BY h.id LIMIT 500 FOR UPDATE OF h SKIP LOCKED", &[]).await?;
    for r in &rows {
        end(&tx, r.get(0)).await?;
        notice::add(&tx, r.get(1), "預約已逾期取消", &format!("您預約的「{}」超過保留期限仍未領取，已自動取消。如果還需要，請重新預約。", r.get::<_, String>(2))).await?;
        auth::log(&tx, &By::default(), "hold_expire", &r.get::<_, i64>(3).to_string(), "").await?;
    }
    tx.commit().await?;
    Ok(rows.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{catalog, circ::{checkin, checkout, lost, renew, tests::setup}, patron};

    #[tokio::test]
    async fn 預約從排隊到領取() {
        let p = setup("hold").await;
        let c = p.get().await.unwrap();
        let at = |b: i16| By { branch: Some(b), ..Default::default() };
        let id = |card: &'static str| { let c = &c; async move { c.query_one("SELECT id FROM patron WHERE card_no = $1", &[&card]).await.unwrap().get::<_, i64>(0) } };
        let (p1, p2, p3, blocked) = (id("P1").await, id("P2").await, id("P3").await, id("BLOCKED").await);
        // 只留一件可借，方便排隊
        c.batch_execute("UPDATE item SET status = 1 WHERE record_id = 1 AND barcode NOT IN ('B1', 'B2')").await.unwrap();
        checkout(&p, &at(1), "P1", "B1").await.unwrap();
        assert_eq!(place(&p, &at(1), p1, 1, None, 1).await.unwrap_err(), Denied("已經借了這筆資料，不必預約"));
        assert_eq!(place(&p, &at(1), p2, 2, None, 1).await.unwrap_err(), Denied("沒有可以外借的館藏，不能預約"));
        assert!(place(&p, &at(1), blocked, 1, None, 1).await.is_err());
        assert_eq!(place(&p, &at(1), p2, 1, None, 2).await.unwrap().ahead, 0);
        assert_eq!(place(&p, &at(1), p3, 1, None, 1).await.unwrap().ahead, 1);
        assert_eq!(place(&p, &at(1), p2, 1, None, 1).await.unwrap_err(), Denied("已經預約過這筆資料"));
        assert_eq!(renew(&p, &at(1), "B1", None).await.unwrap_err(), Denied("有其他讀者預約，不能續借"));

        // P2 在 2 館取書：1 館還書要送過去，到 2 館掃描才算到館並通知
        assert_eq!(checkin(&p, &at(1), "B1").await.unwrap().next, Some(Next::Transfer { branch: "東區分館".into() }));
        assert_eq!(checkin(&p, &at(1), "B1").await.unwrap().next, Some(Next::Transfer { branch: "東區分館".into() }), "再掃一次結果相同");
        let notes = |who: i64| { let c = &c; async move { c.query_one("SELECT count(*) FROM notice WHERE patron_id = $1", &[&who]).await.unwrap().get::<_, i64>(0) } };
        assert_eq!(notes(p2).await, 0);
        assert!(matches!(checkin(&p, &at(2), "B1").await.unwrap().next, Some(Next::Ready { card, .. }) if card == "P2"));
        assert!(matches!(checkin(&p, &at(2), "B1").await.unwrap().next, Some(Next::Ready { .. })));
        assert_eq!(notes(p2).await, 1, "重複掃描不重複通知");
        assert_eq!(checkout(&p, &at(2), "P3", "B1").await.unwrap_err(), Denied("此資料已保留給預約的讀者"));

        // P2 逾期未取：館員掃描後輪到 P3
        c.batch_execute("UPDATE hold SET ready_until = now() - interval '1 hour' WHERE status = 2").await.unwrap();
        assert_eq!(expire(&p).await.unwrap(), 1);
        assert_eq!((expire(&p).await.unwrap(), notes(p2).await), (0, 2));
        assert_eq!(checkin(&p, &at(2), "B1").await.unwrap().next, Some(Next::Transfer { branch: "總館".into() }));
        assert!(matches!(checkin(&p, &at(1), "B1").await.unwrap().next, Some(Next::Ready { card, .. }) if card == "P3"));
        // P3 改拿架上的另一件：原本保留的那件要取下，不會卡住
        checkout(&p, &at(1), "P3", "B2").await.unwrap();
        assert_eq!(checkin(&p, &at(1), "B1").await.unwrap().next, Some(Next::Released));
        assert_eq!(checkin(&p, &at(1), "B1").await.unwrap_err(), Denied("此資料目前沒有借出紀錄"));
        assert_eq!(c.query_one("SELECT count(*) FROM hold", &[]).await.unwrap().get::<_, i64>(0), 0, "結束的預約不留紀錄");

        // 指定冊次：別冊不能拿來滿足；保留中的館藏改為修復時退回等候
        let b2: i64 = c.query_one("SELECT id FROM item WHERE barcode = 'B2'", &[]).await.unwrap().get(0);
        let h = place(&p, &at(1), p1, 1, Some(b2), 1).await.unwrap().id;
        checkout(&p, &at(1), "P2", "B1").await.unwrap();
        assert_eq!(checkin(&p, &at(1), "B1").await.unwrap().next, None);
        assert!(matches!(checkin(&p, &at(1), "B2").await.unwrap().next, Some(Next::Ready { .. })));
        assert_eq!(catalog::set_deleted(&p, &at(1), 1, true).await.unwrap_err(), Denied("還有讀者預約，不能刪除"));
        let (_, mut i) = catalog::load_item(&c, b2, "").await.unwrap();
        i.status = 2;
        catalog::edit_item(&p, &at(1), b2, &i).await.unwrap();
        assert_eq!(c.query_one("SELECT status FROM hold WHERE id = $1", &[&h]).await.unwrap().get::<_, i16>(0), 0);
        assert!(cancel(&p, &at(1), h, Some(p2)).await.is_err(), "不能取消別人的預約");
        cancel(&p, &at(1), h, Some(p1)).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 同時還回多件不會都給同一人() {
        let p = setup("holdrace").await;
        let by = By { branch: Some(1), ..Default::default() };
        let c = p.get().await.unwrap();
        for n in 1..=10 { checkout(&p, &by, &format!("P{n}"), &format!("B{n}")).await.unwrap(); }
        for n in 11..=16 {
            let id = c.query_one("SELECT id FROM patron WHERE card_no = $1", &[&format!("P{n}")]).await.unwrap().get(0);
            place(&p, &by, id, 1, None, 1).await.unwrap();
        }
        let r = futures_util::future::join_all((1..=10).map(|n| { let (p, by) = (p.clone(), by.clone()); tokio::spawn(async move { checkin(&p, &by, &format!("B{n}")).await.unwrap().next }) })).await;
        let mut cards: Vec<_> = r.into_iter().filter_map(|x| match x.unwrap() { Some(Next::Ready { card, .. }) => Some(card), _ => None }).collect();
        cards.sort();
        assert_eq!(cards, ["P11", "P12", "P13", "P14", "P15", "P16"]);
    }

    #[tokio::test]
    async fn 罰款遺失與通知() {
        let p = setup("fees").await;
        let (c, by) = (p.get().await.unwrap(), By { branch: Some(1), ..Default::default() });
        let p1: i64 = c.query_one("SELECT id FROM patron WHERE card_no = 'P1'", &[]).await.unwrap().get(0);
        for b in ["B1", "B2", "B3"] { checkout(&p, &by, "P1", b).await.unwrap(); }
        assert_eq!(notice::remind(&p).await.unwrap(), 0);
        c.batch_execute("UPDATE loan SET due_at = now() + interval '2 days'").await.unwrap();
        assert_eq!((notice::remind(&p).await.unwrap(), notice::remind(&p).await.unwrap()), (1, 0), "多件合成一則，且只通知一次");
        c.batch_execute("UPDATE loan SET due_at = now() - interval '4 days'").await.unwrap();
        assert_eq!(notice::remind(&p).await.unwrap(), 1);
        let n = c.query_one("SELECT subject, body FROM notice ORDER BY id DESC LIMIT 1", &[]).await.unwrap();
        assert_eq!((n.get::<_, &str>(0), n.get::<_, &str>(1).matches("・紅樓夢").count()), ("借閱資料已逾期", 3));

        assert_eq!(checkin(&p, &by, "B1").await.unwrap().fine, 20);
        c.batch_execute("UPDATE loan SET due_at = now() - interval '400 days'").await.unwrap();
        assert_eq!(checkin(&p, &by, "B2").await.unwrap().fine, 300, "不超過上限");
        lost(&p, &by, "B3", 500).await.unwrap();
        assert_eq!(patron::owed(&c, p1).await.unwrap(), 820);
        assert_eq!(checkout(&p, &by, "P1", "B4").await.unwrap_err(), Denied("未繳費用已達上限，請先繳清"));
        assert_eq!(checkout(&p, &by, "P2", "B3").await.unwrap_err(), Denied("此資料登記為遺失，請交由館員處理"));
        assert!(patron::settle(&p, &by, p1, 821, None).await.is_err());
        assert_eq!(patron::settle(&p, &by, p1, 700, None).await.unwrap(), 120);
        assert!(patron::settle(&p, &by, p1, 120, Some(" ")).await.is_err(), "減免要有原因");
        assert_eq!(patron::settle(&p, &by, p1, 120, Some("館方疏失")).await.unwrap(), 0);
        let t = c.query_one("SELECT sum(amount) FILTER (WHERE waived), sum(amount) FILTER (WHERE NOT waived) FROM fee_tx", &[]).await.unwrap();
        assert_eq!((t.get::<_, i64>(0), t.get::<_, i64>(1)), (120, 700), "帳目要對得起來");
        checkout(&p, &by, "P1", "B4").await.unwrap();
    }
}
