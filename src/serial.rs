//! 期刊：依刊期推算各期、點收與催缺。
use crate::{auth::{self, By}, catalog::{self, Item}, circ::{CircError::{Denied, NotFound}, Res}, marc::taipei_now};
use chrono::{Days, Months, NaiveDate};
use deadpool_postgres::{Pool, Transaction};

/// 編號存進資料庫，只能新增，不能改動
pub const FREQ: [(i16, &str); 10] = [(1, "日刊"), (2, "週刊"), (3, "雙週刊"), (4, "半月刊"), (5, "月刊"), (6, "雙月刊"), (7, "季刊"), (8, "半年刊"), (9, "年刊"), (0, "不定期")];
pub const STATUS: [&str; 4] = ["未到", "已到", "缺期", "未出刊"];
/// 預先列出未來幾天內的期數
const AHEAD: u64 = 45;

pub fn freq_name(f: i16) -> &'static str {
    FREQ.iter().find(|x| x.0 == f).map_or("", |x| x.1)
}

/// 基準日之後第 k 期的預定日。每次都從基準日算起，月底的刊物才不會愈算愈早（1/31 → 2/28 → 3/31）
fn date_at(freq: i16, from: NaiveDate, k: u32) -> Option<NaiveDate> {
    let months = |n: u32| from.checked_add_months(Months::new(n));
    let days = |n: u32| from.checked_add_days(Days::new(n as u64));
    match freq {
        1 => days(k),
        2 => days(k * 7),
        3 => days(k * 14),
        4 => months(k / 2)?.checked_add_days(Days::new((k % 2 * 15) as u64)),
        5 => months(k),
        6 => months(k * 2),
        7 => months(k * 3),
        8 => months(k * 6),
        9 => months(k * 12),
        _ => None,
    }
}

fn next_number(vol: i32, no: i32, per_volume: i16) -> (i32, i32) {
    if per_volume > 0 && no >= per_volume as i32 { (vol + 1, 1) } else { (vol, no + 1) }
}
fn label(vol: i32, no: i32) -> String {
    if vol > 0 { format!("第 {vol} 卷第 {no} 期") } else { format!("第 {no} 期") }
}

#[derive(Debug, Clone, Default)]
pub struct Subscription {
    pub record: i64,
    pub vendor: Option<i32>,
    pub branch: i16,
    pub freq: i16,
    pub per_volume: i16,
    pub claim_days: i16,
    pub vol: i32,
    pub no: i32,
    pub starts: Option<NaiveDate>,
    pub ends: Option<NaiveDate>,
    pub note: String,
}

