use crate::decimal::Decimal;
use crate::error::{DbError, Result};
use crate::json;
use crate::time::{self, DAY_US};
use std::cmp::Ordering;
use std::fmt;

/// 列の型（もとになる種類）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Int,
    Real,
    Decimal,
    Text,
    Bool,
    Date,
    DateTime,
    Time,
    Blob,
    Json,
}

impl DataType {
    pub fn to_u8(self) -> u8 {
        match self {
            DataType::Int => 1,
            DataType::Real => 2,
            DataType::Text => 3,
            DataType::Bool => 4,
            DataType::Decimal => 5,
            DataType::Date => 6,
            DataType::DateTime => 7,
            DataType::Time => 8,
            DataType::Blob => 9,
            DataType::Json => 10,
        }
    }

    pub fn from_u8(b: u8) -> Option<DataType> {
        Some(match b {
            1 => DataType::Int,
            2 => DataType::Real,
            3 => DataType::Text,
            4 => DataType::Bool,
            5 => DataType::Decimal,
            6 => DataType::Date,
            7 => DataType::DateTime,
            8 => DataType::Time,
            9 => DataType::Blob,
            10 => DataType::Json,
            _ => return None,
        })
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            DataType::Int => "INT",
            DataType::Real => "DOUBLE",
            DataType::Decimal => "DECIMAL",
            DataType::Text => "TEXT",
            DataType::Bool => "BOOL",
            DataType::Date => "DATE",
            DataType::DateTime => "DATETIME",
            DataType::Time => "TIME",
            DataType::Blob => "BLOB",
            DataType::Json => "JSON",
        };
        f.write_str(s)
    }
}

/// 型の細かい指定（VARCHAR(50) の 50、DECIMAL(10,2) の 10 と 2 など）
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TypeInfo {
    /// VARCHAR・CHAR・VARBINARY の最大の長さ
    pub len: Option<u32>,
    /// DECIMAL の全体の桁数と小数の桁数
    pub prec: u8,
    pub scale: u8,
    /// DATETIME・TIME の秒の小数の桁数（0〜6）
    pub fsp: u8,
    /// 整数のビット数（8・16・24・32・64）
    pub int_bits: u8,
    pub unsigned: bool,
    /// ENUM の選択肢
    pub enums: Vec<String>,
    /// 表示用の型名（VARCHAR(50) など）
    pub display: String,
}

