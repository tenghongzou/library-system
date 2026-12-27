//! 自動備份與還原演練。備份檔是 pg_dump 的標準格式，不靠本系統也能用 pg_restore 還原。
use crate::{auth, circ::CircError, db, staff::{User, page}, web::{App, Fail, S, comma}};
use anyhow::{Context, Result, bail, ensure};
use axum::{Extension, extract::State, response::Redirect};
use maud::{Markup, html};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::{Path, PathBuf}, process::Stdio, sync::Arc, time::Duration};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, process::Command};
use tokio_postgres::{Client, Config};

/// 同時只能有一個備份或演練，多台伺服器也一樣
const LOCK: i64 = 727006;

#[derive(Clone)]
pub struct Settings {
    pub url: String,
    pub dir: PathBuf,
    /// 執行 pg_dump 的前置指令，例如「docker exec -i library-db」；空白表示本機直接執行
    pub tools: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Manifest {
    file: String,
    bytes: u64,
    sha256: String,
    schema: i32,
    at: chrono::DateTime<chrono::Utc>,
    /// 備份那一瞬間每張表的筆數，還原後逐一核對
    rows: BTreeMap<String, i64>,
}

fn tool(s: &Settings, name: &str, db: &str) -> Result<Command> {
    let cfg: Config = s.url.parse()?;
    let user = cfg.get_user().context("DATABASE_URL 缺少使用者")?.to_string();
    let mut c = match s.tools.split_first() {
        Some((first, rest)) => { let mut c = Command::new(first); c.args(rest).arg(name); c }
        None => {
            let mut c = Command::new(name);
            if let Some(tokio_postgres::config::Host::Tcp(h)) = cfg.get_hosts().first() { c.env("PGHOST", h); }
            if let Some(p) = cfg.get_ports().first() { c.env("PGPORT", p.to_string()); }
            // 用環境變數傳密碼，不會出現在程序清單
            if let Some(p) = cfg.get_password() { c.env("PGPASSWORD", String::from_utf8_lossy(p).as_ref()); }
            c
        }
    };
    c.args(["-U", &user, "-d", db]).stderr(Stdio::piped()).kill_on_drop(true);
    #[cfg(windows)]
    c.creation_flags(0x0800_0000); // 不要跳出命令視窗
    Ok(c)
}

/// 各資料表的實際筆數（分割表算在母表）
async fn rows(c: &Client) -> Result<BTreeMap<String, i64>> {
    let names = c.query("SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p') AND NOT c.relispartition ORDER BY 1", &[]).await?;
    let mut m = BTreeMap::new();
    for r in names {
        let n: String = r.get(0);
        // 演練時不比對備份紀錄本身：備份途中它會改變
        if n != "backup_run" {
            m.insert(n.clone(), c.query_one(&format!("SELECT count(*) FROM public.\"{n}\""), &[]).await?.get(0));
        }
    }
    Ok(m)
}

async fn failed(child: tokio::process::Child, what: &str) -> Result<()> {
    let o = child.wait_with_output().await?;
    let err = String::from_utf8_lossy(&o.stderr);
    ensure!(o.status.success(), "{what} 失敗：{}", err.trim().chars().rev().take(500).collect::<Vec<_>>().into_iter().rev().collect::<String>());
    Ok(())
}

pub async fn backup(s: &Settings) -> Result<(PathBuf, u64)> {
    std::fs::create_dir_all(&s.dir).with_context(|| format!("無法建立 {}", s.dir.display()))?;
    let c = db::connect(&s.url).await?;
    ensure!(c.query_one("SELECT pg_try_advisory_lock($1)", &[&LOCK]).await?.get::<_, bool>(0), "已有備份或還原演練在進行");
    // 筆數與備份內容取自同一個快照，才能逐一核對
    c.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await?;
    let snapshot: String = c.query_one("SELECT pg_export_snapshot()", &[]).await?.get(0);
    let schema: i32 = c.query_one("SELECT max(version) FROM schema_version", &[]).await?.get(0);
    let rows = rows(&c).await?;
    let at = chrono::Utc::now();
    let name = format!("library-{}.dump", crate::marc::taipei_now().format("%Y%m%d-%H%M%S"));
    let (path, part) = (s.dir.join(&name), s.dir.join(format!("{name}.part")));
    let cfg: Config = s.url.parse()?;
    let r = async {
        let mut child = tool(s, "pg_dump", cfg.get_dbname().unwrap_or("library"))?.args(["-Fc", "--compress=zstd:3", "--no-owner", "--no-privileges", &format!("--snapshot={snapshot}")]).stdin(Stdio::null()).stdout(Stdio::piped()).spawn().context("無法執行 pg_dump，請檢查 LIBRARY_PG_TOOLS")?;
        let (mut out, mut f) = (child.stdout.take().context("沒有輸出")?, tokio::fs::File::create(&part).await?);
        let (mut buf, mut sha, mut bytes) = (vec![0; 1 << 20], Sha256::new(), 0u64);
        // 同時讀錯誤輸出，免得訊息太多時 pg_dump 卡住
        let mut err = child.stderr.take().context("沒有錯誤輸出")?;
        let err = tokio::spawn(async move { let mut s = vec![]; let _ = err.read_to_end(&mut s).await; s });
        loop {
            let n = out.read(&mut buf).await?;
            if n == 0 { break }
            sha.update(&buf[..n]);
            bytes += n as u64;
            f.write_all(&buf[..n]).await?;
        }
        f.sync_all().await?;
        let status = child.wait().await?;
        let err = err.await?;
        ensure!(status.success(), "pg_dump 失敗：{}", String::from_utf8_lossy(&err).trim());
        ensure!(bytes > 1000, "備份檔異常地小");
        let m = Manifest { file: name.clone(), bytes, sha256: sha.finalize().iter().map(|b| format!("{b:02x}")).collect(), schema, at, rows };
        tokio::fs::rename(&part, &path).await?;
        // 說明檔最後才寫：有說明檔的才是完整的備份
        tokio::fs::write(path.with_extension("json"), serde_json::to_vec_pretty(&m)?).await?;
        anyhow::Ok(bytes)
    }.await;
    if r.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    let bytes = r?;
    prune(&s.dir)?;
    Ok((path, bytes))
}

fn manifests(dir: &Path) -> Result<Vec<Manifest>> {
    let mut v: Vec<Manifest> = std::fs::read_dir(dir)?.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "json")).filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()).collect();
    v.sort_by(|a, b| b.at.cmp(&a.at));
    Ok(v)
}

