//! MARC 21（ISO 2709）解析與摘要欄位擷取。
use anyhow::{Result, bail, ensure};

pub const END_OF_RECORD: u8 = 0x1D;
const END_OF_FIELD: u8 = 0x1E;
const SUBFIELD: u8 = 0x1F;

/// 資料類型。編號存進資料庫，只能新增，不能改動。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i16)]
pub enum Kind {
    Other = 0,
    Book = 1,
    Serial = 2,
    Map = 3,
    Manuscript = 4,
    Score = 5,
    Audio = 6,
    Video = 7,
    Photo = 8,
    Electronic = 9,
    Archive = 10,
}

pub const KINDS: [(Kind, &str); 11] = [
    (Kind::Other, "其他"),
    (Kind::Book, "圖書"),
    (Kind::Serial, "期刊"),
    (Kind::Map, "地圖"),
    (Kind::Manuscript, "手稿"),
    (Kind::Score, "樂譜"),
    (Kind::Audio, "錄音"),
    (Kind::Video, "影片"),
    (Kind::Photo, "照片與圖像"),
    (Kind::Electronic, "電子資源"),
    (Kind::Archive, "檔案全宗"),
];

pub fn kind_name(k: i16) -> &'static str {
    KINDS.get(k as usize).map_or("其他", |x| x.1)
}

#[derive(Debug, Clone)]
pub struct Field {
    pub tag: String,
    pub ind: String,
    /// 控制欄位（00X）只有一個代碼為空字元的分欄
    pub subs: Vec<(char, String)>,
}

impl Field {
    pub fn get(&self, code: char) -> Option<&str> {
        self.subs.iter().find(|s| s.0 == code).map(|s| s.1.as_str())
    }
    fn join(&self, codes: &str) -> String {
        self.subs.iter().filter(|s| codes.contains(s.0)).map(|s| s.1.trim()).collect::<Vec<_>>().join(" ")
    }
}

#[derive(Debug, Clone)]
pub struct Marc {
    pub leader: String,
    pub fields: Vec<Field>,
}

fn num(b: &[u8]) -> Result<usize> {
    ensure!(!b.is_empty() && b.iter().all(u8::is_ascii_digit), "目次數字格式錯誤");
    Ok(b.iter().fold(0, |n, d| n * 10 + (d - b'0') as usize))
}

impl Marc {
    /// `raw` 是一筆完整紀錄，結尾的 0x1D 可有可無。
    pub fn parse(raw: &[u8]) -> Result<Marc> {
        ensure!(raw.len() > 25, "紀錄太短");
        ensure!(raw[..24].is_ascii(), "標頭不是 ASCII");
        // MARC-8 的非 ASCII 字元不能當 UTF-8 讀，寧可拒收也不要存進亂碼
        if raw[9] != b'a' && raw.iter().any(|b| *b >= 0x80 || *b == 0x1B) {
            bail!("MARC-8 編碼，尚未支援，請先轉成 UTF-8");
        }
        let base = num(&raw[12..17])?;
        ensure!(base > 24 && base <= raw.len() && raw[base - 1] == END_OF_FIELD, "資料起始位置錯誤");
        let dir = &raw[24..base - 1];
        ensure!(dir.len() % 12 == 0, "目次長度錯誤");
        let mut fields = Vec::with_capacity(dir.len() / 12);
        for e in dir.chunks_exact(12) {
            let tag = std::str::from_utf8(&e[..3])?.to_string();
            let (len, start) = (num(&e[3..7])?, base + num(&e[7..12])?);
            let Some(body) = raw.get(start..start + len) else { bail!("欄位 {tag} 超出紀錄範圍") };
            let body = body.strip_suffix(&[END_OF_FIELD]).unwrap_or(body);
            // PostgreSQL 的 text 不接受 NUL
            let text = |b: &[u8]| -> Result<String> { Ok(std::str::from_utf8(b)?.replace('\0', "")) };
            if tag.starts_with("00") {
                fields.push(Field { tag, ind: String::new(), subs: vec![('\0', text(body)?)] });
                continue;
            }
            let mut parts = body.split(|b| *b == SUBFIELD);
            let ind = text(parts.next().unwrap_or_default())?;
            let mut subs = vec![];
            for p in parts {
                let s = text(p)?;
                let mut cs = s.chars();
                if let Some(c) = cs.next() {
                    subs.push((c, cs.as_str().to_string()));
                }
            }
            fields.push(Field { tag, ind, subs });
        }
        Ok(Marc { leader: String::from_utf8(raw[..24].to_vec())?, fields })
    }