impl TypeInfo {
    /// 型名と引数から型を決める。分からない型名なら None。
    pub fn from_parts(name: &str, nums: &[i64], strs: &[String], unsigned: bool) -> std::result::Result<(DataType, TypeInfo), String> {
        let up = name.to_ascii_uppercase();
        let mut info = TypeInfo {
            unsigned,
            int_bits: 64,
            ..Default::default()
        };
        let arg = |i: usize| nums.get(i).copied();
        let ty = match up.as_str() {
            "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "INTEGER" | "BIGINT" | "YEAR" | "SIGNED" | "UNSIGNED" => {
                info.int_bits = match up.as_str() {
                    "TINYINT" => 8,
                    "SMALLINT" | "YEAR" => 16,
                    "MEDIUMINT" => 24,
                    "INT" | "INTEGER" => 32,
                    _ => 64,
                };
                if up == "UNSIGNED" {
                    info.unsigned = true;
                }
                DataType::Int
            }
            "BIT" => DataType::Int,
            "BOOL" | "BOOLEAN" => DataType::Bool,
            "DECIMAL" | "NUMERIC" | "DEC" | "FIXED" => {
                let p = arg(0).unwrap_or(10);
                let s = arg(1).unwrap_or(0);
                if !(1..=crate::decimal::MAX_PREC as i64).contains(&p) {
                    return Err(format!("DECIMAL の桁数は 1〜{} です", crate::decimal::MAX_PREC));
                }
                if s < 0 || s > p || s > crate::decimal::MAX_SCALE as i64 {
                    return Err("DECIMAL の小数の桁数が正しくありません".into());
                }
                info.prec = p as u8;
                info.scale = s as u8;
                DataType::Decimal
            }
            "FLOAT" | "DOUBLE" | "REAL" => DataType::Real,
            "CHAR" | "VARCHAR" | "NCHAR" | "NVARCHAR" => {
                info.len = Some(arg(0).unwrap_or(if up.ends_with("VARCHAR") { 255 } else { 1 }).max(0) as u32);
                DataType::Text
            }
            "TEXT" | "TINYTEXT" | "MEDIUMTEXT" | "LONGTEXT" | "STRING" => DataType::Text,
            "ENUM" | "SET" => {
                if strs.is_empty() {
                    return Err(format!("{up} には選択肢が必要です（{up}('a','b')）"));
                }
                if up == "SET" && strs.iter().any(|x| x.contains(',')) {
                    return Err("SET の選択肢に , は使えません".into());
                }
                info.enums = strs.to_vec();
                DataType::Text
            }
            "DATE" => DataType::Date,
            "DATETIME" | "TIMESTAMP" | "TIME" => {
                let f = arg(0).unwrap_or(0);
                if !(0..=6).contains(&f) {
                    return Err("秒の小数の桁数は 0〜6 です".into());
                }
                info.fsp = f as u8;
                if up == "TIME" { DataType::Time } else { DataType::DateTime }
            }
            "BINARY" | "VARBINARY" => {
                info.len = Some(arg(0).unwrap_or(if up == "BINARY" { 1 } else { 255 }).max(0) as u32);
                DataType::Blob
            }
            "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" => DataType::Blob,
            "JSON" => DataType::Json,
            _ => return Err(format!("型 {name} は使えません")),
        };
        // 表示の型名は MySQL の正式な名前にする（INTEGER → INT、BOOL → TINYINT(1) など。MySQL と同じ）
        let mut disp = canonical_type_name(&up).to_string();
        let nums: &[i64] = if ty == DataType::Bool {
            &[1]
        } else if ty == DataType::Int && up != "TINYINT" && up != "BIT" {
            // 整数の表示幅（INT(11)）は MySQL 8 と同じく出さない（TINYINT(1) だけ残す）
            &[]
        } else if ty == DataType::Int && up == "TINYINT" && nums != [1] {
            &[]
        } else {
            nums
        };
        if !strs.is_empty() {
            let q: Vec<String> = strs.iter().map(|s| format!("'{}'", s.replace('\'', "''"))).collect();
            disp.push_str(&format!("({})", q.join(",")));
        } else if !nums.is_empty() {
            let n: Vec<String> = nums.iter().map(|x| x.to_string()).collect();
            disp.push_str(&format!("({})", n.join(",")));
        } else if ty == DataType::Decimal {
            disp.push_str(&format!("({},{})", info.prec, info.scale));
        }
        if info.unsigned && matches!(ty, DataType::Int | DataType::Decimal | DataType::Real) && up != "UNSIGNED" {
            disp.push_str(" UNSIGNED");
        }
        info.display = disp;
        Ok((ty, info))
    }

    /// YEAR の列
    pub fn is_year(&self) -> bool {
        self.display.get(..4).is_some_and(|d| d.eq_ignore_ascii_case("YEAR"))
    }

    /// 前の版で保存した型名（BOOL・INTEGER・INT(11) など）を今の形にする
    pub fn normalize_display(&mut self, ty: DataType) {
        let d = self.display.clone();
        let (name, rest) = match d.find(['(', ' ']) {
            Some(i) => (&d[..i], &d[i..]),
            None => (d.as_str(), ""),
        };
        let up = name.to_ascii_uppercase();
        let canon = canonical_type_name(&up);
        if ty == DataType::Bool {
            self.display = "TINYINT(1)".into();
        } else if ty == DataType::Int && rest.starts_with('(') && !(up == "TINYINT" && rest.starts_with("(1)")) && up != "BIT" {
            let tail = rest.find(')').map(|i| &rest[i + 1..]).unwrap_or("");
            self.display = format!("{canon}{tail}");
        } else if canon != up {
            self.display = format!("{canon}{rest}");
        }
    }

    /// TINYBLOB・BLOB・MEDIUMBLOB（TEXT も）のバイト数の上限（型名から決める）
    pub fn byte_limit(&self) -> Option<usize> {
        let d = self.display.to_ascii_uppercase();
        let name = d.split(['(', ' ']).next().unwrap_or("");
        match name {
            "TINYBLOB" | "TINYTEXT" => Some(255),
            "BLOB" | "TEXT" => Some(65_535),
            "MEDIUMBLOB" | "MEDIUMTEXT" => Some(16_777_215),
            _ => None,
        }
    }

    /// BINARY(n)：短い値は 0x00 で埋める
    pub fn fixed_binary(&self) -> bool {
        self.display.get(..7).is_some_and(|d| d.eq_ignore_ascii_case("BINARY("))
    }

    /// 型名だけの基本の型
    pub fn plain(ty: DataType) -> TypeInfo {
        TypeInfo {
            int_bits: 64,
            prec: 38,
            scale: 0,
            display: ty.to_string(),
            ..Default::default()
        }
    }

    pub(crate) fn int_range(&self) -> (i128, i128) {
        let b = self.int_bits.clamp(8, 64) as u32;
        if self.unsigned {
            (0, (1i128 << b) - 1)
        } else {
            (-(1i128 << (b - 1)), (1i128 << (b - 1)) - 1)
        }
    }
}

/// MySQL が表示に使う型名（別名を正式な名前に）
fn canonical_type_name(up: &str) -> &str {
    match up {
        "INTEGER" => "INT",
        "BOOL" | "BOOLEAN" => "TINYINT",
        "DEC" | "NUMERIC" | "FIXED" => "DECIMAL",
        "REAL" => "DOUBLE",
        "NCHAR" => "CHAR",
        "NVARCHAR" => "VARCHAR",
        u => u,
    }
}

