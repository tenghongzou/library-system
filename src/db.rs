//! 連線池、結構遷移與分割表維護。
use anyhow::{Context, Result};
use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use tokio_postgres::{Client, NoTls};

const MIGRATIONS: &[(i32, &str)] = &[(1, include_str!("../migrations/001_init.sql")), (2, include_str!("../migrations/002_staff.sql")), (3, include_str!("../migrations/003_catalog.sql")), (4, include_str!("../migrations/004_authority.sql")), (5, include_str!("../migrations/005_authority_source.sql")), (6, include_str!("../migrations/006_circulation.sql")), (7, include_str!("../migrations/007_acquisition.sql")), (8, include_str!("../migrations/008_operations.sql"))];

pub fn pool(url: &str, size: usize) -> Result<Pool> {
    let cfg: tokio_postgres::Config = url.parse().context("DATABASE_URL 格式錯誤")?;
    let m = Manager::from_config(cfg, NoTls, ManagerConfig { recycling_method: RecyclingMethod::Fast });
    Ok(Pool::builder(m).max_size(size).build()?)
}

/// 不進連線池的獨立連線，給批次工作使用
pub async fn connect(url: &str) -> Result<Client> {
    let (c, conn) = tokio_postgres::connect(url, NoTls).await.context("無法連線資料庫")?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            tracing::error!("資料庫連線中斷：{e}");
        }
    });
    Ok(c)
}

pub async fn migrate(url: &str) -> Result<()> {
    let mut c = connect(url).await?;
    let tx = c.transaction().await?;
    tx.batch_execute("SELECT pg_advisory_xact_lock(727001); CREATE TABLE IF NOT EXISTS schema_version (version int PRIMARY KEY, applied_at timestamptz NOT NULL DEFAULT now())").await?;
    let have: i32 = tx.query_one("SELECT coalesce(max(version), 0) FROM schema_version", &[]).await?.get(0);
    for (v, sql) in MIGRATIONS.iter().filter(|m| m.0 > have) {
        tx.batch_execute(sql).await.with_context(|| format!("遷移 {v} 失敗"))?;
        tx.execute("INSERT INTO schema_version (version) VALUES ($1)", &[v]).await?;
        tracing::info!("已套用遷移 {v}");
    }
    tx.commit().await?;
    ensure_partitions(&c).await
}

/// 預先建立本月與後兩個月的借閱歷史與稽核分割。漏建時資料會落到 default 分割，不會遺失。
pub async fn ensure_partitions(c: &Client) -> Result<()> {
    c.batch_execute(
        "DO $$ DECLARE m date; t text; BEGIN
           PERFORM pg_advisory_xact_lock(727002);
           FOREACH t IN ARRAY ARRAY['loan_history', 'audit'] LOOP FOR i IN 0..2 LOOP
             m := date_trunc('month', now())::date + make_interval(months => i);
             EXECUTE format('CREATE TABLE IF NOT EXISTS %I PARTITION OF %I FOR VALUES FROM (%L) TO (%L)',
                            t || to_char(m, '_YYYYMM'), t, m, m + interval '1 month');
           END LOOP; END LOOP; END $$",
    )
    .await
    .context("建立每月分割失敗")
}

pub async fn refresh_stat(c: &mut Client) -> Result<()> {
    let tx = c.transaction().await?;
    tx.batch_execute(
        "DELETE FROM stat;
         INSERT INTO stat (kind, records, items, units)
         SELECT kind, coalesce(r.n, 0), coalesce(i.n, 0), coalesce(r.u, 0)
         FROM (SELECT kind, count(*) n, sum(unit_count)::bigint u FROM record WHERE NOT deleted GROUP BY kind) r
         FULL JOIN (SELECT kind, count(*) n FROM item WHERE status <> 4 GROUP BY kind) i USING (kind)",
    )
    .await?;
    tx.commit().await?;
    Ok(())
}
