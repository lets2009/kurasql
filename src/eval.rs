//! 式の計算
use crate::ast::{BinaryOp, Expr, UnaryOp, AGGREGATES};
use crate::catalog::Column;
use crate::error::{exec_err, DbError, Result};
use crate::value::Value;
use std::cmp::Ordering;

/// 式を計算するときの文脈
pub enum Ctx<'a> {
    /// テーブルなし（SELECT 1+1 など）
    None,
    /// 1 行について計算する
    Row(&'a [Column], &'a [Value]),
    /// 集計：複数行をまとめて計算する
    Agg(&'a [Column], &'a [Vec<Value>]),
}

/// WHERE を通るか（TRUE のときだけ通す。NULL は通さない）
pub fn is_true(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Int(i) => *i != 0,
        Value::Real(r) => *r != 0.0,
        _ => false,
    }
}

fn truth(v: &Value) -> Result<Option<bool>> {
    match v {
        Value::Null => Ok(None),
        Value::Bool(b) => Ok(Some(*b)),
        Value::Int(i) => Ok(Some(*i != 0)),
        Value::Real(r) => Ok(Some(*r != 0.0)),
        Value::Text(s) => exec_err(format!("文字列 '{s}' は真偽値として使えません")),
    }
}

pub fn eval(e: &Expr, ctx: &Ctx) -> Result<Value> {
    match e {
        Expr::Literal(v) => Ok(v.clone()),
        Expr::Column(name) => match ctx {
            Ctx::Row(cols, vals) => {
                let i = cols
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| DbError::Exec(format!("列 {name} がありません")))?;
                Ok(vals[i].clone())
            }
            Ctx::Agg(..) => exec_err(format!(
                "列 {name} は集計関数（COUNT・SUM など）の中でしか使えません（GROUP BY はまだありません）"
            )),
            Ctx::None => exec_err(format!("列 {name} を使うには FROM でテーブルを指定してください")),
        },
        Expr::Unary { op, expr } => {
            let v = eval(expr, ctx)?;
            match op {
                UnaryOp::Neg => match v {
                    Value::Null => Ok(Value::Null),
                    Value::Int(i) => i
                        .checked_neg()
                        .map(Value::Int)
                        .ok_or_else(|| DbError::Exec("整数の範囲を超えました".into())),
                    Value::Real(r) => Ok(Value::Real(-r)),
                    v => exec_err(format!("{} 型に - は使えません", v.type_name())),
                },
                UnaryOp::Not => Ok(match truth(&v)? {
                    None => Value::Null,
                    Some(b) => Value::Bool(!b),
                }),
            }
        }
        Expr::Binary { op, left, right } => match op {
            // AND・OR は NULL を含む 3 値の論理
            BinaryOp::And => {
                let a = truth(&eval(left, ctx)?)?;
                if a == Some(false) {
                    return Ok(Value::Bool(false));
                }
                let b = truth(&eval(right, ctx)?)?;
                Ok(match (a, b) {
                    (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                })
            }
            BinaryOp::Or => {
                let a = truth(&eval(left, ctx)?)?;
                if a == Some(true) {
                    return Ok(Value::Bool(true));
                }
                let b = truth(&eval(right, ctx)?)?;
                Ok(match (a, b) {
                    (_, Some(true)) => Value::Bool(true),
                    (Some(false), Some(false)) => Value::Bool(false),
                    _ => Value::Null,
                })
            }
            _ => binary(*op, eval(left, ctx)?, eval(right, ctx)?),
        },
        Expr::IsNull { expr, negated } => Ok(Value::Bool(eval(expr, ctx)?.is_null() != *negated)),
        Expr::Like {
            expr,
            pattern,
            negated,
        } => {
            let v = eval(expr, ctx)?;
            let p = eval(pattern, ctx)?;
            if v.is_null() || p.is_null() {
                return Ok(Value::Null);
            }
            Ok(Value::Bool(like(&v.to_string(), &p.to_string()) != *negated))
        }
        Expr::Function { name, args, star } => call(name, args, *star, ctx),
    }
}

