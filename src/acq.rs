//! 採購：預算、訂單、驗收、核銷與讀者薦購。
use crate::{auth::{self, By}, catalog::{self, Item}, circ::{CircError::{Denied, Invalid, NotFound}, Res}, notice};
use chrono::NaiveDate;
use deadpool_postgres::{GenericClient, Pool, Transaction};

pub const STATUS: [&str; 4] = ["草稿", "已下訂", "結案", "作廢"];

#[derive(Debug, Clone)]
pub struct Fund {
    pub id: i32,
    pub year: i16,
    pub name: String,
    pub amount: i64,
    /// 已下訂但還沒核銷的預估金額
    pub committed: i64,
    pub spent: i64,
}
impl Fund {
    pub fn left(&self) -> i64 {
        self.amount - self.committed - self.spent
    }
}

pub async fn funds(c: &impl GenericClient, year: Option<i16>) -> Res<Vec<Fund>> {
    let rows = c.query(
        "SELECT f.id, f.year, f.name, f.amount,
                (SELECT coalesce(sum((l.qty - l.cancelled - l.invoiced)::bigint * l.price), 0)::bigint FROM purchase_line l JOIN purchase p ON p.id = l.purchase_id WHERE l.fund_id = f.id AND p.status = 1),
                (SELECT coalesce(sum(i.amount), 0)::bigint FROM invoice_line i WHERE i.fund_id = f.id)
         FROM fund f WHERE $1::smallint IS NULL OR f.year = $1 ORDER BY f.year DESC, f.name", &[&year]).await?;
    Ok(rows.iter().map(|r| Fund { id: r.get(0), year: r.get(1), name: r.get(2), amount: r.get(3), committed: r.get(4), spent: r.get(5) }).collect())
}

pub async fn save_fund(pool: &Pool, by: &By, id: Option<i32>, year: i16, name: &str, amount: i64) -> Res<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 50 || !(2000..=2100).contains(&year) || !(0..=100_000_000_000).contains(&amount) {
        return Err(Denied("請填寫西元年度、名稱（50 字以內）與金額"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let n = match id {
        None => tx.execute("INSERT INTO fund (year, name, amount) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING", &[&year, &name, &amount]).await?,
        Some(id) => tx.execute("UPDATE fund SET amount = $2 WHERE id = $1", &[&id, &amount]).await?,
    };
    if n == 0 {
        return Err(Denied("同年度已有同名的預算"));
    }
    auth::log(&tx, by, "fund_save", name, &format!("{year} 年度 {amount} 元")).await?;
    Ok(tx.commit().await?)
}

pub async fn save_vendor(pool: &Pool, by: &By, id: Option<i32>, name: &str, contact: &str, note: &str, disabled: bool) -> Res<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 100 || contact.chars().count() > 500 || note.chars().count() > 2000 {
        return Err(Denied("請填寫廠商名稱（100 字以內）"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let dup = tx.query_opt("SELECT 1 FROM vendor WHERE name = $1 AND id IS DISTINCT FROM $2", &[&name, &id]).await?;
    if dup.is_some() {
        return Err(Denied("已有同名的廠商"));
    }
    match id {
        None => tx.execute("INSERT INTO vendor (name, contact, note, disabled) VALUES ($1, $2, $3, $4)", &[&name, &contact.trim(), &note.trim(), &disabled]).await?,
        Some(id) => tx.execute("UPDATE vendor SET name = $2, contact = $3, note = $4, disabled = $5 WHERE id = $1", &[&id, &name, &contact.trim(), &note.trim(), &disabled]).await?,
    };
    auth::log(&tx, by, "vendor_save", name, "").await?;
    Ok(tx.commit().await?)
}

pub async fn create(pool: &Pool, by: &By, vendor: i32) -> Res<i64> {
    let c = pool.get().await?;
    let r = c.query_opt("INSERT INTO purchase (vendor_id, staff_id) SELECT id, $2 FROM vendor WHERE id = $1 AND NOT disabled RETURNING id", &[&vendor, &by.staff]).await?;
    Ok(r.ok_or(Denied("請選擇廠商"))?.get(0))
}

/// 鎖住訂單並確認狀態
async fn lock(tx: &Transaction<'_>, id: i64, status: i16, why: &'static str) -> Res<i32> {
    let r = tx.query_opt("SELECT status, vendor_id FROM purchase WHERE id = $1 FOR UPDATE", &[&id]).await?.ok_or(NotFound("查無此訂單"))?;
    if r.get::<_, i16>(0) == status { Ok(r.get(1)) } else { Err(Denied(why)) }
}
const NOT_DRAFT: &str = "已下訂的訂單不能修改內容，可以取消尚未到貨的數量";
const NOT_OPEN: &str = "訂單不是「已下訂」狀態";

#[derive(Debug, Clone, Default)]
pub struct Line {
    pub record: i64,
    pub fund: i32,
    pub branch: i16,
    pub qty: i32,
    pub price: i32,
}

pub fn check_line(l: &Line) -> Res<()> {
    if !(1..=10_000).contains(&l.qty) || !(0..=10_000_000).contains(&l.price) { Err(Denied("數量要在 1 到 10,000 之間，單價要在 0 到 10,000,000 元之間")) } else { Ok(()) }
}

pub async fn add_line(pool: &Pool, order: i64, l: &Line) -> Res<()> {
    check_line(l)?;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    lock(&tx, order, 0, NOT_DRAFT).await?;
    let n = tx.execute(
        "INSERT INTO purchase_line (purchase_id, record_id, fund_id, branch_id, qty, price) SELECT $1, r.id, f.id, b.id, $5, $6 FROM record r, fund f, branch b WHERE r.id = $2 AND NOT r.deleted AND f.id = $3 AND b.id = $4",
        &[&order, &l.record, &l.fund, &l.branch, &l.qty, &l.price]).await?;
    if n == 0 {
        return Err(Denied("查無此書目，或沒有選擇預算與館別"));
    }
    Ok(tx.commit().await?)
}

pub async fn remove_line(pool: &Pool, order: i64, line: i64) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    lock(&tx, order, 0, NOT_DRAFT).await?;
    tx.execute("DELETE FROM purchase_line WHERE id = $1 AND purchase_id = $2", &[&line, &order]).await?;
    Ok(tx.commit().await?)
}

/// 下訂。預算不足時拒絕，除非明確同意超支
pub async fn place(pool: &Pool, by: &By, order: i64, expected: Option<NaiveDate>, over: bool) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    lock(&tx, order, 0, "這張訂單已經下訂或作廢").await?;
    // 先鎖住用到的預算，兩張訂單同時下訂時才不會一起通過檢查
    let ids: Vec<i32> = tx.query("SELECT id FROM fund WHERE id IN (SELECT fund_id FROM purchase_line WHERE purchase_id = $1) ORDER BY id FOR UPDATE", &[&order]).await?.iter().map(|r| r.get(0)).collect();
    if ids.is_empty() {
        return Err(Denied("訂單還沒有任何品項"));
    }
    tx.execute("UPDATE purchase SET status = 1, ordered_on = (now() AT TIME ZONE 'Asia/Taipei')::date, expected_on = $2 WHERE id = $1", &[&order, &expected]).await?;
    let short: Vec<_> = funds(&tx, None).await?.into_iter().filter(|f| ids.contains(&f.id) && f.left() < 0).map(|f| format!("「{}」超支 {} 元", f.name, -f.left())).collect();
    if !short.is_empty() && !over {
        return Err(Invalid(format!("預算不足：{}。如果確定要下訂，請勾選同意超支", short.join("、"))));
    }
    auth::log(&tx, by, "order_place", &format!("訂單 {order}"), &if short.is_empty() { String::new() } else { format!("同意超支：{}", short.join("、")) }).await?;
    Ok(tx.commit().await?)
}

/// 全部到貨（或取消）且全部核銷後自動結案
async fn close_if_done(tx: &Transaction<'_>, order: i64) -> Res<()> {
    tx.execute("UPDATE purchase SET status = 2 WHERE id = $1 AND status = 1 AND NOT EXISTS (SELECT 1 FROM purchase_line WHERE purchase_id = $1 AND (received + cancelled < qty OR invoiced + cancelled < qty))", &[&order]).await?;
    Ok(())
}

/// 到貨驗收：依條碼建立館藏。回傳等候這筆書目的預約人數
pub async fn receive(pool: &Pool, by: &By, order: i64, line: i64, barcodes: &[String]) -> Res<i64> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    lock(&tx, order, 1, NOT_OPEN).await?;
    let l = tx.query_opt("SELECT l.record_id, l.branch_id, r.kind, l.qty - l.received - l.cancelled FROM purchase_line l JOIN record r ON r.id = l.record_id WHERE l.id = $1 AND l.purchase_id = $2", &[&line, &order]).await?.ok_or(NotFound("查無此品項"))?;
    if barcodes.len() as i32 > l.get::<_, i32>(3) {
        return Err(Denied("條碼數量超過尚未到貨的數量"));
    }
    let record: i64 = l.get(0);
    catalog::insert_items(&tx, by, record, &Item { branch: l.get(1), kind: l.get(2), ..Default::default() }, barcodes).await?;
    tx.execute("UPDATE purchase_line SET received = received + $2 WHERE id = $1", &[&line, &(barcodes.len() as i32)]).await?;
    close_if_done(&tx, order).await?;
    auth::log(&tx, by, "order_receive", &format!("訂單 {order}"), &format!("書目 {record}，{} 件", barcodes.len())).await?;
    let waiting = tx.query_one("SELECT count(*) FROM hold WHERE record_id = $1 AND status = 0", &[&record]).await?.get(0);
    tx.commit().await?;
    Ok(waiting)
}

/// 取消品項中尚未到貨也尚未核銷的數量
pub async fn cancel_line(pool: &Pool, by: &By, order: i64, line: i64) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    lock(&tx, order, 1, NOT_OPEN).await?;
    let r = tx.query_opt("UPDATE purchase_line SET cancelled = qty - greatest(received, invoiced) WHERE id = $1 AND purchase_id = $2 AND qty - cancelled > greatest(received, invoiced) RETURNING cancelled, record_id", &[&line, &order]).await?.ok_or(Denied("沒有可以取消的數量"))?;
    close_if_done(&tx, order).await?;
    auth::log(&tx, by, "order_cancel", &format!("訂單 {order}"), &format!("書目 {}，取消 {} 件", r.get::<_, i64>(1), r.get::<_, i32>(0))).await?;
    Ok(tx.commit().await?)
}

pub async fn void(pool: &Pool, by: &By, order: i64) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    lock(&tx, order, 0, "已下訂的訂單不能作廢，請逐項取消").await?;
    tx.execute("UPDATE purchase SET status = 3 WHERE id = $1", &[&order]).await?;
    auth::log(&tx, by, "order_cancel", &format!("訂單 {order}"), "作廢草稿").await?;
    Ok(tx.commit().await?)
}

