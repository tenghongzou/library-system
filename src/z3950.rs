//! Z39.50：讓其他圖書館查詢本館，也用來向外館抓書目。只實作查詢與取回，編碼為 BER。
use crate::{catalog, index::{Rpn, Use}, marc::Marc, web::App};
use anyhow::{Context, Result, bail, ensure};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::{TcpListener, TcpStream}, sync::Semaphore};

const BIB1: &[u32] = &[1, 2, 840, 10003, 3, 1];
const DIAG: &[u32] = &[1, 2, 840, 10003, 4, 1];
const MARC21: &[u32] = &[1, 2, 840, 10003, 5, 10];
const XML: &[u32] = &[1, 2, 840, 10003, 5, 109, 10];
/// 結果集只能取前面這麼多筆；要整批資料請用匯出檔
const DEEPEST: usize = 10_000;
const PER_PRESENT: usize = 100;

// ---- BER ----

const CTX: u8 = 0x80;
const APP_NONE: u8 = 0x00;

#[derive(Debug, Clone, PartialEq)]
enum Body {
    Prim(Vec<u8>),
    Cons(Vec<Node>),
}
#[derive(Debug, Clone, PartialEq)]
struct Node {
    class: u8,
    tag: u32,
    body: Body,
}

fn seq(tag: u32, v: Vec<Node>) -> Node {
    Node { class: CTX, tag, body: Body::Cons(v) }
}
fn prim(tag: u32, v: impl Into<Vec<u8>>) -> Node {
    Node { class: CTX, tag, body: Body::Prim(v.into()) }
}
fn uni(tag: u32, body: Body) -> Node {
    Node { class: APP_NONE, tag, body }
}
fn int(tag: u32, n: i64) -> Node {
    prim(tag, int_bytes(n))
}
fn int_bytes(n: i64) -> Vec<u8> {
    let b = n.to_be_bytes();
    let skip = (0..7).take_while(|i| (b[*i] == 0 && b[i + 1] < 0x80) || (b[*i] == 0xFF && b[i + 1] >= 0x80)).count();
    b[skip..].to_vec()
}
fn base128(mut n: u32, out: &mut Vec<u8>) {
    let mut t = vec![(n & 0x7F) as u8];
    while n > 0x7F {
        n >>= 7;
        t.push((n & 0x7F) as u8 | 0x80);
    }
    out.extend(t.iter().rev());
}
fn oid_bytes(o: &[u32]) -> Vec<u8> {
    let mut v = vec![];
    base128(o[0] * 40 + o[1], &mut v);
    o[2..].iter().for_each(|n| base128(*n, &mut v));
    v
}

impl Node {
    fn encode(&self, out: &mut Vec<u8>) {
        let content = match &self.body {
            Body::Prim(b) => b.clone(),
            Body::Cons(v) => { let mut c = vec![]; v.iter().for_each(|n| n.encode(&mut c)); c }
        };
        let lead = self.class | if matches!(self.body, Body::Cons(_)) { 0x20 } else { 0 };
        if self.tag < 31 { out.push(lead | self.tag as u8) } else { out.push(lead | 31); base128(self.tag, out) }
        if content.len() < 128 {
            out.push(content.len() as u8);
        } else {
            let l = (content.len() as u32).to_be_bytes();
            let l = &l[l.iter().take_while(|b| **b == 0).count()..];
            out.push(0x80 | l.len() as u8);
            out.extend(l);
        }
        out.extend(content);
    }

