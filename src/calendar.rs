//! 休館日曆。到期日與取書期限落在休館日時順延，罰款只算開館日。
use crate::{auth::{self, By}, circ::{CircError::{Denied, Invalid}, Res}, staff::{User, branches, notice, page}, catalog_page::user_error, web::{App, Fail, S}};
use axum::{Extension, Form, extract::State, http::StatusCode, response::{IntoResponse, Redirect, Response}};
use chrono::{Days, NaiveDate};
use deadpool_postgres::{Pool, Transaction};
use maud::{Markup, html};

const WEEK: [&str; 7] = ["日", "一", "二", "三", "四", "五", "六"];

/// 每行「日期 說明」或「起日~迄日 說明」，日期可用 - 或 /
fn parse(text: &str) -> Res<Vec<(NaiveDate, String)>> {
    let mut v = vec![];
    for (n, line) in text.lines().enumerate().filter(|l| !l.1.trim().is_empty()) {
        let bad = || Invalid(format!("第 {} 行看不懂，請寫成「2027-01-01 元旦」或「2027-02-05~2027-02-11 春節」", n + 1));
        let (when, note) = line.trim().split_once(|c: char| c.is_whitespace()).unwrap_or((line.trim(), ""));
        let day = |s: &str| NaiveDate::parse_from_str(&s.replace('/', "-"), "%Y-%m-%d").map_err(|_| bad());
        let (from, to) = match when.split_once(['~', '～']) { Some((a, b)) => (day(a)?, day(b)?), None => (day(when)?, day(when)?) };
        if to < from || (to - from).num_days() > 366 {
            return Err(bad());
        }
        v.extend(from.iter_days().take_while(|d| *d <= to).map(|d| (d, note.trim().chars().take(100).collect())));
    }
    if v.is_empty() || v.len() > 2000 { Err(Denied("請填 1 到 2,000 個日期")) } else { Ok(v) }
}

/// 颱風等臨時休館：把原本在休館日到期的借閱與預約順延到下一個開館日
async fn shift(tx: &Transaction<'_>) -> Res<u64> {
    let end = |b: &str, at: &str| format!("(next_open({b}, ({at} AT TIME ZONE 'Asia/Taipei')::date) + 1)::timestamp AT TIME ZONE 'Asia/Taipei' - interval '1 second'");
    let today = "date_trunc('day', now() AT TIME ZONE 'Asia/Taipei') AT TIME ZONE 'Asia/Taipei'";
    let n = tx.execute(&format!("UPDATE loan l SET due_at = {}, noticed = 0 FROM item i WHERE i.id = l.item_id AND l.due_at >= {today} AND is_closed(i.branch_id, (l.due_at AT TIME ZONE 'Asia/Taipei')::date)", end("i.branch_id", "l.due_at")), &[]).await?;
    tx.execute(&format!("UPDATE hold h SET ready_until = {} WHERE status = 2 AND ready_until >= {today} AND is_closed(branch_id, (ready_until AT TIME ZONE 'Asia/Taipei')::date)", end("h.branch_id", "h.ready_until")), &[]).await?;
    Ok(n)
}

pub async fn add_days(pool: &Pool, by: &By, branch: Option<i16>, text: &str) -> Res<u64> {
    let v = parse(text)?;
    let (days, notes): (Vec<NaiveDate>, Vec<String>) = v.into_iter().unzip();
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    tx.execute("INSERT INTO closed_day (branch_id, day, note) SELECT $1, d, max(n) FROM unnest($2::date[], $3::text[]) u(d, n) GROUP BY d ON CONFLICT (day, branch_id) DO UPDATE SET note = excluded.note", &[&branch, &days, &notes]).await?;
    let moved = shift(&tx).await?;
    auth::log(&tx, by, "calendar", "休館日", &format!("新增 {} 天（{} 起），順延 {moved} 件到期日", days.len(), days.iter().min().unwrap())).await?;
    tx.commit().await?;
    Ok(moved)
}

