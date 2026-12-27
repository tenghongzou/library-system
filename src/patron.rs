//! 讀者：資料管理、登入、費用。
use crate::{auth::{self, By, Who}, circ::{CircError::{Denied, Internal, NotFound}, Res}};
use deadpool_postgres::{GenericClient, Pool, Transaction};
use std::net::IpAddr;
use tokio_postgres::error::SqlState;

/// 登入中的讀者
#[derive(Debug, Clone)]
pub struct Reader {
    pub id: i64,
    pub card: String,
    pub name: String,
    pub must_change: bool,
    pub by: By,
    pub token: Vec<u8>,
}

pub async fn login(pool: &Pool, card: &str, pw: String, ip: Option<IpAddr>) -> Res<Option<String>> {
    let card = card.trim();
    let Some((id, h)) = auth::verify(pool, Who::Patron, card, pw).await? else {
        let c = pool.get().await?;
        if c.query_opt("SELECT 1 FROM patron WHERE card_no = $1", &[&card]).await?.is_some() {
            auth::log(&c, &By { ip, via: Some("讀者自助".into()), ..Default::default() }, "login_fail", card, "").await?;
        }
        return Ok(None);
    };
    let token = auth::new_token()?;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    if tx.execute("UPDATE patron SET failed = 0, locked_until = NULL WHERE id = $1 AND pw_hash = $2", &[&id, &h]).await? == 0 {
        return Ok(None);
    }
    tx.execute("INSERT INTO patron_session (token_hash, patron_id) VALUES ($1, $2)", &[&auth::digest(&token), &id]).await?;
    tx.commit().await?;
    Ok(Some(token))
}

pub async fn session(pool: &Pool, token: &str, ip: Option<IpAddr>) -> Res<Option<Reader>> {
    let (c, token) = (pool.get().await?, auth::digest(token));
    let s = c.prepare_cached(&format!("SELECT p.id, p.card_no, p.name, p.must_change, s.last_seen < now() - interval '1 minute' FROM patron_session s JOIN patron p ON p.id = s.patron_id WHERE token_hash = $1 AND {}", auth::ALIVE)).await?;
    let Some(r) = c.query_opt(&s, &[&token]).await? else { return Ok(None) };
    if r.get(4) {
        c.execute("UPDATE patron_session SET last_seen = now() WHERE token_hash = $1", &[&token]).await?;
    }
    Ok(Some(Reader { id: r.get(0), card: r.get(1), name: r.get(2), must_change: r.get(3), by: By { ip, via: Some("讀者自助".into()), ..Default::default() }, token }))
}

/// 借書證目前有效
pub async fn active(pool: &Pool, token: &str) -> Res<bool> {
    let r = pool.get().await?.query_opt("SELECT NOT p.blocked AND p.expires >= (now() AT TIME ZONE 'Asia/Taipei')::date FROM patron_session s JOIN patron p ON p.id = s.patron_id WHERE token_hash = $1", &[&auth::digest(token)]).await?;
    Ok(r.is_some_and(|r| r.get(0)))
}

pub async fn logout(pool: &Pool, r: &Reader) -> Res<()> {
    pool.get().await?.execute("DELETE FROM patron_session WHERE token_hash = $1", &[&r.token]).await?;
    Ok(())
}

pub async fn change_password(pool: &Pool, r: &Reader, old: String, new: String) -> Res<()> {
    auth::check_password(&new, &r.card, 8)?;
    if old == new {
        return Err(Denied("新密碼不能和目前的密碼相同"));
    }
    let (id, h) = auth::verify(pool, Who::Patron, &r.card, old).await?.ok_or(Denied("目前的密碼不正確，或帳號因多次輸入錯誤暫時鎖定"))?;
    let new = auth::hash(new).await?;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    if tx.execute("UPDATE patron SET pw_hash = $1, must_change = false, failed = 0, locked_until = NULL WHERE id = $2 AND pw_hash = $3", &[&new, &id, &h]).await? == 0 {
        return Err(Denied("密碼剛才已被變更，請重新登入"));
    }
    tx.execute("DELETE FROM patron_session WHERE patron_id = $1 AND token_hash <> $2", &[&id, &r.token]).await?;
    Ok(tx.commit().await?)
}

/// 自助機上輸入的密碼是否正確
pub async fn check_pin(pool: &Pool, card: &str, pw: String) -> Res<bool> {
    let Some((id, _)) = auth::verify(pool, Who::Patron, card, pw).await? else { return Ok(false) };
    pool.get().await?.execute("UPDATE patron SET failed = 0, locked_until = NULL WHERE id = $1", &[&id]).await?;
    Ok(true)
}

#[derive(Default, Clone, Debug)]
pub struct Profile {
    pub card: String,
    pub name: String,
    pub kind: i16,
    pub expires: Option<chrono::NaiveDate>,
    pub email: String,
    pub blocked: bool,
}

pub fn check_email(e: &str) -> Res<Option<&str>> {
    let e = e.trim();
    if e.is_empty() {
        return Ok(None);
    }
    if e.len() > 254 || e.parse::<lettre::Address>().is_err() { Err(Denied("Email 格式不正確")) } else { Ok(Some(e)) }
}

