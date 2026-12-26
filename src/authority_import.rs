//! 匯入現有的權威檔：MARC 21（ISO 2709）、MARCXML，以及國會圖書館的 MADS/RDF JSON-LD。都可以是 .gz。
use crate::{db, marc::{END_OF_RECORD, Field, Marc, heading_of}, text::{heading_key, is_cjk}};
use anyhow::{Context, Result, bail, ensure};
use quick_xml::events::{BytesStart, Event};
use serde_json::Value;
use std::{collections::{BTreeMap, HashMap, HashSet}, io::{BufRead, Read}, path::{Path, PathBuf}};
use tokio_postgres::{Client, binary_copy::BinaryCopyInWriter, types::Type};

const BATCH: usize = 2000;

#[derive(Debug, PartialEq)]
pub struct Entry {
    pub control_no: String,
    pub kind: i16,
    /// 權威檔本身的首選寫法
    pub heading: String,
    /// 與首選對應的漢字寫法，有的話優先顯示
    pub han: Option<String>,
    pub variants: Vec<String>,
}

enum Raw {
    Iso(Vec<u8>),
    Json(Vec<u8>),
    Xml(Result<Marc>),
}

fn has_han(s: &str) -> bool {
    s.chars().any(is_cjk)
}

/// 只收單純的名稱與主題；題名、以及帶有複分的複合標目不收
fn plain(f: &Field) -> bool {
    !f.subs.iter().any(|s| "tvxyz".contains(s.0))
}

/// names 是（是否為首選的對應寫法, 文字）
fn entry(control_no: &str, kind: i16, heading: String, names: Vec<(bool, String)>) -> Entry {
    // 沒有標明對應時，只有唯一一個漢字寫法才敢採用；有好幾個就不知道該顯示哪個
    let han: Vec<&(bool, String)> = names.iter().filter(|n| has_han(&n.1)).collect();
    let han = match han.iter().find(|n| n.0) {
        _ if has_han(&heading) => None,
        Some(n) => Some(n.1.clone()),
        None if han.iter().map(|n| heading_key(&n.1)).collect::<HashSet<_>>().len() == 1 => Some(han[0].1.clone()),
        None => None,
    };
    Entry { control_no: control_no.trim().into(), kind, heading, han, variants: names.into_iter().map(|n| n.1).collect() }
}

pub fn from_marc(m: &Marc) -> Result<Entry> {
    ensure!(m.leader.as_bytes().get(6) == Some(&b'z'), "不是 MARC 21 權威紀錄");
    ensure!(m.leader.as_bytes()[5] != b'd', "來源標示為已刪除");
    let main = m.fields.iter().find(|f| f.tag.starts_with('1')).context("沒有 1XX 首選名稱")?;
    let (kind, heading) = heading_of(&main.tag, main).context("題名等不支援的類別")?;
    ensure!(plain(main), "題名或帶複分的標目");
    let names = m.fields.iter().filter(|f| plain(f)).filter_map(|f| {
        let tag = if f.tag == "880" { f.get('6')?.get(..3)? } else { &f.tag };
        if !(tag.starts_with('4') || (f.tag == "880" && tag.starts_with('1'))) {
            return None;
        }
        let (k, text) = heading_of(tag, f)?;
        (k == kind).then_some((tag.starts_with('1'), text))
    }).collect();
    Ok(entry(m.control("001").context("缺少控制號")?, kind, heading, names))
}

/// JSON-LD 的值可能是字串、{"@value": …}，或兩者混合的陣列
fn values(v: Option<&Value>) -> Vec<&str> {
    match v {
        Some(Value::String(s)) => vec![s],
        Some(Value::Array(a)) => a.iter().flat_map(|x| values(Some(x))).collect(),
        Some(o @ Value::Object(_)) => o.get("@value").or(o.get("@id")).and_then(Value::as_str).into_iter().collect(),
        _ => vec![],
    }
}

/// `1001 $aFranklin, Benjamin,$d1706-1790`
fn marc_key(s: &str) -> Option<Field> {
    let (head, body) = (s.get(..5)?, s.get(5..)?);
    let subs = body.split('$').skip(1).filter_map(|p| { let mut c = p.chars(); Some((c.next()?, c.as_str().to_string())) }).collect();
    Some(Field { tag: head[..3].into(), ind: head[3..].into(), subs })
}