/// 留最近 7 天的全部、最近 5 週每週一份、最近 12 個月每月一份。回傳要保留的檔名
fn keep(all: &[(String, chrono::NaiveDate)], today: chrono::NaiveDate) -> std::collections::HashSet<String> {
    use chrono::Datelike;
    let (mut out, mut weeks, mut months) = (std::collections::HashSet::new(), std::collections::HashSet::new(), std::collections::HashSet::new());
    // 由新到舊：每週、每月留最新的一份
    for (n, (name, d)) in all.iter().enumerate() {
        let age = (today - *d).num_days();
        if n == 0 || age < 7 || (age < 35 && weeks.insert(d.iso_week())) || (age < 366 && months.insert((d.year(), d.month()))) {
            out.insert(name.clone());
        }
    }
    out
}
fn prune(dir: &Path) -> Result<()> {
    let day = |m: &Manifest| m.at.with_timezone(&crate::marc::taipei_now().timezone()).date_naive();
    let all: Vec<_> = manifests(dir)?.iter().map(|m| (m.file.clone(), day(m))).collect();
    let keep = keep(&all, crate::marc::taipei_now().date_naive());
    // 只刪有說明檔、確定是本程式產生的備份
    for (f, _) in all.iter().filter(|a| !keep.contains(&a.0)) {
        ensure!(f.starts_with("library-") && f.ends_with(".dump") && !f.contains(['/', '\\']), "備份檔名不正確：{f}");
        let _ = std::fs::remove_file(dir.join(f));
        std::fs::remove_file(dir.join(f).with_extension("json"))?;
    }
    Ok(())
}

