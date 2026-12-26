//! 通知讀者：到期、逾期、預約到館。站內一定看得到；有設定 SMTP 且讀者留了 Email 時也寄信。
use crate::circ::Res;
use anyhow::{Context, Result};
use deadpool_postgres::{Pool, Transaction};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor, message::{Mailbox, header::ContentType}};

pub async fn add(tx: &Transaction<'_>, patron: i64, subject: &str, body: &str) -> Res<()> {
    let s = tx.prepare_cached("INSERT INTO notice (patron_id, subject, body) VALUES ($1, $2, $3)").await?;
    tx.execute(&s, &[&patron, &subject, &body]).await?;
    Ok(())
}

/// 到期前 3 天、逾期、逾期 7 天、逾期 30 天各通知一次。同一位讀者的多件合成一則
pub async fn remind(pool: &Pool) -> Res<u64> {
    let c = pool.get().await?;
    Ok(c.execute(
        "WITH stage AS (
           SELECT l.item_id, l.patron_id, l.due_at, CASE WHEN now() > l.due_at + interval '30 days' THEN 4 WHEN now() > l.due_at + interval '7 days' THEN 3 WHEN now() > l.due_at THEN 2 ELSE 1 END AS s
           FROM loan l WHERE l.due_at < now() + interval '3 days' AND l.noticed < 4),
         up AS (UPDATE loan l SET noticed = stage.s FROM stage WHERE l.item_id = stage.item_id AND l.noticed < stage.s RETURNING l.item_id, l.patron_id, l.due_at, stage.s)
         INSERT INTO notice (patron_id, subject, body)
         SELECT up.patron_id, CASE WHEN s > 1 THEN '借閱資料已逾期' ELSE '借閱資料即將到期' END,
                CASE WHEN s > 1 THEN '以下資料已超過歸還期限，請儘快歸還：' ELSE '以下資料即將到期，請歸還或續借：' END || E'\\n\\n' ||
                string_agg('・' || r.title || '（' || to_char(up.due_at AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD') || ' 到期）', E'\\n' ORDER BY up.due_at, r.title)
         FROM up JOIN item i ON i.id = up.item_id JOIN record r ON r.id = i.record_id GROUP BY up.patron_id, s > 1", &[]).await?)
}

pub struct Mailer {
    smtp: AsyncSmtpTransport<Tokio1Executor>,
    from: Mailbox,
    site: String,
}

impl Mailer {
    /// url 例如 `smtps://帳號:密碼@smtp.example.com`；內網無加密的中繼用 `smtp://host:25`
    pub fn new(url: &str, from: &str, site: &str) -> Result<Mailer> {
        let smtp = AsyncSmtpTransport::<Tokio1Executor>::from_url(url).context("LIBRARY_SMTP_URL 格式錯誤")?.timeout(Some(std::time::Duration::from_secs(20))).build();
        Ok(Mailer { smtp, from: from.parse().context("LIBRARY_MAIL_FROM 格式錯誤")?, site: site.trim_end_matches('/').into() })
    }

    async fn send(&self, to: &str, subject: &str, body: &str) -> Result<()> {
        let mut text = body.to_string();
        if !self.site.is_empty() {
            text += &format!("\n\n查看借閱狀況：{}/my", self.site);
        }
        let m = Message::builder().from(self.from.clone()).to(to.parse().context("收件地址格式錯誤")?).subject(subject).header(ContentType::TEXT_PLAIN).body(text)?;
        self.smtp.send(m).await?;
        Ok(())
    }

    /// 通知管理者系統出了問題
    pub async fn alert(&self, to: &str, subject: &str, body: &str) -> Result<()> {
        self.send(to, &format!("【館藏系統】{subject}"), body).await
    }

    /// 寄出一則，回傳是否還有下一則。失敗時逐次拉長間隔，最多試 6 次；超過 2 天的不再寄，避免日後才設定 SMTP 時一次寄出大量舊通知
    pub async fn send_one(&self, pool: &Pool) -> Result<bool> {
        let c = pool.get().await?;
        // 先記下一次嘗試時間再寄：寄到一半當機時，下次重試而不是永遠卡住
        let r = c.query_opt(
            "UPDATE notice n SET tries = tries + 1, next_try = now() + interval '5 minutes' * power(3, tries) FROM patron p
             WHERE p.id = n.patron_id AND n.id = (SELECT n.id FROM notice n JOIN patron p ON p.id = n.patron_id WHERE n.sent_at IS NULL AND n.tries < 6 AND n.next_try <= now() AND n.created_at > now() - interval '2 days' AND p.email IS NOT NULL ORDER BY n.next_try LIMIT 1 FOR UPDATE OF n SKIP LOCKED)
             RETURNING n.id, p.email, n.subject, n.body", &[]).await?;
        let Some(r) = r else { return Ok(false) };
        let id: i64 = r.get(0);
        match self.send(r.get(1), r.get(2), r.get(3)).await {
            Ok(()) => c.execute("UPDATE notice SET sent_at = now(), error = NULL WHERE id = $1", &[&id]).await?,
            Err(e) => {
                tracing::warn!("通知 {id} 寄送失敗：{e:#}");
                c.execute("UPDATE notice SET error = $2 WHERE id = $1", &[&id, &format!("{e:#}").chars().take(300).collect::<String>()]).await?
            }
        };
        Ok(true)
    }
}