/// 1 つの値
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Real(f64),
    Decimal(Decimal),
    Text(String),
    Bool(bool),
    /// 1970-01-01 からの日数
    Date(i64),
    /// 現地時間のそのままの値（マイクロ秒）
    DateTime(i64),
    /// 0 時からのマイクロ秒
    Time(i64),
    Blob(Vec<u8>),
    /// 正規化した JSON の文字列
    Json(String),
}

/// 日時・時刻を、秒の小数を fsp 桁ちょうどにした文字にする（MySQL の列の表示と同じ）。日時でなければ None
pub fn temporal_text(v: &Value, fsp: u8) -> Option<String> {
    if !matches!(v, Value::DateTime(_) | Value::Time(_)) || fsp > 6 {
        return None;
    }
    let s = v.to_string();
    let (head, frac) = s.split_once('.').unwrap_or((s.as_str(), ""));
    if fsp == 0 {
        return Some(head.to_string());
    }
    let f: String = frac.chars().chain(std::iter::repeat('0')).take(fsp as usize).collect();
    Some(format!("{head}.{f}"))
}

/// 文字列を数として読む（"12"→INT、"1.5"→DECIMAL、"1e3"→DOUBLE）
pub fn parse_number(s: &str) -> Option<Value> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(i) = t.parse::<i64>() {
        return Some(Value::Int(i));
    }
    if t.contains(['e', 'E']) {
        return t.parse::<f64>().ok().filter(|f| f.is_finite()).map(Value::Real);
    }
    Decimal::parse(t).map(Value::Decimal)
}

/// 文字列の比べ方：大文字・小文字と全角・半角の英数字を区別しない（MySQL の既定に近い）
/// 半角カナ（U+FF66〜U+FF9D）を全角カナにする表
const HALF_KANA: &str = "ヲァィゥェォャュョッーアイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワン";

/// 比べるための形にする 1 文字分（次の文字が濁点・半濁点なら合わせる）。(文字, 使った文字の数)
fn fold_one(c: char, next: Option<char>) -> (char, usize) {
    let u = c as u32;
    let (mut c, mut used) = (c, 1);
    match u {
        // 全角の英数字・記号を半角に、全角の空白を半角に
        0xFF01..=0xFF5E => c = char::from_u32(u - 0xFEE0).unwrap_or(c),
        0x3000 => c = ' ',
        // 半角カナを全角に（ｶﾞ → ガ、ﾊﾟ → パ）
        0xFF66..=0xFF9D => {
            c = HALF_KANA.chars().nth((u - 0xFF66) as usize).unwrap_or(c);
            let k = c as u32;
            let voiced = matches!(k, 0x30AB..=0x30C8 | 0x30CF..=0x30DB) && !matches!(k, 0x30C3);
            match next {
                Some('\u{FF9E}') if k == 0x30A6 => (c, used) = ('\u{30F4}', 2),
                Some('\u{FF9E}') if voiced => (c, used) = (char::from_u32(k + 1).unwrap_or(c), 2),
                Some('\u{FF9F}') if matches!(k, 0x30CF..=0x30DB) && (k - 0x30CF).is_multiple_of(3) => {
                    (c, used) = (char::from_u32(k + 2).unwrap_or(c), 2)
                }
                _ => {}
            }
        }
        0xFF61 => c = '。',
        0xFF62 => c = '「',
        0xFF63 => c = '」',
        0xFF64 => c = '、',
        0xFF65 => c = '・',
        0xFF9E => c = '゛',
        0xFF9F => c = '゜',
        _ => {}
    }
    // カタカナをひらがなに（ァ〜ヶ）
    let k = c as u32;
    if (0x30A1..=0x30F6).contains(&k) {
        c = char::from_u32(k - 0x60).unwrap_or(c);
    }
    (c, used)
}

/// 比べるための形（大文字・小文字、全角・半角の英数字、ひらがな・カタカナ、半角カナを区別しない）
pub fn fold_chars(s: &str) -> impl Iterator<Item = char> + '_ {
    let mut it = s.chars().peekable();
    let mut extra: Option<std::char::ToLowercase> = None;
    std::iter::from_fn(move || {
        if let Some(x) = extra.as_mut() {
            if let Some(c) = x.next() {
                return Some(c);
            }
            extra = None;
        }
        let c = it.next()?;
        // ASCII は速く（よくある）
        if c.is_ascii() {
            return Some(c.to_ascii_lowercase());
        }
        let (f, used) = fold_one(c, it.peek().copied());
        if used == 2 {
            it.next();
        }
        // かな・漢字などには大文字・小文字が無いので表を引かない
        if f.is_ascii() || (0x2E80..=0xFE4F).contains(&(f as u32)) {
            return Some(f.to_ascii_lowercase());
        }
        let mut lo = f.to_lowercase();
        let first = lo.next();
        if lo.len() > 0 {
            extra = Some(lo);
        }
        first
    })
}

/// fold と同じ形にし、それぞれの文字が元の何文字目から来たかも返す（INSTR などの位置用）
pub fn fold_with_map(s: &str) -> (Vec<char>, Vec<usize>) {
    let cs: Vec<char> = s.chars().collect();
    let (mut out, mut map) = (Vec::with_capacity(cs.len()), Vec::with_capacity(cs.len()));
    let mut i = 0;
    while i < cs.len() {
        let (c, used) = fold_one(cs[i], cs.get(i + 1).copied());
        for l in c.to_lowercase() {
            out.push(l);
            map.push(i);
        }
        i += used;
    }
    (out, map)
}