fn binary(op: BinaryOp, a: Value, b: Value) -> Result<Value> {
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    match op {
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            let o = a.compare(&b).ok_or_else(|| {
                DbError::Exec(format!(
                    "{} と {} は比べられません（{} と {}）",
                    a.type_name(),
                    b.type_name(),
                    a.to_sql(),
                    b.to_sql()
                ))
            })?;
            Ok(Value::Bool(match op {
                BinaryOp::Eq => o == Ordering::Equal,
                BinaryOp::Ne => o != Ordering::Equal,
                BinaryOp::Lt => o == Ordering::Less,
                BinaryOp::Le => o != Ordering::Greater,
                BinaryOp::Gt => o == Ordering::Greater,
                _ => o != Ordering::Less,
            }))
        }
        BinaryOp::Concat => Ok(Value::Text(format!("{a}{b}"))),
        _ => arith(op, a, b),
    }
}

fn num(v: &Value) -> Result<f64> {
    match v {
        Value::Int(i) => Ok(*i as f64),
        Value::Real(r) => Ok(*r),
        v => exec_err(format!("{} は数ではありません", v.to_sql())),
    }
}

fn arith(op: BinaryOp, a: Value, b: Value) -> Result<Value> {
    let overflow = || DbError::Exec("整数の範囲を超えました".into());
    if let (Value::Int(x), Value::Int(y)) = (&a, &b) {
        let (x, y) = (*x, *y);
        let r = match op {
            BinaryOp::Add => x.checked_add(y),
            BinaryOp::Sub => x.checked_sub(y),
            BinaryOp::Mul => x.checked_mul(y),
            BinaryOp::Mod => {
                if y == 0 {
                    return exec_err("0 で割ることはできません");
                }
                x.checked_rem(y)
            }
            // 整数どうしの割り算も小数で返す（7 / 2 = 3.5）
            _ => {
                if y == 0 {
                    return exec_err("0 で割ることはできません");
                }
                return Ok(Value::Real(x as f64 / y as f64));
            }
        };
        return r.map(Value::Int).ok_or_else(overflow);
    }
    let (x, y) = (num(&a)?, num(&b)?);
    Ok(Value::Real(match op {
        BinaryOp::Add => x + y,
        BinaryOp::Sub => x - y,
        BinaryOp::Mul => x * y,
        _ => {
            if y == 0.0 {
                return exec_err("0 で割ることはできません");
            }
            if op == BinaryOp::Mod {
                x % y
            } else {
                x / y
            }
        }
    }))
}