    /// 解出一個節點與它的總長度；資料還不完整時回傳 None
    fn decode(b: &[u8], depth: usize) -> Result<Option<(Node, usize)>> {
        ensure!(depth < 40, "巢狀太深");
        let Some(&first) = b.first() else { return Ok(None) };
        let (mut at, mut tag) = (1, (first & 31) as u32);
        if tag == 31 {
            tag = 0;
            loop {
                let Some(&x) = b.get(at) else { return Ok(None) };
                at += 1;
                ensure!(tag < 1 << 20, "標籤過大");
                tag = tag << 7 | (x & 0x7F) as u32;
                if x < 0x80 { break }
            }
        }
        let Some(&l) = b.get(at) else { return Ok(None) };
        at += 1;
        let cons = first & 0x20 != 0;
        let class = first & 0xC0;
        if l == 0x80 {
            // 不定長度：一直讀到兩個 0
            ensure!(cons, "基本型別不能用不定長度");
            let mut v = vec![];
            loop {
                let Some(rest) = b.get(at..at + 2) else { return Ok(None) };
                if rest == [0, 0] {
                    return Ok(Some((Node { class, tag, body: Body::Cons(v) }, at + 2)));
                }
                let Some((n, used)) = Node::decode(&b[at..], depth + 1)? else { return Ok(None) };
                at += used;
                v.push(n);
            }
        }
        let len = if l < 0x80 { l as usize } else {
            let n = (l & 0x7F) as usize;
            ensure!(n <= 4, "長度過大");
            let Some(x) = b.get(at..at + n) else { return Ok(None) };
            at += n;
            x.iter().fold(0, |a, b| a << 8 | *b as usize)
        };
        ensure!(len <= LIMIT, "訊息過大");
        let Some(content) = b.get(at..at + len) else { return Ok(None) };
        let body = if cons {
            let (mut v, mut i) = (vec![], 0);
            while i < content.len() {
                let (n, used) = Node::decode(&content[i..], depth + 1)?.context("內容不完整")?;
                i += used;
                v.push(n);
            }
            Body::Cons(v)
        } else { Body::Prim(content.to_vec()) };
        Ok(Some((Node { class, tag, body }, at + len)))
    }

    fn kids(&self) -> &[Node] {
        match &self.body { Body::Cons(v) => v, _ => &[] }
    }
    fn get(&self, tag: u32) -> Option<&Node> {
        self.kids().iter().find(|n| n.class == CTX && n.tag == tag)
    }
    /// 字串可能被切成好幾段
    fn bytes(&self) -> Vec<u8> {
        match &self.body { Body::Prim(b) => b.clone(), Body::Cons(v) => v.iter().flat_map(Node::bytes).collect() }
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes()).into_owned()
    }
    fn int(&self) -> i64 {
        let b = self.bytes();
        let neg = b.first().is_some_and(|x| *x >= 0x80);
        b.iter().take(8).fold(if neg { -1 } else { 0 }, |n, x| n << 8 | *x as i64)
    }
}

const LIMIT: usize = 8 << 20;

async fn recv(s: &mut TcpStream, buf: &mut Vec<u8>, limit: usize) -> Result<Option<Node>> {
    loop {
        if let Some((n, used)) = Node::decode(buf, 0)? {
            buf.drain(..used);
            return Ok(Some(n));
        }
        ensure!(buf.len() < limit, "訊息過大");
        if s.read_buf(buf).await? == 0 {
            return Ok(None);
        }
    }
}
async fn send(s: &mut TcpStream, n: &Node) -> Result<()> {
    let mut b = vec![];
    n.encode(&mut b);
    Ok(s.write_all(&b).await?)
}

// ---- 伺服器 ----

/// 標準的診斷碼與補充說明
type Diag = (i64, String);

fn diag(d: &Diag) -> Vec<Node> {
    vec![uni(6, Body::Prim(oid_bytes(DIAG))), uni(2, Body::Prim(int_bytes(d.0))), uni(26, Body::Prim(d.1.clone().into_bytes()))]
}

fn term(n: &Node) -> Result<Rpn, Diag> {
    let attrs = n.get(44).ok_or((108, String::new()))?;
    let mut field = Use::Any;
    for a in attrs.kids() {
        let (kind, value) = (a.get(120).map_or(0, Node::int), a.get(121).map(Node::int).ok_or((123, String::new()))?);
        match (kind, value) {
            (1, v) => field = match v {
                4..=6 | 33 | 36 => Use::Title,
                1..=3 | 1000 | 1003..=1006 | 1009 => Use::Author,
                21 | 25 | 27..=29 | 1008 => Use::Subject,
                7..=9 | 1007 => Use::Number,
                30 | 31 => Use::Year,
                12 => Use::Record,
                1010 | 1016 | 1017 | 1035 => Use::Any,
                _ => return Err((114, v.to_string())),
            },
            (2, 3) | (3 | 4 | 6, _) | (5, 100) => {}
            // 不支援的比對方式要明說，默默忽略會讓對方拿到錯的結果
            (2, v) => return Err((117, v.to_string())),
            (5, v) => return Err((120, v.to_string())),
            (k, _) => return Err((113, k.to_string())),
        }
    }
    let t = n.kids().iter().find(|x| x.class == CTX && matches!(x.tag, 45 | 215 | 216)).ok_or((229, String::new()))?;
    let text = if t.tag == 215 { t.int().to_string() } else { t.text() };
    if text.len() > 1000 { return Err((11, String::new())) }
    Ok(Rpn::Term(field, text))
}

