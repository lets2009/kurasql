//! JSON_TABLE(式, '$パス' COLUMNS (...))：JSON を表の行にする
use crate::ast::{JsonTable, JtColumn, JtOn};
use crate::error::{exec_err, Result};
use crate::json::{self, Json};
use crate::value::{DataType, Value};

/// 列の名前（NESTED の中も順に並べる）
pub fn headers(cols: &[JtColumn], out: &mut Vec<String>) {
    for c in cols {
        match c {
            JtColumn::Ordinality(n) => out.push(n.clone()),
            JtColumn::Path { name, .. } => out.push(name.clone()),
            JtColumn::Nested { columns, .. } => headers(columns, out),
        }
    }
}

fn width(cols: &[JtColumn]) -> usize {
    cols.iter()
        .map(|c| match c {
            JtColumn::Nested { columns, .. } => width(columns),
            _ => 1,
        })
        .sum()
}

fn matches<'a>(node: &'a Json, path: &str) -> Result<Vec<&'a Json>> {
    let p = json::parse_path(path).map_err(|m| crate::error::DbError::Exec(format!("JSON_TABLE のパス {path}：{m}")))?;
    let mut out = Vec::new();
    json::extract(node, &p, &mut out);
    Ok(out)
}

/// JSON の 1 つの値を列の型の値にする
fn to_value(j: &Json, ty: DataType, info: &crate::value::TypeInfo) -> std::result::Result<Value, String> {
    if ty == DataType::Json {
        return Ok(Value::Json(j.text()));
    }
    let v = match j {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Int(i) => Value::Int(*i),
        Json::Float(f) => Value::Real(*f),
        Json::Str(s) => Value::Text(s.clone()),
        Json::Arr(_) | Json::Obj(_) => return Err("配列・オブジェクトはこの型に入りません".into()),
    };
    v.fit(ty, info)
}

/// DEFAULT の値（MySQL と同じく JSON で書く：'"なし"'・'0'）
fn default_value(v: &Value, ty: DataType, info: &crate::value::TypeInfo) -> Result<Value> {
    let Value::Text(t) = v else { return Ok(v.clone().fit(ty, info).unwrap_or(Value::Null)) };
    let j = json::parse(t).map_err(|_| crate::error::DbError::Exec(format!("JSON_TABLE の DEFAULT {} は JSON で書いてください（文字なら '\"なし\"' のように）", v.to_sql())))?;
    to_value(&j, ty, info).map_err(crate::error::DbError::Exec)
}

/// 1 つの行の文脈（node）から、この段の列の行を作る。off は最初の列の位置
fn level(node: &Json, ord: i64, cols: &[JtColumn], off: usize, total: usize) -> Result<Vec<Vec<Value>>> {
    let mut base = vec![Value::Null; total];
    let mut pos = off;
    let mut nested: Vec<Vec<Vec<Value>>> = Vec::new();
    for c in cols {
        match c {
            JtColumn::Ordinality(_) => {
                base[pos] = Value::Int(ord);
                pos += 1;
            }
            JtColumn::Path { name, ty, info, path, exists, on_empty, on_error } => {
                let found = matches(node, path)?;
                base[pos] = if *exists {
                    Value::Int(!found.is_empty() as i64)
                } else if found.is_empty() {
                    match on_empty {
                        JtOn::Null => Value::Null,
                        JtOn::Default(v) => default_value(v, *ty, info)?,
                        JtOn::Error => return exec_err(format!("JSON_TABLE の列 {name}：{path} に値がありません")),
                    }
                } else {
                    let r = if found.len() > 1 { Err("値が 2 つ以上あります".to_string()) } else { to_value(found[0], *ty, info) };
                    match (r, on_error) {
                        (Ok(v), _) => v,
                        (Err(_), JtOn::Null) => Value::Null,
                        (Err(_), JtOn::Default(v)) => default_value(v, *ty, info)?,
                        (Err(m), JtOn::Error) => return exec_err(format!("JSON_TABLE の列 {name}：{m}")),
                    }
                };
                pos += 1;
            }
            JtColumn::Nested { path, columns } => {
                let mut rows = Vec::new();
                for (k, m) in matches(node, path)?.into_iter().enumerate() {
                    rows.extend(level(m, k as i64 + 1, columns, pos, total)?);
                }
                nested.push(rows);
                pos += width(columns);
            }
        }
    }
    // 兄弟の NESTED は 1 つずつ順に並べる（ほかの NESTED の列は NULL）。どれも空なら 1 行
    if nested.iter().all(|n| n.is_empty()) {
        return Ok(vec![base]);
    }
    let mut out = Vec::new();
    for rows in nested {
        for r in rows {
            let mut row = base.clone();
            for (i, v) in r.into_iter().enumerate() {
                if !v.is_null() {
                    row[i] = v;
                }
            }
            out.push(row);
        }
    }
    Ok(out)
}

/// 式の値（JSON の文字）から行を作る
pub fn rows(doc: &Value, jt: &JsonTable) -> Result<Vec<Vec<Value>>> {
    let text = match doc {
        Value::Null => return Ok(Vec::new()),
        Value::Json(t) | Value::Text(t) => t,
        v => return exec_err(format!("JSON_TABLE の 1 つ目は JSON にしてください（{}）", v.to_sql())),
    };
    let j = json::parse(text).map_err(|m| crate::error::DbError::Exec(format!("JSON_TABLE：JSON として読めません（{m}）")))?;
    let total = width(&jt.columns);
    let mut out = Vec::new();
    for (k, m) in matches(&j, &jt.path)?.into_iter().enumerate() {
        out.extend(level(m, k as i64 + 1, &jt.columns, 0, total)?);
    }
    Ok(out)
}