async fn sum(path: &Path) -> Result<(String, u64)> {
    let mut f = tokio::fs::File::open(path).await.with_context(|| format!("無法開啟 {}", path.display()))?;
    let (mut buf, mut sha, mut n) = (vec![0; 1 << 20], Sha256::new(), 0u64);
    loop {
        let k = f.read(&mut buf).await?;
        if k == 0 { break }
        sha.update(&buf[..k]);
        n += k as u64;
    }
    Ok((sha.finalize().iter().map(|b| format!("{b:02x}")).collect(), n))
}

fn quote(db: &str) -> Result<&str> {
    ensure!(!db.is_empty() && db.len() < 60 && db.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'), "資料庫名稱只能用小寫英文、數字和底線");
    Ok(db)
}

/// 還原到一個新的資料庫並核對。絕不覆蓋既有資料庫
pub async fn restore(s: &Settings, path: &Path, target: &str) -> Result<usize> {
    let target = quote(target)?;
    let m: Manifest = serde_json::from_slice(&std::fs::read(path.with_extension("json")).context("找不到備份的說明檔（.json）")?)?;
    let (sha, bytes) = sum(path).await?;
    ensure!(sha == m.sha256 && bytes == m.bytes, "備份檔已損壞：檢查碼不符");
    let admin = db::connect(&s.url).await?;
    if admin.query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&target]).await?.is_some() {
        bail!("資料庫 {target} 已存在。為避免蓋掉資料，請指定新的名稱");
    }
    admin.batch_execute(&format!("CREATE DATABASE {target}")).await?;
    let r = async {
        let mut child = tool(s, "pg_restore", target)?.args(["--no-owner", "--no-privileges", "--exit-on-error"]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().context("無法執行 pg_restore")?;
        let (mut stdin, mut f) = (child.stdin.take().context("無法輸入")?, tokio::fs::File::open(path).await?);
        // pg_restore 出錯會提早結束，這時寫入失敗的原因要看它自己的訊息
        let copied = tokio::io::copy(&mut f, &mut stdin).await;
        drop(stdin);
        failed(child, "pg_restore").await?;
        copied?;
        let cfg: Config = s.url.parse()?;
        let mut cfg = cfg.clone();
        cfg.dbname(target);
        let (c, conn) = cfg.connect(tokio_postgres::NoTls).await?;
        let conn = tokio::spawn(conn);
        let got = rows(&c).await?;
        for (t, n) in &m.rows {
            ensure!(got.get(t) == Some(n), "資料表 {t} 筆數不符：備份時 {n}，還原後 {:?}", got.get(t));
        }
        ensure!(got.len() == m.rows.len(), "資料表數量不符");
        let v: i32 = c.query_one("SELECT max(version) FROM public.schema_version", &[]).await?.get(0);
        ensure!(v == m.schema, "資料結構版本不符");
        drop(c);
        let _ = conn.await;
        anyhow::Ok(got.len())
    }.await;
    if r.is_err() {
        // 只會刪除剛才自己建立的
        let _ = admin.batch_execute(&format!("DROP DATABASE {target} WITH (FORCE)")).await;
    }
    r
}

/// 還原最新的備份到暫時資料庫、核對、再刪除
pub async fn drill(s: &Settings) -> Result<(String, usize)> {
    let m = manifests(&s.dir)?.into_iter().next().context("還沒有任何備份")?;
    let lock = db::connect(&s.url).await?;
    ensure!(lock.query_one("SELECT pg_try_advisory_lock($1)", &[&LOCK]).await?.get::<_, bool>(0), "已有備份或還原演練在進行");
    let db = format!("library_drill_{}", chrono::Utc::now().format("%Y%m%d%H%M%S%3f"));
    let n = restore(s, &s.dir.join(&m.file), &db).await?;
    lock.batch_execute(&format!("DROP DATABASE {db} WITH (FORCE)")).await?;
    Ok((m.file, n))
}