/// id 為 None 時新增
pub async fn save(pool: &Pool, by: &By, id: Option<i64>, p: &Profile) -> Res<i64> {
    let (card, name) = (p.card.trim(), p.name.trim());
    if !(1..=40).contains(&card.len()) || !card.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Denied("借書證號只能用英文、數字與符號，不含空格，最長 40 個字元"));
    }
    if name.is_empty() || name.chars().count() > 50 {
        return Err(Denied("姓名要 1 到 50 個字"));
    }
    let (expires, email) = (p.expires.ok_or(Denied("請填寫有效期限"))?, check_email(&p.email)?);
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let unique = |e: tokio_postgres::Error| match e.code() {
        Some(x) if *x == SqlState::UNIQUE_VIOLATION => Denied("這個借書證號已經有人使用"),
        Some(x) if *x == SqlState::FOREIGN_KEY_VIOLATION => Denied("請選擇讀者類型"),
        _ => e.into(),
    };
    let id = match id {
        None => tx.query_one("INSERT INTO patron (card_no, name, type_id, expires, email, blocked) VALUES ($1, $2, $3, $4, $5, $6) RETURNING id", &[&card, &name, &p.kind, &expires, &email, &p.blocked]).await.map_err(unique)?.get(0),
        Some(id) => {
            if tx.execute("UPDATE patron SET card_no = $2, name = $3, type_id = $4, expires = $5, email = $6, blocked = $7 WHERE id = $1", &[&id, &card, &name, &p.kind, &expires, &email, &p.blocked]).await.map_err(unique)? == 0 {
                return Err(NotFound("查無此讀者"));
            }
            id
        }
    };
    auth::log(&tx, by, "patron_save", card, if p.blocked { "停權" } else { "" }).await?;
    tx.commit().await?;
    Ok(id)
}

/// 換成臨時密碼並登出所有裝置
pub async fn reset(pool: &Pool, by: &By, id: i64) -> Res<(String, String)> {
    let pw = auth::temp_password()?;
    let h = auth::hash(pw.clone()).await?;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let card: String = tx.query_opt("UPDATE patron SET pw_hash = $2, must_change = true, failed = 0, locked_until = NULL WHERE id = $1 RETURNING card_no", &[&id, &h]).await?.ok_or(NotFound("查無此讀者"))?.get(0);
    tx.execute("DELETE FROM patron_session WHERE patron_id = $1", &[&id]).await?;
    auth::log(&tx, by, "patron_reset", &card, "").await?;
    tx.commit().await?;
    Ok((card, pw))
}

pub const FEE_KINDS: [&str; 4] = ["", "逾期", "遺失賠償", "其他"];

pub async fn charge(tx: &Transaction<'_>, patron: i64, item: Option<i64>, kind: i16, amount: i32, note: &str) -> Res<()> {
    let s = tx.prepare_cached("INSERT INTO fee (patron_id, item_id, kind, amount, balance, note) VALUES ($1, $2, $3, $4, $4, $5)").await?;
    tx.execute(&s, &[&patron, &item, &kind, &amount, &note]).await?;
    Ok(())
}

fn check_amount(n: i32) -> Res<()> {
    if (1..=1_000_000).contains(&n) { Ok(()) } else { Err(Denied("金額要在 1 到 1,000,000 元之間")) }
}

/// 櫃檯加收其他費用
pub async fn add_fee(pool: &Pool, by: &By, patron: i64, amount: i32, note: &str) -> Res<()> {
    check_amount(amount)?;
    if note.trim().is_empty() || note.chars().count() > 200 {
        return Err(Denied("請填寫收費原因（200 字以內）"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let card = card_of(&tx, patron).await?;
    charge(&tx, patron, None, 3, amount, note.trim()).await?;
    auth::log(&tx, by, "fee_add", &card, &format!("{amount} 元：{}", note.trim())).await?;
    Ok(tx.commit().await?)
}

/// 鎖住讀者並取得證號
async fn card_of(tx: &Transaction<'_>, patron: i64) -> Res<String> {
    Ok(tx.query_opt("SELECT card_no FROM patron WHERE id = $1 FOR UPDATE", &[&patron]).await?.ok_or(NotFound("查無此讀者"))?.get(0))
}

pub async fn owed(c: &impl GenericClient, patron: i64) -> Res<i64> {
    Ok(c.query_one("SELECT coalesce(sum(balance), 0) FROM fee WHERE patron_id = $1 AND balance > 0", &[&patron]).await?.get(0))
}

/// 收款，或在 waive 有原因時減免，從最早的一筆開始沖銷。回傳剩餘未繳金額
pub async fn settle(pool: &Pool, by: &By, patron: i64, amount: i32, waive: Option<&str>) -> Res<i64> {
    check_amount(amount)?;
    let reason = waive.map(str::trim);
    if reason.is_some_and(|r| r.is_empty() || r.chars().count() > 200) {
        return Err(Denied("請填寫減免原因（200 字以內）"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let card = card_of(&tx, patron).await?;
    let rows = tx.query("SELECT id, balance FROM fee WHERE patron_id = $1 AND balance > 0 ORDER BY id FOR UPDATE", &[&patron]).await?;
    let total: i64 = rows.iter().map(|r| r.get::<_, i32>(1) as i64).sum();
    if amount as i64 > total {
        return Err(Denied("金額超過未繳總額"));
    }
    let mut left = amount;
    for r in rows {
        let take = left.min(r.get(1));
        if take == 0 {
            break;
        }
        left -= take;
        tx.execute("UPDATE fee SET balance = balance - $2 WHERE id = $1", &[&r.get::<_, i64>(0), &take]).await?;
        tx.execute("INSERT INTO fee_tx (fee_id, staff_id, amount, waived, via) VALUES ($1, $2, $3, $4, $5)", &[&r.get::<_, i64>(0), &by.staff, &take, &reason.is_some(), &by.via]).await?;
    }
    if left != 0 {
        return Err(Internal("沖銷金額不符".into()));
    }
    match reason {
        Some(r) => auth::log(&tx, by, "fee_waive", &card, &format!("{amount} 元：{r}")).await?,
        None => auth::log(&tx, by, "fee_pay", &card, &format!("{amount} 元")).await?,
    }
    tx.commit().await?;
    Ok(total - amount as i64)
}
