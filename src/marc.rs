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

/// 權威紀錄的類別。編號存進資料庫，只能新增，不能改動。
pub const HEADINGS: [(i16, &str); 6] = [(1, "人名"), (2, "團體"), (3, "會議"), (4, "主題"), (5, "地名"), (6, "體裁")];

/// 標目欄位的類別與比對用的完整文字。書目（1XX、6XX、7XX）與權威（1XX、4XX）的後兩碼意義相同
pub fn heading_of(tag: &str, f: &Field) -> Option<(i16, String)> {
    if !matches!(tag.as_bytes().first(), Some(b'1' | b'4' | b'6' | b'7')) {
        return None;
    }
    let (kind, codes) = match tag.get(1..3)? {
        "00" => (1, "abcdq"),
        "10" => (2, "abcdn"),
        "11" => (3, "acden"),
        "50" => (4, "ab"),
        "51" => (5, "a"),
        "55" => (6, "a"),
        _ => return None,
    };
    Some((kind, trim(&f.join(codes)))).filter(|h| !h.1.is_empty())
}

pub fn heading_name(k: i16) -> &'static str {
    HEADINGS.iter().find(|h| h.0 == k).map_or("", |h| h.1)
}

/// 書目中的一個標目（作者、主題等），可對應到權威紀錄
#[derive(Debug, Clone, PartialEq)]
pub struct Heading {
    pub kind: i16,
    /// 出現在主題欄位，也就是「關於」而不是「作者」
    pub subject: bool,
    pub text: String,
    /// 主題的複分（例如「歷史」），不參與比對
    pub rest: String,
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
    /// 輸出 ISO 2709，一律 UTF-8。標頭中的長度與位置由程式計算
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        ensure!(self.leader.len() == 24 && self.leader.is_ascii(), "標頭必須是 24 個英數字元");
        let clean = |s: &str| s.chars().filter(|c| !c.is_control()).collect::<String>();
        let (mut dir, mut data) = (String::new(), Vec::new());
        for f in &self.fields {
            let from = data.len();
            if f.tag.starts_with("00") {
                data.extend(clean(f.subs.first().map_or("", |s| &s.1)).bytes());
            } else {
                data.extend(clean(&f.ind).bytes());
                for (c, v) in &f.subs {
                    data.push(SUBFIELD);
                    data.extend(clean(&format!("{c}{v}")).bytes());
                }
            }
            data.push(END_OF_FIELD);
            let len = data.len() - from;
            ensure!(len <= 9999, "欄位 {} 太長，MARC 單一欄位上限約 3,300 個中文字", f.tag);
            dir += &format!("{}{len:04}{from:05}", f.tag);
        }
        let base = 24 + dir.len() + 1;
        let total = base + data.len() + 1;
        ensure!(total <= 99_999, "整筆書目太長，超過 MARC 的上限 99,999 位元組");
        let l = &self.leader;
        let mut out = format!("{total:05}{}a22{base:05}{}4500{dir}\u{1e}", &l[5..9], &l[17..20]).into_bytes();
        out.extend(data);
        out.push(END_OF_RECORD);
        Ok(out)
    }

    /// 給人編輯的格式，一行一個欄位：`245 10 $a書名 /$c作者`。
    /// 空白指標寫成 `#`，內容裡的錢字號寫成 `{dollar}`（與 MarcEdit 相同）
    pub fn to_text(&self) -> String {
        let one_line = |s: &str| s.replace(|c: char| c.is_control(), "").replace('$', "{dollar}");
        let mut o = format!("LDR {}", self.leader);
        for f in &self.fields {
            o += &format!("\n{} ", f.tag);
            if f.tag.starts_with("00") {
                o += &f.subs.first().map_or(String::new(), |s| s.1.replace(|c: char| c.is_control(), ""));
            } else {
                o += &f.ind.replace(' ', "#");
                o.push(' ');
                f.subs.iter().for_each(|(c, v)| o += &format!("${c}{}", one_line(v)));
            }
        }
        o
    }

    pub fn to_xml(&self) -> String {
        let esc = |s: &str| quick_xml::escape::escape(s.replace(|c: char| c.is_control(), "").as_str()).into_owned();
        let mut o = format!("<record xmlns=\"http://www.loc.gov/MARC21/slim\"><leader>{}</leader>", esc(&self.leader));
        for f in &self.fields {
            if f.tag.starts_with("00") {
                o += &format!("<controlfield tag=\"{}\">{}</controlfield>", esc(&f.tag), esc(f.subs.first().map_or("", |s| &s.1)));
                continue;
            }
            let ind: Vec<char> = f.ind.chars().chain([' ', ' ']).take(2).collect();
            o += &format!("<datafield tag=\"{}\" ind1=\"{}\" ind2=\"{}\">", esc(&f.tag), esc(&ind[0].to_string()), esc(&ind[1].to_string()));
            f.subs.iter().for_each(|(c, v)| o += &format!("<subfield code=\"{}\">{}</subfield>", esc(&c.to_string()), esc(v)));
            o += "</datafield>";
        }
        o + "</record>"
    }

    pub fn from_text(text: &str) -> Result<Marc> {
        let (mut leader, mut fields) = (None, vec![]);
        for (n, line) in text.lines().enumerate().filter(|l| !l.1.trim().is_empty()) {
            let n = n + 1;
            let (tag, rest) = (line.get(..3).unwrap_or_default(), line.get(4..).unwrap_or_default());
            ensure!(tag.bytes().all(|b| b.is_ascii_alphanumeric()) && tag.len() == 3 && line.as_bytes().get(3) == Some(&b' '), "第 {n} 行：開頭要是三碼欄位號和一個空格");
            if tag == "LDR" {
                ensure!(leader.is_none(), "第 {n} 行：LDR 只能有一行");
                ensure!(rest.len() == 24 && rest.bytes().all(|b| (0x20..0x7F).contains(&b)), "第 {n} 行：LDR 要剛好 24 個字元，目前 {} 個", rest.chars().count());
                leader = Some(rest.to_string());
            } else if tag.starts_with("00") {
                ensure!(!rest.trim().is_empty(), "第 {n} 行：欄位 {tag} 沒有內容");
                ensure!(tag != "008" || rest.chars().count() == 40, "第 {n} 行：008 要剛好 40 個字元，目前 {} 個", rest.chars().count());
                fields.push(Field { tag: tag.into(), ind: String::new(), subs: vec![('\0', rest.into())] });
            } else {
                let ok = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'#';
                ensure!(rest.len() > 4 && rest.as_bytes()[..2].iter().all(ok) && rest[2..].starts_with(" $"), "第 {n} 行：格式應為「{tag} 指標 $a內容」，兩個指標沒有值時寫 ##");
                let mut subs = vec![];
                for p in rest[4..].split('$') {
                    let mut cs = p.chars();
                    let code = cs.next().filter(|c| c.is_ascii_graphic());
                    let Some(code) = code else { bail!("第 {n} 行：$ 後面要接分欄代碼；內容中的錢字號請寫成 {{dollar}}") };
                    subs.push((code, cs.as_str().replace("{dollar}", "$")));
                }
                fields.push(Field { tag: tag.into(), ind: rest[..2].replace('#', " "), subs });
            }
        }
        let count = |f: fn(&str) -> bool| fields.iter().filter(|x| f(&x.tag)).count();
        ensure!(count(|t| t == "245") == 1, "必須有一個 245（題名）欄位");
        ensure!(fields.iter().any(|f| f.tag == "245" && f.get('a').is_some_and(|a| !a.trim().is_empty())), "245 的 $a（題名）不能空白");
        ensure!(count(|t| t.starts_with('1')) <= 1, "1XX（主要著者）最多只能有一個，其他人請放 7XX");
        ensure!(count(|t| t == "001") <= 1 && count(|t| t == "008") <= 1, "001 和 008 都只能有一個");
        Ok(Marc { leader: leader.ok_or_else(|| anyhow::anyhow!("缺少 LDR（標頭）"))?, fields })
    }

    pub fn control(&self, tag: &str) -> Option<&str> {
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

    /// 所有可做權威控制的標目，原文寫法在前
    pub fn headings(&self) -> Vec<Heading> {
        const NAMES: &[&str] = &["100", "110", "111", "700", "710", "711"];
        const SUBJECTS: &[&str] = &["600", "610", "611", "650", "651", "655"];
        let one = |f: &Field| {
            let tag = if f.tag == "880" { f.get('6')?.get(..3)? } else { &f.tag };
            let (mut kind, text) = heading_of(tag, f)?;
            // 國家、城市當作團體著者時（110 1# $aTaiwan），權威紀錄是地名
            if kind == 2 && f.ind.starts_with('1') && !f.subs.iter().any(|s| "bcdn".contains(s.0)) {
                kind = 5;
            }
            let rest = f.subs.iter().filter(|s| "vxyz".contains(s.0)).map(|s| trim(&s.1)).collect::<Vec<_>>().join(" — ");
            Some(Heading { kind, subject: tag.starts_with('6'), text, rest })
        };
        self.linked(NAMES).chain(self.all(NAMES)).chain(self.linked(SUBJECTS)).chain(self.all(SUBJECTS)).filter_map(one).collect()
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
                headings: self.headings(),
            },
        })
    }
}