pub fn from_mads(line: &[u8]) -> Result<Entry> {
    let d: Value = serde_json::from_slice(line).map_err(|_| anyhow::anyhow!("JSON 格式錯誤"))?;
    let graph = d.get("@graph").and_then(Value::as_array).context("不是 MADS/RDF JSON-LD（請下載 madsrdf 版本，不是 skosrdf）")?;
    let id = |g: &Value| g.get("@id").and_then(Value::as_str).unwrap_or_default().to_string();
    let is = |g: &Value, t: &str| values(g.get("@type")).contains(&t);
    // 姓名的組成部分也會標成 Authority，但只有本體有網址編號
    let main = graph.iter().find(|g| id(g).starts_with("http") && (g.get("madsrdf:authoritativeLabel").is_some() || is(g, "madsrdf:DeprecatedAuthority")) && (is(g, "madsrdf:Authority") || is(g, "madsrdf:DeprecatedAuthority"))).context("沒有首選名稱")?;
    ensure!(is(main, "madsrdf:Authority"), "來源標示為已停用");
    let keys: Vec<Field> = values(main.get("bflc:marcKey")).into_iter().filter_map(marc_key).collect();
    let first = keys.iter().find(|f| f.tag.starts_with('1')).context("沒有 marcKey")?;
    let (kind, heading) = heading_of(&first.tag, first).context("題名等不支援的類別")?;
    ensure!(plain(first), "題名或帶複分的標目");
    let mut names: Vec<(bool, String)> = keys.iter().filter(|f| f.tag.starts_with('4') && plain(f)).filter_map(|f| heading_of(&f.tag, f)).filter(|h| h.0 == kind).map(|h| (true, h.1)).collect();
    let main_types: HashSet<&str> = values(main.get("@type")).into_iter().filter(|t| *t != "madsrdf:Authority").collect();
    let nodes: HashMap<String, &Value> = graph.iter().map(|g| (id(g), g)).collect();
    for v in values(main.get("madsrdf:hasVariant")).into_iter().filter_map(|v| nodes.get(v)) {
        match values(v.get("bflc:marcKey")).into_iter().find_map(marc_key) {
            Some(f) if plain(&f) => names.extend(heading_of(&f.tag, &f).filter(|h| h.0 == kind).map(|h| (false, h.1))),
            Some(_) => {}
            // 沒有 marcKey 的只有顯示文字；類別要相同，且「--」表示帶複分
            None if values(v.get("@type")).iter().any(|t| main_types.contains(t)) => {
                names.extend(values(v.get("madsrdf:variantLabel")).into_iter().filter(|l| !l.contains("--")).map(|l| (false, crate::marc::trim(l))));
            }
            None => {}
        }
    }
    Ok(entry(id(main).rsplit('/').next().unwrap_or_default(), kind, heading, names))
}

fn attr(e: &BytesStart<'_>, name: &str) -> Result<String> {
    let a = e.try_get_attribute(name)?.with_context(|| format!("XML 缺少屬性 {name}"))?;
    Ok(a.normalized_value(quick_xml::XmlVersion::Implicit1_0)?.into_owned())
}

/// 解析單筆 MARCXML
pub fn marc_from_xml(xml: &[u8]) -> Result<Marc> {
    let mut found = None;
    read_xml(xml, |r| { if let Raw::Xml(m) = r { found = Some(m) }; false })?;
    found.context("XML 裡沒有 MARC 紀錄")?
}

