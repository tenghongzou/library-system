//! 權威控制：維護同一對象的各種寫法，並在顯示與建索引時套用。
use crate::{auth::{self, By}, circ::{CircError::{Denied, Invalid, NotFound}, Res}, marc::{HEADINGS, Heading}, text::heading_key};
use deadpool_postgres::{Pool, Transaction};
use std::{collections::{BTreeMap, HashMap}, sync::Arc};
use tokio_postgres::GenericClient;

#[derive(Debug, Clone, Default)]
pub struct Authority {
    pub id: i64,
    pub kind: i16,
    pub preferred: String,
    /// 其他寫法，不含首選
    pub variants: Vec<String>,
    pub note: String,
    pub stamp: String,
    /// 匯入來源與控制號；館員自建的為空
    pub origin: Option<(String, String)>,
}
pub type Map = HashMap<(i16, String), Arc<Authority>>;

/// 一次查出這批標目各屬於哪筆權威。沒有權威的不會出現在結果裡
pub async fn resolve(c: &impl GenericClient, headings: Vec<(i16, String)>) -> Result<Map, tokio_postgres::Error> {
    let want: std::collections::HashSet<_> = headings.into_iter().collect();
    let (kinds, keys): (Vec<i16>, Vec<String>) = want.into_iter().unzip();
    if kinds.is_empty() {
        return Ok(Map::new());
    }
    let rows = c.query(
        "SELECT n.kind, n.key, m.authority_id, m.preferred, m.text FROM unnest($1::smallint[], $2::text[]) u(kind, key)
         JOIN authority_name n ON n.kind = u.kind AND n.key = u.key JOIN authority_name m ON m.authority_id = n.authority_id ORDER BY m.key", &[&kinds, &keys]).await?;
    let mut m: HashMap<(i16, String), Authority> = HashMap::new();
    for r in rows {
        let a = m.entry((r.get(0), r.get(1))).or_insert_with(|| Authority { id: r.get(2), kind: r.get(0), ..Default::default() });
        if r.get(3) { a.preferred = r.get(4) } else { a.variants.push(r.get(4)) }
    }
    Ok(m.into_iter().map(|(k, a)| (k, Arc::new(a))).collect())
}

pub fn of<'a>(m: &'a Map, h: &Heading) -> Option<&'a Arc<Authority>> {
    m.get(&(h.kind, heading_key(&h.text)))
}

pub async fn load(c: &impl GenericClient, id: i64) -> Res<Authority> {
    let r = c.query_opt("SELECT kind, note, updated_at::text, source, control_no FROM authority WHERE id = $1", &[&id]).await?.ok_or(NotFound("查無此權威紀錄"))?;
    let mut a = Authority { id, kind: r.get(0), note: r.get(1), stamp: r.get(2), origin: r.get::<_, Option<String>>(3).zip(r.get(4)), ..Default::default() };
    for r in c.query("SELECT preferred, text FROM authority_name WHERE authority_id = $1 ORDER BY key", &[&id]).await? {
        if r.get(0) { a.preferred = r.get(1) } else { a.variants.push(r.get(1)) }
    }
    Ok(a)
}

/// 寫法 → (顯示文字, 是否首選)
type Names = BTreeMap<String, (String, bool)>;

fn names(a: &Authority) -> Res<Names> {
    if !HEADINGS.iter().any(|h| h.0 == a.kind) {
        return Err(Denied("請選擇類別"));
    }
    let mut m = Names::new();
    let all = std::iter::once((&a.preferred, true)).chain(a.variants.iter().map(|v| (v, false)));
    for (t, preferred) in all {
        let t = t.trim();
        if t.is_empty() && !preferred {
            continue;
        }
        let k = heading_key(t);
        if k.is_empty() {
            return Err(if preferred { Denied("請填寫首選名稱") } else { Invalid(format!("「{t}」沒有可比對的文字")) });
        }
        if t.chars().count() > 300 {
            return Err(Denied("名稱最長 300 個字"));
        }
        // 只差大小寫、標點或繁簡的視為同一種寫法，保留先出現的
        m.entry(k).or_insert((t.to_string(), preferred));
    }
    if m.len() > 500 { Err(Denied("一筆權威最多 500 種寫法")) } else { Ok(m) }
}

async fn enqueue(tx: &Transaction<'_>, kind: i16, keys: &[&String]) -> Res<()> {
    tx.execute("INSERT INTO authority_queue (kind, key) SELECT $1, k FROM unnest($2::text[]) k ORDER BY k ON CONFLICT (kind, key) DO UPDATE SET token = excluded.token", &[&kind, &keys]).await?;
    Ok(())
}

/// 刪除權威，並記下匯入來源的控制號，重新匯入時才不會復活
async fn retire(tx: &Transaction<'_>, ids: &[i64]) -> Res<()> {
    tx.execute("INSERT INTO authority_skip SELECT source, control_no FROM authority WHERE id = ANY($1) AND control_no IS NOT NULL ON CONFLICT DO NOTHING", &[&ids]).await?;
    tx.execute("DELETE FROM authority WHERE id = ANY($1)", &[&ids]).await?;
    Ok(())
}

