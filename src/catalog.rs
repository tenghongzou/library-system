//! 編目：書目與館藏的新增、修改、刪除。每次修改都保留前一版，並與稽核紀錄同一個交易。
use crate::{auth::{self, By}, authority, circ::{CircError::{self, Denied, Internal, Invalid, NotFound}, Res}, marc::{Draft, KINDS, Marc, heading_name, kind_name, taipei_now, valid_number}, text::heading_key};
use deadpool_postgres::{GenericClient, Pool, Transaction};
use tokio_postgres::error::SqlState;

pub const STATUS: [&str; 5] = ["可借", "限館內使用", "修復中", "遺失", "註銷"];

pub struct Record {
    pub control_no: String,
    pub source: String,
    pub kind: i16,
    pub title: String,
    pub parent: Option<i64>,
    pub units: i64,
    pub deleted: bool,
    /// 用來發現「編輯途中被別人改過」
    pub stamp: String,
    pub marc: Marc,
}

pub async fn load(c: &impl GenericClient, id: i64, lock: &str) -> Res<Record> {
    let r = c.query_opt(&format!("SELECT control_no, source, kind, title, parent_id, unit_count, deleted, updated_at::text, marc, creator, year, lang, class_no FROM record WHERE id = $1 {lock}"), &[&id]).await?.ok_or(NotFound("查無此書目"))?;
    let (control_no, kind, title): (String, i16, String) = (r.get(0), r.get(2), r.get(3));
    let marc = match r.get::<_, Option<&[u8]>>(8) {
        Some(m) => Marc::parse(m).map_err(|e| Internal(e.to_string()))?,
        // 只有簡編資料的書目，由現有欄位產生 MARC
        None => Draft {
            kind, title: title.clone(), authors: r.get::<_, Option<String>>(9).into_iter().map(|a| (1, a)).collect(), year: r.get(10),
            lang: r.get::<_, Option<String>>(11).unwrap_or_default(), class_no: r.get::<_, Option<String>>(12).unwrap_or_default(), ..Default::default()
        }.to_marc(&control_no),
    };
    Ok(Record { control_no, source: r.get(1), kind, title, parent: r.get(4), units: r.get(5), deleted: r.get(6), stamp: r.get(7), marc })
}

async fn enqueue(tx: &Transaction<'_>, id: i64) -> Res<()> {
    tx.execute("INSERT INTO index_queue (record_id) VALUES ($1) ON CONFLICT (record_id) DO UPDATE SET token = excluded.token", &[&id]).await?;
    Ok(())
}

