//! 合成資料與壓力測試。
use crate::{circ::{self, CircError}, db, index::{Engine, Params}, marc::Kind, text};
use anyhow::{Result, ensure};
use deadpool_postgres::Pool;
use std::{sync::{Arc, atomic::{AtomicUsize, Ordering}}, time::{Duration, Instant}};
use tokio_postgres::{binary_copy::BinaryCopyInWriter, types::Type};

const GROUP: i64 = 2000; // 每 2,000 筆合成書目的第一筆是全宗，其餘是它底下的單件
const PLACES: [&str; 24] = ["臺北", "臺中", "臺南", "高雄", "基隆", "新竹", "嘉義", "花蓮", "臺東", "宜蘭", "屏東", "彰化", "澎湖", "金門", "上海", "北京", "東京", "京都", "Boston", "Chicago", "London", "Paris", "Berlin", "Vienna"];
const TOPICS: [&str; 24] = ["車站", "港口", "廟宇", "市場", "學校", "街景", "鐵路", "橋樑", "慶典", "人物肖像", "製糖工廠", "茶園", "洪水災害", "選舉", "劇場演出", "棒球比賽", "harbor view", "street scene", "family portrait", "city plan", "letters", "railway survey", "concert recording", "field notes"];
const KIND_MIX: [Kind; 8] = [Kind::Photo, Kind::Photo, Kind::Photo, Kind::Manuscript, Kind::Manuscript, Kind::Map, Kind::Audio, Kind::Book];

