//! JSON：読み書き・パス（$.a.b[0]）での取り出しと書き換え。
//! 書き出しは MySQL と同じ形（`{"a": 1, "b": [1, 2]}`、キーは長さ→文字の順）。
use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

/// MySQL と同じキーの並び（短い順、同じ長さなら文字の順）にし、重複は後勝ち
fn normalize_obj(mut kv: Vec<(String, Json)>) -> Vec<(String, Json)> {
    let mut out: Vec<(String, Json)> = Vec::with_capacity(kv.len());
    for (k, v) in kv.drain(..) {
        if let Some(e) = out.iter_mut().find(|(x, _)| *x == k) {
            e.1 = v;
        } else {
            out.push((k, v));
        }
    }
    out.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));
    out
}

impl Json {
    pub fn obj(kv: Vec<(String, Json)>) -> Json {
        Json::Obj(normalize_obj(kv))
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Json::Null => "NULL",
            Json::Bool(_) => "BOOLEAN",
            Json::Int(_) => "INTEGER",
            Json::Float(_) => "DOUBLE",
            Json::Str(_) => "STRING",
            Json::Arr(_) => "ARRAY",
            Json::Obj(_) => "OBJECT",
        }
    }

    pub fn write(&self, out: &mut String) {
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(i) => {
                let _ = write!(out, "{i}");
            }
            Json::Float(f) => {
                if f.fract() == 0.0 && f.abs() < 1e15 {
                    let _ = write!(out, "{f:.1}");
                } else {
                    let _ = write!(out, "{f}");
                }
            }
            Json::Str(s) => write_str(s, out),
            Json::Arr(a) => {
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    v.write(out);
                }
                out.push(']');
            }
            Json::Obj(o) => {
                out.push('{');
                for (i, (k, v)) in o.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_str(k, out);
                    out.push_str(": ");
                    v.write(out);
                }
                out.push('}');
            }
        }
    }

    pub fn text(&self) -> String {
        let mut s = String::new();
        self.write(&mut s);
        s
    }

    /// ->> や JSON_UNQUOTE：文字列ならかっこを外した中身
    pub fn unquoted(&self) -> String {
        match self {
            Json::Str(s) => s.clone(),
            j => j.text(),
        }
    }
}

