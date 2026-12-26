//! 館員帳號、登入狀態與稽核紀錄。
use crate::circ::{CircError::{Denied, Internal, Invalid, NotFound}, Res};
use argon2::{Argon2, password_hash::{PasswordHasher, PasswordVerifier, phc::PasswordHash}};
use deadpool_postgres::{GenericClient, Pool};
use sha2::{Digest, Sha256};
use std::{net::IpAddr, sync::OnceLock};
use tokio::sync::Semaphore;

pub const CIRC: &str = "circ";
pub const CATALOG: &str = "catalog";
/// 採購、期刊與電子資源
pub const ACQ: &str = "acq";
pub const AUDIT: &str = "audit";
pub const ADMIN: &str = "admin";
/// 新增角色時，資料庫 staff.roles 的檢查條件也要一起改
pub const ROLES: [(&str, &str); 5] = [(CIRC, "流通"), (CATALOG, "編目"), (ACQ, "採訪"), (AUDIT, "稽核"), (ADMIN, "帳號管理")];

pub const ACTIONS: [(&str, &str); 55] = [
    ("checkout", "借書"), ("checkin", "還書"), ("renew", "續借"), ("patron_view", "查閱讀者"),
    ("record_add", "新增書目"), ("record_edit", "修改書目"), ("record_delete", "刪除書目"), ("record_restore", "還原書目"), ("item_add", "新增館藏"), ("item_edit", "修改館藏"),
    ("auth_add", "新增權威"), ("auth_edit", "修改權威"), ("auth_delete", "刪除權威"),
    ("hold_add", "預約"), ("hold_cancel", "取消預約"), ("hold_expire", "預約逾期"), ("lost", "登記遺失"), ("fee_add", "加收費用"), ("fee_pay", "收款"), ("fee_waive", "減免"),
    ("patron_save", "修改讀者"), ("patron_reset", "重設讀者密碼"), ("rule_edit", "修改規則"), ("terminal_add", "新增自助機"), ("terminal_edit", "修改自助機"), ("target_edit", "修改外館"),
    ("vendor_save", "修改廠商"), ("fund_save", "修改預算"), ("fund_spend", "直接支出"), ("order_place", "下訂"), ("order_receive", "到貨驗收"), ("order_pay", "核銷"), ("order_cancel", "取消訂購"),
    ("suggest", "薦購"), ("suggest_reply", "回覆薦購"), ("serial_save", "修改訂閱"), ("serial_receive", "期刊點收"), ("serial_edit", "修改期別"), ("serial_claim", "催缺"), ("eres_save", "修改電子資源"), ("eres_list", "匯入期刊清單"), ("eres_delete", "刪除電子資源"),
    ("calendar", "修改休館日"), ("backup", "執行備份"), ("setting", "修改設定"), ("totp_on", "啟用兩步驟驗證"), ("totp_off", "解除兩步驟驗證"),
    ("login", "登入"), ("login_fail", "登入失敗"), ("logout", "登出"), ("denied", "權限不足"),
    ("password", "更改密碼"), ("staff_add", "新增帳號"), ("staff_edit", "修改帳號"), ("staff_reset", "重設密碼"),
];

pub const MAX_FAILED: i32 = 10;
/// 閒置 2 小時或登入滿 12 小時就要重新登入
pub const ALIVE: &str = "last_seen > now() - interval '2 hours' AND s.created_at > now() - interval '12 hours'";