async fn invoice(tx: &Transaction<'_>, vendor: i32, number: &str, on: NaiveDate) -> Res<i64> {
    let number = number.trim();
    if number.is_empty() || number.chars().count() > 50 {
        return Err(Denied("請填寫發票或單據號碼"));
    }
    Ok(tx.query_one("INSERT INTO invoice (vendor_id, number, on_date) VALUES ($1, $2, $3) ON CONFLICT (vendor_id, number) DO UPDATE SET number = excluded.number RETURNING id", &[&vendor, &number, &on]).await?.get(0))
}

/// 核銷訂單：每個品項的（編號, 數量, 實付總額）
pub async fn pay(pool: &Pool, by: &By, order: i64, number: &str, on: NaiveDate, lines: &[(i64, i32, i64)]) -> Res<()> {
    if lines.is_empty() || lines.iter().any(|l| l.1 < 1 || !(0..=10_000_000_000).contains(&l.2)) {
        return Err(Denied("請至少填一個品項的數量與實付金額"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let vendor = lock(&tx, order, 1, NOT_OPEN).await?;
    let inv = invoice(&tx, vendor, number, on).await?;
    for (line, qty, amount) in lines {
        let r = tx.query_opt("UPDATE purchase_line SET invoiced = invoiced + $3 WHERE id = $1 AND purchase_id = $2 AND invoiced + cancelled + $3 <= qty RETURNING fund_id", &[line, &order, qty]).await?.ok_or(Denied("核銷數量超過訂購數量，可能已經核銷過"))?;
        tx.execute("INSERT INTO invoice_line (invoice_id, line_id, fund_id, staff_id, qty, amount) VALUES ($1, $2, $3, $4, $5, $6)", &[&inv, line, &r.get::<_, i32>(0), &by.staff, qty, amount]).await?;
    }
    close_if_done(&tx, order).await?;
    auth::log(&tx, by, "order_pay", &format!("訂單 {order}"), &format!("單據 {}，{} 元", number.trim(), lines.iter().map(|l| l.2).sum::<i64>())).await?;
    Ok(tx.commit().await?)
}

/// 沒有訂單的支出，例如期刊訂費、資料庫授權；負數表示退款
pub async fn spend(pool: &Pool, by: &By, fund: i32, vendor: i32, number: &str, on: NaiveDate, amount: i64, note: &str) -> Res<()> {
    if amount == 0 || amount.abs() > 10_000_000_000 || note.trim().is_empty() || note.chars().count() > 200 {
        return Err(Denied("請填寫金額與用途（200 字以內）"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let name: String = tx.query_opt("SELECT name FROM fund WHERE id = $1 FOR UPDATE", &[&fund]).await?.ok_or(Denied("請選擇預算"))?.get(0);
    if tx.query_opt("SELECT 1 FROM vendor WHERE id = $1", &[&vendor]).await?.is_none() {
        return Err(Denied("請選擇廠商"));
    }
    let inv = invoice(&tx, vendor, number, on).await?;
    tx.execute("INSERT INTO invoice_line (invoice_id, fund_id, staff_id, amount, note) VALUES ($1, $2, $3, $4, $5)", &[&inv, &fund, &by.staff, &amount, &note.trim()]).await?;
    auth::log(&tx, by, "fund_spend", &name, &format!("單據 {}，{amount} 元：{}", number.trim(), note.trim())).await?;
    Ok(tx.commit().await?)
}

// ---- 薦購 ----

pub async fn suggest(pool: &Pool, by: &By, patron: i64, title: &str, author: &str, number: &str, reason: &str) -> Res<()> {
    let v = [title.trim(), author.trim(), number.trim(), reason.trim()];
    if v[0].is_empty() || v[0].chars().count() > 300 || v[1].chars().count() > 200 || v[2].len() > 30 || v[3].chars().count() > 500 {
        return Err(Denied("請填寫題名（300 字以內），推薦理由最多 500 字"));
    }
    if !v[2].is_empty() && !crate::marc::valid_number(v[2]) {
        return Err(Denied("ISBN 或 ISSN 不正確，不確定時可以留空"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    // 鎖住讀者，避免同時送出而超過上限
    tx.query_opt("SELECT 1 FROM patron WHERE id = $1 AND NOT blocked FOR UPDATE", &[&patron]).await?.ok_or(Denied("借書證已停權，不能薦購"))?;
    if tx.query_one("SELECT count(*) FROM suggestion WHERE patron_id = $1 AND status = 0", &[&patron]).await?.get::<_, i64>(0) >= 10 {
        return Err(Denied("還有 10 筆薦購等待審核，請等館員回覆後再送"));
    }
    tx.execute("INSERT INTO suggestion (patron_id, title, author, number, reason) VALUES ($1, $2, $3, $4, $5)", &[&patron, &v[0], &v[1], &v[2], &v[3]]).await?;
    auth::log(&tx, by, "suggest", v[0], "").await?;
    Ok(tx.commit().await?)
}

pub async fn answer(pool: &Pool, by: &By, id: i64, accept: bool, reply: &str) -> Res<()> {
    let reply = reply.trim();
    if reply.chars().count() > 500 || (!accept && reply.is_empty()) {
        return Err(Denied("婉拒時請說明原因（500 字以內）"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let status = if accept { 1i16 } else { 2 };
    let r = tx.query_opt("UPDATE suggestion SET status = $2, reply = $3 WHERE id = $1 AND status = 0 RETURNING patron_id, title", &[&id, &status, &reply]).await?.ok_or(Denied("這筆薦購已經處理過"))?;
    let title: String = r.get(1);
    let mut body = format!("您推薦的「{title}」{}", if accept { "，本館同意採購。" } else { "，本館這次沒有採購。" });
    if !reply.is_empty() {
        body += &format!("\n\n館員回覆：{reply}");
    }
    notice::add(&tx, r.get(0), "薦購結果", &body).await?;
    auth::log(&tx, by, "suggest_reply", &title, if accept { "同意" } else { "婉拒" }).await?;
    Ok(tx.commit().await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{circ::{self, tests::setup}, hold};

    #[tokio::test]
    async fn 從下訂到結案() {
        let p = setup("acq").await;
        let by = By { branch: Some(1), ..Default::default() };
        let today = crate::marc::taipei_now().date_naive();
        save_vendor(&p, &by, None, "三民", "", "", false).await.unwrap();
        assert!(save_vendor(&p, &by, None, " 三民 ", "", "", false).await.is_err());
        save_fund(&p, &by, None, 2026, "圖書", 1000).await.unwrap();
        assert!(save_fund(&p, &by, None, 2026, "圖書", 1).await.is_err());
        let c = p.get().await.unwrap();
        let fund = async || funds(&p.get().await.unwrap(), Some(2026)).await.unwrap().remove(0);
        let f = fund().await.id;
        // 還沒有任何館藏的新書
        c.batch_execute("INSERT INTO record (id, kind, title, source, control_no) VALUES (9, 1, '新書', 't', '9')").await.unwrap();
        let o = create(&p, &by, 1).await.unwrap();
        assert!(place(&p, &by, o, None, false).await.is_err(), "空訂單不能下訂");
        let l = Line { record: 9, fund: f, branch: 2, qty: 3, price: 400 };
        assert!(add_line(&p, o, &Line { qty: 0, ..l.clone() }).await.is_err());
        assert!(add_line(&p, o, &Line { record: 999, ..l.clone() }).await.is_err());
        add_line(&p, o, &l).await.unwrap();
        assert_eq!(fund().await.committed, 0, "草稿不占預算");
        assert!(matches!(place(&p, &by, o, None, false).await, Err(Invalid(m)) if m.contains("超支 200 元")));
        let reader: i64 = c.query_one("SELECT id FROM patron WHERE card_no = 'P1'", &[]).await.unwrap().get(0);
        assert!(hold::place(&p, &by, reader, 9, None, 2).await.is_err());
        place(&p, &by, o, Some(today), true).await.unwrap();
        assert_eq!((fund().await.committed, fund().await.left()), (1200, -200));
        assert!(add_line(&p, o, &l).await.is_err() && void(&p, &by, o).await.is_err());
        hold::place(&p, &by, reader, 9, None, 2).await.expect("訂購中的新書可以預約");
        assert_eq!(catalog::set_deleted(&p, &by, 9, true).await.unwrap_err(), Denied("還有讀者預約，不能刪除"));

        let line: i64 = c.query_one("SELECT id FROM purchase_line", &[]).await.unwrap().get(0);
        let codes = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(receive(&p, &by, o, line, &codes(&["A1", "A2", "A3", "A4"])).await.is_err());
        assert!(receive(&p, &by, o, line, &codes(&["A1", "B1"])).await.is_err(), "條碼重複時整批取消");
        assert_eq!(receive(&p, &by, o, line, &codes(&["A1", "A2"])).await.unwrap(), 1);
        assert!(matches!(circ::checkin(&p, &By { branch: Some(2), ..Default::default() }, "A1").await.unwrap().next, Some(hold::Next::Ready { .. })), "新書到館後掃描即保留給讀者");
        pay(&p, &by, o, "INV-1", today, &[(line, 2, 700)]).await.unwrap();
        assert_eq!((fund().await.committed, fund().await.spent), (400, 700));
        assert!(pay(&p, &by, o, "INV-1", today, &[(line, 2, 700)]).await.is_err(), "不能重複核銷");
        cancel_line(&p, &by, o, line).await.unwrap();
        assert!(cancel_line(&p, &by, o, line).await.is_err());
        assert_eq!(c.query_one("SELECT status FROM purchase", &[]).await.unwrap().get::<_, i16>(0), 2, "到齊並核銷後自動結案");
        spend(&p, &by, f, 1, "INV-2", today, -100, "退款").await.unwrap();
        assert_eq!((fund().await.committed, fund().await.spent), (0, 600));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 同時下訂不會一起通過預算檢查() {
        let p = setup("acqrace").await;
        let by = By::default();
        save_vendor(&p, &by, None, "甲", "", "", false).await.unwrap();
        save_fund(&p, &by, None, 2026, "圖書", 1000).await.unwrap();
        let mut ids = vec![];
        for _ in 0..8 {
            let o = create(&p, &by, 1).await.unwrap();
            add_line(&p, o, &Line { record: 1, fund: 1, branch: 1, qty: 1, price: 400 }).await.unwrap();
            ids.push(o);
        }
        let r = futures_util::future::join_all(ids.into_iter().map(|o| { let p = p.clone(); tokio::spawn(async move { place(&p, &By::default(), o, None, false).await.is_ok() }) })).await;
        assert_eq!(r.into_iter().filter(|x| *x.as_ref().unwrap()).count(), 2);
    }

    #[tokio::test]
    async fn 薦購與回覆() {
        let p = setup("suggest").await;
        let (c, by) = (p.get().await.unwrap(), By::default());
        assert!(suggest(&p, &by, 1, " ", "", "", "").await.is_err());
        assert!(suggest(&p, &by, 1, "書", "", "123", "").await.is_err());
        for _ in 0..10 { suggest(&p, &by, 1, "想看的書", "某人", "", "").await.unwrap(); }
        assert!(suggest(&p, &by, 1, "第十一本", "", "", "").await.is_err());
        assert!(answer(&p, &by, 1, false, "").await.is_err(), "婉拒要有理由");
        answer(&p, &by, 1, true, "已下訂").await.unwrap();
        assert!(answer(&p, &by, 1, false, "x").await.is_err());
        let n = c.query_one("SELECT body FROM notice WHERE patron_id = 1", &[]).await.unwrap();
        assert!(n.get::<_, &str>(0).contains("同意採購") && n.get::<_, &str>(0).contains("已下訂"));
    }
}