fn write_str(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

// ---------- 読み取り ----------

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }
    fn err<T>(&self, m: &str) -> Result<T, String> {
        Err(format!("JSON の {} 文字目：{m}", self.i + 1))
    }
    fn value(&mut self, depth: usize) -> Result<Json, String> {
        if depth > 100 {
            return self.err("入れ子が深すぎます");
        }
        self.ws();
        let Some(&c) = self.s.get(self.i) else { return self.err("値がありません") };
        match c {
            b'{' => {
                self.i += 1;
                let mut kv = Vec::new();
                self.ws();
                if self.s.get(self.i) == Some(&b'}') {
                    self.i += 1;
                    return Ok(Json::obj(kv));
                }
                loop {
                    self.ws();
                    if self.s.get(self.i) != Some(&b'"') {
                        return self.err("キーは \" で囲んだ文字列です");
                    }
                    let k = self.string()?;
                    self.ws();
                    if self.s.get(self.i) != Some(&b':') {
                        return self.err(": がありません");
                    }
                    self.i += 1;
                    let v = self.value(depth + 1)?;
                    kv.push((k, v));
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b'}') => {
                            self.i += 1;
                            return Ok(Json::obj(kv));
                        }
                        _ => return self.err(", か } がありません"),
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut a = Vec::new();
                self.ws();
                if self.s.get(self.i) == Some(&b']') {
                    self.i += 1;
                    return Ok(Json::Arr(a));
                }
                loop {
                    a.push(self.value(depth + 1)?);
                    self.ws();
                    match self.s.get(self.i) {
                        Some(b',') => self.i += 1,
                        Some(b']') => {
                            self.i += 1;
                            return Ok(Json::Arr(a));
                        }
                        _ => return self.err(", か ] がありません"),
                    }
                }
            }
            b'"' => Ok(Json::Str(self.string()?)),
            b't' if self.s[self.i..].starts_with(b"true") => {
                self.i += 4;
                Ok(Json::Bool(true))
            }
            b'f' if self.s[self.i..].starts_with(b"false") => {
                self.i += 5;
                Ok(Json::Bool(false))
            }
            b'n' if self.s[self.i..].starts_with(b"null") => {
                self.i += 4;
                Ok(Json::Null)
            }
            b'-' | b'0'..=b'9' => {
                let st = self.i;
                self.i += 1;
                while self.i < self.s.len() && matches!(self.s[self.i], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-') {
                    self.i += 1;
                }
                let t = std::str::from_utf8(&self.s[st..self.i]).unwrap();
                if let Ok(i) = t.parse::<i64>() {
                    return Ok(Json::Int(i));
                }
                match t.parse::<f64>() {
                    Ok(f) => Ok(Json::Float(f)),
                    Err(_) => self.err("数の形が正しくありません"),
                }
            }
            _ => self.err("値の始まりが正しくありません"),
        }
    }
    fn string(&mut self) -> Result<String, String> {
        self.i += 1;
        let mut buf: Vec<u8> = Vec::new();
        loop {
            let Some(&c) = self.s.get(self.i) else { return self.err("文字列が閉じられていません") };
            self.i += 1;
            match c {
                b'"' => return String::from_utf8(buf).or_else(|_| self.err("文字が壊れています")),
                b'\\' => {
                    let Some(&e) = self.s.get(self.i) else { return self.err("\\ の後がありません") };
                    self.i += 1;
                    match e {
                        b'"' => buf.push(b'"'),
                        b'\\' => buf.push(b'\\'),
                        b'/' => buf.push(b'/'),
                        b'b' => buf.push(8),
                        b'f' => buf.push(12),
                        b'n' => buf.push(b'\n'),
                        b'r' => buf.push(b'\r'),
                        b't' => buf.push(b'\t'),
                        b'u' => {
                            let mut cp = self.hex4()?;
                            if (0xD800..0xDC00).contains(&cp) && self.s[self.i..].starts_with(b"\\u") {
                                self.i += 2;
                                let lo = self.hex4()?;
                                cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                            }
                            let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
                            let mut tmp = [0u8; 4];
                            buf.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                        }
                        _ => return self.err("使えない \\ の書き方です"),
                    }
                }
                c => buf.push(c),
            }
        }
    }
    fn hex4(&mut self) -> Result<u32, String> {
        let h = self.s.get(self.i..self.i + 4).and_then(|b| std::str::from_utf8(b).ok()).and_then(|t| u32::from_str_radix(t, 16).ok());
        self.i += 4;
        h.ok_or_else(|| "JSON の \\u の後は 16 進 4 桁です".to_string())
    }
}

pub fn parse(s: &str) -> Result<Json, String> {
    let mut p = P { s: s.as_bytes(), i: 0 };
    let v = p.value(0)?;
    p.ws();
    if p.i != p.s.len() {
        return p.err("値の後に余計な文字があります");
    }
    Ok(v)
}

// ---------- パス ----------

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    Key(String),
    AnyKey,
    Index(usize),
    Last(usize),
    AnyIndex,
}