/// 上層必須存在，也不能是自己或自己的下層。鎖住上層，避免同時被刪除
async fn check_parent(tx: &Transaction<'_>, id: i64, parent: i64) -> Res<()> {
    tx.execute("SELECT pg_advisory_xact_lock(727004)", &[]).await?;
    tx.query_opt("SELECT 1 FROM record WHERE id = $1 AND NOT deleted FOR SHARE", &[&parent]).await?.ok_or(Denied("查無上層書目，請確認編號"))?;
    let looped = tx.query_one(
        "WITH RECURSIVE up AS (SELECT id, parent_id FROM record WHERE id = $1 UNION SELECT r.id, r.parent_id FROM record r JOIN up ON r.id = up.parent_id)
         SELECT EXISTS (SELECT 1 FROM up WHERE id = $2)", &[&parent, &id]).await?;
    if looped.get(0) { Err(Denied("上層書目不能是自己或自己的下層")) } else { Ok(()) }
}

fn check_units(n: i64) -> Res<()> {
    if (0..=1_000_000_000).contains(&n) { Ok(()) } else { Err(Denied("整批數量要在 0 到 10 億之間")) }
}

/// 沒指定類別的作者與主題，依現有權威判斷。只有一種可能才採用；有好幾種就請館員選
async fn decide(tx: &Transaction<'_>, names: &[(i16, String)], allowed: &[i16]) -> Res<Vec<(i16, String)>> {
    let key = |s: &str| heading_key(s.split("--").next().unwrap_or_default());
    let want = names.iter().filter(|n| n.0 == 0).flat_map(|n| allowed.iter().map(|k| (*k, key(&n.1)))).collect();
    let map = authority::resolve(&**tx, want).await?;
    names.iter().map(|(kind, name)| {
        if !(0..=6).contains(kind) || (*kind != 0 && !allowed.contains(kind)) {
            return Err(Denied("作者或主題的類別不正確"));
        }
        let found: Vec<i16> = allowed.iter().copied().filter(|k| *kind == 0 && map.contains_key(&(*k, key(name)))).collect();
        match found[..] {
            [] => Ok((*kind, name.clone())),
            [k] => Ok((k, name.clone())),
            _ => Err(Invalid(format!("「{name}」同時是{}，請在前面選擇類別", found.iter().map(|k| heading_name(*k)).collect::<Vec<_>>().join("和")))),
        }
    }).collect()
}
/// 作者可以是人、團體、會議，或當作團體的國家與城市
pub const AUTHOR_KINDS: [i16; 4] = [1, 2, 3, 5];
pub const SUBJECT_KINDS: [i16; 6] = [4, 1, 2, 3, 5, 6];

pub async fn create(pool: &Pool, by: &By, d: &Draft, parent: Option<i64>, units: i64) -> Res<i64> {
    if d.title.trim().is_empty() {
        return Err(Denied("請填寫題名"));
    }
    if d.year.is_some_and(|y| !(1000..=2100).contains(&y)) {
        return Err(Denied("年份要是 1000 到 2100 之間的西元年"));
    }
    if !d.number.trim().is_empty() && !valid_number(&d.number) {
        return Err(Denied("ISBN 或 ISSN 的檢查碼不正確。若書上就印錯，請先留空，建立後再記到 020 $z"));
    }
    check_units(units)?;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let id: i64 = tx.query_one("SELECT nextval(pg_get_serial_sequence('record', 'id'))", &[]).await?.get(0);
    if let Some(p) = parent {
        check_parent(&tx, id, p).await?;
    }
    let no = format!("local{id}");
    let d = Draft { authors: decide(&tx, &d.authors, &AUTHOR_KINDS).await?, subjects: decide(&tx, &d.subjects, &SUBJECT_KINDS).await?, ..d.clone() };
    insert(&tx, by, id, &no, &d.to_marc(&no), parent, units, "").await?;
    tx.commit().await?;
    Ok(id)
}

/// 收錄從外館抓來的書目。原館的控制號改記到 035，並去掉只對原館有意義的欄位
pub async fn adopt(pool: &Pool, by: &By, from: &str, text: &str) -> Res<i64> {
    let mut m = Marc::from_text(text).map_err(|e| Invalid(e.to_string()))?;
    let theirs = m.control("001").unwrap_or_default().trim().to_string();
    m.fields.retain(|f| !matches!(f.tag.as_str(), "001" | "003" | "005" | "852" | "859") && !f.tag.starts_with('9'));
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let id: i64 = tx.query_one("SELECT nextval(pg_get_serial_sequence('record', 'id'))", &[]).await?.get(0);
    let no = format!("local{id}");
    m.fields.insert(0, crate::marc::Field { tag: "001".into(), ind: String::new(), subs: vec![('\0', no.clone())] });
    if !theirs.is_empty() {
        let at = m.fields.iter().position(|f| f.tag.as_str() > "035").unwrap_or(m.fields.len());
        m.fields.insert(at, crate::marc::Field { tag: "035".into(), ind: "  ".into(), subs: vec![('a', format!("({from}){theirs}"))] });
    }
    insert(&tx, by, id, &no, &m, None, 0, &format!("；取自{from}")).await?;
    tx.commit().await?;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
async fn insert(tx: &Transaction<'_>, by: &By, id: i64, no: &str, m: &Marc, parent: Option<i64>, units: i64, note: &str) -> Res<()> {
    let raw = m.to_bytes().map_err(|e| Invalid(e.to_string()))?;
    let s = Marc::parse(&raw).ok().and_then(|m| m.summary()).ok_or(Denied("題名不能只有標點符號"))?;
    tx.execute(
        "INSERT INTO record (id, kind, year, parent_id, unit_count, source, control_no, lang, title, creator, class_no, marc, edited) VALUES ($1, $2, $3, $4, $5, 'local', $6, $7, $8, $9, $10, $11, true)",
        &[&id, &(s.kind as i16), &s.year, &parent, &units, &no, &s.lang, &s.title, &s.creator, &s.class_no, &raw]).await?;
    enqueue(tx, id).await?;
    auth::log(tx, by, "record_add", &id.to_string(), &format!("{}{note}", s.title)).await?;
    Ok(())
}

#[derive(Default, Clone)]
pub struct Edit {
    pub text: String,
    pub parent: Option<i64>,
    pub units: i64,
    pub stamp: String,
}

/// 新舊內容不同的欄位號，給稽核紀錄用。長度與 005 由系統填寫，不算修改
fn changed_tags(old: &Marc, new: &Marc) -> String {
    let text = |m: &Marc| {
        let mut m = m.clone();
        m.leader = format!("{}{}", &m.leader[5..12], &m.leader[17..]);
        m.fields.retain(|f| f.tag != "005");
        m.to_text()
    };
    let (old, new) = (text(old), text(new));
    let mut n = std::collections::BTreeMap::<&str, i32>::new();
    old.lines().for_each(|l| *n.entry(l).or_default() -= 1);
    new.lines().for_each(|l| *n.entry(l).or_default() += 1);
    let mut tags: Vec<_> = n.iter().filter(|x| *x.1 != 0).map(|x| x.0.get(..3).unwrap_or_default()).collect();
    tags.dedup();
    tags.join("、")
}

async fn keep_version(tx: &Transaction<'_>, by: &By, id: i64, r: &Record) -> Res<()> {
    let raw = r.marc.to_bytes().map_err(|e| Internal(e.to_string()))?;
    tx.execute("INSERT INTO record_version (record_id, parent_id, unit_count, staff_id, marc) VALUES ($1, $2, $3, $4, $5)", &[&id, &r.parent, &r.units, &by.staff, &raw]).await?;
    Ok(())
}

pub async fn save(pool: &Pool, by: &By, id: i64, e: &Edit) -> Res<()> {
    let mut new = Marc::from_text(&e.text).map_err(|e| Invalid(e.to_string()))?;
    check_units(e.units)?;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let old = load(&tx, id, "FOR UPDATE").await?;
    if old.deleted {
        return Err(Denied("這筆書目已刪除，請先還原"));
    }
    if old.stamp != e.stamp {
        return Err(Denied("這筆書目剛才已被更改，為避免蓋掉別人的內容，本次沒有儲存。請先複製你的修改，重新開啟後再套用"));
    }
    match new.control("001") {
        // 控制號是重新匯入時辨識同一筆書目的依據
        Some(n) if n.trim() != old.control_no => return Err(Denied("001（控制號）不能更改")),
        Some(_) => {}
        None => new.fields.insert(0, crate::marc::Field { tag: "001".into(), ind: String::new(), subs: vec![('\0', old.control_no.clone())] }),
    }
    let mut diff = vec![];
    let tags = changed_tags(&old.marc, &new);
    if !tags.is_empty() {
        diff.push(format!("欄位：{tags}"));
    }
    let show = |p: Option<i64>| p.map_or("無".to_string(), |p| p.to_string());
    if old.parent != e.parent {
        if let Some(p) = e.parent {
            check_parent(&tx, id, p).await?;
        }
        diff.push(format!("上層：{} → {}", show(old.parent), show(e.parent)));
    }
    if old.units != e.units {
        diff.push(format!("整批數量：{} → {}", old.units, e.units));
    }
    if diff.is_empty() {
        return Ok(());
    }
    // 005 是最後修改時間，依標準由系統填
    new.fields.retain(|f| f.tag != "005");
    let at = new.fields.iter().position(|f| f.tag.as_str() > "005").unwrap_or(new.fields.len());
    let now = taipei_now().format("%Y%m%d%H%M%S.0").to_string();
    new.fields.insert(at, crate::marc::Field { tag: "005".into(), ind: String::new(), subs: vec![('\0', now)] });

    let raw = new.to_bytes().map_err(|e| Invalid(e.to_string()))?;
    let s = Marc::parse(&raw).map_err(|e| Invalid(e.to_string()))?.summary().ok_or(Denied("245 的題名不能只有標點符號"))?;
    let kind = s.kind as i16;
    if kind != old.kind {
        // 類型決定借閱規則。刻意設成不同類型的館藏（例如書附光碟）不動
        tx.execute("UPDATE item SET kind = $1 WHERE record_id = $2 AND kind = $3", &[&kind, &id, &old.kind]).await?;
        diff.push(format!("類型：{} → {}", kind_name(old.kind), kind_name(kind)));
    }
    keep_version(&tx, by, id, &old).await?;
    tx.execute(
        "UPDATE record SET kind = $2, year = $3, parent_id = $4, unit_count = $5, lang = $6, title = $7, creator = $8, class_no = $9, marc = $10, edited = true, updated_at = clock_timestamp() WHERE id = $1",
        &[&id, &kind, &s.year, &e.parent, &e.units, &s.lang, &s.title, &s.creator, &s.class_no, &raw]).await?;
    enqueue(&tx, id).await?;
    auth::log(&tx, by, "record_edit", &id.to_string(), &format!("{}；{}", s.title, diff.join("；"))).await?;
    Ok(tx.commit().await?)
}

pub async fn set_deleted(pool: &Pool, by: &By, id: i64, deleted: bool) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let r = load(&tx, id, "FOR UPDATE").await?;
    if r.deleted == deleted {
        return Ok(());
    }
    if deleted {
        let q = tx.query_one("SELECT EXISTS (SELECT 1 FROM item WHERE record_id = $1 AND status <> 4), EXISTS (SELECT 1 FROM record WHERE parent_id = $1 AND NOT deleted), EXISTS (SELECT 1 FROM hold WHERE record_id = $1)", &[&id]).await?;
        if q.get(2) {
            return Err(Denied("還有讀者預約，不能刪除"));
        }
        let busy = tx.query_one("SELECT EXISTS (SELECT 1 FROM purchase_line l JOIN purchase p ON p.id = l.purchase_id WHERE l.record_id = $1 AND p.status < 2), EXISTS (SELECT 1 FROM subscription WHERE record_id = $1 AND NOT disabled)", &[&id]).await?;
        if busy.get(0) {
            return Err(Denied("還在訂購中，不能刪除"));
        }
        if busy.get(1) {
            return Err(Denied("還在訂閱中，不能刪除"));
        }
        if q.get(0) {
            return Err(Denied("還有未註銷的館藏，不能刪除書目"));
        }
        if q.get(1) {
            return Err(Denied("還有下層書目，不能刪除"));
        }
    } else if let Some(p) = r.parent {
        check_parent(&tx, id, p).await?;
    }
    tx.execute("UPDATE record SET deleted = $2, edited = true, updated_at = clock_timestamp() WHERE id = $1", &[&id, &deleted]).await?;
    enqueue(&tx, id).await?;
    auth::log(&tx, by, if deleted { "record_delete" } else { "record_restore" }, &id.to_string(), &r.title).await?;
    Ok(tx.commit().await?)
}

#[derive(Default, Clone, Debug)]
pub struct Item {
    pub barcode: String,
    pub branch: i16,
    pub kind: i16,
    pub status: i16,
    pub call_no: String,
    /// 改為遺失或註銷的原因，只寫進稽核
    pub reason: String,
}

fn check_item(i: &Item) -> Res<()> {
    if !(0..5).contains(&i.status) || KINDS.get(i.kind as usize).is_none() {
        return Err(Denied("狀態或類型不正確"));
    }
    if i.call_no.chars().count() > 100 { Err(Denied("索書號太長")) } else { Ok(()) }
}

fn check_barcode(b: &str) -> Res<()> {
    let ok = (1..=40).contains(&b.len()) && b.bytes().all(|c| c.is_ascii_graphic());
    if ok { Ok(()) } else { Err(Invalid(format!("條碼「{b}」不正確：只能用英文、數字與符號，不含空格，最長 40 個字元"))) }
}

pub async fn add_items(pool: &Pool, by: &By, record: i64, i: &Item, barcodes: &[String]) -> Res<usize> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    let n = insert_items(&tx, by, record, i, barcodes).await?;
    tx.commit().await?;
    Ok(n)
}