/// 新增（id 為 0）或修改。寫法已屬於別筆時，merge 為真就把那幾筆整筆併進來，否則拒絕
pub async fn save(pool: &Pool, by: &By, a: &Authority, merge: bool) -> Res<i64> {
    let mut new = names(a)?;
    if a.note.chars().count() > 2000 {
        return Err(Denied("附註最長 2,000 個字"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    // 權威異動很少，全部排隊執行，檢查與合併就不必擔心同時有人改
    tx.execute("SELECT pg_advisory_xact_lock(727005)", &[]).await?;
    let old = if a.id == 0 { None } else { Some(load(&*tx, a.id).await?) };
    if let Some(o) = &old {
        if o.stamp != a.stamp {
            return Err(Denied("這筆權威剛才已被更改，為避免蓋掉別人的內容，本次沒有儲存。請重新開啟後再修改"));
        }
        if o.kind != a.kind {
            return Err(Denied("類別不能更改，請刪除後重新建立"));
        }
    }
    let keys: Vec<&String> = new.keys().collect();
    let used = tx.query("SELECT DISTINCT authority_id FROM authority_name WHERE kind = $1 AND key = ANY($2) AND authority_id <> $3 ORDER BY 1", &[&a.kind, &keys, &a.id]).await?;
    let mut merged = vec![];
    for r in &used {
        merged.push(load(&*tx, r.get(0)).await?);
    }
    if !merged.is_empty() && !merge {
        let who: Vec<_> = merged.iter().take(5).map(|m| format!("「{}」", m.preferred)).collect();
        return Err(Invalid(format!("有些寫法已屬於{}。如果是同一對象，請勾選合併；如果只是同名，請加上生卒年等資訊區分", who.join("、"))));
    }
    for m in &merged {
        for (k, (t, _)) in names(m)? {
            new.entry(k).or_insert((t, false));
        }
    }
    let before = old.as_ref().map(names).transpose()?.unwrap_or_default();
    let note = a.note.trim();
    // 改首選名稱時，舊名留作其他寫法，否則仍用舊名的書目會脫離這筆權威。真的不要，可以再編輯一次移除
    if let Some((k, (t, _))) = before.iter().find(|x| x.1.1) {
        new.entry(k.clone()).or_insert((t.clone(), false));
    }
    if before == new && old.as_ref().is_some_and(|o| o.note == note) {
        return Ok(a.id);
    }
    let gone: Vec<i64> = merged.iter().map(|m| m.id).collect();
    retire(&tx, &gone).await?;
    let id: i64 = match old {
        None => tx.query_one("INSERT INTO authority (kind, note) VALUES ($1, $2) RETURNING id", &[&a.kind, &note]).await?.get(0),
        Some(_) => {
            tx.execute("DELETE FROM authority_name WHERE authority_id = $1", &[&a.id]).await?;
            tx.execute("UPDATE authority SET note = $2, edited = true, updated_at = clock_timestamp() WHERE id = $1", &[&a.id, &note]).await?;
            a.id
        }
    };
    let (ks, (ts, ps)): (Vec<&String>, (Vec<&String>, Vec<bool>)) = new.iter().map(|(k, (t, p))| (k, (t, *p))).unzip();
    tx.execute("INSERT INTO authority_name (kind, key, authority_id, preferred, text) SELECT $1, k, $2, p, t FROM unnest($3::text[], $4::text[], $5::bool[]) u(k, t, p)", &[&a.kind, &id, &ks, &ts, &ps]).await?;
    if before != new {
        // 新舊寫法都要處理：移除的寫法，書目也要改回原樣
        let touched: Vec<&String> = before.keys().chain(new.keys()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        enqueue(&tx, a.kind, &touched).await?;
    }
    let list = |x: &Names, y: &Names| x.iter().filter(|(k, v)| y.get(*k).is_none_or(|w| w.0 != v.0)).map(|(_, v)| v.0.as_str()).collect::<Vec<_>>().join("、");
    let first = |x: &Names| x.values().find(|v| v.1).map(|v| v.0.clone()).unwrap_or_default();
    let mut detail = vec![first(&new)];
    if !before.is_empty() && first(&before) != first(&new) {
        detail.push(format!("首選：{} → {}", first(&before), first(&new)));
    }
    for (what, s) in [("加入", list(&new, &before)), ("移除", list(&before, &new))] {
        if !s.is_empty() && !(before.is_empty() && new.len() == 1) {
            detail.push(format!("{what}：{s}"));
        }
    }
    for m in &merged {
        detail.push(format!("併入 a{}「{}」", m.id, m.preferred));
    }
    auth::log(&tx, by, if a.id == 0 { "auth_add" } else { "auth_edit" }, &format!("a{id}"), &detail.join("；")).await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn delete(pool: &Pool, by: &By, id: i64) -> Res<()> {
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    tx.execute("SELECT pg_advisory_xact_lock(727005)", &[]).await?;
    let a = load(&*tx, id).await?;
    let n = names(&a)?;
    enqueue(&tx, a.kind, &n.keys().collect::<Vec<_>>()).await?;
    retire(&tx, &[id]).await?;
    // 權威刪除後無法還原，把所有寫法記下來，需要時可以重建
    auth::log(&tx, by, "auth_delete", &format!("a{id}"), &format!("{}；其他寫法：{}", a.preferred, a.variants.join("、"))).await?;
    Ok(tx.commit().await?)
}