/// "$.a.b[0]"、"$.\"キー\""、"$[*]"、"$.*"、"$[last]"
pub fn parse_path(p: &str) -> Result<Vec<Step>, String> {
    let bad = || Err(format!("JSON のパス '{p}' が正しくありません"));
    let cs: Vec<char> = p.trim().chars().collect();
    if cs.first() != Some(&'$') {
        return bad();
    }
    let mut i = 1;
    let mut steps = Vec::new();
    while i < cs.len() {
        match cs[i] {
            '.' => {
                i += 1;
                if cs.get(i) == Some(&'*') {
                    steps.push(Step::AnyKey);
                    i += 1;
                } else if cs.get(i) == Some(&'"') {
                    i += 1;
                    let mut k = String::new();
                    while i < cs.len() && cs[i] != '"' {
                        if cs[i] == '\\' && i + 1 < cs.len() {
                            i += 1;
                        }
                        k.push(cs[i]);
                        i += 1;
                    }
                    if i >= cs.len() {
                        return bad();
                    }
                    i += 1;
                    steps.push(Step::Key(k));
                } else {
                    let st = i;
                    while i < cs.len() && cs[i] != '.' && cs[i] != '[' {
                        i += 1;
                    }
                    if st == i {
                        return bad();
                    }
                    steps.push(Step::Key(cs[st..i].iter().collect()));
                }
            }
            '[' => {
                let st = i + 1;
                while i < cs.len() && cs[i] != ']' {
                    i += 1;
                }
                if i >= cs.len() {
                    return bad();
                }
                let inner: String = cs[st..i].iter().collect::<String>().trim().to_string();
                i += 1;
                if inner == "*" {
                    steps.push(Step::AnyIndex);
                } else if inner == "last" {
                    steps.push(Step::Last(0));
                } else if let Some(n) = inner.strip_prefix("last").map(|r| r.trim()).and_then(|r| r.strip_prefix('-')) {
                    match n.trim().parse() {
                        Ok(n) => steps.push(Step::Last(n)),
                        Err(_) => return bad(),
                    }
                } else {
                    match inner.parse() {
                        Ok(n) => steps.push(Step::Index(n)),
                        Err(_) => return bad(),
                    }
                }
            }
            ' ' => i += 1,
            _ => return bad(),
        }
    }
    Ok(steps)
}

pub fn has_wildcard(path: &[Step]) -> bool {
    path.iter().any(|s| matches!(s, Step::AnyKey | Step::AnyIndex))
}