pub async fn subscribe(pool: &Pool, by: &By, s: &Subscription) -> Res<i32> {
    let starts = s.starts.ok_or(Denied("請填寫第一期的預定出刊日"))?;
    let today = taipei_now().date_naive();
    if starts < today - Days::new(366) || starts > today + Days::new(731) {
        return Err(Denied("第一期的日期要在一年前到兩年後之間；更早的期數請直接登錄館藏"));
    }
    if s.ends.is_some_and(|e| e < starts) {
        return Err(Denied("訂閱結束日不能早於第一期"));
    }
    if !FREQ.iter().any(|f| f.0 == s.freq) || !(0..=400).contains(&s.per_volume) || !(0..=365).contains(&s.claim_days) || !(0..=100_000).contains(&s.vol) || !(1..=1_000_000).contains(&s.no) {
        return Err(Denied("刊期、卷期或催缺天數不正確"));
    }
    if s.per_volume > 0 && (s.vol == 0 || s.no > s.per_volume as i32) {
        return Err(Denied("有設定每卷期數時，要填卷號，且期號不能超過每卷期數"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let r = tx.query_opt(
        "INSERT INTO subscription (record_id, vendor_id, branch_id, freq, per_volume, claim_days, first_vol, first_no, anchor_date, ends_on, note)
         SELECT r.id, (SELECT id FROM vendor WHERE id = $2), b.id, $4, $5, $6, $7, $8, $9, $10, $11 FROM record r, branch b WHERE r.id = $1 AND NOT r.deleted AND b.id = $3 RETURNING id",
        &[&s.record, &s.vendor, &s.branch, &s.freq, &s.per_volume, &s.claim_days, &s.vol, &s.no, &starts, &s.ends, &s.note.trim()]).await?.ok_or(Denied("查無此書目，或沒有選擇館別"))?;
    let id: i32 = r.get(0);
    predict(&tx, id).await?;
    auth::log(&tx, by, "serial_save", &format!("訂閱 {id}"), &format!("書目 {}，{}", s.record, freq_name(s.freq))).await?;
    tx.commit().await?;
    Ok(id)
}

/// 補上到 45 天後為止應有的各期
async fn predict(tx: &Transaction<'_>, id: i32) -> Res<()> {
    let s = tx.query_one("SELECT freq, per_volume, first_vol, first_no, anchor_seq, anchor_date, ends_on, disabled FROM subscription WHERE id = $1 FOR UPDATE", &[&id]).await?;
    let (freq, per): (i16, i16) = (s.get(0), s.get(1));
    if s.get(7) || freq == 0 {
        return Ok(());
    }
    let (anchor_seq, anchor): (i32, NaiveDate) = (s.get(4), s.get(5));
    let until = (taipei_now().date_naive() + Days::new(AHEAD)).min(s.get::<_, Option<NaiveDate>>(6).unwrap_or(NaiveDate::MAX));
    let last = tx.query_opt("SELECT seq, vol, no FROM issue WHERE subscription_id = $1 AND seq IS NOT NULL ORDER BY seq DESC LIMIT 1", &[&id]).await?;
    let (mut seq, (mut vol, mut no)) = match last { Some(r) => (r.get::<_, i32>(0) + 1, next_number(r.get(1), r.get(2), per)), None => (1, (s.get(2), s.get(3))) };
    // 日刊一年多也不過四百期，設上限只是防止設定錯誤時無止境地產生
    for _ in 0..500 {
        let Some(on) = date_at(freq, anchor, (seq - anchor_seq).max(0) as u32).filter(|d| *d <= until) else { break };
        tx.execute("INSERT INTO issue (subscription_id, seq, vol, no, expected_on, label) VALUES ($1, $2, $3, $4, $5, $6)", &[&id, &seq, &vol, &no, &on, &label(vol, no)]).await?;
        seq += 1;
        (vol, no) = next_number(vol, no, per);
    }
    Ok(())
}

/// 背景工作：讓所有訂閱都保持預先列好的狀態
pub async fn predict_all(pool: &Pool) -> Res<()> {
    let mut c = pool.get().await?;
    let ids = c.query("SELECT s.id FROM subscription s WHERE NOT disabled AND freq > 0 AND (ends_on IS NULL OR ends_on > (SELECT coalesce(max(expected_on), '-infinity') FROM issue i WHERE i.subscription_id = s.id AND seq IS NOT NULL)) ORDER BY id", &[]).await?;
    for r in ids {
        let tx = c.transaction().await?;
        predict(&tx, r.get(0)).await?;
        tx.commit().await?;
    }
    Ok(())
}

struct Locked {
    sub: i32,
    seq: Option<i32>,
    status: i16,
    item: Option<i64>,
    label: String,
    record: i64,
    branch: i16,
    kind: i16,
}
async fn lock(tx: &Transaction<'_>, issue: i64) -> Res<Locked> {
    // 先鎖訂閱再鎖期，與推算的順序一致，不會互相等待
    tx.query_opt("SELECT 1 FROM subscription WHERE id = (SELECT subscription_id FROM issue WHERE id = $1) FOR UPDATE", &[&issue]).await?;
    let r = tx.query_opt("SELECT i.subscription_id, i.seq, i.status, i.item_id, i.label, s.record_id, s.branch_id, r.kind FROM issue i JOIN subscription s ON s.id = i.subscription_id JOIN record r ON r.id = s.record_id WHERE i.id = $1 FOR UPDATE OF i", &[&issue]).await?.ok_or(NotFound("查無此期"))?;
    Ok(Locked { sub: r.get(0), seq: r.get(1), status: r.get(2), item: r.get(3), label: r.get(4), record: r.get(5), branch: r.get(6), kind: r.get(7) })
}

/// 點收。有條碼就同時建立館藏，卷期寫進索書號
pub async fn receive(pool: &Pool, by: &By, issue: i64, barcode: &str) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let i = lock(&tx, issue).await?;
    if i.status == 1 {
        return Err(Denied("這一期已經點收過"));
    }
    let barcode = barcode.trim();
    if !barcode.is_empty() {
        let item = Item { branch: i.branch, kind: i.kind, call_no: i.label.clone(), ..Default::default() };
        catalog::insert_items(&tx, by, i.record, &item, &[barcode.to_string()]).await?;
    }
    tx.execute("UPDATE issue SET status = 1, received_on = (now() AT TIME ZONE 'Asia/Taipei')::date, item_id = (SELECT id FROM item WHERE barcode = $2) WHERE id = $1", &[&issue, &barcode]).await?;
    auth::log(&tx, by, "serial_receive", &format!("訂閱 {}", i.sub), &i.label).await?;
    Ok(tx.commit().await?)
}

/// 標記缺期、未出刊，或把誤點的改回未到
pub async fn mark(pool: &Pool, by: &By, issue: i64, status: i16) -> Res<()> {
    if !matches!(status, 0 | 2 | 3) {
        return Err(Denied("狀態不正確"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let i = lock(&tx, issue).await?;
    if i.item.is_some() {
        return Err(Denied("這一期已登錄館藏，請到編目頁修改館藏狀態"));
    }
    tx.execute("UPDATE issue SET status = $2, received_on = NULL WHERE id = $1", &[&issue, &status]).await?;
    auth::log(&tx, by, "serial_edit", &format!("訂閱 {}", i.sub), &format!("{}：{} → {}", i.label, STATUS[i.status as usize], STATUS[status as usize])).await?;
    Ok(tx.commit().await?)
}

/// 改卷期或出刊日，之後各期依此重新推算
pub async fn renumber(pool: &Pool, by: &By, issue: i64, vol: i32, no: i32, on: NaiveDate) -> Res<()> {
    if !(0..=100_000).contains(&vol) || !(1..=1_000_000).contains(&no) {
        return Err(Denied("卷期不正確"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let i = lock(&tx, issue).await?;
    let seq = i.seq.ok_or(Denied("增刊與不定期刊沒有順序，不能重新推算"))?;
    if tx.query_opt("SELECT 1 FROM issue WHERE subscription_id = $1 AND seq > $2 AND (status <> 0 OR claims > 0) LIMIT 1", &[&i.sub, &seq]).await?.is_some() {
        return Err(Denied("後面已有點收或催缺過的期數，不能從這裡重新推算"));
    }
    tx.execute("DELETE FROM issue WHERE subscription_id = $1 AND seq > $2", &[&i.sub, &seq]).await?;
    let new = label(vol, no);
    tx.execute("UPDATE issue SET vol = $2, no = $3, expected_on = $4, label = $5 WHERE id = $1", &[&issue, &vol, &no, &on, &new]).await?;
    tx.execute("UPDATE subscription SET anchor_seq = $2, anchor_date = $3 WHERE id = $1", &[&i.sub, &seq, &on]).await?;
    predict(&tx, i.sub).await?;
    auth::log(&tx, by, "serial_edit", &format!("訂閱 {}", i.sub), &format!("{} → {new}，{on}", i.label)).await?;
    Ok(tx.commit().await?)
}

/// 增刊、特刊或不定期刊
pub async fn extra(pool: &Pool, by: &By, sub: i32, name: &str, on: NaiveDate) -> Res<()> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(Denied("請填寫期別名稱（80 字以內），例如「2026 年增刊」"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    tx.query_opt("INSERT INTO issue (subscription_id, expected_on, label) SELECT id, $2, $3 FROM subscription WHERE id = $1 RETURNING id", &[&sub, &on, &name]).await?.ok_or(NotFound("查無此訂閱"))?;
    auth::log(&tx, by, "serial_edit", &format!("訂閱 {sub}"), &format!("新增 {name}")).await?;
    Ok(tx.commit().await?)
}

/// 記錄已向廠商催缺
pub async fn claim(pool: &Pool, by: &By, issue: i64) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let i = lock(&tx, issue).await?;
    if i.status != 0 {
        return Err(Denied("只有未到的期數可以催缺"));
    }
    tx.execute("UPDATE issue SET claims = claims + 1, claimed_on = (now() AT TIME ZONE 'Asia/Taipei')::date WHERE id = $1", &[&issue]).await?;
    auth::log(&tx, by, "serial_claim", &format!("訂閱 {}", i.sub), &i.label).await?;
    Ok(tx.commit().await?)
}

/// 續訂（改結束日）或停訂
pub async fn update(pool: &Pool, by: &By, sub: i32, ends: Option<NaiveDate>, claim_days: i16, disabled: bool) -> Res<()> {
    if !(0..=365).contains(&claim_days) {
        return Err(Denied("催缺天數要在 0 到 365 之間"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    if tx.execute("UPDATE subscription SET ends_on = $2, claim_days = $3, disabled = $4 WHERE id = $1", &[&sub, &ends, &claim_days, &disabled]).await? == 0 {
        return Err(NotFound("查無此訂閱"));
    }
    // 結束日提前或停訂時，後面還沒到的預定期數不再等
    tx.execute("DELETE FROM issue WHERE subscription_id = $1 AND seq IS NOT NULL AND status = 0 AND claims = 0 AND (expected_on > $2 OR ($3 AND expected_on > (now() AT TIME ZONE 'Asia/Taipei')::date))", &[&sub, &ends, &disabled]).await?;
    predict(&tx, sub).await?;
    auth::log(&tx, by, "serial_save", &format!("訂閱 {sub}"), &format!("結束日 {}{}", ends.map_or("未定".into(), |e| e.to_string()), if disabled { "，停訂" } else { "" })).await?;
    Ok(tx.commit().await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circ::tests::setup;

    #[test]
    fn 刊期推算() {
        let d = |s: &str| s.parse::<NaiveDate>().unwrap();
        let run = |f, from: &str, n| (0..n).map(|k| date_at(f, d(from), k).unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(run(5, "2026-01-31", 4), ["2026-01-31", "2026-02-28", "2026-03-31", "2026-04-30"], "月底不會愈算愈早");
        assert_eq!(run(4, "2026-01-01", 4), ["2026-01-01", "2026-01-16", "2026-02-01", "2026-02-16"]);
        assert_eq!(run(7, "2026-11-15", 3), ["2026-11-15", "2027-02-15", "2027-05-15"]);
        assert_eq!(run(9, "2024-02-29", 3), ["2024-02-29", "2025-02-28", "2026-02-28"]);
        assert_eq!(date_at(0, d("2026-01-01"), 1), None);
        assert_eq!((next_number(3, 12, 12), next_number(3, 11, 12), next_number(0, 500, 0)), ((4, 1), (3, 12), (0, 501)));
        assert_eq!((label(4, 1), label(0, 501)), ("第 4 卷第 1 期".into(), "第 501 期".into()));
    }

    #[tokio::test]
    async fn 點收催缺與改號() {
        let p = setup("serial").await;
        let (c, by, today) = (p.get().await.unwrap(), By::default(), taipei_now().date_naive());
        c.batch_execute("INSERT INTO record (id, kind, title, source, control_no) VALUES (9, 2, '某週刊', 't', '9')").await.unwrap();
        let s = Subscription { record: 9, branch: 1, freq: 2, per_volume: 4, claim_days: 7, vol: 10, no: 3, starts: Some(today - Days::new(21)), ..Default::default() };
        assert!(subscribe(&p, &by, &Subscription { no: 5, ..s.clone() }).await.is_err());
        assert!(subscribe(&p, &by, &Subscription { starts: Some(today - Days::new(3000)), ..s.clone() }).await.is_err());
        let id = subscribe(&p, &by, &s).await.unwrap();
        let all = async || c.query("SELECT id, label, expected_on, status FROM issue ORDER BY seq NULLS LAST", &[]).await.unwrap().iter().map(|r| (r.get::<_, i64>(0), r.get::<_, String>(1), r.get::<_, NaiveDate>(2), r.get::<_, i16>(3))).collect::<Vec<_>>();
        let v = all().await;
        assert_eq!(v.iter().take(4).map(|x| x.1.as_str()).collect::<Vec<_>>(), ["第 10 卷第 3 期", "第 10 卷第 4 期", "第 11 卷第 1 期", "第 11 卷第 2 期"]);
        assert_eq!((v.len(), v.last().unwrap().2), (10, today + Days::new(42)), "列到 45 天內");
        predict_all(&p).await.unwrap();
        assert_eq!(all().await.len(), 10, "重複執行不會多出來");

        receive(&p, &by, v[0].0, "J1").await.unwrap();
        assert!(receive(&p, &by, v[0].0, "J2").await.is_err(), "不能重複點收");
        assert!(receive(&p, &by, v[1].0, "J1").await.is_err(), "條碼重複時不算點收");
        let i = c.query_one("SELECT call_no, kind FROM item WHERE barcode = 'J1'", &[]).await.unwrap();
        assert_eq!((i.get::<_, &str>(0), i.get::<_, i16>(1)), ("第 10 卷第 3 期", 2));
        assert!(mark(&p, &by, v[0].0, 0).await.is_err());
        receive(&p, &by, v[1].0, "").await.unwrap();
        mark(&p, &by, v[1].0, 0).await.unwrap();
        claim(&p, &by, v[1].0).await.unwrap();

        // 第 3 期起停刊兩週並改號
        assert!(renumber(&p, &by, v[0].0, 1, 1, today).await.is_err(), "後面已有處理過的期數");
        renumber(&p, &by, v[2].0, 20, 4, today + Days::new(7)).await.unwrap();
        let w = all().await;
        assert_eq!((w[2].1.as_str(), w[3].1.as_str(), w[3].2), ("第 20 卷第 4 期", "第 21 卷第 1 期", today + Days::new(14)));
        extra(&p, &by, id, "增刊", today).await.unwrap();
        update(&p, &by, id, Some(today + Days::new(14)), 7, false).await.unwrap();
        assert_eq!(all().await.iter().map(|x| x.1.as_str()).collect::<Vec<_>>(), ["第 10 卷第 3 期", "第 10 卷第 4 期", "第 20 卷第 4 期", "第 21 卷第 1 期", "增刊"]);
        update(&p, &by, id, None, 7, false).await.unwrap();
        assert!(all().await.len() > 6, "續訂後繼續推算");
        update(&p, &by, id, None, 7, true).await.unwrap();
        assert!(all().await.iter().all(|x| x.2 <= today), "停訂後不再等未來的期數");
    }
}
