//! 式の計算
use crate::ast::{BinaryOp, Expr, Select, UnaryOp, AGGREGATES};
use crate::error::{exec_err, DbError, Result};
use crate::value::Value;
use std::cell::RefCell;
use std::cmp::Ordering;

// ---------- 列の見つけ方 ----------

#[derive(Debug, Clone)]
pub struct ScopeCol {
    /// どの表（別名）の列か
    pub table: Option<String>,
    pub name: String,
    /// * で展開しない（_since・_until、USING で重なった列）
    pub hidden: bool,
    /// USING / NATURAL で左の表と重なった列（名前だけで呼んだら左を使う）
    pub using_dup: bool,
}

/// いま見えている列の一覧
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub cols: Vec<ScopeCol>,
}

pub static EMPTY_SCOPE: Scope = Scope { cols: Vec::new() };

impl Scope {
    pub fn named(table: Option<&str>, names: impl IntoIterator<Item = String>) -> Scope {
        Scope {
            cols: names
                .into_iter()
                .map(|name| ScopeCol {
                    table: table.map(|t| t.to_string()),
                    name,
                    hidden: false,
                    using_dup: false,
                })
                .collect(),
        }
    }

    pub fn concat(&self, other: &Scope) -> Scope {
        let mut cols = self.cols.clone();
        cols.extend(other.cols.iter().cloned());
        Scope { cols }
    }

    fn matches(&self, table: Option<&str>, name: &str) -> Vec<usize> {
        let all: Vec<usize> = (0..self.cols.len())
            .filter(|&i| {
                let c = &self.cols[i];
                c.name.eq_ignore_ascii_case(name)
                    && table.is_none_or(|t| c.table.as_deref().is_some_and(|ct| ct.eq_ignore_ascii_case(t)))
            })
            .collect();
        if all.len() > 1 {
            let main: Vec<usize> = all.iter().copied().filter(|&i| !self.cols[i].using_dup).collect();
            if !main.is_empty() {
                return main;
            }
        }
        all
    }

    /// その名前の列があるか（あいまいでも true）
    pub fn has(&self, table: Option<&str>, name: &str) -> bool {
        !self.matches(table, name).is_empty()
    }

    pub fn find(&self, table: Option<&str>, name: &str) -> Result<usize> {
        let m = self.matches(table, name);
        match m.len() {
            1 => Ok(m[0]),
            0 => {
                let shown = match table {
                    Some(t) => format!("{t}.{name}"),
                    None => name.to_string(),
                };
                if self.cols.is_empty() {
                    exec_err(format!("列 {shown} を使うには FROM でテーブルを指定してください"))
                } else {
                    exec_err(format!("列 {shown} がありません"))
                }
            }
            _ => {
                let t = self.cols[m[0]].table.clone().unwrap_or_default();
                exec_err(format!(
                    "列 {name} がどの表のものか分かりません（{t}.{name} のように表名を付けてください）"
                ))
            }
        }
    }
}

// ---------- 文脈 ----------

/// 外側の列を参照するサブクエリを、行ごとに実行する役
pub trait SubRunner {
    fn run(&mut self, q: &Select, scope: &Scope, row: &[Value]) -> Result<Vec<Vec<Value>>>;
}