/// 執行並留下紀錄，失敗時通知管理者
pub async fn run(app: &App, s: &Settings, kind: &str) {
    let id = async { anyhow::Ok(app.pool.get().await?.query_one("INSERT INTO backup_run (kind) VALUES ($1) RETURNING id", &[&kind]).await?.get::<_, i64>(0)) }.await;
    let r = if kind == "drill" { drill(s).await.map(|(f, n)| (None, format!("{f}，{n} 張資料表筆數全部相符"))) } else { backup(s).await.map(|(p, n)| (Some(n as i64), p.file_name().unwrap_or_default().to_string_lossy().into_owned())) };
    let (ok, bytes, detail) = match r {
        Ok((b, d)) => (true, b, d),
        Err(e) => {
            tracing::error!("{} 失敗：{e:#}", if kind == "drill" { "還原演練" } else { "備份" });
            app.alert(if kind == "drill" { "還原演練失敗" } else { "備份失敗" }, &format!("{e:#}")).await;
            (false, None, format!("{e:#}"))
        }
    };
    let saved = async { app.pool.get().await?.execute("UPDATE backup_run SET ok = $2, finished_at = now(), bytes = $3, detail = $4 WHERE id = $1", &[&id?, &ok, &bytes, &detail]).await?; anyhow::Ok(()) }.await;
    if let Err(e) = saved {
        tracing::error!("無法記錄備份結果：{e:#}");
    }
}

/// 每天到了指定時間（台灣時間）就備份；最近 7 天沒有成功演練過就接著演練
pub async fn schedule(app: Arc<App>, s: Settings, hour: u32) {
    use chrono::Timelike;
    loop {
        let due = async {
            let r = app.pool.get().await?.query_one(
                "SELECT EXISTS (SELECT 1 FROM backup_run WHERE kind = 'backup' AND (ok OR started_at > now() - interval '1 hour') AND (started_at AT TIME ZONE 'Asia/Taipei')::date = (now() AT TIME ZONE 'Asia/Taipei')::date),
                        EXISTS (SELECT 1 FROM backup_run WHERE kind = 'drill' AND (started_at > now() - interval '1 day' OR (ok AND started_at > now() - interval '6 days 12 hours')))", &[]).await?;
            anyhow::Ok((!r.get::<_, bool>(0), !r.get::<_, bool>(1)))
        }.await;
        match due {
            Ok((backup, drill)) if crate::marc::taipei_now().hour() >= hour => {
                if backup { run(&app, &s, "backup").await }
                if drill { run(&app, &s, "drill").await }
            }
            Ok(_) => {}
            Err(e) => tracing::error!("無法檢查備份時程：{e:#}"),
        }
        tokio::time::sleep(Duration::from_secs(600)).await;
    }
}

/// 給健康檢查用：off 沒設定、ok、stale 超過 36 小時沒有成功的備份
pub async fn health(app: &App) -> Result<&'static str, CircError> {
    if app.backup.is_none() {
        return Ok("off");
    }
    let ok: bool = app.pool.get().await?.query_one("SELECT EXISTS (SELECT 1 FROM backup_run WHERE kind = 'backup' AND ok AND finished_at > now() - interval '36 hours')", &[]).await?.get(0);
    Ok(if ok { "ok" } else { "stale" })
}