    pub fn all<'a>(&'a self, tags: &'a [&str]) -> impl Iterator<Item = &'a Field> {
        self.fields.iter().filter(move |f| tags.contains(&f.tag.as_str()))
    }
    fn control(&self, tag: &str) -> Option<&str> {
        self.fields.iter().find(|f| f.tag == tag).and_then(|f| f.subs.first()).map(|s| s.1.as_str())
    }
    /// 該欄位的原文（非羅馬字）寫法，放在以 $6 連結的 880 欄位
    fn linked<'a>(&'a self, tags: &'a [&str]) -> impl Iterator<Item = &'a Field> {
        self.fields.iter().filter(move |f| f.tag == "880" && f.get('6').and_then(|l| l.get(..3)).is_some_and(|t| tags.contains(&t)))
    }

    pub fn kind(&self) -> Kind {
        let l = self.leader.as_bytes();
        match (l[6], l[7]) {
            (_, b'c' | b'd') | (b'p', _) => Kind::Archive,
            (b'a', b'b' | b'i' | b's') => Kind::Serial,
            (b'a', _) => Kind::Book,
            (b't', _) => Kind::Manuscript,
            (b'c' | b'd', _) => Kind::Score,
            (b'e' | b'f', _) => Kind::Map,
            (b'g', _) => Kind::Video,
            (b'i' | b'j', _) => Kind::Audio,
            (b'k', _) => Kind::Photo,
            (b'm', _) => Kind::Electronic,
            _ => Kind::Other,
        }
    }

    pub fn summary(&self) -> Option<Summary> {
        const TITLE: &[&str] = &["245"];
        const NAMES: &[&str] = &["100", "110", "111", "700", "710", "711"];
        const SUBJECTS: &[&str] = &["600", "610", "611", "630", "650", "651", "653", "655"];
        let titles: Vec<String> = self.linked(TITLE).chain(self.all(TITLE)).map(|f| trim(&f.join("abnp"))).filter(|t| !t.is_empty()).collect();
        let names: Vec<String> = self.linked(NAMES).chain(self.all(NAMES)).map(|f| trim(&f.join("abcq"))).filter(|t| !t.is_empty()).collect();
        let f008 = self.control("008").unwrap_or_default();
        let year = f008.get(7..11).and_then(plausible_year).or_else(|| {
            self.all(&["264", "260"]).filter_map(|f| f.get('c')).find_map(|c| {
                c.split(|x: char| !x.is_ascii_digit()).find_map(plausible_year)
            })
        });
        let lang = f008.get(35..38).filter(|l| l.bytes().all(|b| b.is_ascii_lowercase())).map(str::to_string);
        let mut ids = vec![];
        for f in self.all(&["010", "020", "022", "024"]) {
            // 「0-19-852663-6 (pbk.)」只取號碼本身
            ids.extend(f.get('a').and_then(|a| a.split_whitespace().next()).map(normalize_id));
        }
        let class_no = self.all(&["084", "050", "082", "090"]).next().map(|f| f.join("ab")).filter(|c| !c.is_empty());
        Some(Summary {
            control_no: self.control("001")?.trim().to_string(),
            kind: self.kind(),
            title: titles.first()?.clone(),
            creator: names.first().cloned(),
            year,
            lang,
            class_no,
            extra: Extra {
                titles: titles.into_iter().skip(1).chain(self.all(&["130", "240", "246", "490", "740", "830"]).map(|f| f.join("abnp"))).collect(),
                names,
                subjects: self.linked(SUBJECTS).chain(self.all(SUBJECTS)).map(|f| f.join("abcdvxyz")).collect(),
                notes: self.all(&["500", "505", "520", "545"]).map(|f| f.join("a")).chain(self.all(&["260", "264"]).map(|f| f.join("ab"))).collect(),
                ids,
            },
        })
    }
}