/// 簡易編目表單的內容
#[derive(Default, Clone, Debug)]
pub struct Draft {
    pub kind: i16,
    pub title: String,
    /// （類別, 名稱）。類別見 HEADINGS，0 表示還沒決定，當作人名。第一位是主要著者
    pub authors: Vec<(i16, String)>,
    pub publisher: String,
    pub year: Option<i16>,
    pub lang: String,
    /// ISBN 或 ISSN
    pub number: String,
    pub extent: String,
    pub class_no: String,
    /// （類別, 主題）。0 當作一般主題；「臺灣 -- 歷史」的後半是複分
    pub subjects: Vec<(i16, String)>,
    pub summary: String,
}

/// 「魯迅, 1881-1936」依 MARC 的規定把生卒年拆到 $d
fn split_dates(name: &str) -> (&str, &str) {
    match name.rfind([',', '，']) {
        Some(i) => {
            let d = name[i..].trim_start_matches([',', '，', ' ']);
            let year = d.chars().take_while(char::is_ascii_digit).count() == 4;
            if year { (&name[..name.len() - d.len()], d) } else { (name, "") }
        }
        None => (name, ""),
    }
}

impl Draft {
    pub fn to_marc(&self, control_no: &str) -> Marc {
        let kind = KINDS.get(self.kind as usize).map_or(Kind::Other, |k| k.0);
        let code = match kind {
            Kind::Book => "am ", Kind::Serial => "as ", Kind::Map => "em ", Kind::Manuscript => "tm ", Kind::Score => "cm ", Kind::Audio => "jm ",
            Kind::Video => "gm ", Kind::Photo => "km ", Kind::Electronic => "mm ", Kind::Archive => "pca", Kind::Other => "rm ",
        };
        let year = self.year.map(|y| format!("{y:04}"));
        let y = year.as_deref().unwrap_or("uuuu");
        let dates = match (kind, &year) { (Kind::Serial, _) => format!("c{y}9999"), (_, Some(_)) => format!("s{y}    "), _ => "nuuuuuuuu".into() };
        let lang = if self.lang.len() == 3 { &self.lang } else { "und" };
        let f008 = format!("{}{dates}xx {}{lang} d", taipei_now().format("%y%m%d"), "|".repeat(17));
        let mut fields: Vec<Field> = [("001", control_no.to_string()), ("008", f008)].map(|(t, v)| Field { tag: t.into(), ind: String::new(), subs: vec![('\0', v)] }).into();
        let mut add = |tag: &str, ind: &str, subs: &[(char, &str)]| {
            let subs: Vec<_> = subs.iter().filter(|s| !s.1.trim().is_empty()).map(|s| (s.0, s.1.trim().to_string())).collect();
            if !subs.is_empty() {
                fields.push(Field { tag: tag.into(), ind: ind.into(), subs });
            }
        };
        add(if normalize_id(&self.number).len() == 8 { "022" } else { "020" }, "  ", &[('a', &self.number)]);
        add("084", "  ", &[('a', &self.class_no)]);
        let authors: Vec<_> = self.authors.iter().filter(|a| !a.1.trim().is_empty()).collect();
        let author = |main: bool, (kind, name): &(i16, String)| {
            let (a, d) = if matches!(kind, 0 | 1) { split_dates(name.trim()) } else { (name.trim(), "") };
            // 國家、城市當作著者時也屬團體，第一指標為 1
            let (tag, ind) = match kind { 2 => ("10", "2 "), 3 => ("11", "2 "), 5 => ("10", "1 "), _ => ("00", "1 ") };
            (format!("{}{tag}", if main { 1 } else { 7 }), ind, [('a', a.to_string()), ('d', d.to_string())])
        };
        let mut put = |main, a| { let (t, i, s) = author(main, a); add(&t, i, &[(s[0].0, &s[0].1), (s[1].0, &s[1].1)]) };
        authors.first().into_iter().for_each(|a| put(true, a));
        add("245", if authors.is_empty() { "00" } else { "10" }, &[('a', &self.title)]);
        add("264", " 1", &[('b', &self.publisher), ('c', year.as_deref().unwrap_or_default())]);
        add("300", "  ", &[('a', &self.extent)]);
        add("520", "  ", &[('a', &self.summary)]);
        for (kind, s) in &self.subjects {
            let mut parts = s.split("--").map(str::trim);
            let name = parts.next().unwrap_or_default();
            let (a, d) = if *kind == 1 { split_dates(name) } else { (name, "") };
            let (tag, ind) = match kind { 1 => ("600", "14"), 2 => ("610", "24"), 3 => ("611", "24"), 5 => ("651", " 4"), 6 => ("655", " 4"), _ => ("650", " 4") };
            let subs: Vec<_> = [('a', a), ('d', d)].into_iter().chain(parts.map(|p| ('x', p))).collect();
            if !a.is_empty() {
                add(tag, ind, &subs);
            }
        }
        let mut put = |main, a| { let (t, i, s) = author(main, a); add(&t, i, &[(s[0].0, &s[0].1), (s[1].0, &s[1].1)]) };
        authors.iter().skip(1).for_each(|a| put(false, a));
        Marc { leader: format!("00000n{code}a22000007  4500"), fields }
    }
}

