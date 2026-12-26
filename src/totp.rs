//! 館員登入的兩步驟驗證（RFC 6238，一般驗證器 App 都能用）。
use crate::{auth::{self, By, Me}, circ::{CircError::{Denied, Internal, NotFound}, Res}};
use deadpool_postgres::Pool;
use sha1::{Digest, Sha1};

fn hmac(key: &[u8], msg: &[u8]) -> [u8; 20] {
    let mut k = [0u8; 64];
    if key.len() > 64 { k[..20].copy_from_slice(&Sha1::digest(key)) } else { k[..key.len()].copy_from_slice(key) }
    let inner = Sha1::new().chain_update(k.map(|b| b ^ 0x36)).chain_update(msg).finalize();
    Sha1::new().chain_update(k.map(|b| b ^ 0x5C)).chain_update(inner).finalize().into()
}
fn code(secret: &[u8], step: i64) -> u32 {
    let h = hmac(secret, &step.to_be_bytes());
    let at = (h[19] & 15) as usize;
    (u32::from_be_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]) & 0x7FFF_FFFF) % 1_000_000
}
/// 手機時鐘可能差一點，前後各容許一個時段（30 秒）
fn matching(secret: &[u8], input: &str, now: i64) -> Option<i64> {
    let digits: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let n: u32 = digits.parse().ok().filter(|_| digits.len() == 6 && digits.is_ascii())?;
    (now / 30 - 1..=now / 30 + 1).find(|s| code(secret, *s) == n)
}
pub fn base32(b: &[u8]) -> String {
    const A: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    b.chunks(5).flat_map(|c| {
        let n = c.iter().fold(0u64, |n, x| n << 8 | *x as u64) << (8 * (5 - c.len()));
        (0..(c.len() * 8).div_ceil(5)).map(move |i| A[(n >> (35 - 5 * i) & 31) as usize] as char)
    }).collect()
}

/// 設定中的金鑰。還沒啟用前重新整理頁面，金鑰不變，才不會掃完就失效
pub async fn setup_key(pool: &Pool, me: &Me) -> Res<Vec<u8>> {
    let new = auth::random::<20>()?.to_vec();
    let r = pool.get().await?.query_opt("UPDATE staff SET totp_secret = coalesce(totp_secret, $2) WHERE id = $1 AND NOT totp_on RETURNING totp_secret", &[&me.id, &new]).await?;
    Ok(r.ok_or(Denied("已經啟用兩步驟驗證"))?.get(0))
}

fn recovery() -> Res<(Vec<String>, Vec<Vec<u8>>)> {
    let codes: Vec<String> = (0..10).map(|_| auth::temp_password()).collect::<Res<_>>()?;
    let hashes = codes.iter().map(|c| auth::digest(&normal(c))).collect();
    Ok((codes, hashes))
}
/// 還原碼不分大小寫，連字號可省略
fn normal(c: &str) -> String {
    c.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

/// 核對一次驗證碼後啟用，回傳還原碼（只顯示一次）
pub async fn enable(pool: &Pool, me: &Me, input: &str) -> Res<Vec<String>> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let r = tx.query_one("SELECT totp_secret, totp_on FROM staff WHERE id = $1 FOR UPDATE", &[&me.id]).await?;
    let secret = r.get::<_, Option<Vec<u8>>>(0).filter(|_| !r.get::<_, bool>(1)).ok_or(Denied("請重新開啟設定頁"))?;
    let step = matching(&secret, input, chrono::Utc::now().timestamp()).ok_or(Denied("驗證碼不正確。請確認手機時間是自動校正，並輸入目前顯示的 6 位數"))?;
    tx.execute("UPDATE staff SET totp_on = true, totp_step = $2 WHERE id = $1", &[&me.id, &step]).await?;
    let (codes, hashes) = recovery()?;
    tx.execute("DELETE FROM staff_recovery WHERE staff_id = $1", &[&me.id]).await?;
    tx.execute("INSERT INTO staff_recovery SELECT $1, h FROM unnest($2::bytea[]) h", &[&me.id, &hashes]).await?;
    // 其他裝置當初只用密碼登入，要重新登入
    tx.execute("DELETE FROM session WHERE staff_id = $1 AND token_hash <> $2", &[&me.id, &me.token]).await?;
    auth::log(&tx, &me.by, "totp_on", &me.username, "").await?;
    tx.commit().await?;
    Ok(codes)
}