pub async fn set_week(pool: &Pool, by: &By, closed: &[(i16, i16)]) -> Res<u64> {
    let (b, d): (Vec<i16>, Vec<i16>) = closed.iter().copied().filter(|x| (0..7).contains(&x.1)).unzip();
    if (0..=i16::MAX).take_while(|x| *x < 1000).any(|x| b.iter().filter(|y| **y == x).count() > 6) {
        return Err(Denied("不能整週都休館"));
    }
    let mut c = pool.get().await?;
    let tx = c.transaction().await?;
    tx.execute("DELETE FROM closed_weekday", &[]).await?;
    tx.execute("INSERT INTO closed_weekday SELECT DISTINCT b.id, d FROM unnest($1::smallint[], $2::smallint[]) u(b, d) JOIN branch b ON b.id = u.b", &[&b, &d]).await?;
    let moved = shift(&tx).await?;
    auth::log(&tx, by, "calendar", "每週休館", &format!("順延 {moved} 件到期日")).await?;
    tx.commit().await?;
    Ok(moved)
}

async fn show(a: &App, me: &auth::Me, msg: Option<Result<&str, &str>>, typed: &str) -> Result<Markup, Fail> {
    let c = a.pool.get().await?;
    let week: Vec<(i16, i16)> = c.query("SELECT branch_id, dow FROM closed_weekday", &[]).await?.iter().map(|r| (r.get(0), r.get(1))).collect();
    let today = crate::marc::taipei_now().date_naive();
    let days = c.query("SELECT d.id, d.day, extract(dow FROM d.day)::int, coalesce(b.name, '全部館'), d.note FROM closed_day d LEFT JOIN branch b ON b.id = d.branch_id WHERE d.day >= $1 ORDER BY d.day, d.branch_id LIMIT 400", &[&(today - Days::new(30))]).await?;
    drop(c);
    let bs = branches(a).await?;
    Ok(page(me, "休館日曆", html! {
        h1 { "休館日曆" }
        p { "到期日和取書期限遇到休館日會順延到下一個開館日，罰款只算開館日。以館藏所屬的館為準。" }
        (notice(msg))
        h2 { "每週固定休館" }
        form method="post" action="/calendar" {
            input type="hidden" name="what" value="week";
            div.scroll { table.week { thead { tr { th { "館別" } @for d in WEEK { th { "星期" (d) } } } } tbody { @for (id, name) in &bs { tr { th scope="row" { (name) } @for (d, w) in WEEK.iter().enumerate() { td { input type="checkbox" name="closed" value=(format!("{id}-{d}")) checked[week.contains(&(*id, d as i16))] aria-label=(format!("{name} 星期{w}休館")); } } } } } } }
            button { "儲存" }
        }
        h2 { "加入休館日" }
        form.narrow method="post" action="/calendar" {
            input type="hidden" name="what" value="days";
            label for="branch" { "適用" } select #branch name="branch" { option value="" { "全部館" } @for (id, n) in &bs { option value=(id) { (n) } } }
            label for="days" { "日期（一行一個，可以貼上整年度）" } p.meta #dayshint { "單日寫「2027-01-01 元旦」，連續多天寫「2027-02-05~2027-02-11 春節」。" } textarea #days name="days" rows="5" required aria-describedby="dayshint" { "\n" (typed) }
            p.meta { "已借出、原本在這幾天到期的資料會一併順延。事後移除休館日不會改回來。" }
            button { "加入" }
        }
        h2 { "休館日清單" }
        @if days.is_empty() { p { "還沒有設定。" } } @else { div.scroll { table { thead { tr { th { "日期" } th { "適用" } th { "說明" } th { "操作" } } } tbody { @for r in &days { tr {
            td.time { (r.get::<_, NaiveDate>(1)) "（" (WEEK[r.get::<_, i32>(2) as usize]) "）" } td { (r.get::<_, String>(3)) } td { (r.get::<_, String>(4)) }
            td { details { summary aria-label=(format!("移除 {}", r.get::<_, NaiveDate>(1))) { "移除" } form method="post" action="/calendar" { p { "已經順延的到期日不會改回來。" } input type="hidden" name="what" value="remove"; input type="hidden" name="id" value=(r.get::<_, i32>(0)); button.danger { "移除 " (r.get::<_, NaiveDate>(1)) } } } }
        } } } } } }
    }))
}
pub async fn view(State(a): S, Extension(me): User) -> Result<Markup, Fail> {
    show(&a, &me, None, "").await
}
pub async fn edit(State(a): S, Extension(me): User, Form(raw): Form<Vec<(String, String)>>) -> Result<Response, Fail> {
    let get = |k: &str| raw.iter().find(|x| x.0 == k).map_or("", |x| x.1.as_str());
    let r = match get("what") {
        "week" => {
            let v: Vec<(i16, i16)> = raw.iter().filter(|x| x.0 == "closed").filter_map(|x| { let (b, d) = x.1.split_once('-')?; Some((b.parse().ok()?, d.parse().ok()?)) }).collect();
            set_week(&a.pool, &me.by, &v).await
        }
        "days" => add_days(&a.pool, &me.by, get("branch").parse().ok(), get("days")).await,
        "remove" => {
            let mut c = a.pool.get().await?;
            let tx = c.transaction().await?;
            if let Some(r) = tx.query_opt("DELETE FROM closed_day WHERE id = $1 RETURNING day", &[&get("id").parse::<i32>().unwrap_or(0)]).await? {
                auth::log(&tx, &me.by, "calendar", "休館日", &format!("移除 {}", r.get::<_, NaiveDate>(0))).await?;
            }
            tx.commit().await?;
            return Ok(Redirect::to("/calendar").into_response());
        }
        _ => Err(Denied("沒有這項操作")),
    };
    match r {
        Ok(n) => Ok(show(&a, &me, Some(Ok(&format!("已儲存，順延了 {n} 件到期日。"))), "").await?.into_response()),
        Err(e) => Ok((StatusCode::UNPROCESSABLE_ENTITY, show(&a, &me, Some(Err(&user_error(e)?)), get("days")).await?).into_response()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::circ::{checkin, checkout, tests::setup};

    #[test]
    fn 解析日期清單() {
        let v = parse("2027-01-01 元旦\n\n 2027/02/05~2027/02/07 春節 連假\n2027-03-01").unwrap();
        assert_eq!((v.len(), v[0].1.as_str(), v[3].0.to_string().as_str(), v[3].1.as_str(), v[4].1.as_str()), (5, "元旦", "2027-02-07", "春節 連假", ""));
        for bad in ["", "元旦", "2027-13-01", "2027-02-07~2027-02-05", "2027-01-01~2030-01-01"] { assert!(parse(bad).is_err(), "{bad}"); }
    }

    #[tokio::test]
    async fn 到期順延與罰款扣除休館日() {
        let p = setup("calendar").await;
        let (c, by, today) = (p.get().await.unwrap(), By { branch: Some(1), ..Default::default() }, crate::marc::taipei_now().date_naive());
        let d = |n: u64| today + Days::new(n);
        let due = async || c.query_one("SELECT (due_at AT TIME ZONE 'Asia/Taipei')::text FROM loan", &[]).await.unwrap().get::<_, String>(0);
        // B1 在總館，借期 28 天；第 28、29 天休館
        add_days(&p, &by, None, &format!("{} 甲\n{} 乙", d(28), d(29))).await.unwrap();
        checkout(&p, &by, "P1", "B1").await.unwrap();
        assert_eq!(due().await, format!("{} 23:59:59", d(30)));
        // 臨時休館：已借出的也順延；別館休館不影響
        assert_eq!(add_days(&p, &by, Some(2), &d(30).to_string()).await.unwrap(), 0);
        assert_eq!(add_days(&p, &by, Some(1), &format!("{} 颱風", d(30))).await.unwrap(), 1);
        assert_eq!(due().await, format!("{} 23:59:59", d(31)));
        // 逾期 5 天，其中 2 天休館，只罰 3 天
        c.execute("UPDATE loan SET due_at = now() - interval '5 days'", &[]).await.unwrap();
        c.batch_execute("INSERT INTO closed_day (day) SELECT (now() AT TIME ZONE 'Asia/Taipei')::date - n FROM generate_series(1, 2) n").await.unwrap();
        assert_eq!(checkin(&p, &by, "B1").await.unwrap().fine, 15);
        assert!(set_week(&p, &by, &(0..7).map(|d| (1, d)).collect::<Vec<_>>()).await.is_err());
        set_week(&p, &by, &[(1, 0), (1, 1)]).await.unwrap();
        let r = c.query_one("SELECT next_open(1::smallint, '2026-12-27'), next_open(2::smallint, '2026-12-20'), open_days(1::smallint, '2030-01-01', '2030-01-15')", &[]).await.unwrap();
        assert_ne!(r.get::<_, NaiveDate>(0).to_string(), "2026-12-27", "星期日休館");
        assert_eq!((r.get::<_, NaiveDate>(1).to_string().as_str(), r.get::<_, i32>(2)), ("2026-12-20", 10), "兩週扣掉四個休館日");
    }
}
