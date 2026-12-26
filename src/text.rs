//! 文字處理：變音符號與繁簡折疊、中文斷詞。取自「尋頁」搜尋引擎。
use jieba_rs::{Jieba, TokenizeMode};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};
use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

static DICT: &[u8] = include_bytes!("../assets/dict.txt.big");
static TS: &str = include_str!("../assets/TSCharacters.txt");

/// 詞典先折疊字形再載入，繁體、簡體、異體字（臺／台）的詞條會合併，
/// 因此不管網頁或使用者用哪種寫法，斷詞結果都一致。
static JIEBA: LazyLock<Jieba> = LazyLock::new(|| {
    let mut words: HashMap<String, (u64, &str)> = HashMap::new();
    for l in std::str::from_utf8(DICT).expect("詞典不是 UTF-8").lines() {
        let mut it = l.split(' ');
        let (Some(w), Some(n)) = (it.next(), it.next().and_then(|n| n.parse::<u64>().ok())) else { continue };
        words.entry(fold(w)).or_insert((0, it.next().unwrap_or("x"))).0 += n;
    }
    let mut dict = String::with_capacity(DICT.len());
    for (w, (n, tag)) in &words {
        dict += &format!("{w} {n} {tag}\n");
    }
    let mut j = Jieba::empty();
    j.load_dict(&mut dict.as_bytes()).expect("詞典格式錯誤");
    j
});

fn rows(src: &'static str) -> impl Iterator<Item = (char, Vec<char>)> {
    src.lines().filter(|l| !l.starts_with('#')).filter_map(|l| {
        let (k, v) = l.split_once('\t')?;
        Some((k.chars().next()?, v.split(' ').filter_map(|s| s.chars().next()).collect()))
    })
}

/// 繁體與異體字 → 簡體，只用來讓各種寫法互相比對得到
static TO_SIMP: LazyLock<HashMap<char, char>> = LazyLock::new(|| rows(TS).filter_map(|(k, v)| Some((k, *v.first()?))).collect());

pub fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}' | '\u{20000}'..='\u{3FFFF}')
}

/// 去掉變音符號，讓 cafe 找得到 café。日文濁點會改變字義，保留。
fn strip_marks(s: &str) -> String {
    if s.is_ascii() {
        return s.to_string();
    }
    s.nfd().filter(|c| !is_combining_mark(*c) || matches!(c, '\u{3099}' | '\u{309A}')).nfc().collect()
}

fn fold_char(c: char) -> char {
    let c = match c {
        '\u{FF10}'..='\u{FF19}' | '\u{FF21}'..='\u{FF3A}' | '\u{FF41}'..='\u{FF5A}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
        _ => *TO_SIMP.get(&c).unwrap_or(&c),
    };
    let mut l = c.to_lowercase();
    match (l.next(), l.next()) {
        (Some(x), None) => x,
        _ => c,
    }
}

/// 正規化：全形英數轉半形、小寫、繁轉簡。只用於比對，不影響顯示。
/// 保證一個字對一個字，才能把斷詞位置對應回原文。
pub fn fold(s: &str) -> String {
    s.chars().map(fold_char).collect()
}

/// 人名、團體、主題等標目的比對用寫法：不分繁簡、大小寫、變音符號與標點。
/// 只用來判斷是否為同一種寫法，不能拿來顯示。
pub fn heading_key(s: &str) -> String {
    let mut o = String::new();
    let mut gap = false;
    for c in fold(&strip_marks(s)).chars() {
        if !c.is_alphanumeric() {
            gap = true;
            continue;
        }
        // 中文字之間有沒有空白不影響
        if gap && !is_cjk(c) && o.chars().next_back().is_some_and(|p| !is_cjk(p)) {
            o.push(' ');
        }
        gap = false;
        o.push(c);
    }
    // 資料庫索引鍵有長度上限；正常的標目不會這麼長
    if let Some((i, _)) = o.char_indices().nth(400) {
        o.truncate(i);
    }
    o
}