/// ISBN-10、ISBN-13 或 ISSN 的檢查碼是否正確
pub fn valid_number(s: &str) -> bool {
    let id = normalize_id(s);
    let last = id.len().saturating_sub(1);
    let d: Option<Vec<u32>> = id.char_indices().map(|(i, c)| if c == 'x' && i == last { Some(10) } else { c.to_digit(10) }).collect();
    let Some(d) = d else { return false };
    let weighted = |n: u32| d.iter().zip((1..=n).rev()).map(|(a, b)| a * b).sum::<u32>();
    match d.len() {
        8 => weighted(8) % 11 == 0,
        10 => weighted(10) % 11 == 0,
        13 => id.starts_with("97") && !id.ends_with('x') && d.iter().enumerate().map(|(i, x)| x * if i % 2 == 0 { 1 } else { 3 }).sum::<u32>() % 10 == 0,
        _ => false,
    }
}

pub fn taipei_now() -> chrono::DateTime<chrono::FixedOffset> {
    chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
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
pub fn trim(s: &str) -> String {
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
    pub headings: Vec<Heading>,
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
        let h = |kind, subject, text: &str, rest: &str| Heading { kind, subject, text: text.into(), rest: rest.into() };
        assert_eq!(s.extra.headings, [h(1, false, "曹雪芹", ""), h(1, false, "Cao, Xueqin", ""), h(4, true, "Chinese fiction", "History")]);
    }

    #[test]
    fn 文字格式來回轉換不失真() {
        let raw = build("am a", &[("001", " 12 "), ("008", "850101s1984    ch            000 0 chi  "), ("020", "  $a0198526636$c"), ("245", "10$a書名 /$c某人")]);
        let mut m = Marc::parse(&raw).unwrap();
        m.fields[2].subs[1].1 = "$20 {x}".into();
        let t = m.to_text();
        assert!(t.contains("\n020 ## $a0198526636$c{dollar}20 {x}\n245 10 $a書名 /$c某人"), "{t}");
        let back = Marc::from_text(&t).unwrap();
        assert_eq!(back.to_text(), t);
        assert_eq!(Marc::parse(&back.to_bytes().unwrap()).unwrap().fields[2].get('c'), Some("$20 {x}"));
        // 沒改過內容的紀錄，輸出要與原檔完全相同
        assert_eq!(Marc::parse(&raw).unwrap().to_bytes().unwrap(), raw);
    }

    /// 用真實資料檢查：`LIBRARY_MRC=檔案.mrc.gz cargo test --release 真實 -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn 真實紀錄轉文字再轉回不失真() {
        use std::io::{BufRead, BufReader};
        let f = std::fs::File::open(std::env::var("LIBRARY_MRC").unwrap()).unwrap();
        let mut r = BufReader::new(flate2::read::MultiGzDecoder::new(f));
        let (mut n, mut why) = (0, std::collections::BTreeMap::<String, (u32, String)>::new());
        loop {
            let mut raw = vec![];
            if r.read_until(END_OF_RECORD, &mut raw).unwrap_or(0) == 0 || n == 200_000 { break }
            let Ok(m) = Marc::parse(&raw) else { continue };
            n += 1;
            let show = |m: &Marc| format!("{:?}", m.fields);
            let r = match Marc::from_text(&m.to_text()) {
                Err(e) => e.to_string().split_once('：').map_or(e.to_string(), |x| x.1.chars().take(30).collect()),
                Ok(b) if show(&b) != show(&m) => "內容改變".into(),
                Ok(b) => match b.to_bytes() { Err(e) => e.to_string(), Ok(x) if show(&Marc::parse(&x).unwrap()) != show(&m) => "位元組改變".into(), Ok(_) => continue },
            };
            why.entry(r).or_insert((0, m.to_text())).0 += 1;
        }
        println!("檢查 {n} 筆");
        why.iter().for_each(|(k, (c, t))| println!("{c} 筆 {k}\n{t}\n"));
        assert!(n > 0 && !why.keys().any(|k| k.ends_with("改變")));
    }

    #[test]
    fn 文字格式錯誤要指出行號() {
        let ok = "LDR 00000nam a2200000 a 4500\n245 10 $a書名";
        assert!(Marc::from_text(ok).is_ok());
        for (bad, why) in [
            ("", "245"), ("245 10 $a書名", "LDR"), ("LDR 123\n245 10 $a書名", "第 1 行"), ("書名", "第 1 行"),
            (&format!("{ok}\n\n650 $a少了指標"), "第 4 行"), (&format!("{ok}\n020 ## $a1$ 20"), "dollar"), (&format!("{ok}\n245 10 $a第二個"), "245"),
            (&format!("{ok}\n008 太短"), "40"), (&format!("{ok}\n100 1# $a甲\n110 2# $a乙"), "1XX"), ("LDR 00000nam a2200000 a 4500\n245 10 $a ", "空白"),
        ] {
            let e = Marc::from_text(bad).unwrap_err().to_string();
            assert!(e.contains(why), "{bad:?} → {e}");
        }
        let long = Marc::from_text(&format!("{ok}\n520 ## $a{}", "長".repeat(4000))).unwrap();
        assert!(long.to_bytes().unwrap_err().to_string().contains("520"));
    }

    #[test]
    fn 簡易表單產生的紀錄可完整讀回() {
        for (k, _) in KINDS {
            let d = Draft { kind: k as i16, title: "臺北$舊照".into(), authors: vec![(0, "王大明".into()), (2, "臺灣總督府".into()), (1, " ".into())], year: Some(1935), lang: "chi".into(), number: "978-957-08-0001-2".into(), class_no: "733".into(), subjects: vec![(5, "臺北 -- 歷史 -- 日治時期".into()), (0, " ".into()), (1, "後藤新平, 1857-1929".into()), (0, "-- 只有複分".into())], ..Default::default() };
            let m = d.to_marc("L1");
            assert_eq!(m.control("008").unwrap().len(), 40);
            Marc::from_text(&m.to_text()).unwrap();
            let s = Marc::parse(&m.to_bytes().unwrap()).unwrap().summary().unwrap();
            assert_eq!((s.kind, s.title.as_str(), s.creator.as_deref(), s.year, s.lang.as_deref(), s.class_no.as_deref()), (k, "臺北$舊照", Some("王大明"), Some(1935), Some("chi"), Some("733")));
            assert!(m.to_text().contains("\n651 #4 $a臺北$x歷史$x日治時期\n") && m.to_text().contains("\n600 14 $a後藤新平,$d1857-1929\n"), "{}", m.to_text());
            let h: Vec<_> = s.extra.headings.iter().map(|h| (h.kind, h.subject, h.text.as_str())).collect();
            assert_eq!(h, [(1, false, "王大明"), (2, false, "臺灣總督府"), (5, true, "臺北"), (1, true, "後藤新平, 1857-1929")]);
        }
    }

    #[test]
    fn 號碼檢查碼() {
        for ok in ["978-957-08-0001-2", "0-19-852663-6", "080442957X", "0378-5955", "2434-561X"] { assert!(valid_number(ok), "{ok}"); }
        for bad in ["978-957-08-0001-3", "0198526637", "0378-5954", "123", "", "X123456789", "書"] { assert!(!valid_number(bad), "{bad}"); }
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