fn mix(n: i64) -> u64 {
    let x = (n as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^ (x >> 31)
}

/// 14 碼條碼，最後一碼是 Luhn 檢查碼
pub fn barcode(id: i64) -> String {
    let body = format!("{id:013}");
    let sum: u32 = body.bytes().rev().enumerate().map(|(i, b)| {
        let d = (b - b'0') as u32 * if i % 2 == 0 { 2 } else { 1 };
        d / 10 + d % 10
    }).sum();
    format!("{body}{}", (10 - sum % 10) % 10)
}

fn synth_kind(base: i64, id: i64) -> Kind {
    if (id - base) % GROUP == 0 { Kind::Archive } else { KIND_MIX[(mix(id) >> 40) as usize % 8] }
}

/// 灌入合成資料。只允許在還沒有任何館藏的資料庫執行。
pub async fn seed(url: &str, records: i64, items: i64, workers: usize) -> Result<()> {
    let c = db::connect(url).await?;
    ensure!(c.query_opt("SELECT 1 FROM item LIMIT 1", &[]).await?.is_none(), "資料庫已有館藏，拒絕灌入合成資料");
    let real: Vec<(i64, i16)> = c.query("SELECT id, kind FROM record ORDER BY id", &[]).await?.iter().map(|r| (r.get(0), r.get(1))).collect();
    let base = real.last().map_or(0, |r| r.0) + 1;
    let t = Instant::now();
    // 大量載入時先拿掉索引與外鍵，載完再建，比逐列維護快得多
    c.batch_execute("ALTER TABLE loan DROP CONSTRAINT loan_item_id_fkey; ALTER TABLE item DROP CONSTRAINT item_record_fk, DROP CONSTRAINT item_branch_fk, DROP CONSTRAINT item_pkey;
                     DROP INDEX item_barcode, item_record, record_control, record_parent; ALTER TABLE record DROP CONSTRAINT record_parent_id_fkey, DROP CONSTRAINT record_pkey;").await?;

    const CHUNK: i64 = 200_000;
    let next = Arc::new(AtomicUsize::new(0));
    let mut tasks = vec![];
    for _ in 0..workers {
        let (c, next) = (db::connect(url).await?, next.clone());
        tasks.push(tokio::spawn(async move {
            c.batch_execute("SET synchronous_commit = off").await?;
            loop {
                let from = base + next.fetch_add(1, Ordering::Relaxed) as i64 * CHUNK;
                if from >= base + records {
                    return anyhow::Ok(());
                }
                let sink = c.copy_in("COPY record (id, parent_id, kind, year, source, control_no, lang, title, unit_count) FROM STDIN BINARY").await?;
                let w = BinaryCopyInWriter::new(sink, &[Type::INT8, Type::INT8, Type::INT2, Type::INT2, Type::TEXT, Type::TEXT, Type::TEXT, Type::TEXT, Type::INT8]);
                let mut w = std::pin::pin!(w);
                for id in from..(from + CHUNK).min(base + records) {
                    let (h, group) = (mix(id), (id - base) / GROUP);
                    let (kind, parent) = (synth_kind(base, id), base + group * GROUP);
                    let g = mix(group);
                    let place = PLACES[g as usize % 24];
                    let year = 1850 + ((g >> 32) % 150) as i16 + (h % 20) as i16;
                    let top = kind == Kind::Archive;
                    let title = if top { format!("{place}影像與文書全宗 第 {} 號", group + 1) } else { format!("{place}{} {year} 年 第 {} 件", TOPICS[(h >> 16) as usize % 24], id - parent) };
                    let lang = ["chi", "chi", "eng", "jpn"][(g >> 8) as usize % 4];
                    w.as_mut().write(&[&id, &(!top).then_some(parent), &(kind as i16), &year, &"synth", &id.to_string(), &lang, &title, &0i64]).await?;
                }
                w.finish().await?;
            }
        }));
    }
    for t in tasks {
        t.await??;
    }
    println!("合成書目 {records} 筆：{:.0} 秒", t.elapsed().as_secs_f64());

    // 先算好每段的起始編號，各工作者就能互不相干地寫入
    let t = Instant::now();
    let real = Arc::new(real);
    let total = real.len() as i64 + records;
    let at = move |real: &[(i64, i16)], n: i64| -> (i64, i16, i64) {
        let (id, kind) = real.get(n as usize).copied().unwrap_or_else(|| {
            let id = base + n - real.len() as i64;
            (id, synth_kind(base, id) as i16)
        });
        let h = (mix(id) >> 8) as i64;
        let copies = if id >= base { if kind == Kind::Archive as i16 { 0 } else { 1 + h % 7 } } else if kind == Kind::Serial as i16 { 1 + h % 60 } else { 1 + h % 20 };
        (id, kind, copies)
    };
    const STEP: i64 = 50_000;
    let mut starts = vec![];
    let mut sum = 0;
    for from in (0..total).step_by(STEP as usize) {
        if sum >= items {
            break;
        }
        starts.push((from, sum));
        sum += (from..(from + STEP).min(total)).map(|n| at(&real, n).2).sum::<i64>();
    }
    ensure!(sum >= items, "書目不足，最多只能產生 {sum} 件館藏，請增加 --records");
    let (starts, next) = (Arc::new(starts), Arc::new(AtomicUsize::new(0)));
    let mut tasks = vec![];
    for _ in 0..workers {
        let (c, next, starts, real) = (db::connect(url).await?, next.clone(), starts.clone(), real.clone());
        tasks.push(tokio::spawn(async move {
            c.batch_execute("SET synchronous_commit = off").await?;
            while let Some(&(from, first)) = starts.get(next.fetch_add(1, Ordering::Relaxed)) {
                let sink = c.copy_in("COPY item (id, record_id, branch_id, kind, status, barcode) FROM STDIN BINARY").await?;
                let w = BinaryCopyInWriter::new(sink, &[Type::INT8, Type::INT8, Type::INT2, Type::INT2, Type::INT2, Type::TEXT]);
                let mut w = std::pin::pin!(w);
                let mut id = first;
                'chunk: for n in from..(from + STEP).min(total) {
                    let (record, kind, copies) = at(&real, n);
                    for _ in 0..copies {
                        if id >= items {
                            break 'chunk;
                        }
                        id += 1;
                        let h = mix(id);
                        let status = if h % 100 < 97 { 0i16 } else { 1 + (h >> 16) as i16 % 3 };
                        w.as_mut().write(&[&id, &record, &(1 + (h >> 32) as i16 % 5).abs().max(1), &kind, &status.abs(), &barcode(id)]).await?;
                    }
                }
                w.finish().await?;
            }
            anyhow::Ok(())
        }));
    }
    for t in tasks {
        t.await??;
    }
    println!("館藏 {items} 件：{:.0} 秒", t.elapsed().as_secs_f64());

    let t = Instant::now();
    // 主鍵要獨占各自的資料表，兩張表可以同時做；其餘索引再一起建
    let steps: [&[&'static str]; 2] = [
        &["ALTER TABLE item ADD PRIMARY KEY (id)", "ALTER TABLE record ADD PRIMARY KEY (id)"],
        &["CREATE UNIQUE INDEX item_barcode ON item (barcode)", "CREATE INDEX item_record ON item (record_id, id)",
          "CREATE UNIQUE INDEX record_control ON record (source, control_no)", "CREATE INDEX record_parent ON record (parent_id, id) WHERE parent_id IS NOT NULL"],
    ];
    for step in steps {
        let mut tasks = vec![];
        for sql in step {
            let c = db::connect(url).await?;
            tasks.push(tokio::spawn(async move { c.batch_execute(sql).await }));
        }
        for t in tasks {
            t.await??;
        }
    }
    println!("建索引：{:.0} 秒", t.elapsed().as_secs_f64());
    let t = Instant::now();
    c.batch_execute("SET work_mem = '1GB'; ALTER TABLE item ADD CONSTRAINT item_branch_fk FOREIGN KEY (branch_id) REFERENCES branch(id), ADD CONSTRAINT item_record_fk FOREIGN KEY (record_id) REFERENCES record(id);
                     ALTER TABLE record ADD CONSTRAINT record_parent_id_fkey FOREIGN KEY (parent_id) REFERENCES record(id);
                     ALTER TABLE loan ADD CONSTRAINT loan_item_id_fkey FOREIGN KEY (item_id) REFERENCES item(id);
                     SELECT setval(pg_get_serial_sequence('item', 'id'), (SELECT max(id) FROM item)), setval(pg_get_serial_sequence('record', 'id'), (SELECT max(id) FROM record));
                     INSERT INTO patron (type_id, expires, card_no, name) SELECT 1 + g % 2, '2099-12-31', 'S' || g, '合成讀者 ' || g FROM generate_series(1, 200000) g;").await?;
    c.batch_execute("VACUUM (ANALYZE) item").await?;
    c.batch_execute("VACUUM (ANALYZE) record").await?;
    println!("外鍵驗證與統計：{:.0} 秒", t.elapsed().as_secs_f64());
    Ok(())
}

fn report(name: &str, mut v: Vec<Duration>, wall: Duration) {
    if v.is_empty() {
        return println!("{name}：沒有成功的樣本");
    }
    v.sort();
    let p = |q: f64| v[((v.len() - 1) as f64 * q) as usize].as_secs_f64() * 1000.0;
    println!("{name}：{} 次，{:.0} 次/秒，p50 {:.1} ms，p95 {:.1} ms，p99 {:.1} ms，最慢 {:.1} ms", v.len(), v.len() as f64 / wall.as_secs_f64(), p(0.5), p(0.95), p(0.99), p(1.0));
}

/// 隨機挑館藏借出再歸還。每件只用一次，避免一直命中快取而高估效能。
pub async fn circulation(pool: &Pool, clients: usize, secs: u64) -> Result<()> {
    let max: i64 = pool.get().await?.query_one("SELECT max(id) FROM item", &[]).await?.get(0);
    let (seq, end) = (Arc::new(AtomicUsize::new(0)), Instant::now() + Duration::from_secs(secs));
    let salt = chrono::Utc::now().timestamp();
    let t = Instant::now();
    let tasks: Vec<_> = (0..clients).map(|me| {
        let (pool, seq) = (pool.clone(), seq.clone());
        tokio::spawn(async move {
            let (mut out, mut back, mut denied) = (vec![], vec![], 0u64);
            while Instant::now() < end {
                let n = seq.fetch_add(1, Ordering::Relaxed) as i64;
                let code = barcode(1 + (mix(salt + n) % max as u64) as i64);
                let card = format!("S{}", 1 + (me * 1000 + n as usize % 1000) % 200_000);
                let t = Instant::now();
                match circ::checkout(&pool, &Default::default(), &card, &code).await {
                    Ok(_) => out.push(t.elapsed()),
                    Err(CircError::Denied(_)) => { denied += 1; continue }
                    Err(e) => anyhow::bail!("{e:?}"),
                }
                let t = Instant::now();
                circ::checkin(&pool, &Default::default(), &code).await.map_err(|e| anyhow::anyhow!("{e:?}"))?;
                back.push(t.elapsed());
            }
            Ok((out, back, denied))
        })
    }).collect();
    let (mut out, mut back, mut denied) = (vec![], vec![], 0);
    for t in tasks {
        let r = t.await??;
        out.extend(r.0);
        back.extend(r.1);
        denied += r.2;
    }
    let wall = t.elapsed();
    report("借書", out, wall);
    report("還書", back, wall);
    println!("依規則拒絕：{denied} 次（手稿、照片等不外借）");
    Ok(())
}

pub async fn search(pool: &Pool, engine: Arc<Engine>, clients: usize, secs: u64) -> Result<()> {
    let c = pool.get().await?;
    let max: i64 = c.query_one("SELECT max(id) FROM record", &[]).await?.get(0);
    let real: i64 = c.query_one("SELECT coalesce(max(id), 0) FROM record WHERE source <> 'synth' AND id < coalesce((SELECT min(id) FROM record WHERE source = 'synth'), 9e18::bigint)", &[]).await?.get(0);
    // 一半取自真實書目，一半取自合成書目
    let ids: Vec<i64> = (0..4000).map(|n| 1 + (mix(n + 77) % if n % 2 == 0 && real > 0 { real } else { max } as u64) as i64).collect();
    let titles: Vec<String> = c.query("SELECT title FROM record WHERE id = ANY($1)", &[&ids]).await?.iter().map(|r| r.get(0)).collect();
    drop(c);
    let pick = |n: usize| titles.iter().map(|t| text::query_units(t).into_iter().map(|u| u.concat()).filter(|w| w.chars().count() > 1).take(n).collect::<Vec<_>>().join(" ")).filter(|q| !q.is_empty()).map(|q| Params { q, ..Default::default() }).collect::<Vec<_>>();
    let common = ["history", "臺北", "車站", "music", "united states", "letters", "東京 街景", "china"].map(|q| Params { q: q.into(), ..Default::default() });
    // 與完整評分比較：前 20 名重疊多少、總數估計差多少
    let (mut same, mut n, mut off) = (0usize, 0usize, vec![]);
    let narrowed = common.clone().map(|p| Params { kind: Some(8), from: Some(1900), ..p });
    for p in pick(1).iter().take(40).chain(pick(3).iter().take(40)).chain(&common).chain(&narrowed) {
        let (a, b) = (engine.search_uncached(p)?, engine.search_exact(p)?);
        same += a.ids.iter().filter(|i| b.ids.contains(i)).count();
        n += b.ids.len();
        if a.approx { off.push((a.total as f64 / b.total as f64 - 1.0).abs() * 100.0) } else { anyhow::ensure!(a.total == b.total && a.kinds == b.kinds && a.langs == b.langs, "精確統計不一致：{p:?}") }
    }
    println!("與完整評分比較：前 20 名重疊 {:.1}%，{} 次估計的總數平均誤差 {:.2}%、最大 {:.2}%", same as f64 * 100.0 / n.max(1) as f64, off.len(), off.iter().sum::<f64>() / off.len().max(1) as f64, off.iter().fold(0.0f64, |a, b| a.max(*b)));
    // 列出最慢的查詢，知道時間花在哪種情況
    let mut slow = vec![];
    for p in pick(1).iter().rev().take(60).chain(pick(3).iter().rev().take(60)).cloned().chain(common.iter().flat_map(|p| [None, Some(1), Some(8)].map(|k| Params { kind: k, ..p.clone() }))) {
        let t = Instant::now();
        let f = engine.search_uncached(&p)?;
        slow.push((t.elapsed(), p.q, p.kind, f.total));
    }
    slow.sort_by_key(|x| std::cmp::Reverse(x.0));
    for (t, q, k, n) in slow.iter().take(8) {
        println!("較慢：{:.0} ms「{q}」類型 {k:?}，{n} 筆", t.as_secs_f64() * 1000.0);
    }
    // 前三組刻意繞過快取，量的是真正的搜尋成本
    let sets: [(&str, Vec<Params>); 4] = [
        ("書名三詞", pick(3)),
        ("書名單詞", pick(1)),
        ("高頻詞＋類型篩選", common.iter().flat_map(|p| [1, 3, 8].map(|k| Params { kind: Some(k), ..p.clone() })).collect()),
        ("瀏覽全館（含快取）", vec![Params::default()]),
    ];
    for (n, (name, set)) in sets.into_iter().enumerate() {
        let (set, seq, t) = (Arc::new(set), Arc::new(AtomicUsize::new(0)), Instant::now());
        let end = t + Duration::from_secs(secs);
        let hs: Vec<_> = (0..clients).map(|_| {
            let (set, seq, e) = (set.clone(), seq.clone(), engine.clone());
            std::thread::spawn(move || -> Result<Vec<Duration>> {
                let mut v = vec![];
                while Instant::now() < end {
                    let t = Instant::now();
                    let p = &set[seq.fetch_add(1, Ordering::Relaxed) % set.len()];
                    if n < 3 {
                        e.search_uncached(p)?;
                    } else {
                        e.search(p)?;
                    }
                    v.push(t.elapsed());
                }
                Ok(v)
            })
        }).collect();
        let mut v = vec![];
        for h in hs {
            v.extend(h.join().expect("查詢執行緒異常結束")?);
        }
        report(name, v, t.elapsed());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn 條碼檢查碼() {
        // 7992739871 的 Luhn 檢查碼是 3
        assert_eq!(super::barcode(7992739871), "00079927398713");
    }
}
