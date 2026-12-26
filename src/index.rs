//! 書目搜尋索引。資料庫是唯一真相，索引可隨時重建；館藏狀態不進索引，由資料庫即時查。
use crate::{db, marc::{self, Marc}, text::{self, ZhTokenizer}};
use anyhow::{Context, Result, ensure};
use deadpool_postgres::Pool;
use futures_util::TryStreamExt;
use serde::Serialize;
use std::{collections::HashMap, ops::Bound, path::{Path, PathBuf}, sync::{Arc, Mutex, RwLock, atomic::{AtomicI64, AtomicU64, Ordering}}};
use tantivy::{
    DocId, Index, IndexReader, IndexWriter, Order, ReloadPolicy, Score, SegmentOrdinal, SegmentReader, TantivyDocument, Term,
    collector::{Collector, SegmentCollector, TopDocs},
    columnar::Column,
    query::{AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, DisjunctionMaxQuery, Occur, PhraseQuery, Query, RangeQuery, TermQuery},
    schema::{FAST, Field, INDEXED, IndexRecordOption, STRING, Schema, TextFieldIndexing, TextOptions},
};
use tokio_postgres::Row;

const TOKENIZER: &str = "zh";
/// 重建與增量更新互斥。重建期間增量更新暫停，變更留在佇列，等新索引啟用後再套用。
const LOCK: &str = "727003";
const COLUMNS: &str = "id, kind, year, lang, title, creator, marc, deleted";
pub const PAGE: usize = 20;
/// 翻太深沒有實際用途，卻會讓每次查詢都要排序大量結果
pub const MAX_PAGE: usize = 50;

#[derive(Clone, Copy)]
struct Fields {
    id: Field,
    kind: Field,
    year: Field,
    lang: Field,
    title: Field,
    names: Field,
    subjects: Field,
    notes: Field,
    ids: Field,
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let zh = || TextOptions::default().set_indexing_options(TextFieldIndexing::default().set_tokenizer(TOKENIZER).set_index_option(IndexRecordOption::WithFreqsAndPositions));
    let f = Fields {
        id: b.add_u64_field("id", INDEXED | FAST),
        kind: b.add_u64_field("kind", INDEXED | FAST),
        year: b.add_u64_field("year", FAST),
        lang: b.add_u64_field("lang", INDEXED | FAST),
        title: b.add_text_field("title", zh()),
        names: b.add_text_field("names", zh()),
        subjects: b.add_text_field("subjects", zh()),
        notes: b.add_text_field("notes", zh()),
        ids: b.add_text_field("ids", STRING),
    };
    (b.build(), f)
}

/// 三碼語言代碼直接壓成整數，統計時不必查字串字典
fn pack_lang(l: &str) -> u64 {
    l.bytes().take(3).fold(0, |n, b| n << 8 | b as u64)
}
fn unpack_lang(n: u64) -> String {
    [n >> 16, n >> 8, n].iter().map(|b| (b & 0xFF) as u8 as char).collect()
}

fn to_doc(f: &Fields, r: &Row) -> TantivyDocument {
    let mut d = TantivyDocument::default();
    d.add_u64(f.id, r.get::<_, i64>(0) as u64);
    d.add_u64(f.kind, r.get::<_, i16>(1) as u64);
    if let Some(y) = r.get::<_, Option<i16>>(2) {
        d.add_u64(f.year, y as u64);
    }
    if let Some(l) = r.get::<_, Option<&str>>(3) {
        d.add_u64(f.lang, pack_lang(l));
    }
    d.add_text(f.title, r.get::<_, &str>(4));
    let extra = r.get::<_, Option<&[u8]>>(6).and_then(|m| Marc::parse(m).ok()?.summary()).map(|s| s.extra);
    match extra {
        Some(x) => {
            x.titles.iter().for_each(|t| d.add_text(f.title, t));
            x.names.iter().for_each(|t| d.add_text(f.names, t));
            x.subjects.iter().for_each(|t| d.add_text(f.subjects, t));
            x.notes.iter().for_each(|t| d.add_text(f.notes, t));
            x.ids.iter().for_each(|t| d.add_text(f.ids, t));
        }
        None => {
            if let Some(c) = r.get::<_, Option<&str>>(5) {
                d.add_text(f.names, c);
            }
        }
    }
    d
}