#[derive(Clone, Copy)]
pub enum Data<'a> {
    None,
    Row(&'a [Value]),
    /// GROUP BY のひとまとまり
    Group(&'a [Vec<Value>]),
}

/// 式を計算するときの文脈。'a は列と行、's はサブクエリを動かす役の寿命。
#[derive(Clone, Copy)]
pub struct Ctx<'a, 's> {
    pub scope: &'a Scope,
    pub data: Data<'a>,
    pub sub: Option<&'s RefCell<dyn SubRunner + 's>>,
}

pub type Sub<'s> = Option<&'s RefCell<dyn SubRunner + 's>>;

impl<'a, 's> Ctx<'a, 's> {
    pub fn none() -> Ctx<'static, 'static> {
        Ctx {
            scope: &EMPTY_SCOPE,
            data: Data::None,
            sub: None,
        }
    }
    pub fn row(scope: &'a Scope, row: &'a [Value], sub: Sub<'s>) -> Ctx<'a, 's> {
        Ctx {
            scope,
            data: Data::Row(row),
            sub,
        }
    }
    pub fn group(scope: &'a Scope, rows: &'a [Vec<Value>], sub: Sub<'s>) -> Ctx<'a, 's> {
        Ctx {
            scope,
            data: Data::Group(rows),
            sub,
        }
    }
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

/// x IN (...) の判定（NULL を含む 3 値）
pub fn in_list(v: &Value, list: &[Value], negated: bool) -> Result<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let mut saw_null = false;
    for x in list {
        if x.is_null() {
            saw_null = true;
            continue;
        }
        if let Value::Bool(true) = binary(BinaryOp::Eq, v.clone(), x.clone())? {
            return Ok(Value::Bool(!negated));
        }
    }
    Ok(if saw_null {
        Value::Null
    } else {
        Value::Bool(negated)
    })
}

fn run_sub(q: &Select, ctx: &Ctx) -> Result<Vec<Vec<Value>>> {
    let Some(sub) = ctx.sub else {
        return exec_err("ここでは外側の列を参照するサブクエリは使えません");
    };
    let empty: Vec<Value>;
    let row: &[Value] = match ctx.data {
        Data::Row(r) => r,
        Data::Group(g) if !g.is_empty() => &g[0],
        _ => {
            empty = vec![Value::Null; ctx.scope.cols.len()];
            &empty
        }
    };
    sub.borrow_mut().run(q, ctx.scope, row)
}

/// サブクエリの結果を 1 つの値にする
pub fn scalar(rows: Vec<Vec<Value>>) -> Result<Value> {
    if rows.len() > 1 {
        return exec_err("値 1 つを返すはずのサブクエリが 2 行以上を返しました");
    }
    match rows.into_iter().next() {
        None => Ok(Value::Null),
        Some(r) if r.len() == 1 => Ok(r.into_iter().next().unwrap()),
        Some(_) => exec_err("サブクエリは列を 1 つだけ返してください"),
    }
}

pub fn first_column(rows: Vec<Vec<Value>>) -> Result<Vec<Value>> {
    rows.into_iter()
        .map(|r| {
            if r.len() != 1 {
                return exec_err("IN のサブクエリは列を 1 つだけ返してください");
            }
            Ok(r.into_iter().next().unwrap())
        })
        .collect()
}

pub fn eval(e: &Expr, ctx: &Ctx) -> Result<Value> {
    match e {
        Expr::Literal(v) => Ok(v.clone()),
        Expr::Column { table, name } => {
            let i = ctx.scope.find(table.as_deref(), name)?;
            Ok(match ctx.data {
                Data::Row(r) => r[i].clone(),
                Data::Group(g) => g.first().map(|r| r[i].clone()).unwrap_or(Value::Null),
                Data::None => Value::Null,
            })
        }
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
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let v = eval(expr, ctx)?;
            let vals = list.iter().map(|x| eval(x, ctx)).collect::<Result<Vec<_>>>()?;
            in_list(&v, &vals, *negated)
        }
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            let op = match operand {
                Some(o) => Some(eval(o, ctx)?),
                None => None,
            };
            for (w, then) in whens {
                let hit = match &op {
                    Some(v) => is_true(&binary(BinaryOp::Eq, v.clone(), eval(w, ctx)?)?),
                    None => is_true(&eval(w, ctx)?),
                };
                if hit {
                    return eval(then, ctx);
                }
            }
            match else_ {
                Some(e) => eval(e, ctx),
                None => Ok(Value::Null),
            }
        }
        Expr::Function {
            name,
            args,
            star,
            distinct,
        } => call(name, args, *star, *distinct, ctx),
        Expr::Subquery(q) => scalar(run_sub(q, ctx)?),
        Expr::Exists(q) => Ok(Value::Bool(!run_sub(q, ctx)?.is_empty())),
        Expr::InSubquery {
            expr,
            query,
            negated,
        } => {
            let v = eval(expr, ctx)?;
            let list = first_column(run_sub(query, ctx)?)?;
            in_list(&v, &list, *negated)
        }
    }
}

