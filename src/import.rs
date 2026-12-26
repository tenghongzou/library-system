//! 批次匯入 ISO 2709 檔（可為 .gz）。重複匯入同一檔案不會產生重複書目。
use crate::{db, marc::{END_OF_RECORD, Marc}};
use anyhow::{Context, Result};
use flate2::read::MultiGzDecoder;
use std::{collections::BTreeMap, io::{BufRead, BufReader, Read}, path::{Path, PathBuf}};
use tokio_postgres::{Client, binary_copy::BinaryCopyInWriter, types::Type};

const BATCH: usize = 5000;

#[derive(Default, Debug)]
pub struct Report {
    pub read: u64,
    pub written: u64,
    pub rejected: BTreeMap<String, u64>,
}
impl Report {
    fn add(&mut self, o: Report) {
        self.read += o.read;
        self.written += o.written;
        for (k, n) in o.rejected {
            *self.rejected.entry(k).or_default() += n;
        }
    }
}

/// 開啟檔案，自動辨識 .gz
pub fn open(path: &Path) -> Result<Box<dyn BufRead>> {
    let mut head = [0u8; 2];
    let gz = std::fs::File::open(path)?.read_exact(&mut head).is_ok() && head == [0x1F, 0x8B];
    let f = std::fs::File::open(path)?;
    Ok(if gz { Box::new(BufReader::with_capacity(1 << 20, MultiGzDecoder::new(f))) } else { Box::new(BufReader::with_capacity(1 << 20, f)) })
}

fn read_batches(path: &Path, tx: &crossbeam_channel::Sender<Vec<Vec<u8>>>) -> Result<()> {
    let mut r = open(path)?;
    let mut batch = Vec::with_capacity(BATCH);
    loop {
        let mut raw = vec![];
        // 損壞的檔案可能一直沒有結束符號，設上限避免吃光記憶體；ISO 2709 單筆最長 99,999
        (&mut r).take(1 << 20).read_until(END_OF_RECORD, &mut raw)?;
        if raw.is_empty() {
            break;
        }
        let blank = raw.iter().take_while(|b| b.is_ascii_whitespace()).count();
        raw.drain(..blank);
        if !raw.is_empty() {
            batch.push(raw);
        }
        if batch.len() == BATCH && tx.send(std::mem::replace(&mut batch, Vec::with_capacity(BATCH))).is_err() {
            return Ok(()); // 寫入端已失敗，錯誤由寫入端回報
        }
    }
    if !batch.is_empty() {
        let _ = tx.send(batch);
    }
    Ok(())
}

async fn write(c: &mut Client, source: &str, batch: Vec<Vec<u8>>) -> Result<Report> {
    let mut rep = Report { read: batch.len() as u64, ..Default::default() };
    // 依控制號排序，多個工作者同時更新時加鎖順序一致，不會死結；同批重複者以後出現的為準
    let mut rows = BTreeMap::new();
    for raw in batch {
        match Marc::parse(&raw).map(|m| m.summary()) {
            Ok(Some(s)) => {
                rows.insert(s.control_no.clone(), (s, raw));
            }
            Ok(None) => *rep.rejected.entry("缺少控制號或書名".into()).or_default() += 1,
            Err(e) => *rep.rejected.entry(e.to_string()).or_default() += 1,
        }
    }
    let tx = c.transaction().await?;
    tx.batch_execute("CREATE TEMP TABLE inc (n int, kind smallint, year smallint, control_no text, lang text, title text, creator text, class_no text, marc bytea) ON COMMIT DROP").await?;
    let sink = tx.copy_in("COPY inc FROM STDIN BINARY").await?;
    let w = BinaryCopyInWriter::new(sink, &[Type::INT4, Type::INT2, Type::INT2, Type::TEXT, Type::TEXT, Type::TEXT, Type::TEXT, Type::TEXT, Type::BYTEA]);
    let mut w = std::pin::pin!(w);
    for (n, (s, raw)) in rows.values().enumerate() {
        w.as_mut().write(&[&(n as i32), &(s.kind as i16), &s.year, &s.control_no, &s.lang, &s.title, &s.creator, &s.class_no, raw]).await?;
    }
    w.finish().await?;
    let kept = tx.query_one("SELECT count(*) FROM inc JOIN record r ON r.source = $1 AND r.control_no = inc.control_no WHERE r.edited AND r.marc IS DISTINCT FROM inc.marc", &[&source]).await?.get::<_, i64>(0);
    if kept > 0 {
        rep.rejected.insert("本館已修改或刪除，保留本館版本".into(), kept as u64);
    }
    // 館藏的類型決定能否外借，書目類型改了要跟著改；刻意設成不同類型的（例如書附光碟）不動
    tx.execute("UPDATE item i SET kind = inc.kind FROM inc JOIN record r ON r.source = $1 AND r.control_no = inc.control_no WHERE i.record_id = r.id AND i.kind = r.kind AND r.kind <> inc.kind AND NOT r.edited", &[&source]).await?;
    // 內容沒變的不更新，重跑同一檔案時不會產生死列與多餘的索引工作
    rep.written = tx.execute(
        "WITH up AS (
           INSERT INTO record (kind, year, source, control_no, lang, title, creator, class_no, marc)
           SELECT kind, year, $1, control_no, lang, title, creator, class_no, marc FROM inc ORDER BY n
           ON CONFLICT (source, control_no) DO UPDATE SET kind = excluded.kind, year = excluded.year, lang = excluded.lang, title = excluded.title,
             creator = excluded.creator, class_no = excluded.class_no, marc = excluded.marc, deleted = false, updated_at = now()
           WHERE NOT record.edited AND (record.marc IS DISTINCT FROM excluded.marc OR record.deleted)
           RETURNING id)
         INSERT INTO index_queue (record_id) SELECT id FROM up ORDER BY id
         ON CONFLICT (record_id) DO UPDATE SET token = excluded.token", &[&source]).await?;
    tx.commit().await?;
    Ok(rep)
}

pub async fn run(url: &str, source: &str, files: Vec<PathBuf>, workers: usize) -> Result<Report> {
    let (tx, rx) = crossbeam_channel::bounded::<Vec<Vec<u8>>>(workers * 2);
    // 解壓縮單執行緒最慢，所以每個檔案各用一條
    let readers: Vec<_> = files.into_iter().map(|f| {
        let tx = tx.clone();
        std::thread::spawn(move || read_batches(&f, &tx).with_context(|| format!("讀取 {} 失敗", f.display())))
    }).collect();
    drop(tx);
    let mut tasks = vec![];
    for _ in 0..workers {
        let (rx, mut c, source) = (rx.clone(), db::connect(url).await?, source.to_string());
        tasks.push(tokio::spawn(async move {
            c.batch_execute("SET synchronous_commit = off").await?;
            let mut rep = Report::default();
            while let Ok(b) = tokio::task::block_in_place(|| rx.recv()) {
                rep.add(write(&mut c, &source, b).await?);
            }
            anyhow::Ok(rep)
        }));
    }
    drop(rx);
    let mut rep = Report::default();
    for t in tasks {
        rep.add(t.await??);
    }
    for r in readers {
        r.join().expect("讀檔執行緒異常結束")?;
    }
    Ok(rep)
}
