//! 小さな正規表現（REGEXP・REGEXP_LIKE・REGEXP_REPLACE など用）。
//! 使える書き方：文字 . [abc] [^a-z] [[:alpha:]] \d \w \s ^ $ ( ) | * + ? {m} {m,} {m,n}
//! 英字の大小は既定で区別しない（MySQL と同じ）。
#[derive(Debug, Clone)]
enum ClassItem {
    Range(char, char),
    Digit,
    Word,
    Space,
    Alpha,
    Alnum,
    Upper,
    Lower,
    Punct,
}

#[derive(Debug, Clone)]
enum Node {
    Char(char),
    Any,
    Class(Vec<ClassItem>, bool),
    Start,
    End,
    Group(Vec<Vec<Item>>),
}

#[derive(Debug, Clone)]
struct Item {
    node: Node,
    min: usize,
    max: usize,
}

pub struct Regex {
    alts: Vec<Vec<Item>>,
    ci: bool,
}

fn class_has(items: &[ClassItem], c: char, ci: bool) -> bool {
    let test = |c: char| {
        items.iter().any(|it| match it {
            ClassItem::Range(a, b) => *a <= c && c <= *b,
            ClassItem::Digit => c.is_ascii_digit(),
            ClassItem::Word => c.is_alphanumeric() || c == '_',
            ClassItem::Space => c.is_whitespace(),
            ClassItem::Alpha => c.is_alphabetic(),
            ClassItem::Alnum => c.is_alphanumeric(),
            ClassItem::Upper => c.is_uppercase(),
            ClassItem::Lower => c.is_lowercase(),
            ClassItem::Punct => c.is_ascii_punctuation(),
        })
    };
    test(c) || (ci && (c.to_lowercase().any(test) || c.to_uppercase().any(test)))
}

struct Parser<'a> {
    cs: &'a [char],
    i: usize,
}

impl Parser<'_> {
    fn err<T>(&self, m: &str) -> Result<T, String> {
        Err(format!("正規表現の {} 文字目：{m}", self.i + 1))
    }

    fn alts(&mut self) -> Result<Vec<Vec<Item>>, String> {
        let mut alts = vec![self.seq()?];
        while self.cs.get(self.i) == Some(&'|') {
            self.i += 1;
            alts.push(self.seq()?);
        }
        Ok(alts)
    }

    fn seq(&mut self) -> Result<Vec<Item>, String> {
        let mut items = Vec::new();
        while let Some(&c) = self.cs.get(self.i) {
            if c == '|' || c == ')' {
                break;
            }
            let node = self.atom()?;
            let (min, max) = self.quant()?;
            items.push(Item { node, min, max });
        }
        Ok(items)
    }

    fn quant(&mut self) -> Result<(usize, usize), String> {
        let q = match self.cs.get(self.i) {
            Some('*') => (0, usize::MAX),
            Some('+') => (1, usize::MAX),
            Some('?') => (0, 1),
            Some('{') => {
                let st = self.i + 1;
                let mut j = st;
                while j < self.cs.len() && self.cs[j] != '}' {
                    j += 1;
                }
                if j >= self.cs.len() {
                    return self.err("{ が閉じられていません");
                }
                let body: String = self.cs[st..j].iter().collect();
                let (a, b) = match body.split_once(',') {
                    Some((a, b)) => (a.trim(), Some(b.trim())),
                    None => (body.trim(), None),
                };
                let min: usize = a.parse().or_else(|_| self.err("{m,n} の数が正しくありません"))?;
                let max = match b {
                    None => min,
                    Some("") => usize::MAX,
                    Some(b) => b.parse().or_else(|_| self.err("{m,n} の数が正しくありません"))?,
                };
                self.i = j;
                (min, max)
            }
            _ => return Ok((1, 1)),
        };
        self.i += 1;
        // 最短一致の ? は受け取って捨てる
        if self.cs.get(self.i) == Some(&'?') {
            self.i += 1;
        }
        Ok(q)
    }

    fn escape(&mut self, c: char) -> Node {
        match c {
            'd' => Node::Class(vec![ClassItem::Digit], false),
            'D' => Node::Class(vec![ClassItem::Digit], true),
            'w' => Node::Class(vec![ClassItem::Word], false),
            'W' => Node::Class(vec![ClassItem::Word], true),
            's' => Node::Class(vec![ClassItem::Space], false),
            'S' => Node::Class(vec![ClassItem::Space], true),
            'n' => Node::Char('\n'),
            't' => Node::Char('\t'),
            c => Node::Char(c),
        }
    }

    fn atom(&mut self) -> Result<Node, String> {
        let c = self.cs[self.i];
        self.i += 1;
        Ok(match c {
            '.' => Node::Any,
            '^' => Node::Start,
            '$' => Node::End,
            '(' => {
                // (?: ...) も普通のかっことして扱う
                if self.cs.get(self.i) == Some(&'?') && self.cs.get(self.i + 1) == Some(&':') {
                    self.i += 2;
                }
                let alts = self.alts()?;
                if self.cs.get(self.i) != Some(&')') {
                    return self.err(") がありません");
                }
                self.i += 1;
                Node::Group(alts)
            }
            '[' => self.class()?,
            '\\' => {
                let Some(&e) = self.cs.get(self.i) else { return self.err("\\ の後がありません") };
                self.i += 1;
                self.escape(e)
            }
            '*' | '+' | '?' => return self.err("繰り返しの記号の前に文字がありません"),
            c => Node::Char(c),
        })
    }

    fn class(&mut self) -> Result<Node, String> {
        let neg = if self.cs.get(self.i) == Some(&'^') {
            self.i += 1;
            true
        } else {
            false
        };
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let Some(&c) = self.cs.get(self.i) else { return self.err("[ が閉じられていません") };
            if c == ']' && !first {
                self.i += 1;
                break;
            }
            first = false;
            if c == '[' && self.cs.get(self.i + 1) == Some(&':') {
                let rest: String = self.cs[self.i..].iter().collect();
                let Some(end) = rest.find(":]") else { return self.err("[: が閉じられていません") };
                let name = &rest[2..end];
                items.push(match name {
                    "alpha" => ClassItem::Alpha,
                    "digit" => ClassItem::Digit,
                    "alnum" => ClassItem::Alnum,
                    "space" => ClassItem::Space,
                    "upper" => ClassItem::Upper,
                    "lower" => ClassItem::Lower,
                    "punct" => ClassItem::Punct,
                    "word" => ClassItem::Word,
                    _ => return self.err("[:...:] の名前が正しくありません"),
                });
                self.i += rest[..end + 2].chars().count();
                continue;
            }
            self.i += 1;
            let lo = if c == '\\' {
                let Some(&e) = self.cs.get(self.i) else { return self.err("\\ の後がありません") };
                self.i += 1;
                match self.escape(e) {
                    Node::Class(mut v, false) => {
                        items.append(&mut v);
                        continue;
                    }
                    Node::Char(x) => x,
                    _ => e,
                }
            } else {
                c
            };
            if self.cs.get(self.i) == Some(&'-') && self.cs.get(self.i + 1).is_some_and(|x| *x != ']') {
                let hi = self.cs[self.i + 1];
                self.i += 2;
                items.push(ClassItem::Range(lo, hi));
            } else {
                items.push(ClassItem::Range(lo, lo));
            }
        }
        Ok(Node::Class(items, neg))
    }
}