pub fn fold(s: &str) -> String {
    if fold_is_identity(s) {
        return s.to_string();
    }
    fold_chars(s).collect()
}

/// 比べる形にしても変わらない文字列か（大文字・全角英数・カタカナ・半角カナなどを含まない）。
/// 漢字・ひらがな・小文字の英数字だけの文字列は、変換を通さずにそのまま使える
pub fn fold_is_identity(s: &str) -> bool {
    s.chars().all(|c| {
        let u = c as u32;
        if u < 0x80 {
            return !c.is_ascii_uppercase();
        }
        // ひらがな・CJK 記号（全角の空白を除く）・漢字・ハングル
        (0x3001..=0x309F).contains(&u) || (0x3400..=0x4DBF).contains(&u) || (0x4E00..=0x9FFF).contains(&u) || (0xAC00..=0xD7A3).contains(&u)
    })
}

pub fn text_cmp(a: &str, b: &str) -> Ordering {
    fold_chars(a).cmp(fold_chars(b))
}

enum Num {
    I(i64),
    D(Decimal),
    F(f64),
}

/// 文字の先頭の数の部分（'12abc' → 12、'a:4' → 0。MySQL が文字を数として比べるとき）
pub(crate) fn text_prefix_f64(t: &str) -> f64 {
    let t = t.trim_start();
    let b = t.as_bytes();
    let mut end = 0;
    if end < b.len() && (b[end] == b'-' || b[end] == b'+') {
        end += 1;
    }
    let digits = end;
    while end < b.len() && b[end].is_ascii_digit() {
        end += 1;
    }
    if end < b.len() && b[end] == b'.' {
        end += 1;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
    }
    if end > digits && end < b.len() && (b[end] == b'e' || b[end] == b'E') {
        let mut e = end + 1;
        if e < b.len() && (b[e] == b'-' || b[e] == b'+') {
            e += 1;
        }
        if e < b.len() && b[e].is_ascii_digit() {
            while e < b.len() && b[e].is_ascii_digit() {
                e += 1;
            }
            end = e;
        }
    }
    t[..end].parse().unwrap_or(0.0)
}

fn num_of(v: &Value) -> Option<Num> {
    match v {
        Value::Int(i) => Some(Num::I(*i)),
        Value::Bool(b) => Some(Num::I(*b as i64)),
        Value::Decimal(d) => Some(Num::D(*d)),
        Value::Real(r) => Some(Num::F(*r)),
        Value::Text(t) => num_of(&parse_number(t)?),
        Value::Json(j) => num_of(&json_scalar(j)?),
        _ => None,
    }
}

fn num_cmp(a: Num, b: Num) -> Option<Ordering> {
    let f = |n: &Num| match n {
        Num::I(i) => *i as f64,
        Num::D(d) => d.to_f64(),
        Num::F(x) => *x,
    };
    let d = |n: &Num| match n {
        Num::I(i) => Decimal::from_i64(*i),
        Num::D(d) => *d,
        Num::F(_) => unreachable!(),
    };
    match (&a, &b) {
        (Num::I(x), Num::I(y)) => Some(x.cmp(y)),
        (Num::F(_), _) | (_, Num::F(_)) => f(&a).partial_cmp(&f(&b)),
        _ => Some(d(&a).cmp_dec(&d(&b))),
    }
}

/// JSON のスカラー（数・文字列・真偽・null）を普通の値にする。配列・オブジェクトは None。
pub fn json_scalar(text: &str) -> Option<Value> {
    match json::parse(text).ok()? {
        json::Json::Null => Some(Value::Null),
        json::Json::Bool(b) => Some(Value::Bool(b)),
        json::Json::Int(i) => Some(Value::Int(i)),
        json::Json::Float(f) => Some(Value::Real(f)),
        json::Json::Str(s) => Some(Value::Text(s)),
        _ => None,
    }
}

