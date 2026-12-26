//! 書目搜尋索引。資料庫是唯一真相，索引可隨時重建；館藏狀態不進索引，由資料庫即時查。
use crate::{authority, db, marc::{self, Heading, Marc}, text::{self, ZhTokenizer, heading_key}};
use anyhow::{Context, Result, ensure};
use deadpool_postgres::Pool;
use serde::Serialize;
use std::{collections::HashMap, ops::Bound, path::{Path, PathBuf}, sync::{Arc, Mutex, RwLock, atomic::{AtomicI64, AtomicU64, Ordering}}};
use tantivy::{
    DocAddress, DocId, Searcher, index::SegmentId, Index, IndexReader, IndexWriter, Order, ReloadPolicy, Score, SegmentOrdinal, SegmentReader, TantivyDocument, Term,
    collector::{Collector, DocSetCollector, SegmentCollector, TopDocs},
    columnar::Column,
    query::{EnableScoring, Weight, AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, DisjunctionMaxQuery, Occur, PhraseQuery, Query, RangeQuery, TermQuery, TermSetQuery},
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
    /// 以上文字欄位的合併，只用來快速找出符合的書目；排序仍看各欄位
    all: Field,
    /// 每個標目一個詞：「類別:寫法」用來找出受權威異動影響的書目，「a編號」用來列出某筆權威的書目
    headings: Field,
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
        all: b.add_text_field("all", zh()),
        headings: b.add_text_field("headings", STRING),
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

fn heading_term(kind: i16, key: &str) -> String {
    format!("{kind}:{key}")
}

/// 解析過的一列書目
struct Parsed {
    extra: Option<marc::Extra>,
    headings: Vec<(Heading, String)>,
}

fn parse(r: &Row) -> Parsed {
    let mut extra = r.get::<_, Option<&[u8]>>(6).and_then(|m| Marc::parse(m).ok()?.summary()).map(|s| s.extra);
    let headings = match &mut extra {
        Some(x) => std::mem::take(&mut x.headings),
        // 簡編書目只有作者一欄，當作人名
        None => r.get::<_, Option<String>>(5).into_iter().map(|text| Heading { kind: 1, subject: false, text, rest: String::new() }).collect(),
    };
    Parsed { extra, headings: headings.into_iter().map(|h| { let k = heading_key(&h.text); (h, k) }).filter(|h| !h.1.is_empty()).collect() }
}

/// 一批書目轉成索引文件，並套用權威紀錄：用任何一種寫法都查得到
async fn to_docs(c: &impl tokio_postgres::GenericClient, f: &Fields, rows: &[Row], has_authority: bool) -> Result<Vec<TantivyDocument>> {
    let parsed: Vec<Parsed> = rows.iter().map(parse).collect();
    let map = if has_authority { authority::resolve(c, parsed.iter().flat_map(|p| p.headings.iter().map(|(h, k)| (h.kind, k.clone()))).collect()).await? } else { Default::default() };
    Ok(rows.iter().zip(parsed).map(|(r, p)| to_doc(f, r, p, &map)).collect())
}

fn to_doc(f: &Fields, r: &Row, p: Parsed, map: &authority::Map) -> TantivyDocument {
    let mut d = TantivyDocument::default();
    d.add_u64(f.id, r.get::<_, i64>(0) as u64);
    d.add_u64(f.kind, r.get::<_, i16>(1) as u64);
    if let Some(y) = r.get::<_, Option<i16>>(2) {
        d.add_u64(f.year, y as u64);
    }
    if let Some(l) = r.get::<_, Option<&str>>(3) {
        d.add_u64(f.lang, pack_lang(l));
    }
    let mut text = |to: Field, t: &str| {
        d.add_text(to, t);
        d.add_text(f.all, t);
    };
    text(f.title, r.get::<_, &str>(4));
    let (mut marks, mut ids) = (vec![], vec![]);
    for (h, k) in p.headings {
        marks.push(heading_term(h.kind, &k));
        if let Some(a) = map.get(&(h.kind, k)) {
            marks.push(format!("a{}", a.id));
            let to = if h.subject { f.subjects } else { f.names };
            std::iter::once(&a.preferred).chain(&a.variants).filter(|t| **t != h.text).for_each(|t| text(to, t));
        }
    }
    match p.extra {
        Some(x) => {
            x.titles.iter().for_each(|t| text(f.title, t));
            x.names.iter().for_each(|t| text(f.names, t));
            x.subjects.iter().for_each(|t| text(f.subjects, t));
            x.notes.iter().for_each(|t| text(f.notes, t));
            ids = x.ids;
        }
        None => {
            if let Some(c) = r.get::<_, Option<&str>>(5) {
                text(f.names, c);
            }
        }
    }
    marks.iter().for_each(|t| d.add_text(f.headings, t));
    ids.iter().for_each(|t| d.add_text(f.ids, t));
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
    snap.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; CREATE TEMP TABLE done AS SELECT * FROM index_queue; CREATE TEMP TABLE done_auth AS SELECT * FROM authority_queue").await?;
    let snapshot: String = snap.query_one("SELECT pg_export_snapshot()", &[]).await?.get(0);
    let max: i64 = snap.query_one("SELECT coalesce(max(id), 0) FROM record", &[]).await?.get(0);
    let has: bool = snap.query_one("SELECT EXISTS (SELECT 1 FROM authority)", &[]).await?.get(0);

    let name = chrono::Utc::now().format("%Y%m%d-%H%M%S%3f").to_string();
    let dir = root.join(&name);
    std::fs::create_dir(&dir)?;
    let (schema, f) = schema();
    let index = Index::create_in_dir(&dir, schema)?;
    index.tokenizers().register(TOKENIZER, ZhTokenizer);
    let mut w: IndexWriter = index.writer_with_num_threads(8, mem_mb << 20)?;

    const STEP: i64 = 5_000;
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
                let rows = c.query(&s, &[&from, &(from + STEP)]).await?;
                for d in to_docs(&c, &f, &rows, has).await? {
                    w.add_document(d)?;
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
    snap.batch_execute("COMMIT; DELETE FROM index_queue q USING done d WHERE q.record_id = d.record_id AND q.token = d.token; DELETE FROM authority_queue q USING done_auth d WHERE q.kind = d.kind AND q.key = d.key AND q.token = d.token").await?;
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
    /// 各區段的分面欄位。開啟一次約 1 毫秒，每次查詢都重開會比查詢本身還慢
    columns: Mutex<HashMap<SegmentId, Columns>>,
}

#[derive(Clone)]
struct Columns {
    id: Column<u64>,
    kind: Column<u64>,
    year: Column<u64>,
    lang: Column<u64>,
}

impl Columns {
    fn allows(&self, d: DocId, p: &Params) -> bool {
        let year = |f: &dyn Fn(i16) -> bool| self.year.first(d).is_some_and(|y| f(y as i16));
        p.kind.is_none_or(|k| self.kind.first(d) == Some(k as u64))
            && p.lang.as_deref().filter(|l| !l.is_empty()).is_none_or(|l| self.lang.first(d) == Some(pack_lang(l)))
            && p.from.is_none_or(|a| year(&|y| y >= a))
            && p.to.is_none_or(|b| year(&|y| y <= b))
    }
}

/// 只有一個條件時不要包成布林查詢，Tantivy 對單一詞才會做高分截斷
fn all_of(mut q: Vec<(Occur, Box<dyn Query>)>) -> Box<dyn Query> {
    if q.len() == 1 { q.remove(0).1 } else { Box::new(BooleanQuery::new(q)) }
}

impl Open {
    fn columns(&self, s: &Searcher) -> tantivy::Result<Vec<Columns>> {
        let mut m = self.columns.lock().unwrap();
        let v = s.segment_readers().iter().map(|r| {
            if let Some(c) = m.get(&r.segment_id()) {
                return Ok(c.clone());
            }
            let f = r.fast_fields();
            let c = Columns { id: f.u64("id")?, kind: f.u64("kind")?, year: f.u64("year")?, lang: f.u64("lang")? };
            m.insert(r.segment_id(), c.clone());
            Ok(c)
        }).collect::<tantivy::Result<Vec<_>>>()?;
        // 合併後已不存在的區段要放掉，否則舊檔案一直被占用
        if m.len() > v.len() {
            let live: std::collections::HashSet<_> = s.segment_readers().iter().map(|r| r.segment_id()).collect();
            m.retain(|k, _| live.contains(k));
        }
        Ok(v)
    }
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
    /// 只列出屬於這筆權威的書目
    pub auth: Option<i64>,
    pub from: Option<i16>,
    pub to: Option<i16>,
    pub sort: Option<String>,
    pub page: Option<usize>,
}

#[derive(Default, Debug, Serialize)]
pub struct Found {
    /// approx 為真時，total 與各項統計是抽樣估計
    pub total: u64,
    pub approx: bool,
    pub ids: Vec<i64>,
    pub kinds: Vec<(i16, u64)>,
    pub langs: Vec<(String, u64)>,
    pub decades: Vec<(i16, u64)>,
}

/// Z39.50 查詢樹
#[derive(Clone, Debug)]
pub enum Rpn {
    Term(Use, String),
    And(Box<Rpn>, Box<Rpn>),
    Or(Box<Rpn>, Box<Rpn>),
    Not(Box<Rpn>, Box<Rpn>),
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Use {
    Any,
    Title,
    Author,
    Subject,
    /// ISBN、ISSN、LCCN
    Number,
    Year,
    /// 本系統的書目編號
    Record,
}

impl Engine {
    fn rpn_query(&self, q: &Rpn) -> Box<dyn Query> {
        let f = &self.fields;
        let both = |a: &Rpn, x, b: &Rpn, y| Box::new(BooleanQuery::new(vec![(x, self.rpn_query(a)), (y, self.rpn_query(b))])) as Box<dyn Query>;
        let none = || Box::new(tantivy::query::EmptyQuery) as Box<dyn Query>;
        let num = |field, s: &str| match s.trim().parse::<u64>() {
            Ok(n) => Box::new(RangeQuery::new(Bound::Included(Term::from_field_u64(field, n)), Bound::Included(Term::from_field_u64(field, n)))) as Box<dyn Query>,
            Err(_) => none(),
        };
        match q {
            Rpn::And(a, b) => both(a, Occur::Must, b, Occur::Must),
            Rpn::Or(a, b) => both(a, Occur::Should, b, Occur::Should),
            Rpn::Not(a, b) => both(a, Occur::Must, b, Occur::MustNot),
            Rpn::Term(_, t) if t.trim().is_empty() => none(),
            Rpn::Term(Use::Any, t) => self.query(&Params { q: t.clone(), ..Default::default() }),
            Rpn::Term(Use::Number, t) => Box::new(TermQuery::new(Term::from_field_text(f.ids, &marc::normalize_id(t)), IndexRecordOption::Basic)),
            Rpn::Term(Use::Year, t) => num(f.year, t),
            Rpn::Term(Use::Record, t) => num(f.id, t),
            Rpn::Term(u, t) => {
                let field = match u { Use::Title => f.title, Use::Author => f.names, _ => f.subjects };
                let words: Vec<(Occur, Box<dyn Query>)> = text::query_units(t).into_iter().map(|w| {
                    let mut t: Vec<Term> = w.iter().map(|w| Term::from_field_text(field, w)).collect();
                    (Occur::Must, if t.len() == 1 { Box::new(TermQuery::new(t.remove(0), IndexRecordOption::Basic)) as Box<dyn Query> } else { Box::new(PhraseQuery::new(t)) })
                }).collect();
                if words.is_empty() { none() } else { Box::new(BooleanQuery::new(words)) }
            }
        }
    }

    /// 依書目編號排序，分段讀取時順序才固定
    pub fn rpn(&self, q: &Rpn, offset: usize, limit: usize) -> Result<(u64, Vec<i64>)> {
        let (s, q) = (self.handle().reader.searcher(), self.rpn_query(q));
        if limit == 0 {
            return Ok((q.count(&s)? as u64, vec![]));
        }
        let (n, d) = s.search(&q, &(tantivy::collector::Count, TopDocs::with_limit(limit).and_offset(offset).order_by_fast_field::<u64>("id", Order::Asc)))?;
        Ok((n as u64, d.into_iter().filter_map(|x| x.0).map(|i| i as i64).collect()))
    }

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
        let index = Index::open_in_dir(self.root.join(&name))?;
        ensure!(index.schema() == schema().0, "索引格式與程式版本不符，請執行 library-system reindex");
        index.tokenizers().register(TOKENIZER, ZhTokenizer);
        let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?;
        tracing::info!("使用索引 {name}");
        *self.open.write().unwrap() = Some(Arc::new(Open { name, reader, index, columns: Mutex::default() }));
        self.forget();
        Ok(true)
    }

    fn handle(&self) -> Arc<Open> {
        self.open.read().unwrap().clone().expect("建構時已開啟")
    }

    pub fn num_docs(&self) -> u64 {
        self.handle().reader.searcher().num_docs()
    }

    fn filters(&self, p: &Params) -> Vec<Box<dyn Query>> {
        let (f, mut all) = (&self.fields, vec![]);
        let term = |t: Term, o| Box::new(TermQuery::new(t, o)) as Box<dyn Query>;
        let mut filter = |q: Box<dyn Query>| all.push(q);
        if let Some(k) = p.kind {
            filter(term(Term::from_field_u64(f.kind, k as u64), IndexRecordOption::Basic));
        }
        if let Some(l) = p.lang.as_deref().filter(|l| !l.is_empty()) {
            filter(term(Term::from_field_u64(f.lang, pack_lang(l)), IndexRecordOption::Basic));
        }
        if let Some(a) = p.auth {
            filter(term(Term::from_field_text(f.headings, &format!("a{a}")), IndexRecordOption::Basic));
        }
        if p.from.is_some() || p.to.is_some() {
            let b = |y: Option<i16>| y.map_or(Bound::Unbounded, |y| Bound::Included(Term::from_field_u64(f.year, y.max(0) as u64)));
            filter(Box::new(RangeQuery::new(b(p.from), b(p.to))));
        }
        all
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
        all.extend(self.filters(p).into_iter().map(|q| (Occur::Must, Box::new(ConstScoreQuery::new(q, 0.0)) as Box<dyn Query>)));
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

    /// 每個詞都必須出現在 field。全部是單純的詞時，Tantivy 可以跳過不可能進前幾名的區塊
    fn every_word(&self, field: Field, units: &[Vec<String>]) -> Vec<(Occur, Box<dyn Query>)> {
        units.iter().map(|u| {
            let mut t: Vec<Term> = u.iter().map(|w| Term::from_field_text(field, w)).collect();
            (Occur::Must, if t.len() == 1 { Box::new(TermQuery::new(t.remove(0), IndexRecordOption::WithFreqs)) as Box<dyn Query> } else { Box::new(PhraseQuery::new(t)) })
        }).collect()
    }

    pub fn search_uncached(&self, p: &Params) -> Result<Found> {
        let open = self.handle();
        let (s, units) = (open.reader.searcher(), text::query_units(&p.q));
        let id = TermQuery::new(Term::from_field_text(self.fields.ids, &marc::normalize_id(&p.q)), IndexRecordOption::Basic);
        // 查到號碼時結果很少，走完整評分；沒有任何可用的詞也一樣
        if !p.q.trim().is_empty() && (units.is_empty() || id.count(&s)? > 0) {
            return self.search_exact(p);
        }
        let (columns, filters) = (open.columns(&s)?, self.filters(p));
        let (page, from) = (p.page.unwrap_or(1).clamp(1, MAX_PAGE), (p.page.unwrap_or(1).clamp(1, MAX_PAGE) - 1) * PAGE);
        let mut matching = self.every_word(self.fields.all, &units);
        matching.extend(filters.iter().map(|f| (Occur::Must, f.box_clone())));
        let matching: Box<dyn Query> = if matching.is_empty() { Box::new(AllQuery) } else { all_of(matching) };
        let docs: Vec<DocAddress> = if p.sort.as_deref() == Some("new") || units.is_empty() {
            s.search(&matching, &TopDocs::with_limit(PAGE).and_offset(from).order_by_fast_field::<u64>("year", Order::Desc))?.into_iter().map(|x| x.1).collect()
        } else {
            // 候選：合併欄位得分最高的，加上題名就含全部詞的；再用完整評分重排
            let keep = if page <= 5 { 200 } else { 1200 };
            let mut c = vec![];
            for field in [self.fields.all, self.fields.title] {
                // 篩選條件不放進查詢，先取多一點再用欄位值過濾：只有單純的詞才能跳過大部分區塊
                let words = all_of(self.every_word(field, &units));
                let wide = if filters.is_empty() { keep } else { 1000.max(keep) };
                let mut got: Vec<DocAddress> = s.search(&words, &TopDocs::with_limit(wide).order_by_score())?.into_iter().map(|x| x.1).collect();
                if !filters.is_empty() {
                    let complete = got.len() < wide;
                    got.retain(|d| p.auth.is_none() && columns[d.segment_ord as usize].allows(d.doc_id, p));
                    if p.auth.is_some() || (!complete && got.len() < (from + PAGE).max(100)) {
                        let mut q = self.every_word(field, &units);
                        q.extend(filters.iter().map(|f| (Occur::Must, f.box_clone())));
                        got = s.search(&all_of(q), &TopDocs::with_limit(keep).order_by_score())?.into_iter().map(|x| x.1).collect();
                    }
                }
                c.extend(got);
            }
            c.sort_unstable();
            c.dedup();
            let full = self.query(p).weight(EnableScoring::enabled_from_searcher(&s))?;
            let mut scored: Vec<(Score, DocAddress)> = vec![];
            for seg in c.chunk_by(|a, b| a.segment_ord == b.segment_ord) {
                let mut scorer = full.scorer(s.segment_reader(seg[0].segment_ord), 1.0)?;
                for d in seg {
                    if scorer.doc() < d.doc_id {
                        scorer.seek(d.doc_id);
                    }
                    if scorer.doc() == d.doc_id {
                        scored.push((scorer.score(), *d));
                    }
                }
            }
            scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
            scored.into_iter().skip(from).take(PAGE).map(|x| x.1).collect()
        };
        let weight = matching.weight(EnableScoring::disabled_from_searcher(&s))?;
        let mut facets = sample(&s, &columns, weight.as_ref(), STRIDE)?;
        let approx = facets.total * STRIDE as u64 >= EXACT_BELOW;
        if approx { facets.scale(STRIDE as u64) } else { facets = sample(&s, &columns, weight.as_ref(), 1)? }
        self.found(&columns, docs, facets, approx)
    }

    /// 完整評分並精確統計，不做任何取捨
    pub fn search_exact(&self, p: &Params) -> Result<Found> {
        let (s, q) = (self.handle().reader.searcher(), self.query(p));
        let top = TopDocs::with_limit(PAGE).and_offset((p.page.unwrap_or(1).clamp(1, MAX_PAGE) - 1) * PAGE);
        let (docs, facets) = if p.sort.as_deref() == Some("new") || p.q.trim().is_empty() {
            let (d, c) = s.search(&q, &(top.order_by_fast_field::<u64>("year", Order::Desc), Facets))?;
            (d.into_iter().map(|x| x.1).collect::<Vec<_>>(), c)
        } else {
            let (d, c) = s.search(&q, &(top.order_by_score(), Facets))?;
            (d.into_iter().map(|x| x.1).collect(), c)
        };
        self.found(&self.handle().columns(&s)?, docs, facets, false)
    }

    fn found(&self, columns: &[Columns], docs: Vec<DocAddress>, facets: Counts, approx: bool) -> Result<Found> {
        let mut ids = vec![];
        for d in docs {
            ids.extend(columns[d.segment_ord as usize].id.first(d.doc_id).map(|i| i as i64));
        }
        let mut kinds: Vec<_> = facets.kinds.iter().enumerate().filter(|x| *x.1 > 0).map(|(k, n)| (k as i16, *n)).collect();
        kinds.sort_by_key(|x| std::cmp::Reverse(x.1));
        let mut langs: Vec<_> = facets.langs.into_iter().map(|(l, n)| (unpack_lang(l), n)).collect();
        langs.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        langs.truncate(10);
        let decades = facets.decades.iter().enumerate().rev().filter(|x| *x.1 > 0).map(|(d, n)| (d as i16 * 10, *n)).take(12).collect();
        Ok(Found { total: facets.total, approx, ids, kinds, langs, decades })
    }

    /// 權威異動後，找出用到那些寫法的書目，排入重新索引。
    /// 索引裡還沒有的書目不必管：它們之後建索引時就會讀到新的權威。
    async fn spread(&self, tx: &deadpool_postgres::Transaction<'_>) -> Result<bool> {
        let q = tx.query("SELECT kind, key, token FROM authority_queue ORDER BY token LIMIT 5000", &[]).await?;
        if q.is_empty() {
            return Ok(false);
        }
        let keys: Vec<(i16, String)> = q.iter().map(|r| (r.get(0), r.get(1))).collect();
        let ids = tokio::task::block_in_place(|| -> Result<Vec<i64>> {
            let s = self.handle().reader.searcher();
            let any = keys.iter().map(|(k, x)| Term::from_field_text(self.fields.headings, &heading_term(*k, x)));
            let mut docs: Vec<_> = s.search(&TermSetQuery::new(any), &DocSetCollector)?.into_iter().collect();
            docs.sort_unstable();
            let mut ids = Vec::with_capacity(docs.len());
            for seg in docs.chunk_by(|a, b| a.segment_ord == b.segment_ord) {
                let col = s.segment_reader(seg[0].segment_ord).fast_fields().u64("id")?;
                ids.extend(seg.iter().filter_map(|d| col.first(d.doc_id)).map(|i| i as i64));
            }
            Ok(ids)
        })?;
        tx.execute("INSERT INTO index_queue (record_id) SELECT i FROM unnest($1::bigint[]) i ORDER BY i ON CONFLICT (record_id) DO UPDATE SET token = excluded.token", &[&ids]).await?;
        let tokens: Vec<i64> = q.iter().map(|r| r.get(2)).collect();
        tx.execute("DELETE FROM authority_queue WHERE token = ANY($1)", &[&tokens]).await?;
        Ok(true)
    }

    /// 處理一批待更新的書目，回傳筆數。索引先提交、佇列後刪除，中途當機頂多重做，不會漏。
    pub async fn sync_once(&self, pool: &Pool, writer: &mut Option<(String, IndexWriter)>) -> Result<usize> {
        let mut c = pool.get().await?;
        let tx = c.transaction().await?;
        if !tx.query_one(&format!("SELECT pg_try_advisory_xact_lock({LOCK})"), &[]).await?.get::<_, bool>(0) {
            return Ok(0); // 正在重建
        }
        self.reopen()?;
        let spread = self.spread(&tx).await?;
        let q = tx.query("SELECT record_id, token FROM index_queue ORDER BY token LIMIT 5000", &[]).await?;
        if q.is_empty() {
            // 權威佇列可能已處理，只是沒有書目受影響。回傳非零，呼叫端才會馬上處理下一批
            tx.commit().await?;
            return Ok(spread as usize);
        }
        let ids: Vec<i64> = q.iter().map(|r| r.get(0)).collect();
        let tokens: Vec<i64> = q.iter().map(|r| r.get(1)).collect();
        let rows = tx.query(&format!("SELECT {COLUMNS} FROM record WHERE id = ANY($1)"), &[&ids]).await?;
        let live: Vec<Row> = rows.into_iter().filter(|r| !r.get::<_, bool>(7)).collect();
        let docs = to_docs(&*tx, &self.fields, &live, true).await?;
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
            for d in docs {
                w.add_document(d)?;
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

/// 抽樣時每 16 個視窗取 1 個；估計筆數低於門檻就改算精確值
const STRIDE: u32 = 16;
const EXACT_BELOW: u64 = 100_000;
/// 視窗取小一點、分散到整份索引，同一批匯入的相似書目才不會讓估計偏掉
const WINDOW: u32 = 512;

/// 統計總數與分面，不算分。stride 大於 1 時只看等距的視窗，中間直接跳過
fn sample(s: &Searcher, columns: &[Columns], w: &dyn Weight, stride: u32) -> Result<Counts> {
    let mut all = vec![];
    for (ord, r) in s.segment_readers().iter().enumerate() {
        let (mut c, mut d) = (SegCounts::new(columns[ord].clone()), w.scorer(r, 1.0)?);
        let (alive, max) = (r.alive_bitset(), r.max_doc());
        // 各區段從不同的視窗開始，避免小區段永遠只取到開頭
        let mut from = if stride > 1 { (ord as u32 * 7 % stride) * WINDOW } else { 0 };
        let len = if stride > 1 { WINDOW } else { max };
        while from < max {
            let to = from.saturating_add(len).min(max);
            if d.doc() < from {
                d.seek(from);
            }
            while d.doc() < to {
                if alive.is_none_or(|a| a.is_alive(d.doc())) {
                    c.collect(d.doc(), 0.0);
                }
                d.advance();
            }
            from = from.saturating_add(len.saturating_mul(stride));
        }
        all.push(c.harvest());
    }
    Ok(Facets.merge_fruits(all)?)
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
        Ok(SegCounts::new(Columns { id: f.u64("id")?, kind: f.u64("kind")?, year: f.u64("year")?, lang: f.u64("lang")? }))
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

impl Counts {
    fn scale(&mut self, n: u64) {
        self.total *= n;
        self.kinds.iter_mut().chain(&mut self.decades).chain(self.langs.values_mut()).for_each(|x| *x *= n);
    }
}

impl SegCounts {
    fn new(x: Columns) -> Self {
        SegCounts { c: Counts { decades: vec![0; 256], ..Default::default() }, kind: x.kind, year: x.year, lang: x.lang, run: (0, 0) }
    }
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

        // 權威控制：歸在一起之後，用任何寫法都查得到；改名、合併、刪除後要跟著變
        let by = crate::auth::By::default();
        let mk = |id, preferred: &str, variants: &[&str], stamp: &str| authority::Authority { id, kind: 1, preferred: preferred.into(), variants: variants.iter().map(|v| v.to_string()).collect(), stamp: stamp.into(), ..Default::default() };
        let with = |a: i64| e.search(&Params { auth: Some(a), ..Default::default() }).unwrap().total;
        let (c, a) = (pool.get().await.unwrap(), authority::save(&pool, &by, &mk(0, "俞平伯, 1900-1990", &["俞铭衡", "俞平伯", "俞 平 伯"], ""), false).await.unwrap());
        assert_eq!(find("俞銘衡").total, 0);
        assert_eq!(e.sync_once(&pool, &mut w).await.unwrap(), 1, "只重建受影響的書目");
        assert_eq!((find("俞銘衡").total, find("俞平伯").total, with(a), find("王大明").total), (1, 1, 1, 1));
        let b = authority::save(&pool, &by, &mk(0, "王大明", &["Wang, Daming"], ""), false).await.unwrap();
        e.sync_once(&pool, &mut w).await.unwrap();
        // 寫法衝突：沒勾合併就拒絕，且不留下任何變動
        let now = authority::load(&**c, a).await.unwrap();
        assert_eq!(now.variants, ["俞平伯", "俞铭衡"]);
        let both = mk(a, "俞平伯", &["俞銘衡", "wang daming"], &now.stamp);
        assert!(matches!(authority::save(&pool, &by, &both, false).await, Err(crate::circ::CircError::Invalid(m)) if m.contains("王大明")));
        assert_eq!(authority::save(&pool, &by, &both, true).await.unwrap(), a);
        assert!(authority::save(&pool, &by, &both, true).await.is_err(), "用舊內容儲存要擋下");
        assert!(authority::load(&**c, b).await.is_err());
        let now = authority::load(&**c, a).await.unwrap();
        assert_eq!((now.preferred.as_str(), now.variants.contains(&"俞平伯, 1900-1990".to_string())), ("俞平伯", true), "改名後舊名仍要留著");
        assert_eq!(e.sync_once(&pool, &mut w).await.unwrap(), 2);
        assert_eq!((with(a), with(b), find("Wang Daming 臺灣").total), (2, 0, 1));
        // 新匯入的書目自動套用；整個重建的結果要與逐筆更新相同
        std::fs::write(tmp.join("b.mrc"), rec("4", "雜拌兒", "俞銘衡,", "am a")).unwrap();
        crate::import::run(&url, "t", vec![tmp.join("b.mrc")], 1).await.unwrap();
        e.sync_once(&pool, &mut w).await.unwrap();
        assert_eq!((with(a), find("俞平伯 雜拌兒").total), (3, 1));
        w = None;
        assert_eq!(rebuild(&url, &tmp.join("index"), 2, 200).await.unwrap(), 4);
        assert_eq!(e.sync_once(&pool, &mut w).await.unwrap(), 0);
        assert_eq!((with(a), find("俞平伯 雜拌兒").total, find("俞銘衡 紅樓夢").total), (3, 1, 1));
        authority::delete(&pool, &by, a).await.unwrap();
        e.sync_once(&pool, &mut w).await.unwrap();
        assert_eq!((with(a), find("俞平伯").total, find("王大明").total), (0, 1, 1), "刪除後恢復原本的寫法");
        authority::save(&pool, &by, &mk(0, "沒有書目的人", &[], ""), false).await.unwrap();
        e.sync_once(&pool, &mut w).await.unwrap();
        assert_eq!(c.query_one("SELECT count(*) FROM authority_queue", &[]).await.unwrap().get::<_, i64>(0), 0, "沒有命中書目也要清掉佇列");
        c.batch_execute("UPDATE record SET deleted = true WHERE control_no = '4'; INSERT INTO index_queue SELECT id FROM record WHERE control_no = '4'").await.unwrap();
        e.sync_once(&pool, &mut w).await.unwrap();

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