pub fn binary(op: BinaryOp, a: Value, b: Value) -> Result<Value> {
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

/// 集計の重複を除くためのキー
pub fn value_key(v: &Value) -> Vec<u8> {
    let v = match v {
        Value::Real(r) if r.fract() == 0.0 && r.abs() < 9.0e15 => Value::Int(*r as i64),
        v => v.clone(),
    };
    crate::btree::value_prefix(&v)
}

fn int_arg(name: &str, v: &Value) -> Result<i64> {
    match v {
        Value::Int(i) => Ok(*i),
        Value::Real(r) => Ok(r.round() as i64),
        v => exec_err(format!("{name}: {} は整数ではありません", v.to_sql())),
    }
}

fn parse_number(s: &str) -> Option<Value> {
    let t = s.trim();
    if let Ok(i) = t.parse::<i64>() {
        return Some(Value::Int(i));
    }
    t.parse::<f64>().ok().map(Value::Real)
}

fn cast(v: Value, ty: &str) -> Result<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let fail = |v: &Value| exec_err(format!("{} を {ty} に変換できません", v.to_sql()));
    match ty {
        "INT" | "INTEGER" | "SIGNED" | "UNSIGNED" | "BIGINT" => match &v {
            Value::Int(_) => Ok(v),
            Value::Real(r) => Ok(Value::Int(r.round() as i64)),
            Value::Bool(b) => Ok(Value::Int(*b as i64)),
            Value::Text(s) => match parse_number(s) {
                Some(Value::Int(i)) => Ok(Value::Int(i)),
                Some(Value::Real(r)) => Ok(Value::Int(r.round() as i64)),
                _ => fail(&v),
            },
            _ => fail(&v),
        },
        "REAL" | "FLOAT" | "DOUBLE" | "DECIMAL" | "NUMERIC" => match &v {
            Value::Int(i) => Ok(Value::Real(*i as f64)),
            Value::Real(_) => Ok(v),
            Value::Bool(b) => Ok(Value::Real(*b as i64 as f64)),
            Value::Text(s) => match parse_number(s) {
                Some(n) => Ok(Value::Real(num(&n)?)),
                None => fail(&v),
            },
            _ => fail(&v),
        },
        "TEXT" | "CHAR" | "VARCHAR" | "STRING" => Ok(Value::Text(v.to_string())),
        "BOOL" | "BOOLEAN" => match &v {
            Value::Bool(_) => Ok(v),
            Value::Int(i) => Ok(Value::Bool(*i != 0)),
            Value::Real(r) => Ok(Value::Bool(*r != 0.0)),
            Value::Text(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Ok(Value::Bool(true)),
                "false" | "0" => Ok(Value::Bool(false)),
                _ => fail(&v),
            },
            _ => fail(&v),
        },
        _ => exec_err(format!("CAST の型 {ty} は使えません")),
    }
}