/// 在呼叫端的交易中新增館藏。只要有一個條碼不能用就整批失敗
pub async fn insert_items(tx: &Transaction<'_>, by: &By, record: i64, i: &Item, barcodes: &[String]) -> Res<usize> {
    check_item(i)?;
    if barcodes.is_empty() || barcodes.len() > 500 {
        return Err(Denied("一次可新增 1 到 500 件，每行一個條碼"));
    }
    barcodes.iter().try_for_each(|b| check_barcode(b))?;
    let mut seen = std::collections::HashSet::new();
    if let Some(b) = barcodes.iter().find(|b| !seen.insert(b.as_str())) {
        return Err(Invalid(format!("條碼「{b}」重複輸入")));
    }
    if load(tx, record, "FOR SHARE").await?.deleted {
        return Err(Denied("這筆書目已刪除，請先還原"));
    }
    let call = Some(i.call_no.trim()).filter(|s| !s.is_empty());
    let done: Vec<String> = tx.query(
        "INSERT INTO item (record_id, branch_id, kind, status, call_no, barcode) SELECT $1, b.id, $3, $4, $5, x FROM unnest($6::text[]) x JOIN branch b ON b.id = $2 ORDER BY x
         ON CONFLICT (barcode) DO NOTHING RETURNING barcode", &[&record, &i.branch, &i.kind, &i.status, &call, &barcodes]).await?.iter().map(|r| r.get(0)).collect();
    if done.is_empty() && tx.query_opt("SELECT 1 FROM branch WHERE id = $1", &[&i.branch]).await?.is_none() {
        return Err(Denied("請選擇館別"));
    }
    if done.len() != barcodes.len() {
        let used: Vec<_> = barcodes.iter().filter(|b| !done.contains(b)).take(10).map(String::as_str).collect();
        return Err(Invalid(format!("這些條碼已經有人使用，本次全部沒有新增：{}", used.join("、"))));
    }
    tx.execute("INSERT INTO audit (staff_id, ip, action, target, detail) SELECT $1, $2, 'item_add', x, $4 FROM unnest($3::text[]) x", &[&by.staff, &by.ip, &barcodes, &format!("書目 {record}")]).await?;
    Ok(done.len())
}

/// 回傳所屬書目與目前內容
pub async fn load_item(c: &impl GenericClient, id: i64, lock: &str) -> Res<(i64, Item)> {
    let r = c.query_opt(&format!("SELECT record_id, barcode, branch_id, kind, status, call_no FROM item WHERE id = $1 {lock}"), &[&id]).await?.ok_or(NotFound("查無此館藏"))?;
    Ok((r.get(0), Item { barcode: r.get(1), branch: r.get(2), kind: r.get(3), status: r.get(4), call_no: r.get::<_, Option<String>>(5).unwrap_or_default(), reason: String::new() }))
}

pub async fn edit_item(pool: &Pool, by: &By, id: i64, i: &Item) -> Res<i64> {
    check_item(i)?;
    check_barcode(&i.barcode)?;
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    // 借書會先鎖住這一列，所以下面查到的借出狀態不會是過期的
    let (record, old) = load_item(&tx, id, "FOR UPDATE").await?;
    let names = |x: i16| STATUS[x as usize].to_string();
    let branch = tx.query_one("SELECT (SELECT name FROM branch WHERE id = $1), (SELECT name FROM branch WHERE id = $2)", &[&old.branch, &i.branch]).await?;
    let to = branch.get::<_, Option<String>>(1).ok_or(Denied("請選擇館別"))?;
    let mut diff: Vec<_> = [
        ("條碼", old.barcode.clone(), i.barcode.clone()),
        ("館別", branch.get(0), to),
        ("類型", kind_name(old.kind).into(), kind_name(i.kind).into()),
        ("狀態", names(old.status), names(i.status)),
        ("索書號", old.call_no.clone(), i.call_no.trim().into()),
    ].into_iter().filter(|(_, a, b): &(_, String, String)| a != b).map(|(k, a, b)| format!("{k}：{a} → {b}")).collect();
    if diff.is_empty() {
        return Ok(record);
    }
    if i.status > 2 && i.status != old.status {
        // 借出中直接改狀態，借閱會一直掛在讀者名下，也不會產生賠償
        if tx.query_opt("SELECT 1 FROM loan WHERE item_id = $1", &[&id]).await?.is_some() {
            return Err(Denied("這件還在借出中，請先還書，或到讀者頁登記遺失"));
        }
        let why = i.reason.trim();
        if why.is_empty() || why.chars().count() > 200 {
            return Err(Denied("請填寫遺失或註銷的原因（200 字以內）"));
        }
        diff.push(format!("原因：{why}"));
    }
    if old.status == 4 && i.status != 4 && load(&tx, record, "FOR SHARE").await?.deleted {
        return Err(Denied("所屬書目已刪除，請先還原書目"));
    }
    if i.status != 0 {
        crate::hold::release_item(&tx, id).await?;
    }
    let call = Some(i.call_no.trim()).filter(|s| !s.is_empty());
    tx.execute("UPDATE item SET barcode = $2, branch_id = $3, kind = $4, status = $5, call_no = $6 WHERE id = $1", &[&id, &i.barcode, &i.branch, &i.kind, &i.status, &call]).await
        .map_err(|e| if e.code() == Some(&SqlState::UNIQUE_VIOLATION) { Denied("這個條碼已經有人使用") } else { CircError::from(e) })?;
    auth::log(&tx, by, "item_edit", &old.barcode, &diff.join("；")).await?;
    tx.commit().await?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{circ::{self, tests::setup}, marc::tests::build};

    #[tokio::test]
    async fn 書目從新增到還原() {
        let p = setup("catalog").await;
        let by = By::default();
        let d = Draft { kind: 1, title: "臺灣通史".into(), authors: vec![(0, "連橫".into())], year: Some(1920), lang: "chi".into(), ..Default::default() };
        for bad in [Draft { title: " / ".into(), ..d.clone() }, Draft { year: Some(20), ..d.clone() }, Draft { number: "123".into(), ..d.clone() }] {
            assert!(matches!(create(&p, &by, &bad, None, 0).await, Err(Denied(_))), "{bad:?}");
        }
        assert!(create(&p, &by, &d, Some(99999), 0).await.is_err(), "上層不存在");
        let id = create(&p, &by, &d, None, 0).await.unwrap();
        let c = p.get().await.unwrap();
        let r = load(&c, id, "").await;
        let r = r.unwrap();
        let mut e = Edit { text: r.marc.to_text(), parent: None, units: 0, stamp: r.stamp.clone() };
        save(&p, &by, id, &e).await.unwrap();
        let n = |t: &'static str| { let c = &c; async move { c.query_one(&format!("SELECT count(*) FROM {t}"), &[]).await.unwrap().get::<_, i64>(0) } };
        assert_eq!(n("record_version").await, 0, "沒改內容就不留版本");

        // 改成手稿：館藏的類型要跟著改，才會套用不外借規則
        let item = Item { barcode: String::new(), branch: 2, kind: 1, status: 0, call_no: "".into(), reason: String::new() };
        assert_eq!(add_items(&p, &by, id, &item, &["N1".into(), "N2".into()]).await.unwrap(), 2);
        e.text = e.text.replace("nam a", "ntm a").replace("臺灣通史", "臺灣通史稿");
        save(&p, &by, id, &e).await.unwrap();
        assert_eq!(circ::checkout(&p, &by, "P1", "N1").await.unwrap_err(), Denied("此類資料不外借"));
        assert!(matches!(save(&p, &by, id, &e).await, Err(Denied(m)) if m.contains("剛才已被更改")), "用舊內容儲存要擋下");
        let r = load(&c, id, "").await.unwrap();
        assert_eq!((r.title.as_str(), r.kind), ("臺灣通史稿", 4));
        assert_eq!(r.marc.control("005").unwrap().len(), 16);
        let d: String = c.query_one("SELECT detail FROM audit WHERE action = 'record_edit'", &[]).await.unwrap().get(0);
        assert_eq!(d, "臺灣通史稿；欄位：245、LDR；類型：圖書 → 手稿");
        let v = c.query_one("SELECT marc FROM record_version WHERE record_id = $1", &[&id]).await.unwrap();
        assert_eq!(Marc::parse(v.get(0)).unwrap().summary().unwrap().title, "臺灣通史", "舊版留存");

        e.stamp = r.stamp.clone();
        e.text = r.marc.to_text().replace(&format!("001 local{id}"), "001 other");
        assert_eq!(save(&p, &by, id, &e).await.unwrap_err(), Denied("001（控制號）不能更改"));
        e.text = r.marc.to_text();
        e.parent = Some(id);
        assert!(save(&p, &by, id, &e).await.is_err(), "上層不能是自己");
        let child = create(&p, &by, &Draft { kind: 8, title: "書影".into(), ..Default::default() }, Some(id), 500).await.unwrap();
        e.parent = Some(child);
        assert_eq!(save(&p, &by, id, &e).await.unwrap_err(), Denied("上層書目不能是自己或自己的下層"));

        assert_eq!(set_deleted(&p, &by, id, true).await.unwrap_err(), Denied("還有未註銷的館藏，不能刪除書目"));
        for b in ["N1", "N2"] {
            let i: i64 = c.query_one("SELECT id FROM item WHERE barcode = $1", &[&b]).await.unwrap().get(0);
            edit_item(&p, &by, i, &Item { barcode: b.into(), status: 4, reason: "破損".into(), ..item.clone() }).await.unwrap();
        }
        assert_eq!(set_deleted(&p, &by, id, true).await.unwrap_err(), Denied("還有下層書目，不能刪除"));
        set_deleted(&p, &by, child, true).await.unwrap();
        set_deleted(&p, &by, id, true).await.unwrap();
        assert!(set_deleted(&p, &by, child, false).await.is_err(), "上層已刪除時不能還原下層");
        assert!(add_items(&p, &by, id, &item, &["N3".into()]).await.is_err());
        set_deleted(&p, &by, id, false).await.unwrap();
        set_deleted(&p, &by, child, false).await.unwrap();
        assert_eq!(n("index_queue").await, 2);
        // 回復舊版：只記真正不同的欄位；內容其實相同時不留版本
        let (r, before) = (load(&c, id, "").await.unwrap(), n("record_version").await);
        save(&p, &by, id, &Edit { text: Marc::parse(v.get(0)).unwrap().to_text(), parent: None, units: 0, stamp: r.stamp }).await.unwrap();
        let d: String = c.query_one("SELECT detail FROM audit WHERE action = 'record_edit' ORDER BY id DESC LIMIT 1", &[]).await.unwrap().get(0);
        assert_eq!(d, "臺灣通史；欄位：245、LDR；類型：手稿 → 圖書");
        let r = load(&c, id, "").await.unwrap();
        save(&p, &by, id, &Edit { text: Marc::parse(v.get(0)).unwrap().to_text(), parent: None, units: 0, stamp: r.stamp }).await.unwrap();
        assert_eq!(n("record_version").await, before + 1);
        // 簡編資料沒有 MARC，也能開啟並編輯
        let r = load(&c, 1, "").await.unwrap();
        save(&p, &by, 1, &Edit { text: r.marc.to_text().replace("紅樓夢", "石頭記"), parent: None, units: 3, stamp: r.stamp }).await.unwrap();
        assert_eq!(load(&c, 1, "").await.unwrap().title, "石頭記");
    }

    #[tokio::test]
    async fn 簡易表單依權威決定類別() {
        let p = setup("decide").await;
        let by = By::default();
        let mk = |kind, name: &str, v: &str| authority::Authority { kind, preferred: name.into(), variants: vec![v.into()], ..Default::default() };
        for a in [mk(1, "魯迅, 1881-1936", "周樹人"), mk(2, "國立臺灣大學", "臺大"), mk(5, "臺灣", "Taiwan"), mk(1, "華盛頓", "x1"), mk(5, "華盛頓", "x2")] {
            authority::save(&p, &by, &a, false).await.unwrap();
        }
        let d = Draft { kind: 1, title: "甲".into(), authors: vec![(0, "台大".into()), (0, "没有權威的人".into())], subjects: vec![(0, "周树人".into()), (0, "Taiwan -- History".into()), (0, "文學".into()), (6, "小說".into())], ..Default::default() };
        let id = create(&p, &by, &d, None, 0).await.unwrap();
        let t = load(&p.get().await.unwrap(), id, "").await.unwrap().marc.to_text();
        for want in ["110 2# $a台大", "700 1# $a没有權威的人", "600 14 $a周树人", "651 #4 $aTaiwan$xHistory", "650 #4 $a文學", "655 #4 $a小說"] {
            assert!(t.contains(want), "{want}\n{t}");
        }
        let two = Draft { subjects: vec![(0, "華盛頓".into())], ..d.clone() };
        assert!(matches!(create(&p, &by, &two, None, 0).await, Err(Invalid(m)) if m.contains("人名和地名")));
        create(&p, &by, &Draft { subjects: vec![(5, "華盛頓".into())], ..d.clone() }, None, 0).await.unwrap();
        assert!(create(&p, &by, &Draft { authors: vec![(4, "主題".into())], ..d }, None, 0).await.is_err(), "主題不能當作者");
    }

    #[tokio::test]
    async fn 館藏條碼與狀態() {
        let p = setup("items").await;
        let (by, i) = (By::default(), Item { barcode: "B1".into(), branch: 1, kind: 1, status: 0, call_no: "857".into(), reason: String::new() });
        for bad in [vec![], vec!["A 1"], vec!["條碼"], vec!["Z1", "Z1"], vec!["Z1", "B1"]] {
            let bad: Vec<String> = bad.into_iter().map(String::from).collect();
            assert!(add_items(&p, &by, 1, &i, &bad).await.is_err(), "{bad:?}");
        }
        assert!(add_items(&p, &by, 1, &Item { branch: 99, ..i.clone() }, &["Z1".into()]).await.is_err());
        let c = p.get().await.unwrap();
        assert_eq!(c.query_one("SELECT count(*) FROM item WHERE barcode LIKE 'Z%'", &[]).await.unwrap().get::<_, i64>(0), 0, "有一個失敗就全部不新增");
        let id: i64 = c.query_one("SELECT id FROM item WHERE barcode = 'B1'", &[]).await.unwrap().get(0);
        assert_eq!(edit_item(&p, &by, id, &Item { barcode: "B2".into(), ..i.clone() }).await.unwrap_err(), Denied("這個條碼已經有人使用"));
        circ::checkout(&p, &by, "P1", "B1").await.unwrap();
        for status in [3, 4] {
            assert_eq!(edit_item(&p, &by, id, &Item { status, reason: "x".into(), ..i.clone() }).await.unwrap_err(), Denied("這件還在借出中，請先還書，或到讀者頁登記遺失"));
        }
        circ::checkin(&p, &by, "B1").await.unwrap();
        edit_item(&p, &by, id, &Item { status: 2, branch: 3, ..i.clone() }).await.unwrap();
        let d = c.query_one("SELECT target, detail FROM audit WHERE action = 'item_edit'", &[]).await.unwrap();
        assert_eq!((d.get(0), d.get(1)), ("B1", "館別：總館 → 西區分館；狀態：可借 → 修復中；索書號： → 857"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 重新匯入不會蓋掉本館的修改() {
        let p = setup("reimport").await;
        let base = std::env::var("DATABASE_URL").unwrap();
        let url = format!("{}/library_test_reimport", base.rsplit_once('/').unwrap().0);
        let file = std::env::temp_dir().join(format!("library-reimport-{}.mrc", std::process::id()));
        let put = |l: &str, t: &str| std::fs::write(&file, ["1", "2"].map(|id| build(l, &[("001", id), ("245", &format!("10$a{t}"))])).concat()).unwrap();
        let go = || crate::import::run(&url, "x", vec![file.clone()], 1);
        put("am a", "原本");
        assert_eq!(go().await.unwrap().written, 2);
        let (c, by) = (p.get().await.unwrap(), By::default());
        let q = c.query("SELECT id FROM record WHERE source = 'x' ORDER BY control_no", &[]).await.unwrap();
        let (a, b): (i64, i64) = (q[0].get(0), q[1].get(0));
        let i = Item { barcode: String::new(), branch: 1, kind: 1, status: 0, call_no: String::new(), reason: String::new() };
        add_items(&p, &by, b, &i, &["K1".into()]).await.unwrap();
        add_items(&p, &by, b, &Item { kind: 6, ..i }, &["K2".into()]).await.unwrap();
        let r = load(&c, a, "").await.unwrap();
        save(&p, &by, a, &Edit { text: r.marc.to_text().replace("原本", "館員改過"), parent: None, units: 0, stamp: r.stamp }).await.unwrap();
        put("tm a", "上游新版");
        let r = go().await.unwrap();
        assert_eq!((r.written, r.rejected.values().sum::<u64>()), (1, 1));
        assert_eq!((load(&c, a, "").await.unwrap().title, load(&c, b, "").await.unwrap().title), ("館員改過".into(), "上游新版".into()));
        let k: Vec<i16> = c.query("SELECT kind FROM item WHERE barcode LIKE 'K%' ORDER BY barcode", &[]).await.unwrap().iter().map(|r| r.get(0)).collect();
        assert_eq!(k, [4, 6], "同類型的館藏跟著改，附件不變");
        let _ = std::fs::remove_file(&file);
    }
}