/// 查詢用斷詞。只取最粗的詞，子詞已在索引端展開；相連的單字合成一組。
/// 詞典沒收的詞會被拆成單字，合成一組後以詞組比對，就不會命中只是剛好含有這幾個字的書目。
pub fn query_units(s: &str) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = vec![];
    let mut run_end = None;
    for t in cut(s, TokenizeMode::Default) {
        let mut cs = t.text.chars();
        let single = matches!((cs.next(), cs.next()), (Some(c), None) if is_cjk(c));
        if single && run_end == Some(t.offset_from) {
            out.last_mut().unwrap().push(t.text);
        } else {
            out.push(vec![t.text]);
        }
        run_end = single.then_some(t.offset_to);
    }
    out
}

pub fn cut(text: &str, mode: TokenizeMode) -> Vec<Token> {
    // 關閉 HMM：新詞會退成單字，索引端與查詢端的切法才會一致
    let text = &strip_marks(text);
    let folded = fold(text);
    let mut at: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    at.push(text.len());
    let mut out: Vec<Token> = JIEBA
        .tokenize(&folded, mode, false)
        .into_iter()
        .filter(|t| t.word.chars().any(char::is_alphanumeric))
        .map(|t| Token { offset_from: at[t.start], offset_to: at[t.end], position: 0, text: t.word.into(), position_length: 1 })
        .collect();
    // 搜尋模式會在長詞之前先輸出它的子詞。讓子詞與長詞共用位置，
    // 查詢端用長詞做詞組比對時，前後詞才會正好相鄰。
    let (mut groups, mut start) = (0, usize::MAX);
    for t in out.iter_mut().rev() {
        if t.offset_from < start {
            // 子詞可能從長詞中間開始，只有落在長詞之外才算新的一組
            groups += 1;
            start = t.offset_from;
        }
        t.position = groups;
    }
    for t in &mut out {
        t.position = groups - t.position;
    }
    out
}

#[derive(Clone)]
pub struct ZhTokenizer;

pub struct ZhStream {
    tokens: Arc<[Token]>,
    cur: Token,
    next: usize,
}

impl Tokenizer for ZhTokenizer {
    type TokenStream<'a> = ZhStream;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> ZhStream {
        ZhStream { tokens: cut(text, TokenizeMode::Search).into(), cur: Token::default(), next: 0 }
    }
}

impl TokenStream for ZhStream {
    fn advance(&mut self) -> bool {
        let Some(t) = self.tokens.get(self.next) else { return false };
        self.cur = t.clone();
        self.next += 1;
        true
    }
    fn token(&self) -> &Token {
        &self.cur
    }
    fn token_mut(&mut self) -> &mut Token {
        &mut self.cur
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        cut(s, TokenizeMode::Default).into_iter().map(|t| t.text).collect()
    }

    #[test]
    fn 標目的比對寫法() {
        for (a, b) in [("魯迅, 1881-1936.", "鲁迅 1881–1936"), ("Brontë, Charlotte,", "BRONTE, CHARLOTTE"), ("臺灣 大學", "台湾大学"), ("U.S. Navy", "u s navy")] {
            assert_eq!(heading_key(a), heading_key(b), "{a}");
        }
        assert_ne!(heading_key("Smith, John, 1940-"), heading_key("Smith, John, 1960-"));
        assert_eq!(heading_key(" ,./"), "");
        assert!(heading_key(&"長 a".repeat(1000)).chars().count() <= 400);
    }

    #[test]
    fn 不同寫法折疊後相同() {
        assert_eq!(words("臺灣圖書館"), words("台湾图书馆"));
        assert_eq!(words("Café"), ["cafe"]);
        assert_eq!(words("Cafe\u{301} ＡＢＣ"), ["cafe", "abc"]);
        assert_ne!(words("が"), words("か"));
    }

    #[test]
    fn 相連單字合成一組() {
        let u = query_units("健保卡 臺灣");
        assert_eq!(u.last().unwrap(), &["台湾"]);
        assert_eq!(u.concat().concat(), "健保卡台湾");
    }
}