/// 値を JSON にする
pub fn to_json(v: &Value) -> json::Json {
    match v {
        Value::Null => json::Json::Null,
        Value::Bool(b) => json::Json::Bool(*b),
        Value::Int(i) => json::Json::Int(*i),
        Value::Real(r) => json::Json::Float(*r),
        Value::Decimal(d) => match d.normalize() {
            n if n.s == 0 && n.m.abs() < i64::MAX as i128 => json::Json::Int(n.m as i64),
            n => json::Json::Float(n.to_f64()),
        },
        Value::Json(t) => json::parse(t).unwrap_or(json::Json::Null),
        v => json::Json::Str(v.to_string()),
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Int(_) => "INT",
            Value::Real(_) => "DOUBLE",
            Value::Decimal(_) => "DECIMAL",
            Value::Text(_) => "TEXT",
            Value::Bool(_) => "BOOL",
            Value::Date(_) => "DATE",
            Value::DateTime(_) => "DATETIME",
            Value::Time(_) => "TIME",
            Value::Blob(_) => "BLOB",
            Value::Json(_) => "JSON",
        }
    }

    /// SQL に書くときの形（文字列は '...' で囲む）
    pub fn to_sql(&self) -> String {
        match self {
            Value::Text(_) | Value::Date(_) | Value::DateTime(_) | Value::Time(_) | Value::Json(_) => {
                format!("'{}'", self.to_string().replace('\'', "''"))
            }
            Value::Blob(b) => format!("X'{}'", hex(b)),
            v => v.to_string(),
        }
    }

    pub fn is_numeric(&self) -> bool {
        matches!(self, Value::Int(_) | Value::Real(_) | Value::Decimal(_))
    }

    /// 比べる。比べられないときは None。NULL も None。
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        use Value::*;
        match (self, other) {
            (Int(a), Int(b)) => Some(a.cmp(b)),
            (Null, _) | (_, Null) => None,
            (Text(a), Text(b)) => Some(text_cmp(a, b)),
            (Bool(a), Bool(b)) => Some(a.cmp(b)),
            (Blob(a), Blob(b)) => Some(a.cmp(b)),
            (Blob(a), Text(b)) => Some(a.as_slice().cmp(b.as_bytes())),
            (Text(a), Blob(b)) => Some(a.as_bytes().cmp(b.as_slice())),
            (Date(a), Date(b)) | (DateTime(a), DateTime(b)) | (Time(a), Time(b)) => Some(a.cmp(b)),
            (Date(a), DateTime(b)) => Some((a * DAY_US).cmp(b)),
            (DateTime(a), Date(b)) => Some(a.cmp(&(b * DAY_US))),
            (Date(_) | DateTime(_) | Time(_), Text(t)) => {
                let o = match self {
                    Date(_) if !t.contains(':') => Date(time::parse_date(t)?),
                    Date(_) | DateTime(_) => DateTime(time::parse_datetime(t)?),
                    _ => Time(time::parse_time(t)?),
                };
                self.compare(&o)
            }
            (Text(_), Date(_) | DateTime(_) | Time(_)) => other.compare(self).map(Ordering::reverse),
            (Json(a), Json(b)) => match (json_scalar(a), json_scalar(b)) {
                (Some(x), Some(y)) => x.compare(&y),
                _ => (a == b).then_some(Ordering::Equal),
            },
            // 配列・オブジェクトと普通の値は「等しくない」（MySQL と同じくエラーにはしない）
            (Json(a), x) => match json_scalar(a) {
                Some(v) => v.compare(x),
                None => Some(Ordering::Greater),
            },
            (x, Json(b)) => match json_scalar(b) {
                Some(v) => x.compare(&v),
                None => Some(Ordering::Less),
            },
            // 文字と数：数として読めなければ、先頭の数の部分（無ければ 0）で比べる（MySQL と同じ）
            (Text(t), Int(_) | Real(_) | Decimal(_) | Bool(_)) => num_cmp(num_of(self).unwrap_or(Num::F(text_prefix_f64(t))), num_of(other)?),
            (Int(_) | Real(_) | Decimal(_) | Bool(_), Text(t)) => num_cmp(num_of(self)?, num_of(other).unwrap_or(Num::F(text_prefix_f64(t)))),
            _ => num_cmp(num_of(self)?, num_of(other)?),
        }
    }

    /// 型を変える（長さや桁の検査はしない）。変えられないときは None。
    pub fn coerce(self, ty: DataType) -> Option<Value> {
        use Value::*;
        if let Null = self {
            return Some(Null);
        }
        Some(match ty {
            DataType::Int => match self {
                Int(i) => Int(i),
                Bool(b) => Int(b as i64),
                Real(r) if r.is_finite() && r.abs() < 9.2e18 => Int(r.round() as i64),
                Decimal(d) => Int(d.round_i64()?),
                Text(t) => parse_number(&t)?.coerce(ty)?,
                Json(j) => json_scalar(&j)?.coerce(ty)?,
                _ => return None,
            },
            DataType::Real => match self {
                Int(i) => Real(i as f64),
                Bool(b) => Real(b as i64 as f64),
                Real(r) => Real(r),
                Decimal(d) => Real(d.to_f64()),
                Text(t) => parse_number(&t)?.coerce(ty)?,
                Json(j) => json_scalar(&j)?.coerce(ty)?,
                _ => return None,
            },
            DataType::Decimal => match self {
                Int(i) => Decimal(crate::decimal::Decimal::from_i64(i)),
                Bool(b) => Decimal(crate::decimal::Decimal::from_i64(b as i64)),
                Real(r) => Decimal(crate::decimal::Decimal::from_f64(r)?),
                Decimal(d) => Decimal(d),
                Text(t) => parse_number(&t)?.coerce(ty)?,
                Json(j) => json_scalar(&j)?.coerce(ty)?,
                _ => return None,
            },
            DataType::Text => match self {
                Text(t) => Text(t),
                Blob(b) => Text(String::from_utf8(b).ok()?),
                v => Text(v.to_string()),
            },
            DataType::Bool => match self {
                Bool(b) => Bool(b),
                Int(i @ (0 | 1)) => Bool(i == 1),
                Text(t) => match t.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" => Bool(true),
                    "false" | "0" => Bool(false),
                    _ => return None,
                },
                _ => return None,
            },
            DataType::Date => match self {
                Date(d) => Date(d),
                DateTime(n) => Date(n.div_euclid(DAY_US)),
                Text(t) => Date(time::parse_date(&t)?),
                // 20261207 のような数
                Int(i) if i >= 10000101 => Date(time::parse_date(&i.to_string())?),
                _ => return None,
            },
            DataType::DateTime => match self {
                DateTime(n) => DateTime(n),
                Date(d) => DateTime(d * DAY_US),
                Text(t) => DateTime(time::parse_datetime(&t)?),
                Int(i) if i >= 10000101 => DateTime(time::parse_datetime(&i.to_string())?),
                _ => return None,
            },
            DataType::Time => match self {
                Time(t) => Time(t),
                DateTime(n) => Time(n.rem_euclid(DAY_US)),
                Text(t) => Time(time::parse_time(&t)?),
                _ => return None,
            },
            DataType::Blob => match self {
                Blob(b) => Blob(b),
                Text(t) => Blob(crate::lexer::raw_bytes(&t)),
                v => Blob(v.to_string().into_bytes()),
            },
            DataType::Json => match self {
                Json(j) => Json(j),
                Text(t) => Json(json::parse(&t).ok()?.text()),
                v => Json(to_json(&v).text()),
            },
        })
    }

    /// 列の型に合わせ、長さ・桁・範囲・選択肢を確かめる。合わなければ理由を返す。
    pub fn fit(self, ty: DataType, info: &TypeInfo) -> std::result::Result<Value, String> {
        let shown = self.to_sql();
        // 厳格モードでないとき（WordPress などが外して使う）に読み替えるための、元の文字
        let text = match (&self, ty) {
            (Value::Text(t), DataType::Int | DataType::Decimal | DataType::Real | DataType::Date | DataType::DateTime) => Some(t.clone()),
            _ => None,
        };
        let from_text = text.is_some();
        let v = match self.coerce(ty) {
            Some(v) => v,
            // 厳格モードでなければ、MySQL と同じく読める形にして警告（数は先頭の数の部分・無ければ 0、日付はゼロの日付）
            None if text.is_some() && !strict_mode() => {
                let t = text.unwrap_or_default();
                crate::eval::WARNINGS.with(|w| {
                    w.borrow_mut().push(format!("Incorrect {} value: '{t}' for column（厳格モードでないので読める値にしました）", info.display.to_lowercase()))
                });
                let lenient = match ty {
                    DataType::Date => Value::Date(time::ZERO_DAYS),
                    DataType::DateTime => Value::DateTime(time::ZERO_DT),
                    DataType::Int => Value::Int(text_prefix_f64(&t).round() as i64),
                    _ => Value::Real(text_prefix_f64(&t)),
                };
                lenient.coerce(ty).ok_or_else(|| format!("{} 型です。{shown} は入れられません", info.display))?
            }
            None => return Err(format!("{} 型です。{shown} は入れられません", info.display)),
        };
        // ゼロの日付は、厳格モードで NO_ZERO_DATE のときだけ断る（MySQL と同じ。WordPress は外して使う）
        if matches!(v, Value::Date(time::ZERO_DAYS) | Value::DateTime(time::ZERO_DT)) && strict_mode() && sql_mode_has("NO_ZERO_DATE") {
            return Err(format!("Incorrect {} value: {shown}（ゼロの日付です。sql_mode から NO_ZERO_DATE を外すと入れられます）", info.display));
        }
        Ok(match v {
            // YEAR：2 桁の年は 1970〜2069 に読み替える（MySQL と同じ。数の 0 は 0000、文字の '0'・'00' は 2000）
            Value::Int(i) if ty == DataType::Int && info.is_year() => {
                let y = match i {
                    0 if from_text => 2000,
                    1..=69 => 2000 + i,
                    70..=99 => 1900 + i,
                    _ => i,
                };
                if y != 0 && !(1901..=2155).contains(&y) {
                    return Err(format!("YEAR の範囲（1901〜2155）を超えています（{i}）"));
                }
                Value::Int(y)
            }
            Value::Int(i) if ty == DataType::Int => {
                let (lo, hi) = info.int_range();
                if (i as i128) < lo || (i as i128) > hi {
                    return Err(format!("{} の範囲（{lo}〜{hi}）を超えています（{i}）", info.display));
                }
                v
            }
            Value::Decimal(d) => {
                if info.unsigned && d.m < 0 {
                    return Err(format!("{shown} は {} の範囲を超えています", info.display));
                }
                let r = d.rescale(info.scale).ok_or_else(|| format!("{shown} は {} に入りません", info.display))?;
                if r.int_digits() > info.prec.saturating_sub(info.scale) as u32 {
                    return Err(format!("{shown} は {} の範囲を超えています", info.display));
                }
                Value::Decimal(r)
            }
            Value::Text(t) => {
                if !info.enums.is_empty() && info.display.get(..4).is_some_and(|d| d.eq_ignore_ascii_case("SET(")) {
                    // SET：カンマ区切りの組み合わせ。選択肢の順に並べ直し、重なりは 1 つにする
                    let mut hit = vec![false; info.enums.len()];
                    for part in t.split(',').filter(|p| !p.is_empty()) {
                        match info.enums.iter().position(|e| e.eq_ignore_ascii_case(part)) {
                            Some(i) => hit[i] = true,
                            None => return Err(format!("{} の選択肢にありません（{part}）", info.display)),
                        }
                    }
                    let v: Vec<&str> = info.enums.iter().zip(&hit).filter(|(_, h)| **h).map(|(e, _)| e.as_str()).collect();
                    return Ok(Value::Text(v.join(",")));
                }
                if !info.enums.is_empty() {
                    match info.enums.iter().find(|e| e.eq_ignore_ascii_case(&t)) {
                        Some(e) => return Ok(Value::Text(e.clone())),
                        None => return Err(format!("{} の選択肢にありません（{shown}）", info.display)),
                    }
                }
                let mut t = t;
                if let Some(n) = info.len
                    && t.chars().count() > n as usize
                {
                    if strict_mode() {
                        return Err(format!("{} 文字までです（{} 文字）", n, t.chars().count()));
                    }
                    t = t.chars().take(n as usize).collect();
                    truncated(&info.display);
                }
                if let Some(n) = info.byte_limit()
                    && t.len() > n
                {
                    if strict_mode() {
                        return Err(format!("{} は {} バイトまでです（{} バイト）", info.display, n, t.len()));
                    }
                    let mut cut = n;
                    while !t.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    t.truncate(cut);
                    truncated(&info.display);
                }
                Value::Text(t)
            }
            Value::Blob(mut b) => {
                if let Some(n) = info.len.map(|n| n as usize).or(info.byte_limit())
                    && b.len() > n
                {
                    if strict_mode() {
                        return Err(format!("{} は {} バイトまでです（{} バイト）", info.display, n, b.len()));
                    }
                    b.truncate(n);
                    truncated(&info.display);
                }
                // BINARY(n) は 0x00 で埋める（MySQL と同じ）
                if info.fixed_binary()
                    && let Some(n) = info.len
                    && b.len() < n as usize
                {
                    b.resize(n as usize, 0);
                }
                Value::Blob(b)
            }
            Value::DateTime(n) | Value::Time(n) if info.fsp < 6 => {
                // 秒の小数を列の桁数に丸める
                let unit = 10i64.pow(6 - info.fsp as u32);
                let r = (n as f64 / unit as f64).round() as i64 * unit;
                if ty == DataType::Time { Value::Time(r) } else { Value::DateTime(r) }
            }
            v => v,
        })
    }
}

