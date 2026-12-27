mod acq;
mod acq_page;
mod auth;
mod authority;
mod authority_import;
mod authority_page;
mod backup;
mod bench;
mod calendar;
mod catalog;
mod catalog_page;
mod circ;
mod db;
mod eres;
mod eres_page;
mod hold;
mod icons;
mod import;
mod index;
mod marc;
mod notice;
mod patron;
mod patron_page;
mod reader_page;
mod serial;
mod sip;
mod staff;
mod text;
mod totp;
mod ui;
mod web;
mod z3950;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::{path::PathBuf, sync::Arc, time::Instant};

/// 超大型圖書館館藏管理系統
#[derive(Parser)]
struct Cli {
    #[arg(long, env = "DATABASE_URL", hide_env_values = true)]
    database_url: String,
    /// 搜尋索引所在目錄
    #[arg(long, env = "LIBRARY_DATA", default_value = "data")]
    data: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 建立或升級資料表
    Migrate,
    /// 匯入 MARC 21（ISO 2709，UTF-8，可為 .gz）
    Import {
        /// 資料來源代碼，與控制號一起識別書目
        #[arg(long)]
        source: String,
        #[arg(long, default_value_t = 8)]
        workers: usize,
        files: Vec<PathBuf>,
    },
    /// 匯入權威檔（MARC 21、MARCXML，或國會圖書館的 MADS/RDF JSON-LD，可為 .gz）。可重跑
    ImportAuthority {
        /// 資料來源代碼，與控制號一起識別權威
        #[arg(long)]
        source: String,
        /// 有對應漢字時仍以羅馬拼音作為首選
        #[arg(long)]
        latin: bool,
        #[arg(long, default_value_t = 6)]
        workers: usize,
        files: Vec<PathBuf>,
    },
    /// 由資料庫重建搜尋索引，完成後自動切換，不必停機
    Reindex {
        #[arg(long, default_value_t = 6)]
        workers: usize,
        #[arg(long, default_value_t = 4000)]
        mem_mb: usize,
    },
    /// 更新首頁的館藏統計
    Stat,
    /// 啟動網站與 API
    Serve {
        #[arg(long, env = "LIBRARY_LISTEN", default_value = "127.0.0.1:8095")]
        listen: String,
        /// 寄信主機，例如 smtps://帳號:密碼@smtp.example.com。不設定就只在網站顯示通知
        #[arg(long, env = "LIBRARY_SMTP_URL", hide_env_values = true)]
        smtp_url: Option<String>,
        /// 寄件人，例如「圖書館 <library@example.com>」
        #[arg(long, env = "LIBRARY_MAIL_FROM", requires = "smtp_url")]
        mail_from: Option<String>,
        /// 通知信中的網站網址
        #[arg(long, env = "LIBRARY_PUBLIC_URL", default_value = "")]
        public_url: String,
        /// 自助借還機（SIP2）的監聽位址，例如 192.168.1.10:6001。沒有加密，不可對外開放
        #[arg(long, env = "LIBRARY_SIP_LISTEN")]
        sip: Option<String>,
        /// Z39.50 的監聽位址，例如 0.0.0.0:210
        #[arg(long, env = "LIBRARY_Z3950_LISTEN")]
        z3950: Option<String>,
        /// 系統出問題（例如備份失敗）時通知的 Email，需要先設定寄信
        #[arg(long, env = "LIBRARY_ALERT_EMAIL")]
        alert_email: Option<String>,
        /// 每天自動備份的目錄；不設定就不備份
        #[arg(long, env = "LIBRARY_BACKUP_DIR")]
        backup_dir: Option<PathBuf>,
        /// 幾點之後備份（台灣時間）
        #[arg(long, env = "LIBRARY_BACKUP_HOUR", default_value_t = 3, value_parser = clap::value_parser!(u32).range(0..24))]
        backup_hour: u32,
        /// 執行 pg_dump 的前置指令，例如「docker exec -i library-db」
        #[arg(long, env = "LIBRARY_PG_TOOLS", default_value = "")]
        pg_tools: String,
    },
    /// 立即備份資料庫
    Backup {
        #[arg(long, env = "LIBRARY_BACKUP_DIR")]
        dir: PathBuf,
        #[arg(long, env = "LIBRARY_PG_TOOLS", default_value = "")]
        pg_tools: String,
    },
    /// 把備份還原到一個新的資料庫並核對，不會動到現有資料庫
    Restore {
        /// 備份檔（.dump），旁邊要有同名的 .json
        file: PathBuf,
        /// 新資料庫的名稱
        #[arg(long)]
        to: String,
        #[arg(long, env = "LIBRARY_PG_TOOLS", default_value = "")]
        pg_tools: String,
    },
    /// 建立管理員帳號並印出臨時密碼；帳號已存在時重設密碼、解除停用並補齊權限
    Admin { username: String },
    /// 灌入合成書目與館藏（只能用在沒有館藏的資料庫）
    Seed {
        #[arg(long)]
        records: i64,
        #[arg(long)]
        items: i64,
        #[arg(long, default_value_t = 6)]
        workers: usize,
    },
    /// 壓力測試：真的會借出再歸還，請勿對正式資料庫執行
    Bench {
        #[arg(long, default_value_t = 32)]
        clients: usize,
        #[arg(long, default_value_t = 10)]
        secs: u64,
        /// 只測搜尋
        #[arg(long)]
        search_only: bool,
        /// 同時查詢數
        #[arg(long, default_value_t = 8)]
        searchers: usize,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    // 沒有 .env 沒關係；有卻寫錯就要停下來，否則錯誤那行之後的設定會全部默默失效
    match dotenvy::dotenv() {
        Err(e) if !e.not_found() => anyhow::bail!(".env 格式錯誤：{e}。含空格的值要加引號"),
        _ => {}
    }
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,tantivy=warn,tokio_postgres=warn".into());
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let Cli { database_url: url, data, cmd } = Cli::parse();
    let (root, t) = (data.join("index"), Instant::now());
    match cmd {
        Cmd::Migrate => db::migrate(&url).await?,
        Cmd::Import { source, workers, files } => {
            anyhow::ensure!(!files.is_empty(), "請指定至少一個檔案");
            let r = import::run(&url, &source, files, workers).await?;
            println!("讀取 {} 筆，新增或更新 {} 筆，{:.0} 秒", r.read, r.written, t.elapsed().as_secs_f64());
            for (why, n) in r.rejected {
                println!("  未匯入 {n} 筆：{why}");
            }
        }
        Cmd::ImportAuthority { source, latin, workers, files } => {
            anyhow::ensure!(!files.is_empty(), "請指定至少一個檔案");
            let r = authority_import::run(&url, &source, files, latin, workers).await?;
            println!("讀取 {} 筆，新增 {} 筆，更新 {} 筆，{:.0} 秒", r.read, r.added, r.changed, t.elapsed().as_secs_f64());
            for (why, n) in r.skipped {
                println!("  未匯入 {n} 筆：{why}");
            }
            println!("搜尋會在背景更新；一次匯入超過 10 萬筆時，執行 reindex 比較快。");
        }
        Cmd::Reindex { workers, mem_mb } => {
            let n = index::rebuild(&url, &root, workers, mem_mb).await?;
            println!("已索引 {n} 筆書目，{:.0} 秒", t.elapsed().as_secs_f64());
        }
        Cmd::Stat => db::refresh_stat(&mut db::connect(&url).await?).await?,
        Cmd::Serve { listen, smtp_url, mail_from, public_url, sip, z3950, alert_email, backup_dir, backup_hour, pg_tools } => {
            let mailer = match (smtp_url.filter(|s| !s.is_empty()), mail_from) {
                (Some(u), Some(f)) => Some(notice::Mailer::new(&u, &f, &public_url)?),
                (Some(_), None) => anyhow::bail!("設定 LIBRARY_SMTP_URL 時也要設定 LIBRARY_MAIL_FROM"),
                _ => None,
            };
            let full = |s: Option<String>| s.filter(|s| !s.is_empty());
            let backup = backup_dir.filter(|d| !d.as_os_str().is_empty()).map(|dir| (backup::Settings { url: url.clone(), dir, tools: backup::tools(&pg_tools) }, backup_hour));
            web::serve(&url, &root, &listen, web::Options { mailer, alert_to: full(alert_email), sip: full(sip), z3950: full(z3950), backup }).await?
        }
        Cmd::Backup { dir, pg_tools } => {
            let (p, n) = backup::backup(&backup::Settings { url, dir, tools: backup::tools(&pg_tools) }).await?;
            println!("已備份到 {}，{} MB，{:.0} 秒", p.display(), n >> 20, t.elapsed().as_secs_f64());
        }
        Cmd::Restore { file, to, pg_tools } => {
            let n = backup::restore(&backup::Settings { url, dir: PathBuf::new(), tools: backup::tools(&pg_tools) }, &file, &to).await?;
            println!("已還原到資料庫 {to}，{n} 張資料表筆數全部相符，{:.0} 秒", t.elapsed().as_secs_f64());
            println!("確認無誤後，把 DATABASE_URL 改成這個資料庫，再執行 reindex。");
        }
        Cmd::Admin { username } => {
            db::migrate(&url).await?;
            match auth::bootstrap(&db::pool(&url, 2)?, &username).await {
                Ok(pw) => println!("帳號：{username}\n臨時密碼：{pw}\n首次登入後會要求更改密碼。"),
                Err(circ::CircError::Denied(m) | circ::CircError::NotFound(m)) => anyhow::bail!(m),
                Err(circ::CircError::Internal(m) | circ::CircError::Invalid(m)) => anyhow::bail!(m),
            }
        }
        Cmd::Seed { records, items, workers } => bench::seed(&url, records, items, workers).await?,
        Cmd::Bench { clients, secs, search_only, searchers } => {
            let pool = db::pool(&url, clients)?;
            if !search_only {
                bench::circulation(&pool, clients, secs).await?;
            }
            bench::search(&pool, Arc::new(index::Engine::new(&root)?), searchers, secs).await?;
        }
    }
    Ok(())
}