fn rpn(n: &Node, sets: &HashMap<String, Set>, budget: &mut usize) -> Result<Rpn, Diag> {
    *budget = budget.checked_sub(1).ok_or((4, "查詢條件太多".to_string()))?;
    let bad = || (108, String::new());
    match n.tag {
        0 => {
            let o = n.kids().first().ok_or_else(bad)?;
            match o.tag {
                102 => term(o),
                31 => sets.get(&o.text()).map(|s| s.query.clone()).ok_or((30, o.text())),
                _ => Err(bad()),
            }
        }
        1 => {
            let [a, b, op] = n.kids() else { return Err(bad()) };
            let (a, b) = (Box::new(rpn(a, sets, budget)?), Box::new(rpn(b, sets, budget)?));
            match op.kids().first().map(|o| o.tag) { Some(0) => Ok(Rpn::And(a, b)), Some(1) => Ok(Rpn::Or(a, b)), Some(2) => Ok(Rpn::Not(a, b)), _ => Err((110, String::new())) }
        }
        _ => Err(bad()),
    }
}

struct Set {
    query: Rpn,
    total: usize,
    db: String,
}

async fn run(app: &Arc<App>, q: &Rpn, offset: usize, limit: usize) -> Result<(usize, Vec<i64>)> {
    let (a, q) = (app.clone(), q.clone());
    let _slot = app.slots.acquire().await?;
    let (n, ids) = tokio::task::spawn_blocking(move || a.engine.rpn(&q, offset, limit)).await??;
    Ok((n as usize, ids))
}

/// 取回 from（從 1 起算）開始的 n 筆，包成 responseRecords
async fn records(app: &Arc<App>, set: &Set, from: usize, n: usize, xml: bool) -> Result<Vec<Node>> {
    let (_, ids) = run(app, &set.query, from - 1, n).await?;
    let c = app.pool.get().await?;
    let mut v = vec![];
    for id in ids {
        let record = match catalog::load(&c, id, "").await.ok().filter(|r| !r.deleted).and_then(|r| Some(if xml { r.marc.to_xml().into_bytes() } else { r.marc.to_bytes().ok()? })) {
            Some(data) => seq(1, vec![uni(8, Body::Cons(vec![uni(6, Body::Prim(oid_bytes(if xml { XML } else { MARC21 }))), prim(1, data)]))]),
            // 查詢之後剛被刪除，或太長而無法輸出
            None => seq(2, vec![uni(16, Body::Cons(diag(&(14, "無法輸出這筆書目".into()))))]),
        };
        v.push(uni(16, Body::Cons(vec![prim(0, set.db.clone()), seq(1, vec![record])])));
    }
    Ok(v)
}

fn wants_xml(n: Option<&Node>) -> Result<bool, Diag> {
    let Some(b) = n.map(Node::bytes) else { return Ok(false) };
    if b == oid_bytes(XML) { Ok(true) } else if b == oid_bytes(MARC21) { Ok(false) } else { Err((239, "支援 MARC21 與 MARCXML".into())) }
}