/// sql_mode に STRICT_TRANS_TABLES か STRICT_ALL_TABLES があるか（既定はある）
fn sql_mode_has(flag: &str) -> bool {
    crate::infoschema::sys_var("sql_mode").is_some_and(|v| v.to_string().to_ascii_uppercase().split(',').any(|f| f.trim() == flag))
}

fn strict_mode() -> bool {
    crate::infoschema::sys_var("sql_mode").is_none_or(|v| v.to_string().to_ascii_uppercase().contains("STRICT_"))
}

/// 厳密でないときに長すぎる値を切り詰めた：警告を残す（MySQL の 1265）
fn truncated(ty: &str) {
    crate::eval::WARNINGS.with(|w| w.borrow_mut().push(format!("Data truncated（{ty} に入るように切り詰めました）")));
}

fn fmt_real(r: f64) -> String {
    if r.is_nan() {
        return "NaN".into();
    }
    if r.is_infinite() {
        return if r > 0.0 { "inf".into() } else { "-inf".into() };
    }
    let a = r.abs();
    if a != 0.0 && !(1e-5..1e15).contains(&a) {
        format!("{r:e}")
    } else {
        format!("{r}")
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Real(r) => f.write_str(&fmt_real(*r)),
            Value::Decimal(d) => write!(f, "{d}"),
            Value::Text(s) | Value::Json(s) => f.write_str(s),
            Value::Bool(b) => f.write_str(if *b { "TRUE" } else { "FALSE" }),
            Value::Date(d) => f.write_str(&time::format_date(*d)),
            Value::DateTime(n) => f.write_str(&time::format_datetime(*n)),
            Value::Time(t) => f.write_str(&time::format_time(*t)),
            Value::Blob(b) => match std::str::from_utf8(b) {
                Ok(s) => f.write_str(s),
                Err(_) => write!(f, "0x{}", hex(b)),
            },
        }
    }
}

