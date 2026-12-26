mod bench;
mod circ;
mod db;
mod import;
mod index;
mod marc;
mod text;
mod web;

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
        /// 流通 API 的館員權杖，至少 32 字元
        #[arg(long, env = "LIBRARY_STAFF_TOKEN", hide_env_values = true)]
        staff_token: String,
    },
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
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    dotenvy::dotenv().ok();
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
                println!("  拒收 {n} 筆：{why}");
            }
        }
        Cmd::Reindex { workers, mem_mb } => {
            let n = index::rebuild(&url, &root, workers, mem_mb).await?;
            println!("已索引 {n} 筆書目，{:.0} 秒", t.elapsed().as_secs_f64());
        }
        Cmd::Stat => db::refresh_stat(&mut db::connect(&url).await?).await?,
        Cmd::Serve { listen, staff_token } => web::serve(&url, &root, &listen, staff_token).await?,
        Cmd::Seed { records, items, workers } => bench::seed(&url, records, items, workers).await?,
        Cmd::Bench { clients, secs } => {
            let pool = db::pool(&url, clients)?;
            bench::circulation(&pool, clients, secs).await?;
            bench::search(&pool, Arc::new(index::Engine::new(&root)?), 8, secs).await?;
        }
    }
    Ok(())
}