impl Regex {
    pub fn new(pat: &str, ci: bool) -> Result<Regex, String> {
        let cs: Vec<char> = pat.chars().collect();
        let mut p = Parser { cs: &cs, i: 0 };
        let alts = p.alts()?;
        if p.i != cs.len() {
            return p.err("かっこの対応が正しくありません");
        }
        Ok(Regex { alts, ci })
    }

    fn eq(&self, a: char, b: char) -> bool {
        a == b || (self.ci && a.to_lowercase().eq(b.to_lowercase()))
    }

    fn m_alts(&self, alts: &[Vec<Item>], s: &[char], pos: usize, k: &dyn Fn(usize) -> bool) -> bool {
        alts.iter().any(|seq| self.m_seq(seq, s, pos, k))
    }

    fn m_seq(&self, seq: &[Item], s: &[char], pos: usize, k: &dyn Fn(usize) -> bool) -> bool {
        match seq.split_first() {
            None => k(pos),
            Some((it, rest)) => self.m_rep(it, 0, s, pos, &|p| self.m_seq(rest, s, p, k)),
        }
    }

    fn m_rep(&self, it: &Item, n: usize, s: &[char], pos: usize, k: &dyn Fn(usize) -> bool) -> bool {
        // できるだけ多く当てる。空の一致を繰り返して止まらなくならないようにする
        if n < it.max && self.m_node(&it.node, s, pos, &|p| p != pos && self.m_rep(it, n + 1, s, p, k)) {
            return true;
        }
        if n < it.min && n < it.max && self.m_node(&it.node, s, pos, &|p| p == pos && self.m_rep(it, it.min, s, p, k)) {
            return true;
        }
        n >= it.min && k(pos)
    }

    fn m_node(&self, node: &Node, s: &[char], pos: usize, k: &dyn Fn(usize) -> bool) -> bool {
        match node {
            Node::Char(c) => pos < s.len() && self.eq(s[pos], *c) && k(pos + 1),
            Node::Any => pos < s.len() && s[pos] != '\n' && k(pos + 1),
            Node::Class(items, neg) => pos < s.len() && class_has(items, s[pos], self.ci) != *neg && k(pos + 1),
            Node::Start => pos == 0 && k(pos),
            Node::End => pos == s.len() && k(pos),
            Node::Group(alts) => self.m_alts(alts, s, pos, k),
        }
    }

    /// from 文字目以降で最初に当たる場所（文字の位置で 始まり, 終わり）
    pub fn find(&self, s: &[char], from: usize) -> Option<(usize, usize)> {
        for st in from..=s.len() {
            let end = std::cell::Cell::new(None);
            if self.m_alts(&self.alts, s, st, &|e| {
                end.set(Some(e));
                true
            }) {
                return Some((st, end.get().unwrap()));
            }
        }
        None
    }

    pub fn is_match(&self, s: &str) -> bool {
        let cs: Vec<char> = s.chars().collect();
        self.find(&cs, 0).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn m(p: &str, s: &str) -> bool {
        Regex::new(p, true).unwrap().is_match(s)
    }
    #[test]
    fn basics() {
        assert!(m("^a.c$", "abc"));
        assert!(m("b+", "abbbc"));
        assert!(!m("^b", "abc"));
        assert!(m("^[0-9]{3}-[0-9]{4}$", "123-4567"));
        assert!(!m("^[0-9]{3}-[0-9]{4}$", "12-4567"));
        assert!(m("^(cat|dog)s?$", "Dogs"));
        assert!(m("[[:alpha:]]+", "あいう"));
        assert!(m("^\\d+$", "2026"));
        assert!(m("^東京", "東京都"));
        assert!(m("a{2,}", "caaat"));
        assert!(m("^(ab)*$", ""));
        assert!(Regex::new("(a", true).is_err());
        let r = Regex::new("[0-9]+", true).unwrap();
        let s: Vec<char> = "ab12cd345".chars().collect();
        assert_eq!(r.find(&s, 0), Some((2, 4)));
        assert_eq!(r.find(&s, 4), Some((6, 9)));
    }
}