fn current(root: &Path) -> Option<String> {
    Some(std::fs::read_to_string(root.join("CURRENT")).ok()?.trim().to_string()).filter(|s| !s.is_empty())
}

fn set_current(root: &Path, name: &str) -> Result<()> {
    std::fs::write(root.join("CURRENT.tmp"), name)?;
    Ok(std::fs::rename(root.join("CURRENT.tmp"), root.join("CURRENT"))?)
}

/// 從資料庫整個重建，完成後原子切換。服務不必停機。
pub async fn rebuild(url: &str, root: &Path, workers: usize, mem_mb: usize) -> Result<u64> {
    std::fs::create_dir_all(root)?;
    let lock = db::connect(url).await?;
    lock.batch_execute(&format!("SELECT pg_advisory_lock({LOCK})")).await?;
    // 所有讀取者共用同一個快照，讀到的是同一瞬間的資料
    let snap = db::connect(url).await?;
    snap.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; CREATE TEMP TABLE done AS SELECT * FROM index_queue").await?;
    let snapshot: String = snap.query_one("SELECT pg_export_snapshot()", &[]).await?.get(0);
    let max: i64 = snap.query_one("SELECT coalesce(max(id), 0) FROM record", &[]).await?.get(0);

    let name = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    let dir = root.join(&name);
    std::fs::create_dir(&dir)?;
    let (schema, f) = schema();
    let index = Index::create_in_dir(&dir, schema)?;
    index.tokenizers().register(TOKENIZER, ZhTokenizer);
    let mut w: IndexWriter = index.writer_with_num_threads(8, mem_mb << 20)?;

    const STEP: i64 = 20_000;
    let (next, count) = (Arc::new(AtomicI64::new(1)), Arc::new(AtomicU64::new(0)));
    let shared = Arc::new(w);
    let mut tasks = vec![];
    for _ in 0..workers {
        let (c, next, count, w) = (db::connect(url).await?, next.clone(), count.clone(), shared.clone());
        c.batch_execute(&format!("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY; SET TRANSACTION SNAPSHOT '{snapshot}'")).await?;
        tasks.push(tokio::spawn(async move {
            let s = c.prepare(&format!("SELECT {COLUMNS} FROM record WHERE id >= $1 AND id < $2 AND NOT deleted")).await?;
            loop {
                let from = next.fetch_add(STEP, Ordering::Relaxed);
                if from > max {
                    return anyhow::Ok(());
                }
                let rows = c.query_raw(&s, [from, from + STEP]).await?;
                let mut rows = std::pin::pin!(rows);
                while let Some(r) = rows.try_next().await? {
                    w.add_document(to_doc(&f, &r))?;
                    let n = count.fetch_add(1, Ordering::Relaxed) + 1;
                    if n % 1_000_000 == 0 {
                        tracing::info!("已送入 {n} 筆");
                    }
                }
            }
        }));
    }
    for t in tasks {
        t.await??;
    }
    w = Arc::into_inner(shared).context("索引寫入器仍被占用")?;
    w.commit()?;
    w.wait_merging_threads()?;
    let n = count.load(Ordering::Relaxed);
    ensure!(index.reader()?.searcher().num_docs() == n, "索引筆數與讀出的書目數不符");

    let prev = current(root);
    set_current(root, &name)?;
    // 只清掉快照當時已在佇列、且之後沒再變動的紀錄
    snap.batch_execute("COMMIT; DELETE FROM index_queue q USING done d WHERE q.record_id = d.record_id AND q.token = d.token").await?;
    // 保留前一版供回復，更舊的刪除（仍被開啟的檔案在 Windows 刪不掉，下次再清）
    for e in std::fs::read_dir(root)?.flatten().filter(|e| e.path().is_dir()) {
        let d = e.file_name().to_string_lossy().to_string();
        if d != name && Some(&d) != prev.as_ref() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
    Ok(n)
}

struct Open {
    name: String,
    reader: IndexReader,
    index: Index,
}

pub struct Engine {
    root: PathBuf,
    fields: Fields,
    open: RwLock<Option<Arc<Open>>>,
    /// 近期查詢結果。瀏覽全館要掃過所有書目算分面，但結果在索引更新前都不變。
    /// 開頭的數字是索引版次，每次更新都加一，避免把更新前算的結果存成新的。
    cache: Mutex<(u64, HashMap<String, Arc<Found>>)>,
}

const CACHE_SIZE: usize = 2000;

#[derive(Default, Clone, Debug, serde::Deserialize)]
#[serde(default)]
pub struct Params {
    pub q: String,
    pub kind: Option<i16>,
    pub lang: Option<String>,
    pub from: Option<i16>,
    pub to: Option<i16>,
    pub sort: Option<String>,
    pub page: Option<usize>,
}

#[derive(Default, Debug, Serialize)]
pub struct Found {
    pub total: u64,
    pub ids: Vec<i64>,
    pub kinds: Vec<(i16, u64)>,
    pub langs: Vec<(String, u64)>,
    pub decades: Vec<(i16, u64)>,
}

impl Engine {
    pub fn new(root: &Path) -> Result<Engine> {
        let e = Engine { root: root.into(), fields: schema().1, open: RwLock::new(None), cache: Mutex::default() };
        if current(root).is_none() {
            // 全新安裝：先開一個空索引，之後的匯入靠佇列更新即可
            let name = "initial";
            std::fs::create_dir_all(root.join(name))?;
            Index::open_or_create(tantivy::directory::MmapDirectory::open(root.join(name))?, schema().0)?;
            set_current(root, name)?;
        }
        e.reopen()?;
        Ok(e)
    }

    /// 重建完成後 CURRENT 會改變，換開新索引。回傳是否有切換。
    fn reopen(&self) -> Result<bool> {
        let name = current(&self.root).context("找不到 CURRENT")?;
        if self.open.read().unwrap().as_ref().is_some_and(|o| o.name == name) {
            return Ok(false);
        }
        let mut index = Index::open_in_dir(self.root.join(&name))?;
        ensure!(index.schema() == schema().0, "索引格式與程式版本不符，請執行 library-system reindex");
        index.tokenizers().register(TOKENIZER, ZhTokenizer);
        index.set_default_multithread_executor()?;
        let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?;
        tracing::info!("使用索引 {name}");
        *self.open.write().unwrap() = Some(Arc::new(Open { name, reader, index }));
        self.forget();
        Ok(true)
    }

    fn handle(&self) -> Arc<Open> {
        self.open.read().unwrap().clone().expect("建構時已開啟")
    }

    pub fn num_docs(&self) -> u64 {
        self.handle().reader.searcher().num_docs()
    }

    fn query(&self, p: &Params) -> Box<dyn Query> {
        let f = &self.fields;
        let term = |t: Term, o| Box::new(TermQuery::new(t, o)) as Box<dyn Query>;
        let freq = IndexRecordOption::WithFreqs;
        let words = |field: Field, w: &[String]| -> Box<dyn Query> {
            let mut t: Vec<Term> = w.iter().map(|w| Term::from_field_text(field, w)).collect();
            if t.len() == 1 { term(t.remove(0), freq) } else { Box::new(PhraseQuery::new(t)) }
        };
        let mut all: Vec<(Occur, Box<dyn Query>)> = vec![];
        let units = text::query_units(&p.q);
        if !p.q.trim().is_empty() {
            // 每個詞都必須出現，但可以分散在不同欄位（書名＋作者）
            let mut every: Vec<(Occur, Box<dyn Query>)> = units.iter().map(|u| {
                let per = [(f.title, 4.0), (f.names, 3.0), (f.subjects, 2.0), (f.notes, 1.0)]
                    .map(|(x, b)| Box::new(BoostQuery::new(words(x, u), b)) as Box<dyn Query>);
                (Occur::Must, Box::new(DisjunctionMaxQuery::with_tie_breaker(per.into(), 0.2)) as Box<dyn Query>)
            }).collect();
            if units.len() > 1 && !every.is_empty() {
                every.push((Occur::Should, Box::new(BoostQuery::new(words(f.title, &units.concat()), 6.0))));
            }
            // 整串當作 ISBN、ISSN 或 LCCN 再比一次
            let id = term(Term::from_field_text(f.ids, &marc::normalize_id(&p.q)), IndexRecordOption::Basic);
            let mut either: Vec<(Occur, Box<dyn Query>)> = vec![(Occur::Should, Box::new(ConstScoreQuery::new(id, 1000.0)))];
            if !every.is_empty() {
                either.push((Occur::Should, Box::new(BooleanQuery::new(every))));
            }
            all.push((Occur::Must, Box::new(BooleanQuery::new(either))));
        }
        let mut filter = |q: Box<dyn Query>| all.push((Occur::Must, Box::new(ConstScoreQuery::new(q, 0.0))));
        if let Some(k) = p.kind {
            filter(term(Term::from_field_u64(f.kind, k as u64), IndexRecordOption::Basic));
        }
        if let Some(l) = p.lang.as_deref().filter(|l| !l.is_empty()) {
            filter(term(Term::from_field_u64(f.lang, pack_lang(l)), IndexRecordOption::Basic));
        }
        if p.from.is_some() || p.to.is_some() {
            let b = |y: Option<i16>| y.map_or(Bound::Unbounded, |y| Bound::Included(Term::from_field_u64(f.year, y.max(0) as u64)));
            filter(Box::new(RangeQuery::new(b(p.from), b(p.to))));
        }
        if all.is_empty() { Box::new(AllQuery) } else { Box::new(BooleanQuery::new(all)) }
    }

    fn forget(&self) {
        let mut c = self.cache.lock().unwrap();
        c.0 += 1;
        c.1.clear();
    }

    pub fn search(&self, p: &Params) -> Result<Arc<Found>> {
        let key = format!("{p:?}");
        let version = {
            let c = self.cache.lock().unwrap();
            if let Some(f) = c.1.get(&key) {
                return Ok(f.clone());
            }
            c.0
        };
        let f = Arc::new(self.search_uncached(p)?);
        let mut c = self.cache.lock().unwrap();
        if c.0 == version {
            if c.1.len() >= CACHE_SIZE {
                c.1.clear();
            }
            c.1.insert(key, f.clone());
        }
        Ok(f)
    }

    pub fn search_uncached(&self, p: &Params) -> Result<Found> {
        let (s, q) = (self.handle().reader.searcher(), self.query(p));
        let top = TopDocs::with_limit(PAGE).and_offset((p.page.unwrap_or(1).clamp(1, MAX_PAGE) - 1) * PAGE);
        let (docs, facets) = if p.sort.as_deref() == Some("new") || p.q.trim().is_empty() {
            let (d, c) = s.search(&q, &(top.order_by_fast_field::<u64>("year", Order::Desc), Facets))?;
            (d.into_iter().map(|x| x.1).collect::<Vec<_>>(), c)
        } else {
            let (d, c) = s.search(&q, &(top.order_by_score(), Facets))?;
            (d.into_iter().map(|x| x.1).collect(), c)
        };
        let mut ids = vec![];
        for d in docs {
            ids.extend(s.segment_reader(d.segment_ord).fast_fields().u64("id")?.first(d.doc_id).map(|i| i as i64));
        }
        let mut kinds: Vec<_> = facets.kinds.iter().enumerate().filter(|x| *x.1 > 0).map(|(k, n)| (k as i16, *n)).collect();
        kinds.sort_by_key(|x| std::cmp::Reverse(x.1));
        let mut langs: Vec<_> = facets.langs.into_iter().map(|(l, n)| (unpack_lang(l), n)).collect();
        langs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        langs.truncate(10);
        let decades = facets.decades.iter().enumerate().rev().filter(|x| *x.1 > 0).map(|(d, n)| (d as i16 * 10, *n)).take(12).collect();
        Ok(Found { total: facets.total, ids, kinds, langs, decades })
    }

    /// 處理一批待更新的書目，回傳筆數。索引先提交、佇列後刪除，中途當機頂多重做，不會漏。
    pub async fn sync_once(&self, pool: &Pool, writer: &mut Option<(String, IndexWriter)>) -> Result<usize> {
        let mut c = pool.get().await?;
        let tx = c.transaction().await?;
        if !tx.query_one(&format!("SELECT pg_try_advisory_xact_lock({LOCK})"), &[]).await?.get::<_, bool>(0) {
            return Ok(0); // 正在重建
        }
        self.reopen()?;
        let q = tx.query("SELECT record_id, token FROM index_queue ORDER BY token LIMIT 5000", &[]).await?;
        if q.is_empty() {
            return Ok(0);
        }
        let ids: Vec<i64> = q.iter().map(|r| r.get(0)).collect();
        let tokens: Vec<i64> = q.iter().map(|r| r.get(1)).collect();
        let rows = tx.query(&format!("SELECT {COLUMNS} FROM record WHERE id = ANY($1)"), &[&ids]).await?;
        let o = self.handle();
        if writer.as_ref().is_none_or(|w| w.0 != o.name) {
            *writer = None; // 先釋放舊索引的鎖
            *writer = Some((o.name.clone(), o.index.writer_with_num_threads(2, 128 << 20)?));
        }
        let w = &mut writer.as_mut().unwrap().1;
        tokio::task::block_in_place(|| -> Result<()> {
            for id in &ids {
                w.delete_term(Term::from_field_u64(self.fields.id, *id as u64));
            }
            for r in rows.iter().filter(|r| !r.get::<_, bool>(7)) {
                w.add_document(to_doc(&self.fields, r))?;
            }
            w.commit()?;
            o.reader.reload()?;
            self.forget();
            Ok(())
        })?;
        tx.execute("DELETE FROM index_queue WHERE (record_id, token) IN (SELECT * FROM unnest($1::bigint[], $2::bigint[]))", &[&ids, &tokens]).await?;
        tx.commit().await?;
        Ok(ids.len())
    }
}

/// 一次掃描同時算出總數與三種分面
struct Facets;

#[derive(Default)]
struct Counts {
    total: u64,
    kinds: [u64; 16],
    decades: Vec<u64>,
    langs: HashMap<u64, u64>,
}

struct SegCounts {
    c: Counts,
    kind: Column<u64>,
    year: Column<u64>,
    lang: Column<u64>,
    /// 相鄰書目的語言多半相同，連續相同時不必每次查表
    run: (u64, u64),
}

impl Collector for Facets {
    type Fruit = Counts;
    type Child = SegCounts;
    fn for_segment(&self, _: SegmentOrdinal, s: &SegmentReader) -> tantivy::Result<SegCounts> {
        let f = s.fast_fields();
        Ok(SegCounts { c: Counts { decades: vec![0; 256], ..Default::default() }, kind: f.u64("kind")?, year: f.u64("year")?, lang: f.u64("lang")?, run: (0, 0) })
    }
    fn requires_scoring(&self) -> bool {
        false
    }
    fn merge_fruits(&self, all: Vec<Counts>) -> tantivy::Result<Counts> {
        let mut o = Counts { decades: vec![0; 256], ..Default::default() };
        for c in all {
            o.total += c.total;
            o.kinds.iter_mut().zip(c.kinds).for_each(|(a, b)| *a += b);
            o.decades.iter_mut().zip(c.decades).for_each(|(a, b)| *a += b);
            c.langs.into_iter().for_each(|(l, n)| *o.langs.entry(l).or_default() += n);
        }
        Ok(o)
    }
}

impl SegCounts {
    fn flush(&mut self) {
        if self.run.1 > 0 {
            *self.c.langs.entry(self.run.0).or_default() += self.run.1;
        }
    }
}

impl SegmentCollector for SegCounts {
    type Fruit = Counts;
    fn collect(&mut self, d: DocId, _: Score) {
        self.c.total += 1;
        if let Some(k) = self.kind.first(d) {
            self.c.kinds[k as usize & 15] += 1;
        }
        if let Some(y) = self.year.first(d) {
            self.c.decades[(y / 10) as usize & 255] += 1;
        }
        if let Some(l) = self.lang.first(d) {
            if l != self.run.0 {
                self.flush();
                self.run = (l, 0);
            }
            self.run.1 += 1;
        }
    }
    fn harvest(mut self) -> Counts {
        self.flush();
        self.c
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::marc::tests::build;

    #[tokio::test(flavor = "multi_thread")]
    async fn 匯入更新重建與搜尋() {
        dotenvy::dotenv().ok();
        let base = std::env::var("DATABASE_URL").expect("測試需要 DATABASE_URL");
        let admin = db::connect(&base).await.unwrap();
        admin.batch_execute("DROP DATABASE IF EXISTS library_test_index WITH (FORCE)").await.unwrap();
        admin.batch_execute("CREATE DATABASE library_test_index").await.unwrap();
        let url = format!("{}/library_test_index", base.rsplit_once('/').unwrap().0);
        db::migrate(&url).await.unwrap();
        let tmp = std::env::temp_dir().join(format!("library-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let (pool, mut w) = (db::pool(&url, 4).unwrap(), None);
        let e = Engine::new(&tmp.join("index")).unwrap();

        let rec = |id: &str, t: &str, who: &str, l: &str| build(l, &[("001", id), ("008", "850101s1984    ch            000 0 chi  "), ("020", &format!("  $a978957080001{id}")), ("100", &format!("1 $a{who}")), ("245", &format!("10$a{t}"))]);
        let file = tmp.join("a.mrc");
        std::fs::write(&file, [rec("1", "紅樓夢研究", "俞平伯", "am a"), rec("2", "臺灣地圖集", "王大明", "em a"), rec("3", "Café society", "Dupont", "am a"), b"garbage-that-is-long-enough-to-parse\x1d".to_vec()].concat()).unwrap();
        let go = || crate::import::run(&url, "t", vec![file.clone()], 2);
        let r = go().await.unwrap();
        assert_eq!((r.read, r.written, r.rejected.values().sum::<u64>()), (4, 3, 1));
        assert_eq!(go().await.unwrap().written, 0, "重複匯入不應有變更");
        assert_eq!(e.sync_once(&pool, &mut w).await.unwrap(), 3);

        let find = |q: &str| e.search(&Params { q: q.into(), ..Default::default() }).unwrap();
        assert_eq!(find("红楼梦 俞平伯").total, 1, "簡體查得到繁體，且可跨欄位");
        assert_eq!(find("台湾").total, 1);
        assert_eq!(find("cafe").total, 1);
        assert_eq!(find("978-957-08-0001-2").ids.len(), 1);
        assert_eq!(find("紅樓夢 王大明").total, 0);
        let all = find("");
        assert_eq!((all.total, all.kinds.clone(), all.langs.clone(), all.decades.clone()), (3, vec![(1, 2), (3, 1)], vec![("chi".to_string(), 3)], vec![(1980, 3)]));
        assert_eq!(e.search(&Params { kind: Some(3), from: Some(1980), to: Some(1984), ..Default::default() }).unwrap().total, 1);
        assert_eq!(e.search(&Params { from: Some(1985), ..Default::default() }).unwrap().total, 0);

        // 改書名後舊書名就查不到
        std::fs::write(&file, rec("1", "石頭記", "俞平伯", "am a")).unwrap();
        assert_eq!(go().await.unwrap().written, 1);
        assert_eq!(e.sync_once(&pool, &mut w).await.unwrap(), 1);
        assert_eq!((find("紅樓夢").total, find("石頭記").total), (0, 1));

        // 刪除後重建，執行中的服務會自動換到新索引
        pool.get().await.unwrap().batch_execute("UPDATE record SET deleted = true WHERE control_no = '3'").await.unwrap();
        assert_eq!(rebuild(&url, &tmp.join("index"), 2, 200).await.unwrap(), 2);
        e.sync_once(&pool, &mut w).await.unwrap();
        assert_eq!((find("cafe").total, find("石頭記").total), (0, 1));
        drop(w);
        drop(e);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