pub async fn disable(pool: &Pool, by: &By, id: i64) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let name: String = tx.query_opt("SELECT username FROM staff WHERE id = $1 FOR UPDATE", &[&id]).await?.ok_or(NotFound("查無此帳號"))?.get(0);
    clear(&tx, id).await?;
    auth::log(&tx, by, "totp_off", &name, "").await?;
    Ok(tx.commit().await?)
}
pub async fn clear(tx: &deadpool_postgres::Transaction<'_>, id: i64) -> Res<()> {
    tx.execute("UPDATE staff SET totp_on = false, totp_secret = NULL, totp_step = 0 WHERE id = $1", &[&id]).await?;
    tx.execute("DELETE FROM staff_recovery WHERE staff_id = $1", &[&id]).await?;
    Ok(())
}

/// 登入的第二步。成功時換一個新的權杖；失敗與密碼錯誤共用同一個次數上限
pub async fn confirm(pool: &Pool, token: &str, input: &str, ip: Option<std::net::IpAddr>) -> Res<Option<String>> {
    let old = auth::digest(token);
    let mut c = pool.get().await?;
    let r = c.query_opt(
        "UPDATE staff u SET locked_until = CASE WHEN locked_until IS NULL AND failed + 1 >= $2 THEN now() + interval '15 minutes' END, failed = CASE WHEN locked_until IS NULL THEN failed + 1 ELSE 1 END
         FROM session s WHERE s.token_hash = $1 AND s.pending AND s.created_at > now() - interval '5 minutes' AND u.id = s.staff_id AND NOT u.disabled AND (locked_until IS NULL OR locked_until <= now()) RETURNING u.id, u.username, u.totp_secret", &[&old, &auth::MAX_FAILED]).await?;
    let Some(r) = r else { return Ok(None) };
    let (id, name): (i64, String) = (r.get(0), r.get(1));
    let by = By { staff: Some(id), ip, ..Default::default() };
    let tx = c.transaction().await?;
    let secret = r.get::<_, Option<Vec<u8>>>(2).ok_or(Internal("缺少兩步驟驗證金鑰".into()))?;
    let mut how = "";
    let ok = match matching(&secret, input, chrono::Utc::now().timestamp()) {
        Some(step) => tx.execute("UPDATE staff SET totp_step = $2 WHERE id = $1 AND totp_step < $2", &[&id, &step]).await? == 1,
        None => {
            how = "使用還原碼";
            tx.execute("DELETE FROM staff_recovery WHERE staff_id = $1 AND code_hash = $2", &[&id, &auth::digest(&normal(input))]).await? == 1
        }
    };
    if !ok {
        auth::log(&tx, &By { staff: None, ..by }, "login_fail", &name, "驗證碼錯誤").await?;
        tx.commit().await?;
        return Ok(None);
    }
    let new = auth::new_token()?;
    tx.execute("UPDATE staff SET failed = 0, locked_until = NULL WHERE id = $1", &[&id]).await?;
    if tx.execute("DELETE FROM session WHERE token_hash = $1", &[&old]).await? == 0 {
        return Ok(None);
    }
    tx.execute("INSERT INTO session (token_hash, staff_id) VALUES ($1, $2)", &[&auth::digest(&new), &id]).await?;
    auth::log(&tx, &by, "login", &name, how).await?;
    tx.commit().await?;
    Ok(Some(new))
}

pub fn qr(username: &str, secret: &[u8]) -> Res<String> {
    let issuer = crate::web::encode("圖書館");
    let uri = format!("otpauth://totp/{issuer}:{}?secret={}&issuer={issuer}", crate::web::encode(username), base32(secret));
    let q = qrcode::QrCode::new(uri).map_err(|e| Internal(e.to_string()))?;
    let svg = q.render::<qrcode::render::svg::Color>().min_dimensions(220, 220).build();
    // 去掉 XML 宣告，直接放進網頁
    Ok(svg.find("<svg").map_or(svg.clone(), |i| svg[i..].to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circ::tests::setup;

    #[test]
    fn 標準測試值() {
        // RFC 6238 附錄 B（取末 6 碼）
        let k = b"12345678901234567890";
        for (t, want) in [(59, 287082), (1111111109, 81804), (1111111111, 50471), (1234567890, 5924), (2000000000, 279037), (20000000000, 353130)] {
            assert_eq!(code(k, t / 30), want, "{t}");
        }
        assert_eq!(base32(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32(k), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
        assert_eq!((matching(k, "287 082", 59), matching(k, "287082", 89), matching(k, "287082", 120)), (Some(1), Some(1), None));
        for bad in ["", "28708", "2870822", "+28708", "二八七零八二"] { assert_eq!(matching(k, bad, 59), None, "{bad}"); }
    }

    #[tokio::test]
    async fn 啟用後登入要兩步驟() {
        let p = setup("totp").await;
        let temp = auth::bootstrap(&p, "boss").await.unwrap();
        let pw = "correct horse battery";
        let t = auth::login(&p, "boss", temp.clone(), None).await.unwrap().unwrap();
        let me = auth::session(&p, &t, None).await.unwrap().unwrap();
        auth::change_password(&p, &me, temp, pw.into()).await.unwrap();
        let key = setup_key(&p, &me).await.unwrap();
        assert_eq!(setup_key(&p, &me).await.unwrap(), key, "設定完成前金鑰不變");
        let now = || chrono::Utc::now().timestamp() / 30;
        assert!(enable(&p, &me, "000000").await.is_err() || code(&key, now()) == 0);
        let used = format!("{:06}", code(&key, now()));
        let codes = enable(&p, &me, &used).await.unwrap();
        assert!(auth::session(&p, &t, None).await.unwrap().is_some(), "目前的裝置維持登入");

        let t = auth::login(&p, "boss", pw.into(), None).await.unwrap().unwrap();
        assert!(auth::session(&p, &t, None).await.unwrap().is_none(), "只有密碼不算登入");
        assert!(confirm(&p, &t, &used, None).await.unwrap().is_none(), "同一組驗證碼不能用兩次");
        let next = format!("{:06}", code(&key, now() + 1));
        let new = confirm(&p, &t, &next, None).await.unwrap().unwrap();
        assert!(auth::session(&p, &new, None).await.unwrap().is_some());
        assert!(auth::session(&p, &t, None).await.unwrap().is_none() && confirm(&p, &t, &next, None).await.unwrap().is_none(), "舊權杖作廢");
        // 還原碼只能用一次
        for (n, want) in [(0, true), (0, false), (1, true)] {
            let t = auth::login(&p, "boss", pw.into(), None).await.unwrap().unwrap();
            assert_eq!(confirm(&p, &t, &codes[n].to_uppercase().replace('-', ""), None).await.unwrap().is_some(), want, "第 {n} 組");
        }
        // 知道密碼的人反覆重新登入，也不能重設嘗試次數
        let mut tries = 0;
        while let Some(t) = auth::login(&p, "boss", pw.into(), None).await.unwrap() {
            assert!(confirm(&p, &t, "123456", None).await.unwrap().is_none());
            tries += 1;
            assert!(tries < 10, "一直沒有鎖定");
        }
        // 主機指令可以救回遺失手機的管理員
        let temp = auth::bootstrap(&p, "boss").await.unwrap();
        let t = auth::login(&p, "boss", temp, None).await.unwrap().unwrap();
        assert!(auth::session(&p, &t, None).await.unwrap().is_some());
    }
}