pub async fn view(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    let rows = a.pool.get().await?.query("SELECT kind, ok, to_char(started_at AT TIME ZONE 'Asia/Taipei', 'YYYY-MM-DD HH24:MI'), extract(epoch FROM finished_at - started_at)::int, bytes, detail FROM backup_run ORDER BY id DESC LIMIT 60", &[]).await?;
    let state = health(&a).await?;
    Ok(page(&me, "備份", html! {
        h1 { "備份" }
        @match state {
            "off" => { p.note.no { (crate::ui::icon("circle-x")) span { "還沒有設定自動備份。請在主機設定 LIBRARY_BACKUP_DIR 後重新啟動。" } } }
            "ok" => { p.note.yes { (crate::ui::icon("circle-check")) span { "最近 36 小時內有成功的備份。" } } }
            _ => { p.note.no { (crate::ui::icon("circle-x")) span { "超過 36 小時沒有成功的備份，請立即處理。" } } }
        }
        @if let Some(s) = &a.backup {
            p { "每天自動備份到 " code { (s.dir.display()) } "，每週自動還原一次到暫時的資料庫並核對筆數。保留最近 7 天、5 週各一份、12 個月各一份。" }
            form.inline method="post" action="/backup" { button { "立即備份" } button.ghost formaction="/backup/drill" { "立即還原演練" } }
        }
        @if !rows.is_empty() { div.scroll tabindex="0" role="region" aria-label="紀錄" { table {
            thead { tr { th { "開始時間" } th { "項目" } th { "結果" } th.n { "秒數" } th.n { "大小（KB）" } th { "說明" } } }
            tbody { @for r in &rows { tr {
                td.time { (r.get::<_, String>(2)) } td { @if r.get::<_, &str>(0) == "drill" { "還原演練" } @else { "備份" } }
                td { @match r.get::<_, Option<bool>>(1) { Some(true) => { (crate::ui::ok("成功")) } Some(false) => { (crate::ui::bad("失敗")) } None => { "進行中或中斷" } } }
                td.n { (r.get::<_, Option<i32>>(3).map(|n| n.to_string()).unwrap_or_default()) } td.n { (r.get::<_, Option<i64>>(4).map(|n| comma(n / 1024)).unwrap_or_default()) } td { (r.get::<_, String>(5)) }
            } } }
        } } }
    }))
}
async fn start(a: Arc<App>, me: &auth::Me, kind: &'static str) -> Result<Redirect, Fail> {
    if let Some(s) = a.backup.clone() {
        auth::log(&a.pool.get().await?, &me.by, "backup", if kind == "drill" { "還原演練" } else { "備份" }, "").await?;
        tokio::spawn(async move { run(&a, &s, kind).await });
        // 等一下再轉回去，清單才看得到剛開始的這一筆
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    Ok(Redirect::to("/backup"))
}
pub async fn now(State(a): S, Extension(me): User) -> Result<Redirect, Fail> {
    start(a, &me, "backup").await
}
pub async fn drill_now(State(a): S, Extension(me): User) -> Result<Redirect, Fail> {
    start(a, &me, "drill").await
}

pub fn tools(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circ::tests::setup;

    #[test]
    fn 保留規則() {
        let d = |s: &str| s.parse::<chrono::NaiveDate>().unwrap();
        let today = d("2026-12-27");
        let all: Vec<_> = (0..800).map(|n| (format!("f{n}"), today - chrono::Days::new(n))).collect();
        let k = keep(&all, today);
        assert!((0..7).all(|n| k.contains(&format!("f{n}"))));
        assert!((17..=26).contains(&k.len()), "{}", k.len());
        assert!(!k.contains("f500"));
        // 停擺很久之後，唯一的舊備份不可刪
        assert_eq!(keep(&all[700..], today).len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 備份還原與損壞偵測() {
        let p = setup("backup").await;
        let base = std::env::var("DATABASE_URL").unwrap();
        let dir = std::env::temp_dir().join(format!("library-backup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Settings { url: format!("{}/library_test_backup", base.rsplit_once('/').unwrap().0), dir: dir.clone(), tools: tools(&std::env::var("LIBRARY_PG_TOOLS").unwrap_or_default()) };
        assert!(drill(&s).await.is_err(), "沒有備份時演練要失敗");
        let (path, bytes) = backup(&s).await.unwrap();
        assert!(bytes > 1000 && path.exists());
        // 備份後才寫入的資料不影響核對
        p.get().await.unwrap().batch_execute("INSERT INTO patron (type_id, expires, card_no, name) VALUES (1, '2999-01-01', 'NEW', 'x')").await.unwrap();
        assert!(drill(&s).await.unwrap().1 > 30);
        assert!(restore(&s, &path, "library_test_backup").await.unwrap_err().to_string().contains("已存在"), "絕不覆蓋既有資料庫");
        assert!(restore(&s, &path, "x; DROP").await.is_err());
        let mut b = std::fs::read(&path).unwrap();
        let at = b.len() / 2;
        b[at] ^= 1;
        std::fs::write(&path, b).unwrap();
        assert!(drill(&s).await.unwrap_err().to_string().contains("檢查碼不符"));
        let left: i64 = p.get().await.unwrap().query_one("SELECT count(*) FROM pg_database WHERE datname LIKE 'library_drill_%'", &[]).await.unwrap().get(0);
        assert_eq!(left, 0, "演練用的資料庫要清掉");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