/// パスに当たる値をすべて集める
pub fn extract<'a>(doc: &'a Json, path: &[Step], out: &mut Vec<&'a Json>) {
    let Some((first, rest)) = path.split_first() else {
        out.push(doc);
        return;
    };
    match (first, doc) {
        (Step::Key(k), Json::Obj(o)) => {
            if let Some((_, v)) = o.iter().find(|(x, _)| x == k) {
                extract(v, rest, out);
            }
        }
        (Step::AnyKey, Json::Obj(o)) => o.iter().for_each(|(_, v)| extract(v, rest, out)),
        (Step::Index(n), Json::Arr(a)) => {
            if let Some(v) = a.get(*n) {
                extract(v, rest, out);
            }
        }
        (Step::Last(n), Json::Arr(a)) => {
            if *n < a.len() {
                extract(&a[a.len() - 1 - n], rest, out);
            }
        }
        (Step::AnyIndex, Json::Arr(a)) => a.iter().for_each(|v| extract(v, rest, out)),
        // MySQL は配列でない値の [0] をその値自身とみなす
        (Step::Index(0) | Step::Last(0), v) if !matches!(v, Json::Arr(_)) => extract(v, rest, out),
        _ => {}
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum SetMode {
    /// JSON_SET：あれば置き換え、無ければ足す
    Set,
    /// JSON_INSERT：無いときだけ足す
    Insert,
    /// JSON_REPLACE：あるときだけ置き換える
    Replace,
}

/// パスの場所に値を書く（ワイルドカードは不可）
pub fn set(doc: &mut Json, path: &[Step], val: Json, mode: SetMode) {
    let Some((first, rest)) = path.split_first() else {
        if mode != SetMode::Insert {
            *doc = val;
        }
        return;
    };
    match (first, doc) {
        (Step::Key(k), Json::Obj(o)) => {
            if let Some((_, v)) = o.iter_mut().find(|(x, _)| x == k) {
                set(v, rest, val, mode);
            } else if rest.is_empty() && mode != SetMode::Replace {
                o.push((k.clone(), val));
                let kv = std::mem::take(o);
                *o = normalize_obj(kv);
            }
        }
        (Step::Index(n), Json::Arr(a)) => {
            if *n < a.len() {
                set(&mut a[*n], rest, val, mode);
            } else if rest.is_empty() && mode != SetMode::Replace {
                a.push(val);
            }
        }
        (Step::Last(n), Json::Arr(a)) => {
            if *n < a.len() {
                let i = a.len() - 1 - n;
                set(&mut a[i], rest, val, mode);
            }
        }
        (Step::Index(n), v) if rest.is_empty() && !matches!(v, Json::Arr(_)) => {
            // 配列でない値に [1] で足すと、配列にしてから足す（MySQL と同じ）
            if *n == 0 {
                if mode != SetMode::Insert {
                    *v = val;
                }
            } else if mode != SetMode::Replace {
                let old = std::mem::replace(v, Json::Null);
                *v = Json::Arr(vec![old, val]);
            }
        }
        _ => {}
    }
}

/// パスの値を消す
pub fn remove(doc: &mut Json, path: &[Step]) {
    let Some((first, rest)) = path.split_first() else { return };
    match (first, doc) {
        (Step::Key(k), Json::Obj(o)) => {
            if rest.is_empty() {
                o.retain(|(x, _)| x != k);
            } else if let Some((_, v)) = o.iter_mut().find(|(x, _)| x == k) {
                remove(v, rest);
            }
        }
        (Step::Index(n), Json::Arr(a)) => {
            if rest.is_empty() {
                if *n < a.len() {
                    a.remove(*n);
                }
            } else if let Some(v) = a.get_mut(*n) {
                remove(v, rest);
            }
        }
        (Step::Last(n), Json::Arr(a))
            if *n < a.len() => {
                let i = a.len() - 1 - n;
                if rest.is_empty() {
                    a.remove(i);
                } else {
                    remove(&mut a[i], rest);
                }
            }
        _ => {}
    }
}

/// JSON_CONTAINS：candidate が target に含まれるか
pub fn contains(target: &Json, cand: &Json) -> bool {
    match (target, cand) {
        (Json::Arr(_), Json::Arr(c)) => c.iter().all(|x| contains(target, x)),
        (Json::Arr(t), c) => t.iter().any(|x| contains(x, c)),
        (Json::Obj(t), Json::Obj(c)) => c
            .iter()
            .all(|(k, v)| t.iter().any(|(tk, tv)| tk == k && contains(tv, v))),
        (Json::Int(a), Json::Float(b)) | (Json::Float(b), Json::Int(a)) => (*a as f64) == *b,
        (a, b) => a == b,
    }
}

pub fn depth(j: &Json) -> i64 {
    match j {
        Json::Arr(a) if !a.is_empty() => 1 + a.iter().map(depth).max().unwrap_or(0),
        Json::Obj(o) if !o.is_empty() => 1 + o.iter().map(|(_, v)| depth(v)).max().unwrap_or(0),
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_and_print() {
        let j = parse(r#"{"b": [1, 2.5, "x"], "a": {"c": null}, "aa": true}"#).unwrap();
        assert_eq!(j.text(), r#"{"a": {"c": null}, "b": [1, 2.5, "x"], "aa": true}"#);
        let p = parse_path("$.b[1]").unwrap();
        let mut out = Vec::new();
        extract(&j, &p, &mut out);
        assert_eq!(out, vec![&Json::Float(2.5)]);
        let mut j2 = j.clone();
        set(&mut j2, &parse_path("$.a.d").unwrap(), Json::Int(5), SetMode::Set);
        assert_eq!(j2.text(), r#"{"a": {"c": null, "d": 5}, "b": [1, 2.5, "x"], "aa": true}"#);
        remove(&mut j2, &parse_path("$.b[0]").unwrap());
        assert!(j2.text().contains("[2.5, \"x\"]"));
        assert!(parse("{\"a\":}").is_err());
        assert_eq!(parse(r#""あ""#).unwrap(), Json::Str("あ".into()));
    }
}
