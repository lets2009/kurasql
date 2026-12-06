use crate::error::{DbError, Result};
use std::cmp::Ordering;
use std::fmt;

/// 列の型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Int,
    Real,
    Text,
    Bool,
}

impl DataType {
    /// SQL の型名から型を決める。MySQL でよく使う名前も受け付ける。
    pub fn from_name(s: &str) -> Option<DataType> {
        match s.to_ascii_uppercase().as_str() {
            "INT" | "INTEGER" | "BIGINT" | "SMALLINT" | "TINYINT" | "MEDIUMINT" => {
                Some(DataType::Int)
            }
            "REAL" | "FLOAT" | "DOUBLE" | "DECIMAL" | "NUMERIC" => Some(DataType::Real),
            "TEXT" | "VARCHAR" | "CHAR" | "STRING" => Some(DataType::Text),
            "BOOL" | "BOOLEAN" => Some(DataType::Bool),
            _ => None,
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            DataType::Int => 1,
            DataType::Real => 2,
            DataType::Text => 3,
            DataType::Bool => 4,
        }
    }

    pub fn from_u8(b: u8) -> Option<DataType> {
        match b {
            1 => Some(DataType::Int),
            2 => Some(DataType::Real),
            3 => Some(DataType::Text),
            4 => Some(DataType::Bool),
            _ => None,
        }
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            DataType::Int => "INT",
            DataType::Real => "REAL",
            DataType::Text => "TEXT",
            DataType::Bool => "BOOL",
        };
        f.write_str(s)
    }
}

/// 1 つの値
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Bool(bool),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Int(_) => "INT",
            Value::Real(_) => "REAL",
            Value::Text(_) => "TEXT",
            Value::Bool(_) => "BOOL",
        }
    }

    /// SQL に書くときの形（文字列は '...' で囲む）
    pub fn to_sql(&self) -> String {
        match self {
            Value::Text(s) => format!("'{}'", s.replace('\'', "''")),
            v => v.to_string(),
        }
    }

    /// 比べる。型が違って比べられないときは None。NULL も None。
    pub fn compare(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Int(a), Value::Real(b)) => (*a as f64).partial_cmp(b),
            (Value::Real(a), Value::Int(b)) => a.partial_cmp(&(*b as f64)),
            (Value::Real(a), Value::Real(b)) => a.partial_cmp(b),
            (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }

    /// 列の型に合わせる。合わせられないときは None。
    pub fn coerce(self, ty: DataType) -> Option<Value> {
        match (self, ty) {
            (Value::Null, _) => Some(Value::Null),
            (Value::Int(i), DataType::Int) => Some(Value::Int(i)),
            (Value::Int(i), DataType::Real) => Some(Value::Real(i as f64)),
            (Value::Real(f), DataType::Real) => Some(Value::Real(f)),
            (Value::Real(f), DataType::Int)
                if f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 =>
            {
                Some(Value::Int(f as i64))
            }
            (Value::Text(s), DataType::Text) => Some(Value::Text(s)),
            (Value::Bool(b), DataType::Bool) => Some(Value::Bool(b)),
            (Value::Int(i @ (0 | 1)), DataType::Bool) => Some(Value::Bool(i == 1)),
            (Value::Bool(b), DataType::Int) => Some(Value::Int(b as i64)),
            _ => None,
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Real(r) => write!(f, "{r:?}"),
            Value::Text(s) => f.write_str(s),
            Value::Bool(b) => f.write_str(if *b { "TRUE" } else { "FALSE" }),
        }
    }
}

/// 並べ替え用の比較。NULL がいちばん小さい。
pub fn sort_cmp(a: &Value, b: &Value) -> Ordering {
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Int(_) | Value::Real(_) => 2,
            Value::Text(_) => 3,
        }
    }
    a.compare(b).unwrap_or_else(|| rank(a).cmp(&rank(b)))
}

// ---- 行をバイト列にする / 戻す ----
// 各値は「種類 1 バイト + 中身」。0=NULL 1=INT(8) 2=REAL(8) 3=TEXT(長さ4+UTF-8) 4=BOOL(1)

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
            Value::Text(s) => {
                out.push(3);
                out.extend_from_slice(&(s.len() as u32).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
            Value::Bool(b) => {
                out.push(4);
                out.push(*b as u8);
            }
        }
    }
    out
}

pub fn decode_row(buf: &[u8], ncols: usize) -> Result<Vec<Value>> {
    let corrupt = || DbError::Corrupt("行データを読めません".into());
    let mut p = 0usize;
    let mut vals = Vec::with_capacity(ncols);
    for _ in 0..ncols {
        let tag = *buf.get(p).ok_or_else(corrupt)?;
        p += 1;
        let v = match tag {
            0 => Value::Null,
            1 | 2 => {
                let b: [u8; 8] = buf.get(p..p + 8).ok_or_else(corrupt)?.try_into().unwrap();
                p += 8;
                if tag == 1 {
                    Value::Int(i64::from_le_bytes(b))
                } else {
                    Value::Real(f64::from_le_bytes(b))
                }
            }
            3 => {
                let lb: [u8; 4] = buf.get(p..p + 4).ok_or_else(corrupt)?.try_into().unwrap();
                p += 4;
                let len = u32::from_le_bytes(lb) as usize;
                let bytes = buf.get(p..p + len).ok_or_else(corrupt)?;
                p += len;
                Value::Text(String::from_utf8(bytes.to_vec()).map_err(|_| corrupt())?)
            }
            4 => {
                let b = *buf.get(p).ok_or_else(corrupt)?;
                p += 1;
                Value::Bool(b != 0)
            }
            _ => return Err(corrupt()),
        };
        vals.push(v);
    }
    Ok(vals)
}