/// LIKE（% は 0 文字以上、_ は 1 文字。英字の大小は区別しない）
fn like(s: &str, p: &str) -> bool {
    let s: Vec<char> = s.to_lowercase().chars().collect();
    let p: Vec<char> = p.to_lowercase().chars().collect();
    let (mut i, mut j) = (0, 0);
    let mut star: Option<usize> = None;
    let mut mark = 0;
    while i < s.len() {
        if j < p.len() && (p[j] == '_' || p[j] == s[i]) {
            i += 1;
            j += 1;
        } else if j < p.len() && p[j] == '%' {
            star = Some(j);
            mark = i;
            j += 1;
        } else if let Some(sj) = star {
            j = sj + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while j < p.len() && p[j] == '%' {
        j += 1;
    }
    j == p.len()
}

fn arg_count(name: &str, args: &[Value], min: usize, max: usize) -> Result<()> {
    if args.len() < min || args.len() > max {
        if min == max {
            return exec_err(format!("{name} には引数が {min} つ必要です"));
        }
        return exec_err(format!("{name} の引数は {min}〜{max} 個です"));
    }
    Ok(())
}

fn call(name: &str, args: &[Expr], star: bool, ctx: &Ctx) -> Result<Value> {
    if AGGREGATES.contains(&name) {
        let (cols, rows) = match ctx {
            Ctx::Agg(c, r) => (*c, *r),
            _ => return exec_err(format!("集計関数 {name} はここでは使えません")),
        };
        if star {
            if name != "COUNT" {
                return exec_err(format!("{name}(*) は使えません"));
            }
            return Ok(Value::Int(rows.len() as i64));
        }
        if args.len() != 1 {
            return exec_err(format!("{name} には引数が 1 つ必要です"));
        }
        let mut vals = Vec::new();
        for r in rows {
            let v = eval(&args[0], &Ctx::Row(cols, r))?;
            if !v.is_null() {
                vals.push(v);
            }
        }
        return match name {
            "COUNT" => Ok(Value::Int(vals.len() as i64)),
            "SUM" | "AVG" => {
                if vals.is_empty() {
                    return Ok(Value::Null);
                }
                let n = vals.len();
                let mut acc = Value::Int(0);
                for v in vals {
                    num(&v)?;
                    acc = arith(BinaryOp::Add, acc, v)?;
                }
                if name == "AVG" {
                    Ok(Value::Real(num(&acc)? / n as f64))
                } else {
                    Ok(acc)
                }
            }
            _ => {
                // MIN・MAX
                let mut best: Option<Value> = None;
                for v in vals {
                    best = Some(match best {
                        None => v,
                        Some(b) => {
                            let o = v.compare(&b).ok_or_else(|| {
                                DbError::Exec(format!("{name}: 型の違う値は比べられません"))
                            })?;
                            let take = if name == "MIN" {
                                o == Ordering::Less
                            } else {
                                o == Ordering::Greater
                            };
                            if take {
                                v
                            } else {
                                b
                            }
                        }
                    });
                }
                Ok(best.unwrap_or(Value::Null))
            }
        };
    }
    if star {
        return exec_err(format!("{name}(*) は使えません"));
    }
    let vals: Vec<Value> = args.iter().map(|a| eval(a, ctx)).collect::<Result<_>>()?;
    match name {
        "UPPER" | "LOWER" | "LENGTH" => {
            arg_count(name, &vals, 1, 1)?;
            let v = &vals[0];
            if v.is_null() {
                return Ok(Value::Null);
            }
            let s = v.to_string();
            Ok(match name {
                "UPPER" => Value::Text(s.to_uppercase()),
                "LOWER" => Value::Text(s.to_lowercase()),
                _ => Value::Int(s.chars().count() as i64),
            })
        }
        "ABS" => {
            arg_count(name, &vals, 1, 1)?;
            match &vals[0] {
                Value::Null => Ok(Value::Null),
                Value::Int(i) => i
                    .checked_abs()
                    .map(Value::Int)
                    .ok_or_else(|| DbError::Exec("整数の範囲を超えました".into())),
                Value::Real(r) => Ok(Value::Real(r.abs())),
                v => exec_err(format!("ABS: {} は数ではありません", v.to_sql())),
            }
        }
        "ROUND" => {
            arg_count(name, &vals, 1, 2)?;
            let d = match vals.get(1) {
                None => 0,
                Some(Value::Int(d)) => *d as i32,
                Some(v) => return exec_err(format!("ROUND の桁数 {} は整数で書きます", v.to_sql())),
            };
            match &vals[0] {
                Value::Null => Ok(Value::Null),
                Value::Int(i) if d >= 0 => Ok(Value::Int(*i)),
                v => {
                    let m = 10f64.powi(d);
                    Ok(Value::Real((num(v)? * m).round() / m))
                }
            }
        }
        "COALESCE" | "IFNULL" => {
            if vals.is_empty() {
                return exec_err(format!("{name} には引数が必要です"));
            }
            Ok(vals.into_iter().find(|v| !v.is_null()).unwrap_or(Value::Null))
        }
        "NOW" | "CURRENT_TIMESTAMP" => {
            arg_count(name, &vals, 0, 0)?;
            Ok(Value::Text(crate::time::format(crate::time::now_micros())))
        }
        "CONCAT" => {
            if vals.iter().any(|v| v.is_null()) {
                return Ok(Value::Null);
            }
            Ok(Value::Text(vals.iter().map(|v| v.to_string()).collect()))
        }
        _ => exec_err(format!("関数 {name} はありません")),
    }
}