/// 並べ替え用の比較。NULL がいちばん小さい。
pub fn sort_cmp(a: &Value, b: &Value) -> Ordering {
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Int(_) | Value::Real(_) | Value::Decimal(_) => 2,
            Value::Date(_) | Value::DateTime(_) | Value::Time(_) => 3,
            Value::Text(_) | Value::Json(_) => 4,
            Value::Blob(_) => 5,
        }
    }
    a.compare(b).unwrap_or_else(|| rank(a).cmp(&rank(b)))
}

// ---------- 行をバイト列にする / 戻す ----------
// 各値は「種類 1 バイト + 中身」。
// 0=NULL 1=INT(8) 2=DOUBLE(8) 3=TEXT(長さ4+UTF-8) 4=BOOL(1) 5=DECIMAL(16+桁1)
// 6=DATE(8) 7=DATETIME(8) 8=TIME(8) 9=BLOB(長さ4+中身) 10=JSON(長さ4+UTF-8)

fn put_bytes(out: &mut Vec<u8>, tag: u8, b: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

pub fn encode_row(vals: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in vals {
        match v {
            Value::Null => out.push(0),
            Value::Int(i) => {
                out.push(1);
                out.extend_from_slice(&i.to_le_bytes());
            }
            Value::Real(r) => {
                out.push(2);
                out.extend_from_slice(&r.to_le_bytes());
            }
            Value::Text(s) => put_bytes(&mut out, 3, s.as_bytes()),
            Value::Bool(b) => {
                out.push(4);
                out.push(*b as u8);
            }
            Value::Decimal(d) => {
                out.push(5);
                out.extend_from_slice(&d.m.to_le_bytes());
                out.push(d.s);
            }
            Value::Date(n) | Value::DateTime(n) | Value::Time(n) => {
                out.push(match v {
                    Value::Date(_) => 6,
                    Value::DateTime(_) => 7,
                    _ => 8,
                });
                out.extend_from_slice(&n.to_le_bytes());
            }
            Value::Blob(b) => put_bytes(&mut out, 9, b),
            Value::Json(s) => put_bytes(&mut out, 10, s.as_bytes()),
        }
    }
    out
}

pub fn decode_row(buf: &[u8], ncols: usize) -> Result<Vec<Value>> {
    decode_row_some(buf, ncols, None)
}

/// need が false の列は読み飛ばして NULL にする（使わない列の文字列を作らない）
pub fn decode_row_some(buf: &[u8], ncols: usize, need: Option<&[bool]>) -> Result<Vec<Value>> {
    let mut vals = Vec::with_capacity(ncols);
    decode_row_into(buf, ncols, need, &mut vals)?;
    Ok(vals)
}

/// decode_row_some の、置き場を使い回す形（vals は空にしてから入れる）
pub fn decode_row_into(buf: &[u8], ncols: usize, need: Option<&[bool]>, vals: &mut Vec<Value>) -> Result<()> {
    vals.clear();
    let corrupt = || DbError::Corrupt("行データを読めません".into());
    let mut p = 0usize;
    let take = |n: usize, p: &mut usize| -> Result<&[u8]> {
        let s = buf.get(*p..*p + n).ok_or_else(corrupt)?;
        *p += n;
        Ok(s)
    };
    for col in 0..ncols {
        let tag = take(1, &mut p)?[0];
        if need.is_some_and(|n| !n.get(col).copied().unwrap_or(true)) {
            let skip = match tag {
                0 => 0,
                1 | 2 | 6..=8 => 8,
                4 => 1,
                5 => 17,
                3 | 9 | 10 => 4 + u32::from_le_bytes(take(4, &mut p)?.try_into().unwrap()) as usize,
                _ => return Err(corrupt()),
            };
            if matches!(tag, 3 | 9 | 10) {
                take(skip - 4, &mut p)?;
            } else {
                take(skip, &mut p)?;
            }
            vals.push(Value::Null);
            continue;
        }
        let v = match tag {
            0 => Value::Null,
            1 => Value::Int(i64::from_le_bytes(take(8, &mut p)?.try_into().unwrap())),
            2 => Value::Real(f64::from_le_bytes(take(8, &mut p)?.try_into().unwrap())),
            4 => Value::Bool(take(1, &mut p)?[0] != 0),
            5 => {
                let m = i128::from_le_bytes(take(16, &mut p)?.try_into().unwrap());
                let s = take(1, &mut p)?[0];
                Value::Decimal(Decimal::new(m, s))
            }
            6..=8 => {
                let n = i64::from_le_bytes(take(8, &mut p)?.try_into().unwrap());
                match tag {
                    6 => Value::Date(n),
                    7 => Value::DateTime(n),
                    _ => Value::Time(n),
                }
            }
            3 | 9 | 10 => {
                let len = u32::from_le_bytes(take(4, &mut p)?.try_into().unwrap()) as usize;
                let bytes = take(len, &mut p)?.to_vec();
                match tag {
                    9 => Value::Blob(bytes),
                    3 => Value::Text(String::from_utf8(bytes).map_err(|_| corrupt())?),
                    _ => Value::Json(String::from_utf8(bytes).map_err(|_| corrupt())?),
                }
            }
            _ => return Err(corrupt()),
        };
        vals.push(v);
    }
    Ok(())
}