/// 逐筆讀出 MARCXML 的 record，不把整個檔案載入記憶體
fn read_xml(r: impl BufRead, mut send: impl FnMut(Raw) -> bool) -> Result<()> {
    let mut x = quick_xml::Reader::from_reader(r);
    let (mut buf, mut cur, mut text) = (vec![], None::<Marc>, None::<String>);
    loop {
        buf.clear();
        match x.read_event_into(&mut buf).context("XML 格式錯誤")? {
            Event::Start(e) => match (e.local_name().as_ref(), &mut cur) {
                ("record", _) => cur = Some(Marc { leader: String::new(), fields: vec![] }),
                ("leader", Some(_)) => text = Some(String::new()),
                ("controlfield", Some(m)) => {
                    m.fields.push(Field { tag: attr(&e, "tag")?, ind: String::new(), subs: vec![('\0', String::new())] });
                    text = Some(String::new());
                }
                ("datafield", Some(m)) => m.fields.push(Field { tag: attr(&e, "tag")?, ind: attr(&e, "ind1")? + &attr(&e, "ind2")?, subs: vec![] }),
                ("subfield", Some(m)) => {
                    let code = attr(&e, "code")?.chars().next().unwrap_or(' ');
                    m.fields.last_mut().context("XML 結構錯誤：subfield 不在 datafield 內")?.subs.push((code, String::new()));
                    text = Some(String::new());
                }
                _ => {}
            },
            Event::Text(e) => if let Some(t) = &mut text { t.push_str(&e) },
            Event::CData(e) => if let Some(t) = &mut text { t.push_str(&e) },
            Event::GeneralRef(e) => if let Some(t) = &mut text {
                match e.resolve_char_ref()? {
                    Some(c) => t.push(c),
                    None => t.push_str(quick_xml::escape::resolve_predefined_entity(&e).context("XML 含有未定義的實體")?),
                }
            },
            Event::End(e) => {
                let done = text.take().map(|t| t.replace('\0', ""));
                match (e.local_name().as_ref(), &mut cur) {
                    ("leader", Some(m)) => m.leader = done.unwrap_or_default(),
                    ("controlfield" | "subfield", Some(m)) => if let Some(s) = m.fields.last_mut().and_then(|f| f.subs.last_mut()) { s.1 = done.unwrap_or_default() },
                    ("record", Some(_)) => {
                        let m = cur.take().unwrap();
                        let ok = m.leader.len() >= 24 && m.leader.is_ascii();
                        if !send(Raw::Xml(if ok { Ok(m) } else { Err(anyhow::anyhow!("標頭不正確")) })) {
                            return Ok(());
                        }
                    }
                    _ => {}
                }
            }
            Event::Eof => {
                ensure!(cur.is_none(), "XML 檔案不完整，最後一筆沒有結束");
                return Ok(());
            }
            _ => {}
        }
    }
}

fn read(path: &Path, tx: &crossbeam_channel::Sender<Vec<Raw>>) -> Result<()> {
    let mut r = crate::import::open(path)?;
    // 略過 BOM 與開頭空白，再看第一個字判斷格式
    if r.fill_buf()?.starts_with(b"\xEF\xBB\xBF") {
        r.consume(3);
    }
    while let Some(b) = r.fill_buf()?.first() && b.is_ascii_whitespace() {
        r.consume(1);
    }
    let first = r.fill_buf()?.first().copied().context("檔案是空的")?;
    let mut batch = Vec::with_capacity(BATCH);
    let mut send = |x: Raw| {
        batch.push(x);
        batch.len() < BATCH || tx.send(std::mem::replace(&mut batch, Vec::with_capacity(BATCH))).is_ok()
    };
    let end = match first {
        b'<' => {
            read_xml(r, &mut send)?;
            return if batch.is_empty() { Ok(()) } else { Ok(drop(tx.send(batch))) };
        }
        b'{' => b'\n',
        b'0'..=b'9' => END_OF_RECORD,
        _ => bail!("認不出格式。支援 MARC 21（ISO 2709）、MARCXML、國會圖書館 MADS/RDF JSON-LD"),
    };
    loop {
        let mut raw = vec![];
        // 單筆上限 64 MB，避免損壞的檔案吃光記憶體
        (&mut r).take(64 << 20).read_until(end, &mut raw)?;
        if raw.is_empty() {
            break;
        }
        let raw = raw.trim_ascii().to_vec();
        if !raw.is_empty() && !send(if end == b'\n' { Raw::Json(raw) } else { Raw::Iso(raw) }) {
            return Ok(());
        }
    }
    if !batch.is_empty() {
        let _ = tx.send(batch);
    }
    Ok(())
}

#[derive(Default, Debug)]
pub struct Report {
    pub read: u64,
    pub added: u64,
    pub changed: u64,
    pub skipped: BTreeMap<String, u64>,
}

type Parsed = (u64, Vec<Entry>, BTreeMap<String, u64>);

fn parse(raw: Vec<Raw>) -> Parsed {
    let (n, mut ok, mut bad) = (raw.len() as u64, vec![], BTreeMap::new());
    for r in raw {
        let e = match r {
            Raw::Iso(b) => Marc::parse(&b).and_then(|m| from_marc(&m)),
            Raw::Json(b) => from_mads(&b),
            Raw::Xml(m) => m.and_then(|m| from_marc(&m)),
        };
        match e {
            Ok(e) if e.control_no.is_empty() || heading_key(&e.heading).is_empty() => *bad.entry("缺少控制號或名稱".into()).or_default() += 1,
            Ok(e) => ok.push(e),
            Err(e) => *bad.entry(e.to_string()).or_default() += 1,
        }
    }
    (n, ok, bad)
}