/// 誰做的。staff 與 via 都是 None 表示由主機指令執行
#[derive(Debug, Clone, Default)]
pub struct By {
    pub staff: Option<i64>,
    pub ip: Option<IpAddr>,
    /// 在哪一館操作，決定還書後要留在本館還是送走
    pub branch: Option<i16>,
    /// 不是館員操作時的來源，例如「讀者自助」或自助機名稱
    pub via: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Me {
    pub by: By,
    pub id: i64,
    pub username: String,
    pub name: String,
    pub branch: String,
    pub roles: Vec<String>,
    pub must_change: bool,
    /// 已啟用兩步驟驗證
    pub totp: bool,
    /// 館方要求但還沒啟用
    pub must_totp: bool,
    pub token: Vec<u8>,
}
impl Me {
    pub fn has(&self, role: &str) -> bool {
        self.roles.iter().any(|r| r == role)
    }
}

pub async fn log(c: &impl GenericClient, by: &By, action: &str, target: &str, detail: &str) -> Result<(), tokio_postgres::Error> {
    let s = c.prepare_cached("INSERT INTO audit (staff_id, ip, action, target, detail, via) VALUES ($1, $2, $3, $4, $5, $6)").await?;
    c.execute(&s, &[&by.staff, &by.ip, &action, &target, &detail, &by.via]).await?;
    Ok(())
}

pub fn role_names(roles: &[String]) -> String {
    let v: Vec<_> = ROLES.iter().filter(|r| roles.iter().any(|x| x == r.0)).map(|r| r.1).collect();
    if v.is_empty() { "無".into() } else { v.join("、") }
}

pub fn new_token() -> Res<String> {
    Ok(random::<32>()?.iter().map(|b| format!("{b:02x}")).collect())
}

pub fn random<const N: usize>() -> Res<[u8; N]> {
    let mut b = [0; N];
    getrandom::fill(&mut b).map_err(|e| Internal(e.to_string()))?;
    Ok(b)
}

/// 80 位元的臨時密碼，去掉容易看錯的字母
pub fn temp_password() -> Res<String> {
    const A: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let c: Vec<char> = random::<16>()?.iter().map(|b| A[(b & 31) as usize] as char).collect();
    Ok(c.chunks(4).map(|x| x.iter().collect::<String>()).collect::<Vec<_>>().join("-"))
}

/// 每次雜湊吃 19 MB 記憶體，限制同時數量，大量登入請求才不會耗盡主機
static SLOTS: Semaphore = Semaphore::const_new(4);
async fn hashing<T: Send + 'static>(f: impl FnOnce() -> Res<T> + Send + 'static) -> Res<T> {
    let _slot = SLOTS.acquire().await.map_err(|e| Internal(e.to_string()))?;
    tokio::task::spawn_blocking(f).await.map_err(|e| Internal(e.to_string()))?
}
pub async fn hash(pw: String) -> Res<String> {
    hashing(move || Argon2::default().hash_password(pw.as_bytes()).map(|h| h.to_string()).map_err(|e| Internal(e.to_string()))).await
}

/// 館員與讀者共用同一套密碼核對與鎖定
#[derive(Clone, Copy)]
pub enum Who {
    Staff,
    Patron,
}