fn plausible_year(s: &str) -> Option<i16> {
    if s.len() != 4 {
        return None;
    }
    s.parse().ok().filter(|y| (1000..=2100).contains(y))
}

pub fn normalize_id(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect()
}

/// 去掉 ISBD 著錄標點（「書名 /」「作者,」）
fn trim(s: &str) -> String {
    s.trim().trim_end_matches([' ', '/', ':', ';', ',', '=']).to_string()
}

pub struct Summary {
    pub control_no: String,
    pub kind: Kind,
    pub title: String,
    pub creator: Option<String>,
    pub year: Option<i16>,
    pub lang: Option<String>,
    pub class_no: Option<String>,
    pub extra: Extra,
}

/// 只進搜尋索引、不進資料庫欄位的內容
#[derive(Default)]
pub struct Extra {
    pub titles: Vec<String>,
    pub names: Vec<String>,
    pub subjects: Vec<String>,
    pub notes: Vec<String>,
    pub ids: Vec<String>,
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn build(leader6_9: &str, fields: &[(&str, &str)]) -> Vec<u8> {
        let (mut dir, mut data) = (String::new(), Vec::new());
        for (tag, body) in fields {
            let mut b = body.replace('$', "\u{1f}").into_bytes();
            b.push(END_OF_FIELD);
            dir += &format!("{tag}{:04}{:05}", b.len(), data.len());
            data.extend(b);
        }
        let base = 24 + dir.len() + 1;
        let mut out = format!("{:05}n{leader6_9}22{base:05} a 4500{dir}\u{1e}", base + data.len() + 1).into_bytes();
        out.extend(data);
        out.push(END_OF_RECORD);
        out
    }

    #[test]
    fn 解析圖書並優先採用原文書名() {
        let raw = build("am a", &[
            ("001", "  123 "),
            ("008", "850101s1984    ch            000 0 chi  "),
            ("020", "  $a978-957-08-0001-2 (平裝)"),
            ("100", "1 $6880-01$aCao, Xueqin,"),
            ("245", "10$6880-02$aHong lou meng /$cCao Xueqin."),
            ("650", " 0$aChinese fiction$xHistory"),
            ("880", "1 $6100-01/$1$a曹雪芹,"),
            ("880", "10$6245-02/$1$a紅樓夢 /$c曹雪芹."),
        ]);
        let s = Marc::parse(&raw).unwrap().summary().unwrap();
        assert_eq!((s.control_no.as_str(), s.kind, s.title.as_str()), ("123", Kind::Book, "紅樓夢"));
        assert_eq!((s.creator.as_deref(), s.year, s.lang.as_deref()), (Some("曹雪芹"), Some(1984), Some("chi")));
        assert_eq!(s.extra.titles, ["Hong lou meng"]);
        assert_eq!(s.extra.ids, ["9789570800012"]);
        assert_eq!(s.extra.subjects, ["Chinese fiction History"]);
    }

    #[test]
    fn 依標頭判斷資料類型() {
        for (l, k) in [("as a", Kind::Serial), ("em a", Kind::Map), ("tm a", Kind::Manuscript), ("km a", Kind::Photo), ("jm a", Kind::Audio), ("gm a", Kind::Video), ("pc a", Kind::Archive), ("cm a", Kind::Score)] {
            assert_eq!(Marc::parse(&build(l, &[("001", "1")])).unwrap().kind(), k, "{l}");
        }
    }

    #[test]
    fn 拒收損壞與無法解碼的紀錄() {
        let good = build("am a", &[("001", "1"), ("245", "10$a書名")]);
        // 任意截斷或改壞一個位元組都只能回傳錯誤，不能 panic
        for n in 0..good.len() {
            let _ = Marc::parse(&good[..n]);
            for x in [0u8, b'9', 0x1E, 0x1F, 0xFF] {
                let mut bad = good.clone();
                bad[n] = x;
                if let Ok(m) = Marc::parse(&bad) {
                    m.summary();
                }
            }
        }
        let marc8 = build("am  ", &[("001", "1"), ("245", "10$aé")]);
        assert!(Marc::parse(&marc8).unwrap_err().to_string().contains("MARC-8"));
    }
}