async fn session(app: Arc<App>, mut s: TcpStream) -> Result<()> {
    s.set_nodelay(true)?;
    let (mut buf, mut sets, mut ready) = (vec![], HashMap::<String, Set>::new(), false);
    loop {
        let wait = Duration::from_secs(if ready { 600 } else { 30 });
        let Some(q) = tokio::time::timeout(wait, recv(&mut s, &mut buf, 256 << 10)).await?? else { return Ok(()) };
        let mut out: Vec<Node> = q.get(2).cloned().into_iter().collect();
        let num = |t: u32| q.get(t).map_or(0, Node::int).clamp(0, 1 << 40) as usize;
        let reply = match q.tag {
            20 => {
                ready = true;
                // 版本 1–3；支援查詢、取回、刪除結果集與具名結果集
                out.extend([prim(3, vec![5, 0xE0]), prim(4, vec![1, 0xE0, 0x02]), int(5, 1 << 20), int(6, 1 << 20), prim(12, vec![0xFF]), prim(110, "81"), prim(111, "library-system"), prim(112, env!("CARGO_PKG_VERSION"))]);
                seq(21, out)
            }
            _ if !ready => return Ok(()),
            22 => {
                let name = q.get(17).map_or("default".into(), Node::text);
                let db = q.get(18).and_then(|d| d.kids().first()).map_or("Default".into(), Node::text);
                let r = async {
                    let tree = q.get(21).and_then(|n| n.get(1)).ok_or((107, "只支援 Type-1 查詢".to_string()))?;
                    let node = tree.kids().iter().find(|n| n.class == CTX).ok_or((108, String::new()))?;
                    let query = rpn(node, &sets, &mut 50)?;
                    let xml = wants_xml(q.get(104))?;
                    let (total, _) = run(&app, &query, 0, 0).await.map_err(|e| { tracing::error!("Z39.50 查詢失敗：{e:#}"); (2, String::new()) })?;
                    Ok::<_, Diag>((Set { query, total, db }, xml))
                }.await;
                match r {
                    Ok((set, xml)) => {
                        // 結果很少時可以直接附上，由對方指定門檻
                        let (small, large, medium) = (num(13), num(14), num(15));
                        let n = if set.total <= small { set.total } else if set.total < large { medium.min(set.total) } else { 0 }.min(PER_PRESENT);
                        let recs = if n > 0 { records(&app, &set, 1, n, xml).await? } else { vec![] };
                        out.extend([int(23, set.total as i64), int(24, recs.len() as i64), int(25, if recs.len() < set.total { recs.len() as i64 + 1 } else { 0 }), prim(22, vec![0xFF])]);
                        if !recs.is_empty() { out.extend([int(27, 0), seq(28, recs)]) }
                        if sets.len() >= 20 && !sets.contains_key(&name) { sets.clear() }
                        sets.insert(name, set);
                    }
                    Err(d) => out.extend([int(23, 0), int(24, 0), int(25, 0), prim(22, vec![0]), int(26, 3), seq(130, diag(&d))]),
                }
                seq(23, out)
            }
            24 => {
                let name = q.get(31).map_or("default".into(), Node::text);
                let (from, n) = (num(30), num(29));
                let r = match (sets.get(&name), wants_xml(q.get(104))) {
                    (None, _) => Err((30, name)),
                    (_, Err(d)) => Err(d),
                    (Some(set), Ok(xml)) => {
                        if from == 0 || from > set.total || from + n - 1 > set.total.min(DEEPEST) { Err((13, format!("可取回第 1 到 {} 筆", set.total.min(DEEPEST)))) }
                        else { Ok((records(&app, set, from, n.min(PER_PRESENT), xml).await?, set.total)) }
                    }
                };
                match r {
                    Ok((recs, total)) => {
                        let next = from + recs.len();
                        out.extend([int(24, recs.len() as i64), int(25, if next <= total { next as i64 } else { 0 }), int(27, if recs.len() < n { 2 } else { 0 }), seq(28, recs)]);
                    }
                    Err(d) => out.extend([int(24, 0), int(25, 0), int(27, 5), seq(130, diag(&d))]),
                }
                seq(25, out)
            }
            26 => {
                match q.get(31).or(q.get(33)) { Some(l) if num(32) == 0 => { for x in l.kids() { sets.remove(&x.text()); } } _ => sets.clear() }
                out.push(int(0, 0));
                seq(27, out)
            }
            48 => {
                out.push(int(211, 0));
                send(&mut s, &seq(48, out)).await?;
                return Ok(());
            }
            _ => {
                // 不支援的服務：依標準回覆 Close（協定錯誤）
                out.extend([int(211, 2), prim(3, "不支援的服務".as_bytes().to_vec())]);
                send(&mut s, &seq(48, out)).await?;
                return Ok(());
            }
        };
        tokio::time::timeout(Duration::from_secs(60), send(&mut s, &reply)).await??;
    }
}