fn aggregate(name: &str, args: &[Expr], star: bool, distinct: bool, ctx: &Ctx) -> Result<Value> {
    let rows: &[Vec<Value>] = match ctx.data {
        Data::Group(g) => g,
        _ => return exec_err(format!("集計関数 {name} はここでは使えません")),
    };
    if star {
        if name != "COUNT" {
            return exec_err(format!("{name}(*) は使えません"));
        }
        return Ok(Value::Int(rows.len() as i64));
    }
    let want = if name == "GROUP_CONCAT" { 2 } else { 1 };
    if args.len() != want {
        return exec_err(format!("{name} には引数が 1 つ必要です"));
    }
    let mut vals = Vec::new();
    for r in rows {
        let v = eval(&args[0], &Ctx::row(ctx.scope, r, ctx.sub))?;
        if !v.is_null() {
            vals.push(v);
        }
    }
    if distinct {
        let mut seen = std::collections::HashSet::new();
        vals.retain(|v| seen.insert(value_key(v)));
    }
    match name {
        "COUNT" => Ok(Value::Int(vals.len() as i64)),
        "GROUP_CONCAT" => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            let sep = match &args[1] {
                Expr::Literal(Value::Text(s)) => s.clone(),
                _ => ",".into(),
            };
            Ok(Value::Text(vals.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(&sep)))
        }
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
                        let o = v
                            .compare(&b)
                            .ok_or_else(|| DbError::Exec(format!("{name}: 型の違う値は比べられません")))?;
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
    }
}

fn text_of(v: &Value) -> Option<String> {
    if v.is_null() { None } else { Some(v.to_string()) }
}