/// 核對密碼，回傳帳號編號與當時的雜湊。
/// 先記一次失敗再核對，同時送出大量猜測也不會超過次數上限。
pub async fn verify(pool: &Pool, who: Who, username: &str, pw: String) -> Res<Option<(i64, String)>> {
    static DUMMY: OnceLock<String> = OnceLock::new();
    let table = match who {
        Who::Staff => ("staff", "username = $1 AND NOT disabled"),
        Who::Patron => ("patron", "card_no = $1 AND pw_hash IS NOT NULL"),
    };
    let r = pool.get().await?.query_opt(
        &format!("UPDATE {} SET
           locked_until = CASE WHEN locked_until IS NULL AND failed + 1 >= $2 THEN now() + interval '15 minutes' END,
           failed = CASE WHEN locked_until IS NULL THEN failed + 1 ELSE 1 END
         WHERE {} AND (locked_until IS NULL OR locked_until <= now()) RETURNING id, pw_hash", table.0, table.1),
        &[&username, &MAX_FAILED]).await?;
    let found = r.map(|r| (r.get::<_, i64>(0), r.get::<_, String>(1)));
    // 帳號不存在時也做一次雜湊，回應時間才不會透露帳號是否存在
    let against = found.as_ref().map(|f| f.1.clone());
    let ok = hashing(move || {
        let h = match against {
            Some(h) => h,
            None => match DUMMY.get() {
                Some(h) => h.clone(),
                None => {
                    let h = Argon2::default().hash_password(b"-").map_err(|e| Internal(e.to_string()))?.to_string();
                    DUMMY.get_or_init(|| h).clone()
                }
            },
        };
        let h = PasswordHash::new(&h).map_err(|e| Internal(e.to_string()))?;
        Ok(Argon2::default().verify_password(pw.as_bytes(), &h).is_ok())
    }).await?;
    Ok(found.filter(|_| ok))
}

/// 成功時回傳要放進 cookie 的權杖
pub async fn login(pool: &Pool, username: &str, pw: String, ip: Option<IpAddr>) -> Res<Option<String>> {
    let username = username.trim().to_lowercase();
    let ok = verify(pool, Who::Staff, &username, pw).await?;
    let mut c = pool.get().await?;
    if let Some((id, h)) = ok {
        let token = new_token()?;
        let tx = c.transaction().await?;
        // 再比對一次雜湊：核對期間密碼可能剛被重設，或帳號剛被停用
        // 有兩步驟驗證時還不算登入，也不歸零失敗次數：否則知道密碼的人可以無限次猜驗證碼
        let r = tx.query_opt("UPDATE staff SET failed = CASE WHEN totp_on THEN failed ELSE 0 END, locked_until = CASE WHEN totp_on THEN locked_until END WHERE id = $1 AND pw_hash = $2 AND NOT disabled RETURNING totp_on", &[&id, &h]).await?;
        if let Some(r) = r {
            let pending: bool = r.get(0);
            tx.execute("INSERT INTO session (token_hash, staff_id, pending) VALUES ($1, $2, $3)", &[&digest(&token), &id, &pending]).await?;
            if !pending {
                log(&tx, &By { staff: Some(id), ip, ..Default::default() }, "login", &username, "").await?;
            }
            tx.commit().await?;
            return Ok(Some(token));
        }
    }
    // 不記下不存在的帳號名稱：有人會誤把密碼打在帳號欄
    let known = c.query_opt("SELECT 1 FROM staff WHERE username = $1", &[&username]).await?.is_some();
    log(&c, &By { ip, ..Default::default() }, "login_fail", if known { &username } else { "（不存在的帳號）" }, "").await?;
    Ok(None)
}

pub fn digest(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// 每個請求都查一次，所以停用帳號或收回權限會立即生效
pub async fn session(pool: &Pool, token: &str, ip: Option<IpAddr>) -> Res<Option<Me>> {
    let (c, token) = (pool.get().await?, digest(token));
    let s = c.prepare_cached(&format!(
        "SELECT u.id, u.username, u.name, b.name, u.roles, u.must_change, s.last_seen < now() - interval '1 minute', u.branch_id, u.totp_on, EXISTS (SELECT 1 FROM setting WHERE key = 'require_totp')
         FROM session s JOIN staff u ON u.id = s.staff_id JOIN branch b ON b.id = u.branch_id WHERE token_hash = $1 AND NOT s.pending AND NOT u.disabled AND {ALIVE}")).await?;
    let Some(r) = c.query_opt(&s, &[&token]).await? else { return Ok(None) };
    if r.get(6) {
        c.execute("UPDATE session SET last_seen = now() WHERE token_hash = $1", &[&token]).await?;
    }
    let id = r.get(0);
    Ok(Some(Me { by: By { staff: Some(id), ip, branch: Some(r.get(7)), via: None }, id, username: r.get(1), name: r.get(2), branch: r.get(3), roles: r.get(4), must_change: r.get(5), totp: r.get(8), must_totp: r.get::<_, bool>(9) && !r.get::<_, bool>(8), token }))
}

/// 密碼已通過、正在等驗證碼
pub async fn pending(pool: &Pool, token: &str) -> Res<bool> {
    Ok(pool.get().await?.query_opt("SELECT 1 FROM session WHERE token_hash = $1 AND pending AND created_at > now() - interval '5 minutes'", &[&digest(token)]).await?.is_some())
}

pub async fn logout(pool: &Pool, me: &Me) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    tx.execute("DELETE FROM session WHERE token_hash = $1", &[&me.token]).await?;
    log(&tx, &me.by, "logout", &me.username, "").await?;
    Ok(tx.commit().await?)
}

pub async fn purge_sessions(pool: &Pool) -> Res<()> {
    pool.get().await?.execute(&format!("DELETE FROM session s WHERE NOT ({ALIVE}) OR (pending AND created_at < now() - interval '10 minutes')"), &[]).await?;
    pool.get().await?.execute(&format!("DELETE FROM patron_session s WHERE NOT ({ALIVE})"), &[]).await?;
    Ok(())
}

pub fn check_password(new: &str, account: &str, min: usize) -> Res<()> {
    let mut seen: Vec<char> = new.chars().collect();
    let len = seen.len();
    seen.sort_unstable();
    seen.dedup();
    if !(min..=128).contains(&len) {
        return Err(Invalid(format!("新密碼要 {min} 到 128 個字元")));
    }
    if seen.len() < 5 || new.to_lowercase().contains(&account.to_lowercase()) {
        return Err(Denied("新密碼太容易猜到：不要包含帳號或證號，也不要大量重複同一個字元"));
    }
    Ok(())
}

pub async fn change_password(pool: &Pool, me: &Me, old: String, new: String) -> Res<()> {
    check_password(&new, &me.username, 12)?;
    if old == new {
        return Err(Denied("新密碼不能和目前的密碼相同"));
    }
    let (id, h) = verify(pool, Who::Staff, &me.username, old).await?.ok_or(Denied("目前的密碼不正確，或帳號因多次輸入錯誤暫時鎖定"))?;
    let new = hash(new).await?;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let n = tx.execute("UPDATE staff SET pw_hash = $1, must_change = false, failed = 0, locked_until = NULL WHERE id = $2 AND pw_hash = $3", &[&new, &id, &h]).await?;
    if n == 0 {
        return Err(Denied("密碼剛才已被變更，請重新登入"));
    }
    tx.execute("DELETE FROM session WHERE staff_id = $1 AND token_hash <> $2", &[&id, &me.token]).await?;
    log(&tx, &me.by, "password", &me.username, "").await?;
    Ok(tx.commit().await?)
}

#[derive(Debug, Default, Clone)]
pub struct Account {
    pub username: String,
    pub name: String,
    pub branch: i16,
    pub roles: Vec<String>,
    pub disabled: bool,
}

fn check_name(name: &str) -> Res<()> {
    if name.is_empty() || name.chars().count() > 50 { Err(Denied("姓名要 1 到 50 個字")) } else { Ok(()) }
}

/// 回傳臨時密碼，只有這一次看得到
pub async fn add(pool: &Pool, by: &By, a: &Account) -> Res<String> {
    check_name(&a.name)?;
    let u = a.username.as_bytes();
    if !(2..=32).contains(&u.len()) || !u[0].is_ascii_alphanumeric() || !u.iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(b)) {
        return Err(Denied("帳號要 2 到 32 個字元，只能用小寫英文、數字和 . _ -，並以英文或數字開頭"));
    }
    let pw = temp_password()?;
    let h = hash(pw.clone()).await?;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let n = tx.execute("INSERT INTO staff (username, name, branch_id, roles, pw_hash) VALUES ($1, $2, $3, $4, $5) ON CONFLICT (username) DO NOTHING", &[&a.username, &a.name, &a.branch, &a.roles, &h]).await?;
    if n == 0 {
        return Err(Denied("這個帳號已經有人使用"));
    }
    log(&tx, by, "staff_add", &a.username, &format!("姓名：{}；權限：{}", a.name, role_names(&a.roles))).await?;
    tx.commit().await?;
    Ok(pw)
}

pub async fn edit(pool: &Pool, me: &Me, id: i64, a: &Account) -> Res<()> {
    check_name(&a.name)?;
    if id == me.id && (a.disabled || !a.roles.iter().any(|r| r == ADMIN)) {
        return Err(Denied("不能停用自己，也不能移除自己的帳號管理權限"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let r = tx.query_opt("SELECT u.username, u.name, b.name, u.roles, u.disabled, (SELECT name FROM branch WHERE id = $2) FROM staff u JOIN branch b ON b.id = u.branch_id WHERE u.id = $1 FOR UPDATE OF u", &[&id, &a.branch]).await?.ok_or(NotFound("查無此帳號"))?;
    let branch = r.get::<_, Option<String>>(5).ok_or(Denied("請選擇館別"))?;
    let state = |d: bool| if d { "停用" } else { "啟用" }.to_string();
    let diff: Vec<_> = [
        ("姓名", r.get(1), a.name.clone()),
        ("館別", r.get(2), branch),
        ("權限", role_names(&r.get::<_, Vec<String>>(3)), role_names(&a.roles)),
        ("狀態", state(r.get(4)), state(a.disabled)),
    ].into_iter().filter(|(_, old, new): &(_, String, String)| old != new).map(|(k, old, new)| format!("{k}：{old} → {new}")).collect();
    if diff.is_empty() {
        return Ok(());
    }
    tx.execute("UPDATE staff SET name = $1, branch_id = $2, roles = $3, disabled = $4 WHERE id = $5", &[&a.name, &a.branch, &a.roles, &a.disabled, &id]).await?;
    if a.disabled {
        // 刪掉登入狀態，重新啟用後舊的登入才不會復活
        tx.execute("DELETE FROM session WHERE staff_id = $1", &[&id]).await?;
    }
    log(&tx, &me.by, "staff_edit", r.get(0), &diff.join("；")).await?;
    Ok(tx.commit().await?)
}

/// 換成新的臨時密碼並登出所有裝置，回傳帳號與臨時密碼
pub async fn reset(pool: &Pool, by: &By, id: i64) -> Res<(String, String)> {
    let pw = temp_password()?;
    let h = hash(pw.clone()).await?;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let r = tx.query_opt("UPDATE staff SET pw_hash = $1, must_change = true, failed = 0, locked_until = NULL WHERE id = $2 RETURNING username", &[&h, &id]).await?.ok_or(NotFound("查無此帳號"))?;
    tx.execute("DELETE FROM session WHERE staff_id = $1", &[&id]).await?;
    let username: String = r.get(0);
    log(&tx, by, "staff_reset", &username, "").await?;
    tx.commit().await?;
    Ok((username, pw))
}

/// 主機指令：建立第一個管理員，或救回被鎖住、忘記密碼的管理員
pub async fn bootstrap(pool: &Pool, username: &str) -> Res<String> {
    let by = By::default();
    let roles: Vec<String> = ROLES.iter().map(|r| r.0.into()).collect();
    let r = pool.get().await?.query_opt("SELECT id FROM staff WHERE username = $1", &[&username]).await?;
    let Some(r) = r else {
        return add(pool, &by, &Account { username: username.into(), name: username.into(), branch: 1, roles, disabled: false }).await;
    };
    let id: i64 = r.get(0);
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    tx.execute("UPDATE staff SET roles = $1, disabled = false WHERE id = $2", &[&roles, &id]).await?;
    crate::totp::clear(&tx, id).await?;
    log(&tx, &by, "staff_edit", username, &format!("主機指令：啟用帳號、解除兩步驟驗證；權限：{}", role_names(&roles))).await?;
    tx.commit().await?;
    drop(c);
    Ok(reset(pool, &by, id).await?.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circ::tests::setup;

    async fn count(p: &Pool, action: &str) -> i64 {
        p.get().await.unwrap().query_one("SELECT count(*) FROM audit WHERE action = $1", &[&action]).await.unwrap().get(0)
    }

    #[tokio::test]
    async fn 帳號從建立到停用() {
        let p = setup("auth").await;
        let temp = bootstrap(&p, "boss").await.unwrap();
        assert!(login(&p, "boss", "wrong".into(), None).await.unwrap().is_none());
        assert!(login(&p, "nobody", temp.clone(), None).await.unwrap().is_none());
        let t = login(&p, " Boss ", temp.clone(), None).await.unwrap().expect("臨時密碼可登入，帳號不分大小寫");
        let other = login(&p, "boss", temp.clone(), None).await.unwrap().unwrap();
        let me = session(&p, &t, None).await.unwrap().unwrap();
        assert!(me.must_change && me.has(ADMIN));
        assert!(session(&p, "bogus", None).await.unwrap().is_none());

        let new = "correct horse battery".to_string();
        for bad in ["short", "aaaaaaaaaaaaaaa", "my-boss-is-great", temp.as_str()] {
            assert!(change_password(&p, &me, temp.clone(), bad.into()).await.is_err(), "{bad}");
        }
        assert!(change_password(&p, &me, "wrong".into(), new.clone()).await.is_err());
        change_password(&p, &me, temp.clone(), new.clone()).await.unwrap();
        assert!(!session(&p, &t, None).await.unwrap().unwrap().must_change);
        assert!(session(&p, &other, None).await.unwrap().is_none(), "改密碼後其他裝置要登出");
        assert!(login(&p, "boss", temp, None).await.unwrap().is_none(), "臨時密碼失效");

        let mut a = Account { username: "amy".into(), name: "小美".into(), branch: 2, roles: vec![CIRC.into()], disabled: false };
        let pw = add(&p, &me.by, &a).await.unwrap();
        assert_eq!(add(&p, &me.by, &a).await.unwrap_err(), Denied("這個帳號已經有人使用"));
        assert!(add(&p, &me.by, &Account { username: "Bad Name".into(), ..a.clone() }).await.is_err());
        let amy = login(&p, "amy", pw, None).await.unwrap().unwrap();
        let id = session(&p, &amy, None).await.unwrap().unwrap().id;
        a.roles.clear();
        edit(&p, &me, id, &a).await.unwrap();
        assert!(!session(&p, &amy, None).await.unwrap().unwrap().has(CIRC), "收回權限立即生效");
        a.disabled = true;
        edit(&p, &me, id, &a).await.unwrap();
        assert!(session(&p, &amy, None).await.unwrap().is_none(), "停用立即生效");
        a.disabled = false;
        edit(&p, &me, id, &a).await.unwrap();
        assert!(session(&p, &amy, None).await.unwrap().is_none(), "重新啟用後舊登入不可復活");
        assert!(edit(&p, &me, me.id, &Account { name: "x".into(), branch: 1, ..Default::default() }).await.is_err(), "不能移除自己的管理權限");

        let c = p.get().await.unwrap();
        let d: String = c.query_one("SELECT detail FROM audit WHERE action = 'staff_edit' ORDER BY id LIMIT 1", &[]).await.unwrap().get(0);
        assert_eq!(d, "權限：流通 → 無");
        assert_eq!(c.query_one("SELECT count(*) FROM audit WHERE target LIKE '%nobody%'", &[]).await.unwrap().get::<_, i64>(0), 0);
        for sql in ["DELETE FROM audit", "UPDATE audit SET target = 'x'", "TRUNCATE audit"] {
            assert!(c.batch_execute(sql).await.is_err(), "{sql}");
        }

        c.batch_execute("UPDATE session SET last_seen = now() - interval '3 hours'").await.unwrap();
        assert!(session(&p, &t, None).await.unwrap().is_none(), "閒置過久要重新登入");
        c.batch_execute("UPDATE session SET last_seen = now(), created_at = now() - interval '13 hours'").await.unwrap();
        assert!(session(&p, &t, None).await.unwrap().is_none(), "登入過久要重新登入");
        purge_sessions(&p).await.unwrap();
        assert_eq!(c.query_one("SELECT count(*) FROM session", &[]).await.unwrap().get::<_, i64>(0), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 同時猜密碼也會鎖定() {
        let p = setup("lock").await;
        let pw = bootstrap(&p, "boss").await.unwrap();
        futures_util::future::join_all((0..30).map(|_| login(&p, "boss", "guess".into(), None))).await;
        assert!(login(&p, "boss", pw.clone(), None).await.unwrap().is_none(), "鎖定期間正確密碼也不能登入");
        assert_eq!(count(&p, "login_fail").await, 31);
        let c = p.get().await.unwrap();
        c.batch_execute("UPDATE staff SET locked_until = now() - interval '1 second'").await.unwrap();
        assert!(login(&p, "boss", pw, None).await.unwrap().is_some(), "期滿自動解鎖");
        let pw = bootstrap(&p, "boss").await.unwrap();
        assert!(login(&p, "boss", pw, None).await.unwrap().is_some(), "主機指令可救回帳號");
    }
}