/// 寫入一批。每批是一個交易，並與館員在網頁上的修改互斥
async fn write(c: &mut Client, source: &str, latin: bool, entries: Vec<Entry>, rep: &mut Report) -> Result<()> {
    // 同一批內控制號重複時，以後出現的為準
    let entries: BTreeMap<String, Entry> = entries.into_iter().map(|e| (e.control_no.clone(), e)).collect();
    let tx = c.transaction().await?;
    tx.batch_execute(
        "SELECT pg_advisory_xact_lock(727005);
         CREATE TEMP TABLE inc (n int PRIMARY KEY, kind smallint, control_no text, id bigint, fresh boolean NOT NULL DEFAULT false, adopt boolean NOT NULL DEFAULT false) ON COMMIT DROP;
         CREATE TEMP TABLE inc_name (n int, kind smallint, role smallint, key text, text text) ON COMMIT DROP;
         CREATE TEMP TABLE touched (kind smallint, key text) ON COMMIT DROP;
         CREATE TEMP TABLE dirty (id bigint) ON COMMIT DROP").await?;
    let w = BinaryCopyInWriter::new(tx.copy_in("COPY inc (n, kind, control_no) FROM STDIN BINARY").await?, &[Type::INT4, Type::INT2, Type::TEXT]);
    let mut w = std::pin::pin!(w);
    for (n, e) in entries.values().enumerate() {
        w.as_mut().write(&[&(n as i32), &e.kind, &e.control_no]).await?;
    }
    w.finish().await?;
    // role：0 首選寫法、1 對應的漢字寫法、2 其他
    let w = BinaryCopyInWriter::new(tx.copy_in("COPY inc_name FROM STDIN BINARY").await?, &[Type::INT4, Type::INT2, Type::INT2, Type::TEXT, Type::TEXT]);
    let mut w = std::pin::pin!(w);
    for (n, e) in entries.values().enumerate() {
        let mut seen = HashSet::new();
        let han = e.han.as_ref().filter(|_| !latin);
        for (role, t) in std::iter::once((0i16, &e.heading)).chain(han.map(|h| (1, h))).chain(e.variants.iter().map(|v| (2, v))) {
            let k = heading_key(t);
            if !k.is_empty() && t.chars().count() <= 300 && seen.len() < 500 && seen.insert(k.clone()) {
                w.as_mut().write(&[&(n as i32), &e.kind, &role, &k, t]).await?;
            }
        }
    }
    w.finish().await?;
    tx.batch_execute("CREATE INDEX ON inc_name (kind, key); CREATE INDEX ON inc_name (n); ANALYZE inc; ANALYZE inc_name").await?;

    let mut skip = |why: &str, n: u64| if n > 0 { *rep.skipped.entry(why.into()).or_default() += n };
    skip("本館已刪除或併入別筆", tx.execute("DELETE FROM inc USING authority_skip s WHERE s.source = $1 AND s.control_no = inc.control_no", &[&source]).await?);
    skip("本館已修改，保留本館版本", tx.execute("DELETE FROM inc USING authority a WHERE a.source = $1 AND a.control_no = inc.control_no AND a.edited", &[&source]).await?);
    tx.execute("UPDATE inc SET id = a.id FROM authority a WHERE a.source = $1 AND a.control_no = inc.control_no AND a.kind = inc.kind", &[&source]).await?;
    skip("類別與先前匯入的不同", tx.execute("DELETE FROM inc USING authority a WHERE inc.id IS NULL AND a.source = $1 AND a.control_no = inc.control_no", &[&source]).await?);
    // 館員已自建同名的權威：不另開一筆，把匯入檔的其他寫法補進去，首選維持館員的決定
    tx.execute(
        "UPDATE inc SET id = m.id, adopt = true FROM (
           SELECT DISTINCT ON (a.id) a.id, i.n FROM inc i JOIN inc_name x ON x.n = i.n AND x.role = 0 JOIN authority_name o ON o.kind = x.kind AND o.key = x.key
           JOIN authority a ON a.id = o.authority_id WHERE i.id IS NULL AND a.source IS NULL ORDER BY a.id, i.n) m WHERE m.n = inc.n", &[]).await?;
    // 首選名稱已是別筆的首選，或屬於館員改過的權威：不能搶，整筆略過。同一批內重複的取第一筆
    skip("首選名稱與其他權威重複", tx.execute(
        "DELETE FROM inc USING inc_name x WHERE x.n = inc.n AND x.role = 0 AND NOT inc.adopt AND (
           EXISTS (SELECT 1 FROM authority_name o JOIN authority a ON a.id = o.authority_id WHERE o.kind = x.kind AND o.key = x.key AND o.authority_id IS DISTINCT FROM inc.id AND (o.heading OR a.edited))
           OR EXISTS (SELECT 1 FROM inc_name y JOIN inc j ON j.n = y.n WHERE y.role = 0 AND y.kind = x.kind AND y.key = x.key AND y.n < x.n))", &[]).await?);
    tx.batch_execute(
        "DELETE FROM inc_name x WHERE NOT EXISTS (SELECT 1 FROM inc WHERE inc.n = x.n);
         -- 屬於某筆首選的寫法，不能同時是別筆的其他寫法
         DELETE FROM inc_name x USING inc_name y WHERE x.role > 0 AND y.role = 0 AND y.kind = x.kind AND y.key = x.key AND y.n <> x.n;
         -- 兩筆以上共用的其他寫法：誰都不給
         CREATE TEMP TABLE shared ON COMMIT DROP AS SELECT kind, key FROM inc_name WHERE role > 0 GROUP BY kind, key HAVING count(*) > 1 UNION SELECT x.kind, x.key FROM inc_name x JOIN inc ON inc.n = x.n JOIN authority_name o ON o.kind = x.kind AND o.key = x.key JOIN authority a ON a.id = o.authority_id
           WHERE x.role > 0 AND o.authority_id IS DISTINCT FROM inc.id AND NOT o.heading AND NOT a.edited;
         INSERT INTO authority_shared SELECT kind, key FROM shared ON CONFLICT DO NOTHING;
         DELETE FROM inc_name x USING authority_shared s WHERE x.role > 0 AND s.kind = x.kind AND s.key = x.key;
         -- 從現有權威拿掉：共用的寫法，以及現在成為別筆首選的寫法
         WITH gone AS (
           DELETE FROM authority_name o USING authority a WHERE a.id = o.authority_id AND NOT a.edited AND NOT o.heading AND (
             EXISTS (SELECT 1 FROM shared s WHERE s.kind = o.kind AND s.key = o.key)
             OR EXISTS (SELECT 1 FROM inc_name x JOIN inc ON inc.n = x.n WHERE x.role = 0 AND NOT inc.adopt AND x.kind = o.kind AND x.key = o.key AND inc.id IS DISTINCT FROM o.authority_id))
             AND (o.kind, o.key) IN (SELECT kind, key FROM shared UNION ALL SELECT kind, key FROM inc_name WHERE role = 0) RETURNING o.kind, o.key, o.authority_id),
         q AS (INSERT INTO touched SELECT kind, key FROM gone)
         INSERT INTO dirty SELECT DISTINCT authority_id FROM gone").await?;
    tx.batch_execute("UPDATE inc SET id = nextval(pg_get_serial_sequence('authority', 'id')), fresh = true WHERE id IS NULL").await?;
    rep.added += tx.execute("INSERT INTO authority (id, kind, source, control_no, edited) OVERRIDING SYSTEM VALUE SELECT id, kind, $1, control_no, false FROM inc WHERE fresh", &[&source]).await?;
    tx.execute("UPDATE authority a SET source = $1, control_no = inc.control_no, updated_at = clock_timestamp() FROM inc WHERE inc.adopt AND a.id = inc.id", &[&source]).await?;
    // 只動真正不同的寫法，重跑同一個檔案不會產生變更
    tx.batch_execute(
        "WITH gone AS (
           DELETE FROM authority_name o USING inc WHERE o.authority_id = inc.id AND NOT inc.fresh AND NOT inc.adopt AND NOT EXISTS (SELECT 1 FROM inc_name x WHERE x.n = inc.n AND x.key = o.key)
           RETURNING o.kind, o.key, o.authority_id),
         q AS (INSERT INTO touched SELECT kind, key FROM gone)
         INSERT INTO dirty SELECT DISTINCT authority_id FROM gone;
         WITH added AS (
           INSERT INTO authority_name AS o (kind, key, authority_id, preferred, heading, text)
           SELECT x.kind, x.key, inc.id, inc.fresh AND x.key = b.key, x.role = 0 AND NOT inc.adopt, x.text FROM inc_name x JOIN inc ON inc.n = x.n
             JOIN (SELECT DISTINCT ON (n) n, key FROM inc_name WHERE role < 2 ORDER BY n, role DESC) b ON b.n = x.n ORDER BY x.kind, x.key
           ON CONFLICT (kind, key) DO UPDATE SET text = excluded.text, heading = excluded.heading
             WHERE o.authority_id = excluded.authority_id AND (o.text, o.heading) IS DISTINCT FROM (excluded.text, excluded.heading) AND EXISTS (SELECT 1 FROM inc WHERE inc.id = o.authority_id AND NOT inc.adopt)
           RETURNING authority_id)
         INSERT INTO dirty SELECT DISTINCT authority_id FROM added;
         -- 顯示用的首選：有對應漢字就用漢字，否則用權威檔的首選
         CREATE TEMP TABLE pick ON COMMIT DROP AS
           SELECT DISTINCT ON (inc.id) inc.id, o.key FROM inc JOIN inc_name x ON x.n = inc.n AND x.role < 2 JOIN authority_name o ON o.kind = x.kind AND o.key = x.key AND o.authority_id = inc.id
           WHERE NOT inc.adopt ORDER BY inc.id, x.role DESC;
         ANALYZE pick; ANALYZE dirty; ANALYZE touched;
         UPDATE authority_name o SET preferred = false FROM pick p WHERE o.authority_id = p.id AND o.preferred AND o.key <> p.key;
         UPDATE authority_name o SET preferred = true FROM pick p WHERE o.authority_id = p.id AND NOT o.preferred AND o.key = p.key").await?;
    rep.changed += tx.query_one("SELECT count(DISTINCT d.id) FROM dirty d WHERE NOT EXISTS (SELECT 1 FROM inc WHERE inc.id = d.id AND inc.fresh)", &[]).await?.get::<_, i64>(0) as u64;
    // 現有權威的首選若剛被拿走（漢字寫法變成共用），退回權威檔的首選
    tx.batch_execute(
        "UPDATE authority_name o SET preferred = true WHERE o.heading AND NOT o.preferred AND o.authority_id IN (SELECT id FROM dirty) AND NOT EXISTS (SELECT 1 FROM authority_name p WHERE p.authority_id = o.authority_id AND p.preferred);
         UPDATE authority a SET updated_at = clock_timestamp() WHERE id IN (SELECT id FROM dirty);
         INSERT INTO authority_queue (kind, key) SELECT kind, key FROM (SELECT kind, key FROM touched UNION SELECT kind, key FROM authority_name WHERE authority_id IN (SELECT id FROM dirty)) t ORDER BY 1, 2
           ON CONFLICT (kind, key) DO UPDATE SET token = excluded.token").await?;
    tx.commit().await?;
    Ok(())
}

pub async fn run(url: &str, source: &str, files: Vec<PathBuf>, latin: bool, workers: usize) -> Result<Report> {
    let (raw_tx, raw_rx) = crossbeam_channel::bounded::<Vec<Raw>>(workers * 2);
    let (tx, rx) = crossbeam_channel::bounded::<Parsed>(8);
    // 檔案依序讀，後面的檔案可以蓋過前面的
    let reader = std::thread::spawn(move || files.iter().try_for_each(|f| read(f, &raw_tx).with_context(|| format!("讀取 {} 失敗", f.display()))));
    for _ in 0..workers {
        let (raw_rx, tx) = (raw_rx.clone(), tx.clone());
        std::thread::spawn(move || raw_rx.iter().try_for_each(|b| tx.send(parse(b))));
    }
    drop((tx, raw_rx));
    let mut c = db::connect(url).await?;
    c.batch_execute("SET synchronous_commit = off").await?;
    let (mut rep, mut pending, t) = (Report::default(), vec![], std::time::Instant::now());
    while let Ok((n, ok, bad)) = tokio::task::block_in_place(|| rx.recv()) {
        let before = rep.read / 200_000;
        rep.read += n;
        for (k, n) in bad {
            *rep.skipped.entry(k).or_default() += n;
        }
        pending.extend(ok);
        if pending.len() >= 10_000 {
            write(&mut c, source, latin, std::mem::take(&mut pending), &mut rep).await?;
        }
        if rep.read / 200_000 > before {
            tracing::info!("已處理 {} 筆，{:.0} 秒", rep.read, t.elapsed().as_secs_f64());
        }
    }
    write(&mut c, source, latin, pending, &mut rep).await?;
    reader.join().expect("讀檔執行緒異常結束")?;
    c.batch_execute("ANALYZE authority; ANALYZE authority_name").await?;
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{auth::By, authority::{self, Authority}, circ::tests::setup, marc::tests::build};

    fn auth(id: &str, fields: &[(&str, &str)]) -> Vec<u8> {
        build("z  a", &[&[("001", id)], fields].concat())
    }

    #[test]
    fn 三種格式讀出相同內容() {
        let want = Entry { control_no: "n1".into(), kind: 1, heading: "Yamashita, Yūji, 1958-".into(), han: Some("山下裕二, 1958-".into()), variants: vec!["山下裕二, 1958-".into(), "Yamasita, Y. & Co".into()] };
        let iso = auth("n1", &[("100", "1 $aYamashita, Yūji,$d1958-"), ("400", "1 $aYamasita, Y. & Co"), ("400", "1 $aYamashita, Yūji.$tWorks"), ("500", "1 $aSomeone else"), ("880", "1 $6100-01$a山下裕二,$d1958-")]);
        let mut e = from_marc(&Marc::parse(&iso).unwrap()).unwrap();
        e.variants.sort_by_key(|v| !has_han(v));
        assert_eq!(e, want);

        let xml = r#"<?xml version="1.0"?><m:collection xmlns:m="http://www.loc.gov/MARC21/slim"><m:record><m:leader>00000cz  a2200000n  4500</m:leader><m:controlfield tag="001">n1 </m:controlfield>
          <m:datafield tag="100" ind1="1" ind2=" "><m:subfield code="a">Yamashita, Y&#363;ji,</m:subfield><m:subfield code="d">1958-</m:subfield></m:datafield>
          <m:datafield tag="880" ind1="1" ind2=" "><m:subfield code="6">100-01</m:subfield><m:subfield code="a">山下裕二,</m:subfield><m:subfield code="d">1958-</m:subfield></m:datafield>
          <m:datafield tag="400" ind1="1" ind2=" "><m:subfield code="a">Yamasita, Y. &amp; Co</m:subfield></m:datafield></m:record></m:collection>"#;
        let mut got = vec![];
        read_xml(xml.as_bytes(), |r| { got.extend(parse(vec![r]).1); true }).unwrap();
        assert_eq!(got, [want]);
        assert!(read_xml(&xml.as_bytes()[..400], |_| true).is_err(), "截斷的檔案要報錯");

        let json = r#"{"@graph":[{"@id":"_:b1","@type":["madsrdf:Authority","madsrdf:PersonalName"],"madsrdf:authoritativeLabel":"別人"},
          {"@id":"http://id.loc.gov/authorities/names/n1","@type":["madsrdf:Authority","madsrdf:PersonalName"],"madsrdf:authoritativeLabel":["x"],"madsrdf:hasVariant":[{"@id":"_:v1"},{"@id":"_:v2"},{"@id":"_:v3"}],
           "bflc:marcKey":["1001 $aYamashita, Yūji,$d1958-",{"@language":"zxx-Hani","@value":"4001 $a山下裕二,$d1958-"}]},
          {"@id":"_:v1","@type":["madsrdf:PersonalName","madsrdf:Variant"],"madsrdf:variantLabel":"Yamasita, Y. & Co"},
          {"@id":"_:v2","@type":["madsrdf:Title","madsrdf:Variant"],"madsrdf:variantLabel":"不同類別"},
          {"@id":"_:v3","@type":["madsrdf:PersonalName","madsrdf:Variant"],"madsrdf:variantLabel":"A--History"}]}"#;
        let got = from_mads(json.replace('\n', "").as_bytes()).unwrap();
        assert_eq!(got, Entry { control_no: "n1".into(), kind: 1, heading: "Yamashita, Yūji, 1958-".into(), han: Some("山下裕二, 1958-".into()), variants: vec!["山下裕二, 1958-".into(), "Yamasita, Y. & Co".into()] });
        for (bad, why) in [(r#"{"@graph":[]}"#, "首選"), (r#"{"a":1}"#, "madsrdf"), ("{", "JSON")] {
            assert!(from_mads(bad.as_bytes()).unwrap_err().to_string().contains(why));
        }
        assert!(from_marc(&Marc::parse(&build("am a", &[("001", "1"), ("100", "1 $aX")])).unwrap()).is_err(), "書目檔不能當權威檔匯入");
        // 有兩個不同的漢字寫法又沒標明對應時，不猜
        let two = auth("n2", &[("100", "1 $aLu, Xun"), ("400", "1 $a周樹人"), ("400", "1 $a魯迅")]);
        assert_eq!(from_marc(&Marc::parse(&two).unwrap()).unwrap().han, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 匯入規則() {
        let p = setup("authimport").await;
        let base = std::env::var("DATABASE_URL").unwrap();
        let url = format!("{}/library_test_authimport", base.rsplit_once('/').unwrap().0);
        let file = std::env::temp_dir().join(format!("library-auth-{}.mrc", std::process::id()));
        let c = p.get().await.unwrap();
        let by = By::default();
        // 館員先自建一筆「魯迅」
        let mine = authority::save(&p, &by, &Authority { kind: 1, preferred: "魯迅".into(), ..Default::default() }, false).await.unwrap();
        let put = |recs: &[Vec<u8>]| std::fs::write(&file, recs.concat()).unwrap();
        let recs = vec![
            auth("a1", &[("100", "1 $a魯迅"), ("400", "1 $a周樹人")]),
            auth("a2", &[("100", "1 $aCao, Xueqin"), ("400", "1 $a曹雪芹"), ("400", "1 $aCao, Zhan")]),
            auth("a3", &[("100", "1 $aWang, Wei,$d1955-"), ("400", "1 $a王偉")]),
            auth("a4", &[("100", "1 $aWang, Wei,$d1960-"), ("400", "1 $a王伟"), ("400", "1 $aCao, Zhan,")]),
            auth("a5", &[("150", "  $aMusic"), ("450", "  $aMusical works")]),
            auth("a6", &[("150", "  $aMusic$xHistory")]),
            auth("a7", &[("130", " 0$aBible")]),
            auth("a8", &[("100", "1 $aCao, Xueqin.")]),
        ];
        put(&recs);
        let go = || run(&url, "lc", vec![file.clone()], false, 2);
        let r = go().await.unwrap();
        assert_eq!((r.read, r.added), (8, 4), "{r:?}");
        assert_eq!(r.skipped.values().sum::<u64>(), 3, "{r:?}");
        let find = |k: i16, name: &'static str| { let c = &c; async move { authority::resolve(&***c, vec![(k, heading_key(name))]).await.unwrap().into_values().next().map(|a| (a.id, a.preferred.clone())) } };
        assert_eq!(find(1, "周樹人").await, Some((mine, "魯迅".into())), "補進館員自建的權威");
        let cao = find(1, "曹雪芹").await.unwrap();
        assert_eq!(cao.1, "曹雪芹", "有漢字就優先顯示漢字");
        assert_eq!(find(1, "王偉").await, None, "同名異人不能隨便歸給一個人");
        assert_eq!(find(1, "Cao, Zhan").await, None);
        assert_eq!(find(1, "Wang Wei 1960-").await.unwrap().1, "Wang, Wei, 1960-");
        assert_eq!(find(4, "musical works").await.unwrap().1, "Music");

        let state = || async { let r = c.query_one("SELECT (SELECT count(*) FROM authority_queue), (SELECT string_agg(concat_ws('|', n.kind, key, authority_id, preferred, text, updated_at), ';' ORDER BY n.kind, key) FROM authority_name n JOIN authority a ON a.id = authority_id)", &[]).await.unwrap(); (r.get::<_, i64>(0), r.get::<_, String>(1)) };
        c.batch_execute("DELETE FROM authority_queue").await.unwrap();
        let before = state().await;
        let r = go().await.unwrap();
        assert_eq!((r.added, r.changed), (0, 0), "重跑同一檔案不應有變更：{r:?}");
        assert_eq!(state().await, before);

        // 館員改過的不動、刪除的不復活；上游新增與移除的寫法要跟上
        let a = authority::load(&**c, cao.0).await.unwrap();
        authority::save(&p, &by, &Authority { preferred: "曹霑".into(), ..a }, false).await.unwrap();
        let wang = find(1, "Wang Wei 1955-").await.unwrap().0;
        authority::delete(&p, &by, wang).await.unwrap();
        let mut recs = recs;
        recs[1] = auth("a2", &[("100", "1 $aCao, Xueqin"), ("400", "1 $a上游新寫法")]);
        recs[4] = auth("a5", &[("150", "  $aMusic"), ("450", "  $aMelody")]);
        recs.push(auth("a9", &[("150", "  $aMelody")]));
        put(&recs);
        let r = go().await.unwrap();
        assert_eq!((r.added, r.changed), (1, 1), "{r:?}");
        assert_eq!((find(1, "上游新寫法").await, find(1, "Wang Wei 1955-").await, find(4, "musical works").await), (None, None, None));
        assert_eq!(find(1, "Cao Xueqin").await.unwrap().1, "曹霑");
        assert_eq!(find(4, "Melody").await.unwrap().1, "Melody", "自成一筆的名稱，不再是別筆的其他寫法");
        assert_eq!(c.query_one("SELECT count(*) FROM authority a WHERE (SELECT count(*) FROM authority_name n WHERE n.authority_id = a.id AND preferred) <> 1", &[]).await.unwrap().get::<_, i64>(0), 0, "每筆都要剛好一個首選");
        let _ = std::fs::remove_file(&file);
    }
}