fn call(name: &str, args: &[Expr], star: bool, distinct: bool, ctx: &Ctx) -> Result<Value> {
    if AGGREGATES.contains(&name) {
        return aggregate(name, args, star, distinct, ctx);
    }
    if star {
        return exec_err(format!("{name}(*) は使えません"));
    }
    // IF・COALESCE は使わない側を計算しない
    if name == "IF" {
        if args.len() != 3 {
            return exec_err("IF には引数が 3 つ必要です");
        }
        return if is_true(&eval(&args[0], ctx)?) {
            eval(&args[1], ctx)
        } else {
            eval(&args[2], ctx)
        };
    }
    if name == "COALESCE" || name == "IFNULL" {
        if args.is_empty() {
            return exec_err(format!("{name} には引数が必要です"));
        }
        for a in args {
            let v = eval(a, ctx)?;
            if !v.is_null() {
                return Ok(v);
            }
        }
        return Ok(Value::Null);
    }
    let vals: Vec<Value> = args.iter().map(|a| eval(a, ctx)).collect::<Result<_>>()?;
    let any_null = vals.iter().any(|v| v.is_null());
    match name {
        "CAST" => {
            let ty = vals[1].to_string();
            cast(vals[0].clone(), &ty)
        }
        "UPPER" | "UCASE" | "LOWER" | "LCASE" | "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH"
        | "OCTET_LENGTH" | "TRIM" | "LTRIM" | "RTRIM" | "REVERSE" => {
            arg_count(name, &vals, 1, 1)?;
            let Some(s) = text_of(&vals[0]) else { return Ok(Value::Null) };
            Ok(match name {
                "UPPER" | "UCASE" => Value::Text(s.to_uppercase()),
                "LOWER" | "LCASE" => Value::Text(s.to_lowercase()),
                // hakodb の LENGTH は文字数（MySQL はバイト数）。バイト数は OCTET_LENGTH
                "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" => Value::Int(s.chars().count() as i64),
                "OCTET_LENGTH" => Value::Int(s.len() as i64),
                "TRIM" => Value::Text(s.trim_matches(' ').into()),
                "LTRIM" => Value::Text(s.trim_start_matches(' ').into()),
                "RTRIM" => Value::Text(s.trim_end_matches(' ').into()),
                _ => Value::Text(s.chars().rev().collect()),
            })
        }
        "SUBSTRING" | "SUBSTR" | "MID" => {
            arg_count(name, &vals, 2, 3)?;
            if any_null {
                return Ok(Value::Null);
            }
            let cs: Vec<char> = vals[0].to_string().chars().collect();
            let n = cs.len() as i64;
            let pos = int_arg(name, &vals[1])?;
            let start = if pos > 0 { pos - 1 } else if pos < 0 { n + pos } else { return Ok(Value::Text(String::new())) };
            if start < 0 || start >= n {
                return Ok(Value::Text(String::new()));
            }
            let len = match vals.get(2) {
                Some(l) => int_arg(name, l)?.max(0),
                None => n,
            };
            let end = (start + len).min(n);
            Ok(Value::Text(cs[start as usize..end as usize].iter().collect()))
        }
        "LEFT" | "RIGHT" => {
            arg_count(name, &vals, 2, 2)?;
            if any_null {
                return Ok(Value::Null);
            }
            let cs: Vec<char> = vals[0].to_string().chars().collect();
            let k = (int_arg(name, &vals[1])?.max(0) as usize).min(cs.len());
            Ok(Value::Text(if name == "LEFT" {
                cs[..k].iter().collect()
            } else {
                cs[cs.len() - k..].iter().collect()
            }))
        }
        "REPLACE" => {
            arg_count(name, &vals, 3, 3)?;
            if any_null {
                return Ok(Value::Null);
            }
            let from = vals[1].to_string();
            if from.is_empty() {
                return Ok(Value::Text(vals[0].to_string()));
            }
            Ok(Value::Text(vals[0].to_string().replace(&from, &vals[2].to_string())))
        }
        "INSTR" | "LOCATE" | "POSITION" => {
            arg_count(name, &vals, 2, 3)?;
            if any_null {
                return Ok(Value::Null);
            }
            // INSTR(文字列, 探す)、LOCATE(探す, 文字列[, 開始])
            let (hay, needle) = if name == "INSTR" {
                (vals[0].to_string(), vals[1].to_string())
            } else {
                (vals[1].to_string(), vals[0].to_string())
            };
            let from = match vals.get(2) {
                Some(v) => (int_arg(name, v)?.max(1) - 1) as usize,
                None => 0,
            };
            let hc: Vec<char> = hay.chars().collect();
            if from > hc.len() {
                return Ok(Value::Int(0));
            }
            let tail: String = hc[from..].iter().collect();
            Ok(Value::Int(match tail.find(&needle) {
                Some(b) => (from + tail[..b].chars().count() + 1) as i64,
                None => 0,
            }))
        }
        "LPAD" | "RPAD" => {
            arg_count(name, &vals, 3, 3)?;
            if any_null {
                return Ok(Value::Null);
            }
            let s: Vec<char> = vals[0].to_string().chars().collect();
            let n = int_arg(name, &vals[1])?.max(0) as usize;
            let pad: Vec<char> = vals[2].to_string().chars().collect();
            if s.len() >= n {
                return Ok(Value::Text(s[..n].iter().collect()));
            }
            if pad.is_empty() {
                return Ok(Value::Null);
            }
            let fill: String = pad.iter().cycle().take(n - s.len()).collect();
            let s: String = s.iter().collect();
            Ok(Value::Text(if name == "LPAD" { fill + &s } else { s + &fill }))
        }
        "REPEAT" => {
            arg_count(name, &vals, 2, 2)?;
            if any_null {
                return Ok(Value::Null);
            }
            let n = int_arg(name, &vals[1])?.clamp(0, 1_000_000) as usize;
            Ok(Value::Text(vals[0].to_string().repeat(n)))
        }
        "CONCAT" => {
            if any_null {
                return Ok(Value::Null);
            }
            Ok(Value::Text(vals.iter().map(|v| v.to_string()).collect()))
        }
        "CONCAT_WS" => {
            if vals.is_empty() {
                return exec_err("CONCAT_WS には引数が必要です");
            }
            let Some(sep) = text_of(&vals[0]) else { return Ok(Value::Null) };
            let parts: Vec<String> = vals[1..].iter().filter_map(text_of).collect();
            Ok(Value::Text(parts.join(&sep)))
        }
        "NULLIF" => {
            arg_count(name, &vals, 2, 2)?;
            if is_true(&binary(BinaryOp::Eq, vals[0].clone(), vals[1].clone())?) {
                Ok(Value::Null)
            } else {
                Ok(vals[0].clone())
            }
        }
        "ABS" | "SIGN" | "FLOOR" | "CEIL" | "CEILING" | "SQRT" | "EXP" | "LN" | "LOG10" | "LOG2" => {
            arg_count(name, &vals, 1, 1)?;
            let v = &vals[0];
            if v.is_null() {
                return Ok(Value::Null);
            }
            if let Value::Int(i) = v {
                match name {
                    "ABS" => {
                        return i
                            .checked_abs()
                            .map(Value::Int)
                            .ok_or_else(|| DbError::Exec("整数の範囲を超えました".into()));
                    }
                    "SIGN" => return Ok(Value::Int(i.signum())),
                    "FLOOR" | "CEIL" | "CEILING" => return Ok(Value::Int(*i)),
                    _ => {}
                }
            }
            let x = num(v)?;
            Ok(match name {
                "ABS" => Value::Real(x.abs()),
                "SIGN" => Value::Int(if x > 0.0 { 1 } else if x < 0.0 { -1 } else { 0 }),
                "FLOOR" => Value::Int(x.floor() as i64),
                "CEIL" | "CEILING" => Value::Int(x.ceil() as i64),
                "SQRT" if x < 0.0 => Value::Null,
                "SQRT" => Value::Real(x.sqrt()),
                "EXP" => Value::Real(x.exp()),
                _ if x <= 0.0 => Value::Null,
                "LN" => Value::Real(x.ln()),
                "LOG10" => Value::Real(x.log10()),
                _ => Value::Real(x.log2()),
            })
        }
        "ROUND" | "TRUNCATE" => {
            arg_count(name, &vals, if name == "ROUND" { 1 } else { 2 }, 2)?;
            if any_null {
                return Ok(Value::Null);
            }
            let d = match vals.get(1) {
                None => 0,
                Some(v) => int_arg(name, v)? as i32,
            };
            match &vals[0] {
                Value::Int(i) if d >= 0 => Ok(Value::Int(*i)),
                v => {
                    let m = 10f64.powi(d);
                    let x = num(v)? * m;
                    let r = if name == "ROUND" { x.round() } else { x.trunc() } / m;
                    Ok(if d <= 0 { Value::Int(r as i64) } else { Value::Real(r) })
                }
            }
        }
        "MOD" => {
            arg_count(name, &vals, 2, 2)?;
            binary(BinaryOp::Mod, vals[0].clone(), vals[1].clone())
        }
        "POW" | "POWER" => {
            arg_count(name, &vals, 2, 2)?;
            if any_null {
                return Ok(Value::Null);
            }
            Ok(Value::Real(num(&vals[0])?.powf(num(&vals[1])?)))
        }
        "PI" => {
            arg_count(name, &vals, 0, 0)?;
            Ok(Value::Real(std::f64::consts::PI))
        }
        "GREATEST" | "LEAST" => {
            if vals.is_empty() {
                return exec_err(format!("{name} には引数が必要です"));
            }
            if any_null {
                return Ok(Value::Null);
            }
            let mut best = vals[0].clone();
            for v in &vals[1..] {
                let o = v
                    .compare(&best)
                    .ok_or_else(|| DbError::Exec(format!("{name}: 型の違う値は比べられません")))?;
                if (name == "GREATEST" && o == Ordering::Greater) || (name == "LEAST" && o == Ordering::Less) {
                    best = v.clone();
                }
            }
            Ok(best)
        }
        "NOW" | "CURRENT_TIMESTAMP" | "SYSDATE" => {
            arg_count(name, &vals, 0, 0)?;
            Ok(Value::Text(crate::time::format(crate::time::now_micros())))
        }
        _ => exec_err(format!("関数 {name} はありません")),
    }
}