pub async fn serve(app: Arc<App>, l: TcpListener) {
    let slots = Arc::new(Semaphore::new(200));
    loop {
        let Ok(slot) = slots.clone().acquire_owned().await else { return };
        match l.accept().await {
            Ok((s, peer)) => {
                let app = app.clone();
                tokio::spawn(async move {
                    let _slot = slot;
                    if let Err(e) = session(app, s).await {
                        tracing::info!("Z39.50 連線結束 {peer}：{e:#}");
                    }
                });
            }
            Err(e) => {
                tracing::error!("Z39.50 無法接受連線：{e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

// ---- 用戶端 ----

pub struct Target {
    pub host: String,
    pub port: u16,
    pub db: String,
}

/// 向外館查詢，回傳（總筆數, 前幾筆）。attr 是 bib-1 的 Use 屬性
pub async fn fetch(t: &Target, attr: i64, q: &str, count: usize) -> Result<(i64, Vec<Marc>)> {
    tokio::time::timeout(Duration::from_secs(25), fetch_inner(t, attr, q, count)).await.context("對方太久沒有回應")?
}

async fn fetch_inner(t: &Target, attr: i64, q: &str, count: usize) -> Result<(i64, Vec<Marc>)> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((t.host.as_str(), t.port)).await.context("找不到對方主機")?.collect();
    let mut s = TcpStream::connect(&addrs[..]).await.context("無法連線到對方")?;
    let mut buf = vec![];
    let mut ask = async |n: Node, want: u32| -> Result<Node> {
        send(&mut s, &n).await?;
        let r = recv(&mut s, &mut buf, LIMIT).await?.context("對方中斷連線")?;
        ensure!(r.tag == want, "對方回應不正確：{}", r.get(3).map(Node::text).unwrap_or_default());
        Ok(r)
    };
    let init = ask(seq(20, vec![prim(3, vec![5, 0xE0]), prim(4, vec![1, 0xE0, 0x02]), int(5, 4 << 20), int(6, 4 << 20), prim(110, "81"), prim(111, "library-system"), prim(112, env!("CARGO_PKG_VERSION"))]), 21).await?;
    ensure!(init.get(12).is_some_and(|n| n.int() != 0), "對方拒絕連線");

    let elem = |k: i64, v: i64| uni(16, Body::Cons(vec![int(120, k), int(121, v)]));
    // 含空白的書名、作者以詞組清單（structure=6）查詢，號碼用單詞
    let attrs = vec![elem(1, attr), elem(4, if q.contains(' ') { 6 } else { 2 })];
    let operand = seq(0, vec![seq(102, vec![seq(44, attrs), prim(45, q.as_bytes())])]);
    let query = seq(21, vec![seq(1, vec![uni(6, Body::Prim(oid_bytes(BIB1))), operand])]);
    let r = ask(seq(22, vec![int(13, 0), int(14, 1), int(15, 0), prim(16, vec![0xFF]), prim(17, "default"), seq(18, vec![prim(105, t.db.as_bytes())]), query]), 23).await?;
    problem(&r)?;
    ensure!(r.get(22).is_some_and(|n| n.int() != 0), "對方查詢失敗");
    let total = r.get(23).map_or(0, Node::int);
    let n = total.clamp(0, count as i64);
    if n == 0 {
        return Ok((total, vec![]));
    }
    let mut last = None;
    // 先要 MARCXML，一定是 UTF-8；對方不支援再改要 MARC 21
    for syntax in [XML, MARC21] {
        let mut out = vec![];
        while (out.len() as i64) < n {
            let r = ask(seq(24, vec![prim(31, "default"), int(30, out.len() as i64 + 1), int(29, n - out.len() as i64), seq(19, vec![prim(0, "F")]), prim(104, oid_bytes(syntax))]), 25).await?;
            if let Err(e) = problem(&r) {
                last = Some(e);
                break;
            }
            let got: Vec<Marc> = r.get(28).map_or(&[][..], Node::kids).iter().filter_map(|x| unpack(x, syntax == XML)).collect();
            if got.is_empty() { break }
            out.extend(got);
        }
        if !out.is_empty() {
            return Ok((total, out));
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("對方的書目格式無法讀取（可能是 MARC-8 編碼）")))
}

/// 對方回報的診斷訊息
fn problem(r: &Node) -> Result<()> {
    let Some(d) = r.get(130) else { return Ok(()) };
    let code = d.kids().iter().find(|n| n.class == 0 && n.tag == 2).map_or(0, Node::int);
    let info = d.kids().last().map(Node::text).unwrap_or_default();
    bail!("對方回報錯誤 {code} {info}")
}

fn unpack(n: &Node, xml: bool) -> Option<Marc> {
    let ext = n.get(1)?.get(1)?.kids().first()?;
    // 內容可能是位元組，也可能包成 ASN.1 字串
    let data = ext.get(1).or(ext.get(0))?.bytes();
    if xml { crate::authority_import::marc_from_xml(&data).ok() } else { Marc::parse(&data).ok() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{circ::tests::setup, index::Engine, marc::Draft};

    #[test]
    fn 編碼來回與損壞資料() {
        for n in [0i64, 1, 127, 128, 255, 256, 65535, -1, -128, -129, 1 << 40] {
            assert_eq!(int(5, n).int(), n);
        }
        assert_eq!(oid_bytes(MARC21), [0x2A, 0x86, 0x48, 0xCE, 0x13, 5, 10]);
        let n = seq(20, vec![prim(110, "書".repeat(100)), seq(200, vec![int(5000, 7)])]);
        let mut b = vec![];
        n.encode(&mut b);
        assert_eq!(Node::decode(&b, 0).unwrap().unwrap(), (n.clone(), b.len()));
        // 任意截斷都只是「還不完整」，改壞任何位元組都不可 panic
        for i in 0..b.len() {
            assert!(Node::decode(&b[..i], 0).unwrap().is_none());
            for x in [0, 0x1F, 0x3F, 0x7F, 0x80, 0x84, 0xFF] {
                let mut c = b.clone();
                c[i] = x;
                let _ = Node::decode(&c, 0);
            }
        }
        assert!(Node::decode(&[0x30, 0x80].repeat(100), 0).is_err(), "巢狀過深要拒絕");
        // 不定長度
        assert_eq!(Node::decode(&[0xA0, 0x80, 0x81, 1, 9, 0, 0], 0).unwrap().unwrap().0, seq(0, vec![int(1, 9)]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 自己的用戶端查自己的伺服器() {
        let p = setup("z3950").await;
        let tmp = std::env::temp_dir().join(format!("library-z-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let app = Arc::new(App::new(p.clone(), Engine::new(&tmp).unwrap()));
        let by = crate::auth::By::default();
        for (t, a, n) in [("臺灣通史", "連橫", "0-19-852663-6"), ("臺灣地圖集 & <特刊>", "王大明", ""), ("Café society", "Dupont, A.", "")] {
            catalog::create(&p, &by, &Draft { kind: 1, title: t.into(), authors: vec![(1, a.into())], number: n.into(), lang: "chi".into(), ..Default::default() }, None, 0).await.unwrap();
        }
        let mut w = None;
        while app.engine.sync_once(&p, &mut w).await.unwrap() > 0 {}
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let t = Target { host: "127.0.0.1".into(), port: l.local_addr().unwrap().port(), db: "Default".into() };
        tokio::spawn(serve(app, l));
        let titles = |r: Vec<Marc>| r.iter().map(|m| m.summary().unwrap().title).collect::<Vec<_>>();
        let (n, r) = fetch(&t, 4, "台湾", 10).await.unwrap();
        assert_eq!((n, titles(r)), (2, vec!["臺灣通史".to_string(), "臺灣地圖集 & <特刊>".into()]));
        assert_eq!(titles(fetch(&t, 7, "0198526636", 10).await.unwrap().1), ["臺灣通史"]);
        assert_eq!(titles(fetch(&t, 1003, "dupont", 10).await.unwrap().1), ["Café society"]);
        assert_eq!(fetch(&t, 4, "連橫", 10).await.unwrap().0, 0, "作者不會出現在題名查詢");
        assert_eq!(fetch(&t, 1016, "台灣 連橫", 1).await.unwrap().0, 1);
        assert!(fetch(&t, 9999, "x", 1).await.unwrap_err().to_string().contains("114"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
