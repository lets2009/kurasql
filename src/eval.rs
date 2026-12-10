//! 式の計算
use crate::ast::{BinaryOp, Expr, Select, UnaryOp, AGGREGATES};
use crate::decimal::Decimal;
use crate::json::{self, Json};
use crate::value::{json_scalar, parse_number, to_json, DataType, TypeInfo};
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
        // よくある形（ちょうど 1 つ当たる）は、メモリを確保せずに探す
        let mut hit = None;
        let mut count = 0;
        for (i, c) in self.cols.iter().enumerate() {
            if c.name.eq_ignore_ascii_case(name) && table.is_none_or(|t| c.table.as_deref().is_some_and(|ct| ct.eq_ignore_ascii_case(t))) {
                count += 1;
                hit.get_or_insert(i);
            }
        }
        if count == 1 {
            return Ok(hit.unwrap());
        }
        let m = self.matches(table, name);
        match m.len() {
            1 => Ok(m[0]),
            0 => {
                let shown = match table {
                    Some(t) => format!("{t}.{name}"),
                    None => name.to_string(),
                };
                if self.cols.is_empty() {
                    exec_err(format!("列 {shown} がありません（使うには FROM でテーブルを指定してください）"))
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

thread_local! {
    /// LAST_INSERT_ID() の値（文を実行する前に Database が入れる）
    pub static LAST_INSERT_ID: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
    /// ROW_COUNT() の値
    pub static ROW_COUNT: std::cell::Cell<i64> = const { std::cell::Cell::new(-1) };
    pub static FOUND_ROWS: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
    /// @変数（文の間は Database の session に戻す）
    pub static USER_VARS: RefCell<std::collections::HashMap<String, Value>> = RefCell::new(std::collections::HashMap::new());
    /// 文の実行中に出た警告（IGNORE で飛ばした行など）
    pub static WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// SET kurasql_exact_compare = 1：文字の比較を完全に一致で行う（= も == と同じ）
    pub static EXACT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// INSERT・UPDATE の値を作っている（0 で割ると、厳格モードではエラー。それ以外は NULL と警告）
    pub static WRITING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// @@システム変数
    pub(crate) static SYS_VARS: RefCell<crate::infoschema::DynVars> = RefCell::new(Default::default());
}

/// @@session.x・@@global.x の「x」だけにする
pub fn sysvar_name(n: &str) -> String {
    let mut l = n.to_ascii_lowercase();
    for p in ["session.", "global.", "local.", "persist."] {
        if let Some(r) = l.strip_prefix(p) {
            l = r.to_string();
            break;
        }
    }
    // 前の名前（hakodb_〜）も受け付ける（KuraSQL の前は hakodb という名前だった）
    match l.strip_prefix("hakodb_") {
        Some(r) => format!("kurasql_{r}"),
        None => l,
    }
}

/// WHERE を通るか（TRUE のときだけ通す。NULL は通さない）
pub fn is_true(v: &Value) -> bool {
    matches!(truth(v), Ok(Some(true)))
}

fn truth(v: &Value) -> Result<Option<bool>> {
    Ok(match v {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        Value::Int(i) => Some(*i != 0),
        Value::Real(r) => Some(*r != 0.0),
        Value::Decimal(d) => Some(!d.is_zero()),
        Value::Date(_) | Value::DateTime(_) => Some(true),
        Value::Time(t) => Some(*t != 0),
        Value::Json(j) => match json_scalar(j) {
            Some(x) => return truth(&x),
            None => Some(true),
        },
        Value::Text(s) => match parse_number(s) {
            Some(n) => return truth(&n),
            None => return exec_err(format!("文字列 '{s}' は真偽値として使えません")),
        },
        Value::Blob(_) => return exec_err("BLOB は真偽値として使えません"),
    })
}

/// この文の警告の数
pub fn warning_count() -> usize {
    WARNINGS.with(|w| w.borrow().len())
}

/// 組み込みの関数の名前（eval の call と datefn の call から抜き出したもの。ストアド関数より先に使う：MySQL と同じ）
const BUILTIN_FUNCTIONS: &[&str] = &[
    "ABS", "ACOS", "ADDDATE", "ADDTIME", "ANY_VALUE", "ASCII", "ASIN", "ATAN", "BIN", "BIN_TO_UUID", "BIT_COUNT", "BIT_LENGTH", "CAST",
    "CEIL", "CEILING", "CHAR", "CHARACTER_LENGTH", "CHAR_LENGTH", "COALESCE", "CONCAT", "CONCAT_WS", "CONNECTION_ID", "CONV", "COS", "COT",
    "CRC32", "CURDATE", "CURRENT_DATE", "CURRENT_ROLE", "CURRENT_TIME", "CURRENT_TIMESTAMP", "CURRENT_USER", "CURTIME", "DATABASE", "DATE",
    "DATEDIFF", "DATE_ADD", "DATE_FORMAT", "DATE_SUB", "DAY", "DAYNAME", "DAYOFMONTH", "DAYOFWEEK", "DAYOFYEAR", "DEGREES", "ELT", "EXP",
    "EXTRACT", "FALSE", "FIELD", "FIND_IN_SET", "FLOOR", "FORMAT", "FOUND_ROWS", "FROM_BASE64", "FROM_DAYS", "FROM_UNIXTIME", "GREATEST",
    "HEX", "HOUR", "IF", "IFNULL", "INSERT", "INSTR", "INTERVAL", "ISNULL", "IS_TRUTH", "LASTVAL", "LAST_DAY", "LAST_INSERT_ID", "LCASE",
    "LEAST", "LEFT", "LENGTH", "LN", "LOCALTIME", "LOCALTIMESTAMP", "LOCATE", "LOG", "LOG10", "LOG2", "LOWER", "LPAD", "LTRIM", "MAKEDATE",
    "MAKETIME", "MD5", "MICROSECOND", "MID", "MINUTE", "MOD", "MONTH", "MONTHNAME", "NEXTVAL", "NOW", "NULLIF", "OCT", "OCTET_LENGTH",
    "ORD", "PI", "POW", "POWER", "QUARTER", "QUOTE", "RAND", "REGEXP_INSTR", "REGEXP_LIKE", "REGEXP_REPLACE", "REGEXP_SUBSTR", "REPEAT",
    "REPLACE", "REVERSE", "RIGHT", "ROUND", "ROW", "ROW_COUNT", "RPAD", "RTRIM", "SCHEMA", "SECOND", "SEC_TO_TIME", "SESSION_USER",
    "SETVAL", "SHA", "SHA1", "SHA2", "SIGN", "SIN", "SLEEP", "SPACE", "SQRT", "STRCMP", "STR_TO_DATE", "SUBDATE", "SUBSTR", "SUBSTRING",
    "SUBSTRING_INDEX", "SUBTIME", "SYSDATE", "SYSTEM_USER", "TAN", "TIME", "TIMEDIFF", "TIMESTAMP", "TIMESTAMPADD", "TIMESTAMPDIFF",
    "TIME_FORMAT", "TIME_TO_SEC", "TO_BASE64", "TO_DAYS", "TRIM", "TRIM_MODE", "TRUE", "TRUNCATE", "UCASE", "UNHEX", "UNIX_TIMESTAMP",
    "UPPER", "USER", "UTC_DATE", "UTC_TIME", "UTC_TIMESTAMP", "UUID", "UUID_TO_BIN", "VERSION", "WEEK", "WEEKDAY", "WEEKOFYEAR", "YEAR",
    "YEAR_MONTH", "YEARWEEK", "ATAN2", "MAKE_SET", "EXPORT_SET", "SOUNDEX", "INTERVAL_FN", "INET_ATON", "INET_NTOA", "INET6_ATON",
    "INET6_NTOA", "IS_IPV4", "IS_IPV6", "IS_IPV4_COMPAT", "IS_IPV4_MAPPED", "IS_UUID", "CHARSET", "COLLATION", "COERCIBILITY",
    "BENCHMARK", "WEIGHT_STRING", "CONVERT_TZ", "GET_FORMAT", "GET_LOCK", "RELEASE_LOCK", "IS_FREE_LOCK", "IS_USED_LOCK",
    "RELEASE_ALL_LOCKS", "PERIOD_ADD", "PERIOD_DIFF",
];

/// 組み込みの関数か（同じ名前のストアド関数より先に使う）
pub(crate) fn is_builtin_function(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    BUILTIN_FUNCTIONS.contains(&up.as_str())
        || AGGREGATES.contains(&up.as_str())
        || crate::ast::WINDOW_ONLY.contains(&up.as_str())
        || ["JSON_", "REGEXP_", "ST_"].iter().any(|p| up.starts_with(p))
}

/// 値が読めないとき：書き込みの値を作っていて厳格モードならエラー、ほかは警告にして続ける（MySQL と同じ）
pub(crate) fn warn_or_fail(msg: String) -> Result<()> {
    let strict = crate::infoschema::sys_var("sql_mode").is_none_or(|v| v.to_string().to_ascii_uppercase().contains("STRICT_"));
    if WRITING.with(|w| w.get()) && strict {
        return exec_err(msg);
    }
    WARNINGS.with(|w| w.borrow_mut().push(msg));
    Ok(())
}

/// 警告を 1 つ足す（SHOW WARNINGS で見える）
pub fn push_warning(msg: String) {
    WARNINGS.with(|w| w.borrow_mut().push(msg));
}

/// x 比較 ANY/ALL (...) の判定（NULL を含む 3 値。空なら ANY は偽・ALL は真）
pub fn quantified(v: &Value, op: BinaryOp, all: bool, list: &[Value]) -> Result<Value> {
    let mut saw_null = false;
    for x in list {
        match truth(&binary(op, v.clone(), x.clone())?)? {
            Some(t) if t != all => return Ok(Value::Bool(t)),
            None => saw_null = true,
            _ => {}
        }
    }
    Ok(if saw_null { Value::Null } else { Value::Bool(all) })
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
    Ok(if saw_null { Value::Null } else { Value::Bool(negated) })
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

/// INTERVAL n 単位 の式なら (n の式, 単位)
pub(crate) fn as_interval(e: &Expr) -> Option<(&Expr, String)> {
    match e {
        Expr::Function { name, args, .. } if name == "INTERVAL" && args.len() == 2 => {
            Some((&args[0], args[1].to_string().trim_matches('\'').to_string()))
        }
        _ => None,
    }
}

/// 行の繰り返しの前に、列の位置を決めた写しを作る（行ごとに名前で探さない）。
/// 見つからない・あいまいな列はそのまま（評価のときに同じエラーになる）。サブクエリの中には入らない
pub fn bind(e: &Expr, scope: &Scope) -> Expr {
    let mut e = e.clone();
    bind_in(&mut e, scope);
    e
}

fn bind_in(e: &mut Expr, scope: &Scope) {
    if let Expr::Column { table, name } = e {
        if let Ok(idx) = scope.find(table.as_deref(), name) {
            *e = Expr::ColumnAt { idx, table: table.take(), name: std::mem::take(name) };
        }
        return;
    }
    // 窓関数の中は別の仕組みで計算するので触らない
    if matches!(e, Expr::Window { .. }) {
        return;
    }
    for c in e.children_mut() {
        bind_in(c, scope);
    }
}

/// 列（位置つき）と定数は値をコピーせずに参照で、それ以外は計算して返す
pub fn eval_ref<'a>(e: &'a Expr, ctx: &'a Ctx) -> Result<std::borrow::Cow<'a, Value>> {
    use std::borrow::Cow;
    Ok(match (e, &ctx.data) {
        (Expr::Literal(v), _) => Cow::Borrowed(v),
        (Expr::ColumnAt { idx, .. }, Data::Row(r)) => Cow::Borrowed(&r[*idx]),
        _ => Cow::Owned(eval(e, ctx)?),
    })
}

pub fn eval(e: &Expr, ctx: &Ctx) -> Result<Value> {
    match e {
        Expr::Literal(v) => Ok(v.clone()),
        Expr::ColumnAt { idx, .. } => Ok(match ctx.data {
            Data::Row(r) => r[*idx].clone(),
            Data::Group(g) => g.first().map(|r| r[*idx].clone()).unwrap_or(Value::Null),
            Data::None => Value::Null,
        }),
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
                UnaryOp::Neg => match to_num(v)? {
                    Value::Null => Ok(Value::Null),
                    Value::Int(i) => i.checked_neg().map(Value::Int).ok_or_else(overflow),
                    Value::Real(r) => Ok(Value::Real(-r)),
                    Value::Decimal(d) => Ok(Value::Decimal(d.neg())),
                    _ => unreachable!(),
                },
                UnaryOp::Not => Ok(match truth(&v)? {
                    None => Value::Null,
                    Some(b) => Value::Bool(!b),
                }),
                UnaryOp::BitNot => match bits(&v)? {
                    None => Ok(Value::Null),
                    Some(x) => Ok(unsigned_value(!(x as u64))),
                },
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
            BinaryOp::Xor => {
                let a = truth(&eval(left, ctx)?)?;
                let b = truth(&eval(right, ctx)?)?;
                Ok(match (a, b) {
                    (Some(x), Some(y)) => Value::Bool(x != y),
                    _ => Value::Null,
                })
            }
            BinaryOp::Add | BinaryOp::Sub if as_interval(right).is_some() || as_interval(left).is_some() => {
                // 日付 ± INTERVAL n 単位
                let (date, (n, unit)) = match as_interval(right) {
                    Some(iv) => (eval(left, ctx)?, iv),
                    None => (eval(right, ctx)?, as_interval(left).unwrap()),
                };
                let n = eval(n, ctx)?;
                let sign = if *op == BinaryOp::Sub { -1 } else { 1 };
                crate::datefn::add_interval(&date, &n, &unit, sign)
            }
            // 比べるだけなら、列・定数の値をコピーせずに比べる
            BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge if !exact_mode() => {
                let (a, b) = (eval_ref(left, ctx)?, eval_ref(right, ctx)?);
                if a.is_null() || b.is_null() {
                    return Ok(Value::Null);
                }
                match a.compare(&b) {
                    Some(o) => Ok(Value::Bool(match op {
                        BinaryOp::Eq => o == Ordering::Equal,
                        BinaryOp::Ne => o != Ordering::Equal,
                        BinaryOp::Lt => o == Ordering::Less,
                        BinaryOp::Le => o != Ordering::Greater,
                        BinaryOp::Gt => o == Ordering::Greater,
                        _ => o != Ordering::Less,
                    })),
                    // 比べられない組み合わせは、いつもの処理でエラーにする
                    None => binary(*op, a.into_owned(), b.into_owned()),
                }
            }
            _ => binary(*op, eval(left, ctx)?, eval(right, ctx)?),
        },
        Expr::IsNull { expr, negated } => Ok(Value::Bool(eval(expr, ctx)?.is_null() != *negated)),
        Expr::Like {
            expr,
            pattern,
            negated,
        } => {
            let v = eval_ref(expr, ctx)?;
            let (p, esc) = match &**pattern {
                Expr::Function { name, args, .. } if name == "LIKE_ESCAPE" && args.len() == 2 => {
                    let e = eval(&args[1], ctx)?.to_string();
                    (eval_ref(&args[0], ctx)?, e.chars().next())
                }
                p => (eval_ref(p, ctx)?, Some('\\')),
            };
            if v.is_null() || p.is_null() {
                return Ok(Value::Null);
            }
            let (vs, ps) = (text_cow(&v), text_cow(&p));
            let hit = if exact_mode() { like_exact(&vs, &ps, esc) } else { like(&vs, &ps, esc) };
            Ok(Value::Bool(hit != *negated))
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
        Expr::UserVar(n) => Ok(USER_VARS.with(|v| v.borrow().get(&n.to_lowercase()).cloned()).unwrap_or(Value::Null)),
        Expr::AssignVar(n, e) => {
            let v = eval(e, ctx)?;
            USER_VARS.with(|m| m.borrow_mut().insert(n.to_lowercase(), v.clone()));
            Ok(v)
        }
        Expr::SysVar(n) => {
            let key = sysvar_name(n);
            crate::infoschema::sys_var(&key).ok_or_else(|| DbError::Exec(format!("システム変数 {n} はありません")))
        }
        Expr::Param(i) => exec_err(format!("{} 番目の ? に値が渡されていません", i + 1)),
        Expr::Window { .. } => exec_err("窓関数（OVER）は SELECT の列か ORDER BY で使ってください"),
        Expr::Subquery(q) => scalar(run_sub(q, ctx)?),
        Expr::Exists(q) => Ok(Value::Bool(!run_sub(q, ctx)?.is_empty())),
        Expr::InSubquery {
            expr,
            query,
            negated,
            quant,
        } => {
            let v = eval(expr, ctx)?;
            let list = first_column(run_sub(query, ctx)?)?;
            match quant {
                None => in_list(&v, &list, *negated),
                Some((op, all)) => quantified(&v, *op, *all, &list),
            }
        }
    }
}

fn overflow() -> DbError {
    DbError::Exec("BIGINT value is out of range（数の範囲を超えました）".into())
}

/// 計算に使う数にする（数字の文字列も数とみなす）
fn to_num(v: Value) -> Result<Value> {
    Ok(match v {
        Value::Null | Value::Int(_) | Value::Real(_) | Value::Decimal(_) => v,
        Value::Bool(b) => Value::Int(b as i64),
        Value::Text(ref t) => match parse_number(t) {
            Some(n) => n,
            // MySQL と同じく、読める先頭の数（無ければ 0）にして警告 1292。書き込みの値を作るときに厳格モードならエラー
            None => {
                let strict = crate::infoschema::sys_var("sql_mode").is_none_or(|v| v.to_string().to_ascii_uppercase().contains("STRICT_"));
                let msg = format!("Truncated incorrect DOUBLE value: '{t}'");
                if WRITING.with(|w| w.get()) && strict {
                    return exec_err(msg);
                }
                WARNINGS.with(|w| w.borrow_mut().push(msg));
                Value::Real(crate::value::text_prefix_f64(t))
            }
        },
        Value::Json(ref j) => match json_scalar(j) {
            Some(n @ (Value::Int(_) | Value::Real(_) | Value::Null)) => n,
            _ => return exec_err(format!("{} は数ではありません", v.to_sql())),
        },
        // MySQL と同じく、数字を並べた数にする（DATE は YYYYMMDD、DATETIME は YYYYMMDDHHMMSS、TIME は HHMMSS）
        Value::Date(_) | Value::DateTime(_) | Value::Time(_) => temporal_number(&v)?,
        Value::Blob(_) => return exec_err("BLOB は計算に使えません"),
    })
}

/// 日付・時刻を数字の並びの数にする（秒の端数があれば小数。TIME の負は負の数）
fn temporal_number(v: &Value) -> Result<Value> {
    let text = v.to_string();
    let neg = matches!(v, Value::Time(_)) && text.starts_with('-');
    let mut body: String = text.chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
    // 値は秒の端数の桁数を持たないので、端数の終わりの 0 は落とす
    if body.contains('.') {
        body = body.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    let s = if neg { format!("-{body}") } else { body };
    parse_number(&s).ok_or_else(|| DbError::Exec(format!("{} は数ではありません", v.to_sql())))
}

/// ビット演算の値（MySQL と同じく 64 ビットの符号なしとして扱う）
fn bits(v: &Value) -> Result<Option<i64>> {
    Ok(match to_num(v.clone())? {
        Value::Null => None,
        Value::Int(i) => Some(i),
        Value::Real(r) => Some(r.round() as i64),
        Value::Decimal(d) => match d.round_i64() {
            Some(i) => Some(i),
            // BIGINT UNSIGNED の範囲（i64 を超える）
            None => Some(d.round_to(0, true).and_then(|x| x.to_string().parse::<u64>().ok()).ok_or_else(overflow)? as i64),
        },
        _ => unreachable!(),
    })
}

/// 64 ビットの符号なしの値（i64 に入らなければ DECIMAL で）
pub(crate) fn unsigned_value(x: u64) -> Value {
    match i64::try_from(x) {
        Ok(i) => Value::Int(i),
        Err(_) => Decimal::parse(&x.to_string()).map(Value::Decimal).unwrap_or(Value::Null),
    }
}

fn to_dec(v: &Value) -> Decimal {
    match v {
        Value::Int(i) => Decimal::from_i64(*i),
        Value::Decimal(d) => *d,
        _ => Decimal::from_i64(0),
    }
}

/// 完全に一致で比べる設定か
pub fn exact_mode() -> bool {
    EXACT.with(|e| e.get())
}

pub fn binary(op: BinaryOp, a: Value, b: Value) -> Result<Value> {
    // kurasql_exact_compare：文字どうしの比較は、かな・大文字小文字・全角半角も区別する
    if exact_mode()
        && let (Value::Text(x), Value::Text(y)) = (&a, &b)
    {
        let o = x.cmp(y);
        let r = match op {
            BinaryOp::Eq | BinaryOp::NullSafeEq => Some(o == Ordering::Equal),
            BinaryOp::Ne => Some(o != Ordering::Equal),
            BinaryOp::Lt => Some(o == Ordering::Less),
            BinaryOp::Le => Some(o != Ordering::Greater),
            BinaryOp::Gt => Some(o == Ordering::Greater),
            BinaryOp::Ge => Some(o != Ordering::Less),
            _ => None,
        };
        if let Some(r) = r {
            return Ok(Value::Bool(r));
        }
    }
    if matches!(op, BinaryOp::ExactEq | BinaryOp::ExactNe) {
        if a.is_null() || b.is_null() {
            return Ok(Value::Null);
        }
        let eq = match (&a, &b) {
            (Value::Text(x), Value::Text(y)) => x == y,
            _ => is_true(&binary(BinaryOp::Eq, a, b)?),
        };
        return Ok(Value::Bool(eq == (op == BinaryOp::ExactEq)));
    }
    if op == BinaryOp::NullSafeEq {
        return Ok(Value::Bool(match (a.is_null(), b.is_null()) {
            (true, true) => true,
            (false, false) => is_true(&binary(BinaryOp::Eq, a, b)?),
            _ => false,
        }));
    }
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
        BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor | BinaryOp::Shl | BinaryOp::Shr => {
            let (x, y) = (bits(&a)?.unwrap(), bits(&b)?.unwrap());
            Ok(unsigned_value(match op {
                BinaryOp::BitAnd => (x & y) as u64,
                BinaryOp::BitOr => (x | y) as u64,
                BinaryOp::BitXor => (x ^ y) as u64,
                BinaryOp::Shl => {
                    if !(0..64).contains(&y) {
                        0
                    } else {
                        (x as u64) << y
                    }
                }
                _ => {
                    if !(0..64).contains(&y) {
                        0
                    } else {
                        (x as u64) >> y
                    }
                }
            }))
        }
        _ => arith(op, a, b),
    }
}

fn arith(op: BinaryOp, a: Value, b: Value) -> Result<Value> {
    let (a, b) = (to_num(a)?, to_num(b)?);
    // 0 で割る：MySQL と同じく、書き込みの値を作るときに厳格モードならエラー、ほかは NULL と警告（1365）
    let zero = || {
        let strict = crate::infoschema::sys_var("sql_mode").is_none_or(|v| v.to_string().to_ascii_uppercase().contains("STRICT_"));
        if WRITING.with(|w| w.get()) && strict {
            return exec_err("Division by 0（0 で割ることはできません）");
        }
        WARNINGS.with(|w| w.borrow_mut().push("Division by 0（0 で割りました。NULL にします）".into()));
        Ok(Value::Null)
    };
    match (&a, &b) {
        (Value::Int(x), Value::Int(y)) => {
            let (x, y) = (*x, *y);
            let r = match op {
                BinaryOp::Add => x.checked_add(y),
                BinaryOp::Sub => x.checked_sub(y),
                BinaryOp::Mul => x.checked_mul(y),
                BinaryOp::Mod => {
                    if y == 0 {
                        return zero();
                    }
                    x.checked_rem(y)
                }
                BinaryOp::IntDiv => {
                    if y == 0 {
                        return zero();
                    }
                    x.checked_div(y)
                }
                // 整数どうしの / は小数 4 桁の DECIMAL（MySQL と同じ：7 / 2 = 3.5000）
                _ => {
                    if y == 0 {
                        return zero();
                    }
                    return Decimal::from_i64(x)
                        .div(Decimal::from_i64(y), 4)
                        .map(Value::Decimal)
                        .ok_or_else(overflow);
                }
            };
            // 64 ビットの符号つきを超えても、0〜18446744073709551615 に入るなら符号なしの値にする
            // （BIGINT UNSIGNED の上の半分。KuraSQL は値に符号なしの印を持たないので、MySQL のように 1690 にはしない）
            match r {
                Some(v) => Ok(Value::Int(v)),
                None => {
                    let wide = match op {
                        BinaryOp::Add => (x as i128).checked_add(y as i128),
                        BinaryOp::Sub => (x as i128).checked_sub(y as i128),
                        BinaryOp::Mul => (x as i128).checked_mul(y as i128),
                        _ => None,
                    };
                    match wide {
                        Some(w) if (0..=u64::MAX as i128).contains(&w) => Ok(unsigned_value(w as u64)),
                        _ => Err(overflow()),
                    }
                }
            }
        }
        (Value::Real(_), _) | (_, Value::Real(_)) => {
            let f = |v: &Value| match v {
                Value::Int(i) => *i as f64,
                Value::Real(r) => *r,
                Value::Decimal(d) => d.to_f64(),
                _ => 0.0,
            };
            let (x, y) = (f(&a), f(&b));
            Ok(match op {
                BinaryOp::Add => Value::Real(x + y),
                BinaryOp::Sub => Value::Real(x - y),
                BinaryOp::Mul => Value::Real(x * y),
                _ => {
                    if y == 0.0 {
                        return zero();
                    }
                    match op {
                        BinaryOp::Mod => Value::Real(x % y),
                        BinaryOp::IntDiv => Value::Int((x / y).trunc() as i64),
                        _ => Value::Real(x / y),
                    }
                }
            })
        }
        _ => {
            let (x, y) = (to_dec(&a), to_dec(&b));
            let r = match op {
                BinaryOp::Add => x.add(y),
                BinaryOp::Sub => x.sub(y),
                BinaryOp::Mul => x.mul(y),
                _ => {
                    if y.is_zero() {
                        return zero();
                    }
                    match op {
                        BinaryOp::Mod => x.rem(y),
                        BinaryOp::IntDiv => {
                            let q = x.div(y, 0).ok_or_else(overflow)?;
                            let t = q.round_to(0, true).ok_or_else(overflow)?;
                            return t.round_i64().map(Value::Int).ok_or_else(overflow);
                        }
                        _ => x.div(y, 4),
                    }
                }
            };
            r.map(Value::Decimal).ok_or_else(overflow)
        }
    }
}

/// 完全に一致の LIKE（kurasql_exact_compare）：比べる形にしないで照らす
fn like_exact(s: &str, p: &str, esc: Option<char>) -> bool {
    with_pattern(p, esc, true, |toks| like_toks(s.chars(), toks))
}

/// LIKE（% は 0 文字以上、_ は 1 文字。英字の大小は区別しない。esc の次の文字はそのまま）
fn like(s: &str, p: &str, esc: Option<char>) -> bool {
    with_pattern(p, esc, false, |toks| {
        // 値が比べる形にしても変わらない文字列なら、そのまま比べる（よくある形は標準の速い探し方で）
        if crate::value::fold_is_identity(s) {
            if let Some(hit) = with_simple_pattern(toks, |kind, lit| match kind {
                SimpleLike::Prefix => s.starts_with(lit),
                SimpleLike::Contains => contains_short(s.as_bytes(), lit.as_bytes()),
                SimpleLike::Exact => s == lit,
            }) {
                return hit;
            }
            return like_toks(s.chars(), toks);
        }
        like_toks(crate::value::fold_chars(s), toks)
    })
}

#[derive(Clone, Copy)]
enum SimpleLike {
    Prefix,
    Contains,
    Exact,
}

/// 直前のパターンの単純な形：(パターンの長さ, 先頭の文字, 形, 文字列)
type SimpleCache = Option<(usize, Option<char>, SimpleLike, String)>;

thread_local! {
    /// 行ごとに作らない
    static SIMPLE_CACHE: RefCell<SimpleCache> = const { RefCell::new(None) };
}

/// 短い文字列の部分一致（行ごとに探す仕組みを作らない）
fn contains_short(h: &[u8], n: &[u8]) -> bool {
    let Some((&first, rest)) = n.split_first() else { return true };
    if h.len() < n.len() {
        return false;
    }
    let last = h.len() - n.len();
    let mut i = 0;
    while i <= last {
        match h[i..=last].iter().position(|&b| b == first) {
            Some(k) => {
                let at = i + k;
                if &h[at + 1..at + n.len()] == rest {
                    return true;
                }
                i = at + 1;
            }
            None => return false,
        }
    }
    false
}

/// パターンが単純な形なら、その形と文字列で f を呼ぶ（文字列はコピーしない）
fn with_simple_pattern<R>(toks: &[LikeTok], f: impl FnOnce(SimpleLike, &str) -> R) -> Option<R> {
    let first = toks.first().map(|t| if let LikeTok::Lit(c) = t { Some(*c) } else { None }).unwrap_or(None);
    let cached = SIMPLE_CACHE.with(|c| matches!(&*c.borrow(), Some((n, fc, k, s)) if *n == toks.len() && *fc == first && lit_matches(toks, *k, s)));
    if !cached {
        simple_pattern(toks)?;
    }
    SIMPLE_CACHE.with(|c| c.borrow().as_ref().map(|(_, _, k, s)| f(*k, s)))
}

/// 'abc%'・'%abc%'・'abc'（% と _ がその形だけ）なら、その形と文字列
fn simple_pattern(toks: &[LikeTok]) -> Option<(SimpleLike, String)> {
    let first = toks.first().map(|t| if let LikeTok::Lit(c) = t { Some(*c) } else { None }).unwrap_or(None);
    if let Some(hit) = SIMPLE_CACHE.with(|c| match &*c.borrow() {
        Some((n, f, k, s)) if *n == toks.len() && *f == first && lit_matches(toks, *k, s) => Some((*k, s.clone())),
        _ => None,
    }) {
        return Some(hit);
    }
    let lits = |t: &[LikeTok]| -> Option<String> { t.iter().map(|x| if let LikeTok::Lit(c) = x { Some(*c) } else { None }).collect() };
    let n = toks.len();
    let r = if n >= 2 && toks[n - 1] == LikeTok::Many && toks[0] != LikeTok::Many {
        lits(&toks[..n - 1]).map(|s| (SimpleLike::Prefix, s))
    } else if n >= 3 && toks[0] == LikeTok::Many && toks[n - 1] == LikeTok::Many {
        lits(&toks[1..n - 1]).map(|s| (SimpleLike::Contains, s))
    } else {
        lits(toks).map(|s| (SimpleLike::Exact, s))
    };
    if let Some((k, s)) = &r {
        SIMPLE_CACHE.with(|c| *c.borrow_mut() = Some((n, first, *k, s.clone())));
    }
    r
}

/// 覚えている単純な形が、このパターンと同じか
fn lit_matches(toks: &[LikeTok], kind: SimpleLike, s: &str) -> bool {
    let n = toks.len();
    let body: &[LikeTok] = match kind {
        SimpleLike::Prefix if n >= 2 && toks[n - 1] == LikeTok::Many => &toks[..n - 1],
        SimpleLike::Contains if n >= 3 && toks[0] == LikeTok::Many && toks[n - 1] == LikeTok::Many => &toks[1..n - 1],
        SimpleLike::Exact => toks,
        _ => return false,
    };
    body.len() == s.chars().count() && body.iter().zip(s.chars()).all(|(t, c)| *t == LikeTok::Lit(c))
}

/// 文字の値はコピーせずに、それ以外は文字にして
fn text_cow(x: &Value) -> std::borrow::Cow<'_, str> {
    match x {
        Value::Text(s) => std::borrow::Cow::Borrowed(s.as_str()),
        x => std::borrow::Cow::Owned(x.to_string()),
    }
}

#[derive(PartialEq, Clone)]
enum LikeTok {
    Lit(char),
    One,
    Many,
}

/// 直前に使った LIKE のパターン：(パターン, エスケープ, 完全一致か, 組み立てたもの)
type LikeCache = Option<(String, Option<char>, bool, Vec<LikeTok>)>;

thread_local! {
    /// 行ごとにパターンを読み直さない
    static LIKE_CACHE: RefCell<LikeCache> = const { RefCell::new(None) };
}

fn with_pattern<R>(p: &str, esc: Option<char>, exact: bool, f: impl FnOnce(&[LikeTok]) -> R) -> R {
    LIKE_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        let hit = matches!(&*c, Some((cp, ce, cx, _)) if cp == p && *ce == esc && *cx == exact);
        if !hit {
            let chars: Vec<char> = if exact { p.chars().collect() } else { crate::value::fold(p).chars().collect() };
            *c = Some((p.to_string(), esc, exact, like_tokens(chars, esc)));
        }
        f(&c.as_ref().unwrap().3)
    })
}

fn like_tokens(p: Vec<char>, esc: Option<char>) -> Vec<LikeTok> {
    use LikeTok as T;
    let mut toks = Vec::new();
    let mut it = p.into_iter();
    while let Some(c) = it.next() {
        if Some(c) == esc {
            match it.next() {
                Some(n) => toks.push(T::Lit(n)),
                None => toks.push(T::Lit(c)),
            }
        } else if c == '%' {
            toks.push(T::Many);
        } else if c == '_' {
            toks.push(T::One);
        } else {
            toks.push(T::Lit(c));
        }
    }
    toks
}

thread_local! {
    /// LIKE で比べる形の文字を入れる置き場（行ごとに取り直さない）
    static LIKE_BUF: RefCell<Vec<char>> = const { RefCell::new(Vec::new()) };
}

/// LIKE の照らし合わせ（s は比べる形にした文字の並び）
fn like_toks(mut s_it: impl Iterator<Item = char>, toks: &[LikeTok]) -> bool {
    use LikeTok as T;
    // よくある形「前方一致」（'abc%'）：先頭だけ比べて打ち切る
    if let Some(T::Many) = toks.last()
        && toks[..toks.len() - 1].iter().all(|t| matches!(t, T::Lit(_) | T::One))
    {
        for t in &toks[..toks.len() - 1] {
            match (t, s_it.next()) {
                (_, None) => return false,
                (T::Lit(c), Some(x)) if *c != x => return false,
                _ => {}
            }
        }
        return true;
    }
    LIKE_BUF.with(|b| {
        let mut s = b.borrow_mut();
        s.clear();
        s.extend(s_it);
        like_match(&s, toks)
    })
}

fn like_match(s: &[char], toks: &[LikeTok]) -> bool {
    use LikeTok as T;
    // よくある形「途中一致」（'%abc%'）：部分の並びを探す
    if toks.len() >= 3
        && toks[0] == T::Many
        && toks[toks.len() - 1] == T::Many
        && toks[1..toks.len() - 1].iter().all(|t| matches!(t, T::Lit(_)))
    {
        let lit: Vec<char> = toks[1..toks.len() - 1].iter().map(|t| if let T::Lit(c) = t { *c } else { '\0' }).collect();
        return s.windows(lit.len()).any(|w| w == lit.as_slice());
    }
    let (mut i, mut j) = (0, 0);
    let mut star: Option<usize> = None;
    let mut mark = 0;
    while i < s.len() {
        if j < toks.len() && (toks[j] == T::One || toks[j] == T::Lit(s[i])) {
            i += 1;
            j += 1;
        } else if j < toks.len() && toks[j] == T::Many {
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
    while j < toks.len() && toks[j] == T::Many {
        j += 1;
    }
    j == toks.len()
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

/// 集計の重複を除く・GROUP BY・結合のためのキー（1 と 1.0 は同じにする）
pub fn value_key(v: &Value) -> Vec<u8> {
    let mut k = Vec::new();
    value_key_into(v, &mut k);
    k
}

/// value_key を out の終わりに足す
pub fn value_key_into(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Real(r) if r.fract() == 0.0 && r.abs() < 9.0e15 => crate::btree::encode_value(&Value::Int(*r as i64), out),
        Value::Decimal(d) => {
            let n = d.normalize();
            if n.s == 0 && n.m.abs() <= i64::MAX as i128 {
                crate::btree::encode_value(&Value::Int(n.m as i64), out)
            } else {
                out.push(5);
                out.extend(n.to_string().into_bytes());
            }
        }
        v => crate::btree::encode_value(v, out),
    }
}

fn int_arg(name: &str, v: &Value) -> Result<i64> {
    match v.clone().coerce(DataType::Int) {
        Some(Value::Int(i)) => Ok(i),
        _ => exec_err(format!("{name}: {} は整数ではありません", v.to_sql())),
    }
}

/// CAST・CONVERT
fn cast(v: Value, ty: &str) -> Result<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let (name, nums): (&str, Vec<i64>) = match ty.split_once('(') {
        Some((n, rest)) => (n, rest.trim_end_matches(')').split(',').filter_map(|x| x.trim().parse().ok()).collect()),
        None => (ty, vec![]),
    };
    let name = match name {
        "SIGNED" | "INTEGER" => "BIGINT",
        "CHAR" | "NCHAR" if nums.is_empty() => "TEXT",
        "BINARY" if nums.is_empty() => "BLOB",
        n => n,
    };
    let unsigned = name == "UNSIGNED";
    let (dt, mut info) = TypeInfo::from_parts(name, &nums, &[], unsigned).map_err(DbError::Exec)?;
    let shown = v.to_sql();
    // 数への変換で、文字列の先頭だけが数のとき（'12abc'）は、その部分にして警告（MySQL と同じ）
    let v = match (&v, dt) {
        // 整数にするときは、'3.7'・'1e3' も先頭の整数だけ（MySQL と同じく 3・1 と警告。数の 3.7 は丸めて 4）
        (Value::Text(t), DataType::Int | DataType::Decimal | DataType::Real)
            if v.clone().coerce(dt).is_none() || (dt == DataType::Int && t.trim().contains(['.', 'e', 'E'])) =>
        {
            let t = t.trim_start();
            let b = t.as_bytes();
            let mut end = 0;
            if end < b.len() && (b[end] == b'-' || b[end] == b'+') {
                end += 1;
            }
            while end < b.len() && b[end].is_ascii_digit() {
                end += 1;
            }
            if dt != DataType::Int && end < b.len() && b[end] == b'.' {
                end += 1;
                while end < b.len() && b[end].is_ascii_digit() {
                    end += 1;
                }
            }
            let head = &t[..end];
            let kind = if dt == DataType::Int { "INTEGER" } else { "DECIMAL" };
            WARNINGS.with(|w| w.borrow_mut().push(format!("Truncated incorrect {kind} value: '{}'（数として読める先頭だけにしました）", t)));
            Value::Text(if head.is_empty() || head == "-" || head == "+" { "0".into() } else { head.trim_end_matches('.').to_string() })
        }
        _ => v,
    };
    if unsigned {
        // 負の数は 2^64 を足した値になる（MySQL と同じ：CAST(-1 AS UNSIGNED) = 18446744073709551615）
        if let Some(Value::Int(i)) = v.clone().coerce(DataType::Int)
            && i < 0
        {
            return Ok(unsigned_value(i as u64));
        }
        info.int_bits = 64;
        info.unsigned = false;
    }
    // CAST(x AS CHAR(3)) は長さに切り詰める
    let len = info.len.take();
    let out = match v.fit(dt, &info) {
        Ok(x) => x,
        Err(_) => return exec_err(format!("{shown} を {ty} に変換できません")),
    };
    Ok(match (out, len) {
        (Value::Text(t), Some(n)) => Value::Text(t.chars().take(n as usize).collect()),
        (Value::Blob(mut b), Some(n)) => {
            b.truncate(n as usize);
            Value::Blob(b)
        }
        (x, _) => x,
    })
}

/// 足し算（整数があふれたら DECIMAL で続ける）
pub fn add_values(a: Value, b: Value) -> Result<Value> {
    let (a, b) = (to_num(a)?, to_num(b)?);
    match arith(BinaryOp::Add, a.clone(), b.clone()) {
        Ok(x) => Ok(x),
        Err(_) => Ok(Value::Decimal(to_dec(&a).add(to_dec(&b)).ok_or_else(overflow)?)),
    }
}

/// 合計を件数で割った平均（整数・DECIMAL なら小数 4 桁を足した DECIMAL、DOUBLE なら DOUBLE）
pub fn avg_of(sum: Value, n: i64) -> Result<Value> {
    match sum {
        Value::Real(r) => Ok(Value::Real(r / n as f64)),
        s => Ok(Value::Decimal(to_dec(&s).div(Decimal::from_i64(n), 4).ok_or_else(overflow)?)),
    }
}

fn sum_values(vals: Vec<Value>) -> Result<Value> {
    // 全部が整数で、途中であふれなければ整数のまま足す（よくある場合）
    if vals.iter().all(|v| matches!(v, Value::Int(_))) {
        let mut acc: i64 = 0;
        let mut ok = true;
        for v in &vals {
            if let Value::Int(i) = v {
                match acc.checked_add(*i) {
                    Some(x) => acc = x,
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
        }
        if ok {
            return Ok(Value::Int(acc));
        }
    }
    let mut acc = Value::Int(0);
    for v in vals {
        acc = add_values(acc, v)?;
    }
    Ok(acc)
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
    let per_row = |e: &Expr| -> Result<Vec<Value>> { rows.iter().map(|r| eval(e, &Ctx::row(ctx.scope, r, ctx.sub))).collect() };
    match name {
        "JSON_ARRAYAGG" => {
            arg_count(name, &[Value::Null; 1][..args.len().min(1)], 1, 1).or_else(|_| exec_err("JSON_ARRAYAGG には引数が 1 つ必要です"))?;
            if rows.is_empty() {
                return Ok(Value::Null);
            }
            let a = per_row(&args[0])?.iter().map(to_json).collect();
            return Ok(Value::Json(Json::Arr(a).text()));
        }
        "JSON_OBJECTAGG" => {
            if args.len() != 2 {
                return exec_err("JSON_OBJECTAGG には引数が 2 つ必要です");
            }
            if rows.is_empty() {
                return Ok(Value::Null);
            }
            let ks = per_row(&args[0])?;
            let vs = per_row(&args[1])?;
            let mut kv = Vec::new();
            for (k, v) in ks.into_iter().zip(vs) {
                if k.is_null() {
                    return exec_err("JSON_OBJECTAGG のキーに NULL は使えません");
                }
                kv.push((k.to_string(), to_json(&v)));
            }
            return Ok(Value::Json(Json::obj(kv).text()));
        }
        _ => {}
    }
    if name == "GROUP_CONCAT" {
        // [式, 区切り, 並べ替えの式, 降順か, ...]
        let sep = match args.get(1) {
            Some(Expr::Literal(Value::Text(s))) => s.clone(),
            _ => ",".into(),
        };
        let order: Vec<(&Expr, bool)> = args[2..].chunks(2).map(|c| (&c[0], matches!(c.get(1), Some(Expr::Literal(Value::Bool(true)))))).collect();
        let mut items = Vec::new();
        for r in rows {
            let c = Ctx::row(ctx.scope, r, ctx.sub);
            let v = eval(&args[0], &c)?;
            if v.is_null() {
                continue;
            }
            let keys = order.iter().map(|(e, _)| eval(e, &c)).collect::<Result<Vec<_>>>()?;
            items.push((keys, v));
        }
        if distinct {
            let mut seen = std::collections::HashSet::new();
            items.retain(|(_, v)| seen.insert(value_key(v)));
        }
        items.sort_by(|a, b| {
            for (i, (_, desc)) in order.iter().enumerate() {
                let o = crate::value::sort_cmp(&a.0[i], &b.0[i]);
                let o = if *desc { o.reverse() } else { o };
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        });
        if items.is_empty() {
            return Ok(Value::Null);
        }
        return Ok(Value::Text(items.iter().map(|(_, v)| v.to_string()).collect::<Vec<_>>().join(&sep)));
    }
    if args.len() != 1 {
        return exec_err(format!("{name} には引数が 1 つ必要です"));
    }
    let mut vals: Vec<Value> = per_row(&args[0])?.into_iter().filter(|v| !v.is_null()).collect();
    if distinct {
        let mut seen = std::collections::HashSet::new();
        vals.retain(|v| seen.insert(value_key(v)));
    }
    let n = vals.len();
    match name {
        "COUNT" => Ok(Value::Int(n as i64)),
        "SUM" => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            sum_values(vals)
        }
        "AVG" => {
            if vals.is_empty() {
                return Ok(Value::Null);
            }
            avg_of(sum_values(vals)?, n as i64)
        }
        "BIT_AND" | "BIT_OR" | "BIT_XOR" => {
            let mut acc: i64 = if name == "BIT_AND" { -1 } else { 0 };
            for v in &vals {
                let x = bits(v)?.unwrap_or(0);
                acc = match name {
                    "BIT_AND" => acc & x,
                    "BIT_OR" => acc | x,
                    _ => acc ^ x,
                };
            }
            Ok(Value::Int(acc))
        }
        "STD" | "STDDEV" | "STDDEV_POP" | "STDDEV_SAMP" | "VARIANCE" | "VAR_POP" | "VAR_SAMP" => {
            let sample = name.ends_with("SAMP");
            if n == 0 || (sample && n < 2) {
                return Ok(Value::Null);
            }
            let xs: Vec<f64> = vals
                .into_iter()
                .map(|v| match v.coerce(DataType::Real) {
                    Some(Value::Real(r)) => Ok(r),
                    _ => exec_err(format!("{name} は数に使います")),
                })
                .collect::<Result<_>>()?;
            let mean = xs.iter().sum::<f64>() / n as f64;
            let ss: f64 = xs.iter().map(|x| (x - mean) * (x - mean)).sum();
            let var = ss / if sample { (n - 1) as f64 } else { n as f64 };
            Ok(Value::Real(if name.starts_with("VAR") { var } else { var.sqrt() }))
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
                        let take = if name == "MIN" { o == Ordering::Less } else { o == Ordering::Greater };
                        if take { v } else { b }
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

fn json_arg(name: &str, v: &Value) -> Result<Option<Json>> {
    Ok(match v {
        Value::Null => None,
        Value::Json(t) | Value::Text(t) => match json::parse(t) {
            Ok(j) => Some(j),
            Err(e) => return exec_err(format!("{name}: 正しい JSON ではありません（{e}）")),
        },
        v => Some(to_json(v)),
    })
}

fn json_path(v: &Value) -> Result<Vec<json::Step>> {
    json::parse_path(&v.to_string()).map_err(DbError::Exec)
}

/// 値を JSON に入れるとき：JSON 型ならそのまま、文字列は文字列として
pub(crate) fn json_val(v: &Value) -> Json {
    to_json(v)
}

fn json_fn(name: &str, vals: &[Value]) -> Option<Result<Value>> {
    let r: Result<Value> = (|| {
        Ok(match name {
            "JSON_EXTRACT" => {
                arg_count(name, vals, 2, 64)?;
                let Some(doc) = json_arg(name, &vals[0])? else { return Ok(Value::Null) };
                let mut found = Vec::new();
                let mut wild = vals.len() > 2;
                for p in &vals[1..] {
                    if p.is_null() {
                        return Ok(Value::Null);
                    }
                    let path = json_path(p)?;
                    wild |= json::has_wildcard(&path);
                    json::extract(&doc, &path, &mut found);
                }
                match (found.len(), wild) {
                    (0, _) => Value::Null,
                    (1, false) => Value::Json(found[0].text()),
                    _ => Value::Json(Json::Arr(found.into_iter().cloned().collect()).text()),
                }
            }
            "JSON_UNQUOTE" => {
                arg_count(name, vals, 1, 1)?;
                match &vals[0] {
                    Value::Null => Value::Null,
                    Value::Json(t) => Value::Text(json::parse(t).map(|j| j.unquoted()).unwrap_or_else(|_| t.clone())),
                    Value::Text(t) if t.starts_with('"') => {
                        Value::Text(json::parse(t).map(|j| j.unquoted()).unwrap_or_else(|_| t.clone()))
                    }
                    v => Value::Text(v.to_string()),
                }
            }
            "JSON_OBJECT" => {
                if !vals.len().is_multiple_of(2) {
                    return exec_err("JSON_OBJECT の引数は キー, 値 の組です");
                }
                let mut kv = Vec::new();
                for p in vals.chunks(2) {
                    if p[0].is_null() {
                        return exec_err("JSON_OBJECT のキーに NULL は使えません");
                    }
                    kv.push((p[0].to_string(), json_val(&p[1])));
                }
                Value::Json(Json::obj(kv).text())
            }
            "JSON_ARRAY" => Value::Json(Json::Arr(vals.iter().map(json_val).collect()).text()),
            "JSON_QUOTE" => {
                arg_count(name, vals, 1, 1)?;
                match &vals[0] {
                    Value::Null => Value::Null,
                    v => Value::Json(Json::Str(v.to_string()).text()),
                }
            }
            "JSON_VALID" => {
                arg_count(name, vals, 1, 1)?;
                match &vals[0] {
                    Value::Null => Value::Null,
                    Value::Json(_) => Value::Int(1),
                    v => Value::Int(json::parse(&v.to_string()).is_ok() as i64),
                }
            }
            "JSON_TYPE" => {
                arg_count(name, vals, 1, 1)?;
                match json_arg(name, &vals[0])? {
                    Some(j) => Value::Text(j.type_name().into()),
                    None => Value::Null,
                }
            }
            "JSON_LENGTH" | "JSON_KEYS" | "JSON_DEPTH" => {
                arg_count(name, vals, 1, 2)?;
                let Some(doc) = json_arg(name, &vals[0])? else { return Ok(Value::Null) };
                let target = match vals.get(1) {
                    Some(p) => {
                        let mut f = Vec::new();
                        json::extract(&doc, &json_path(p)?, &mut f);
                        match f.first() {
                            Some(j) => (*j).clone(),
                            None => return Ok(Value::Null),
                        }
                    }
                    None => doc,
                };
                match name {
                    "JSON_LENGTH" => Value::Int(match &target {
                        Json::Arr(a) => a.len(),
                        Json::Obj(o) => o.len(),
                        _ => 1,
                    } as i64),
                    "JSON_DEPTH" => Value::Int(json::depth(&target)),
                    _ => match &target {
                        Json::Obj(o) => Value::Json(Json::Arr(o.iter().map(|(k, _)| Json::Str(k.clone())).collect()).text()),
                        _ => Value::Null,
                    },
                }
            }
            "JSON_CONTAINS" => {
                arg_count(name, vals, 2, 3)?;
                let (Some(doc), Some(cand)) = (json_arg(name, &vals[0])?, json_arg(name, &vals[1])?) else {
                    return Ok(Value::Null);
                };
                let target = match vals.get(2) {
                    Some(p) => {
                        let mut f = Vec::new();
                        json::extract(&doc, &json_path(p)?, &mut f);
                        match f.first() {
                            Some(j) => (*j).clone(),
                            None => return Ok(Value::Null),
                        }
                    }
                    None => doc,
                };
                Value::Int(json::contains(&target, &cand) as i64)
            }
            "JSON_CONTAINS_PATH" => {
                arg_count(name, vals, 3, 64)?;
                let Some(doc) = json_arg(name, &vals[0])? else { return Ok(Value::Null) };
                let all = vals[1].to_string().eq_ignore_ascii_case("all");
                let mut hits = 0;
                for p in &vals[2..] {
                    let mut f = Vec::new();
                    json::extract(&doc, &json_path(p)?, &mut f);
                    if !f.is_empty() {
                        hits += 1;
                    }
                }
                Value::Int(if all { hits == vals.len() - 2 } else { hits > 0 } as i64)
            }
            "JSON_SET" | "JSON_INSERT" | "JSON_REPLACE" => {
                if vals.len() < 3 || vals.len().is_multiple_of(2) {
                    return exec_err(format!("{name}(JSON, パス, 値, ...) の形で書きます"));
                }
                let Some(mut doc) = json_arg(name, &vals[0])? else { return Ok(Value::Null) };
                let mode = match name {
                    "JSON_SET" => json::SetMode::Set,
                    "JSON_INSERT" => json::SetMode::Insert,
                    _ => json::SetMode::Replace,
                };
                for p in vals[1..].chunks(2) {
                    let path = json_path(&p[0])?;
                    if json::has_wildcard(&path) {
                        return exec_err(format!("{name} のパスに * は使えません"));
                    }
                    json::set(&mut doc, &path, json_val(&p[1]), mode);
                }
                Value::Json(doc.text())
            }
            "JSON_REMOVE" => {
                arg_count(name, vals, 2, 64)?;
                let Some(mut doc) = json_arg(name, &vals[0])? else { return Ok(Value::Null) };
                for p in &vals[1..] {
                    json::remove(&mut doc, &json_path(p)?);
                }
                Value::Json(doc.text())
            }
            "JSON_ARRAY_APPEND" => {
                if vals.len() < 3 || vals.len().is_multiple_of(2) {
                    return exec_err("JSON_ARRAY_APPEND(JSON, パス, 値, ...) の形で書きます");
                }
                let Some(mut doc) = json_arg(name, &vals[0])? else { return Ok(Value::Null) };
                for p in vals[1..].chunks(2) {
                    let path = json_path(&p[0])?;
                    let mut f = Vec::new();
                    json::extract(&doc, &path, &mut f);
                    if let Some(cur) = f.first().map(|j| (*j).clone()) {
                        let new = match cur {
                            Json::Arr(mut a) => {
                                a.push(json_val(&p[1]));
                                Json::Arr(a)
                            }
                            other => Json::Arr(vec![other, json_val(&p[1])]),
                        };
                        json::set(&mut doc, &path, new, json::SetMode::Replace);
                    }
                }
                Value::Json(doc.text())
            }
            "JSON_MERGE_PATCH" => {
                arg_count(name, vals, 2, 64)?;
                fn patch(a: Json, b: Json) -> Json {
                    match (a, b) {
                        (Json::Obj(mut o), Json::Obj(p)) => {
                            for (k, v) in p {
                                if v == Json::Null {
                                    o.retain(|(x, _)| *x != k);
                                } else if let Some(pos) = o.iter().position(|(x, _)| *x == k) {
                                    let old = o.remove(pos).1;
                                    o.push((k, patch(old, v)));
                                } else {
                                    o.push((k, patch(Json::Null, v)));
                                }
                            }
                            Json::obj(o)
                        }
                        (_, b) => b,
                    }
                }
                let mut acc = match json_arg(name, &vals[0])? {
                    Some(j) => j,
                    None => return Ok(Value::Null),
                };
                for v in &vals[1..] {
                    match json_arg(name, v)? {
                        Some(j) => acc = patch(acc, j),
                        None => return Ok(Value::Null),
                    }
                }
                Value::Json(acc.text())
            }
            // JSON_MERGE_PRESERVE（JSON_MERGE は古い名前）：配列はつなぎ、同じキーの値は配列にまとめる
            "JSON_MERGE_PRESERVE" | "JSON_MERGE" => {
                arg_count(name, vals, 2, 64)?;
                fn merge(a: Json, b: Json) -> Json {
                    match (a, b) {
                        (Json::Obj(mut o), Json::Obj(p)) => {
                            for (k, v) in p {
                                if let Some(pos) = o.iter().position(|(x, _)| *x == k) {
                                    let old = o.remove(pos).1;
                                    o.push((k, merge(old, v)));
                                } else {
                                    o.push((k, v));
                                }
                            }
                            Json::obj(o)
                        }
                        (a, b) => {
                            let mut out = match a {
                                Json::Arr(x) => x,
                                x => vec![x],
                            };
                            match b {
                                Json::Arr(y) => out.extend(y),
                                y => out.push(y),
                            }
                            Json::Arr(out)
                        }
                    }
                }
                let mut acc: Option<Json> = None;
                for v in vals {
                    let Some(j) = json_arg(name, v)? else { return Ok(Value::Null) };
                    acc = Some(match acc {
                        None => j,
                        Some(a) => merge(a, j),
                    });
                }
                Value::Json(acc.unwrap_or(Json::Null).text())
            }
            // JSON_SEARCH(doc, 'one'|'all', 探す文字 [, エスケープ [, パス...]])：LIKE で合う文字の値のパス
            "JSON_SEARCH" => {
                arg_count(name, vals, 3, 64)?;
                if vals[0].is_null() || vals[1].is_null() || vals[2].is_null() {
                    return Ok(Value::Null);
                }
                let Some(doc) = json_arg(name, &vals[0])? else { return Ok(Value::Null) };
                let all = match vals[1].to_string().to_ascii_lowercase().as_str() {
                    "one" => false,
                    "all" => true,
                    _ => return exec_err("JSON_SEARCH の 2 つ目は 'one' か 'all' です"),
                };
                let pat = vals[2].to_string();
                let esc = match vals.get(3) {
                    Some(Value::Null) | None => Some('\\'),
                    Some(v) => v.to_string().chars().next().or(Some('\\')),
                };
                fn key_path(k: &str) -> String {
                    if !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$') && !k.starts_with(|c: char| c.is_ascii_digit()) {
                        format!(".{k}")
                    } else {
                        format!(".\"{}\"", k.replace('"', "\\\""))
                    }
                }
                fn walk(j: &Json, path: &str, pat: &str, esc: Option<char>, all: bool, out: &mut Vec<String>) {
                    if !all && !out.is_empty() {
                        return;
                    }
                    match j {
                        Json::Str(t) => {
                            if like(t, pat, esc) {
                                out.push(path.to_string());
                            }
                        }
                        Json::Arr(a) => {
                            for (i, x) in a.iter().enumerate() {
                                walk(x, &format!("{path}[{i}]"), pat, esc, all, out);
                            }
                        }
                        Json::Obj(o) => {
                            for (k, x) in o {
                                walk(x, &format!("{path}{}", key_path(k)), pat, esc, all, out);
                            }
                        }
                        _ => {}
                    }
                }
                let mut out = Vec::new();
                if vals.len() > 4 {
                    for p in &vals[4..] {
                        if p.is_null() {
                            return Ok(Value::Null);
                        }
                        let ptxt = p.to_string();
                        let path = json_path(p)?;
                        let mut found = Vec::new();
                        json::extract(&doc, &path, &mut found);
                        for f in found {
                            walk(f, ptxt.trim(), &pat, esc, all, &mut out);
                        }
                    }
                } else {
                    walk(&doc, "$", &pat, esc, all, &mut out);
                }
                out.dedup();
                match out.len() {
                    0 => Value::Null,
                    1 => Value::Json(Json::Str(out.remove(0)).text()),
                    _ => Value::Json(Json::Arr(out.into_iter().map(Json::Str).collect()).text()),
                }
            }
            _ => return Err(DbError::Exec(String::new())),
        })
    })();
    match r {
        Err(DbError::Exec(m)) if m.is_empty() => None,
        r => Some(r),
    }
}

fn regex_of(name: &str, p: &Value, mode: Option<&Value>) -> Result<crate::regex::Regex> {
    let ci = !mode.is_some_and(|m| m.to_string().contains('c'));
    crate::regex::Regex::new(&p.to_string(), ci).map_err(|e| DbError::Exec(format!("{name}: {e}")))
}

fn rand_u64() -> u64 {
    use std::cell::Cell;
    thread_local!(static S: Cell<u64> = const { Cell::new(0) });
    S.with(|s| {
        let mut x = s.get();
        if x == 0 {
            x = crate::time::now_micros() as u64 ^ 0x9E37_79B9_7F4A_7C15 ^ (std::process::id() as u64) << 32;
        }
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.set(x);
        x
    })
}

fn call(name: &str, args: &[Expr], star: bool, distinct: bool, ctx: &Ctx) -> Result<Value> {
    // BEGIN ... END のストアド関数（文の外で呼んで覚えた値。routine.rs の run_deferred）
    if name == "__SF__" {
        let f = match args.first() {
            Some(Expr::Literal(Value::Text(f))) => f.clone(),
            _ => return exec_err("__SF__ の使い方が正しくありません"),
        };
        let vals = args[1..].iter().map(|a| eval(a, ctx)).collect::<Result<Vec<_>>>()?;
        return Ok(crate::routine::deferred_function_value(&f, vals));
    }
    if AGGREGATES.contains(&name) {
        return aggregate(name, args, star, distinct, ctx);
    }
    if star {
        return exec_err(format!("{name}(*) は使えません"));
    }
    // 使わない側を計算しない関数
    match name {
        // シーケンス：引数は名前（列として読まない）
        "NEXTVAL" | "LASTVAL" | "SETVAL" => {
            let seq = match args.first() {
                Some(Expr::Column { name: n, .. } | Expr::ColumnAt { name: n, .. }) => n.clone(),
                Some(Expr::Literal(Value::Text(t))) => t.rsplit('.').next().unwrap_or(t).to_string(),
                _ => return exec_err(format!("{name} の引数はシーケンスの名前です（例：{name}(s)）")),
            };
            return match name {
                "NEXTVAL" if args.len() == 1 => Ok(Value::Int(crate::sequence::nextval(&seq)?)),
                "LASTVAL" if args.len() == 1 => Ok(crate::sequence::lastval(&seq)?.map(Value::Int).unwrap_or(Value::Null)),
                "SETVAL" if (2..=4).contains(&args.len()) => {
                    let n = eval(&args[1], ctx)?;
                    if n.is_null() {
                        return Ok(Value::Null);
                    }
                    let n = match n.coerce(crate::value::DataType::Int) {
                        Some(Value::Int(i)) => i,
                        _ => return exec_err("SETVAL の 2 つ目は整数です"),
                    };
                    let used = match args.get(2) {
                        Some(e) => is_true(&eval(e, ctx)?),
                        None => true,
                    };
                    Ok(crate::sequence::setval(&seq, n, used)?.map(Value::Int).unwrap_or(Value::Null))
                }
                _ => exec_err(format!("{name} の引数の数が違います")),
            };
        }
        "IF" => {
            if args.len() != 3 {
                return exec_err("IF には引数が 3 つ必要です");
            }
            return if is_true(&eval(&args[0], ctx)?) { eval(&args[1], ctx) } else { eval(&args[2], ctx) };
        }
        "COALESCE" | "IFNULL" => {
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
        "INTERVAL" => return exec_err("INTERVAL は日付と + か - で使います（例：d + INTERVAL 1 DAY）"),
        // SLEEP(秒)：0 を返す。KILL・max_execution_time で途中で止まったら 1（MySQL と同じ）
        "SLEEP" => {
            if args.len() != 1 {
                return exec_err("SLEEP には引数が 1 つ必要です");
            }
            let v = eval(&args[0], ctx)?;
            let secs = match v.clone().coerce(crate::value::DataType::Real) {
                Some(Value::Real(s)) if s >= 0.0 => s,
                _ if v.is_null() => return exec_err("SLEEP の秒数が NULL です"),
                _ => return exec_err(format!("SLEEP の秒数が正しくありません（{}）", v.to_sql())),
            };
            let end = std::time::Instant::now() + std::time::Duration::from_secs_f64(secs.min(31_536_000.0));
            loop {
                if crate::executor::check_interrupt_now().is_err() {
                    return Ok(Value::Int(1));
                }
                let now = std::time::Instant::now();
                if now >= end {
                    return Ok(Value::Int(0));
                }
                std::thread::sleep((end - now).min(std::time::Duration::from_millis(20)));
            }
        }
        "DATE_ADD" | "DATE_SUB" | "ADDDATE" | "SUBDATE" if args.len() == 2 => {
            if let Some((n, unit)) = as_interval(&args[1]) {
                let d = eval(&args[0], ctx)?;
                let n = eval(n, ctx)?;
                let sign = if name.ends_with("SUB") || name == "SUBDATE" { -1 } else { 1 };
                return crate::datefn::add_interval(&d, &n, &unit, sign);
            }
        }
        _ => {}
    }
    let vals: Vec<Value> = args.iter().map(|a| eval(a, ctx)).collect::<Result<_>>()?;
    if let Some(r) = crate::morefn::call(name, &vals, args) {
        return r;
    }
    if let Some(r) = crate::datefn::call(name, &vals) {
        return r;
    }
    if name.starts_with("JSON_")
        && let Some(r) = json_fn(name, &vals)
    {
        return r;
    }
    let any_null = vals.iter().any(|v| v.is_null());
    match name {
        "CAST" => {
            let ty = vals[1].to_string();
            cast(vals[0].clone(), &ty)
        }
        "__QUANT" => {
            // 外側を参照しない ANY/ALL を先に実行したもの：[x, 演算子, ALL か, 値...]
            let op = match vals[1].to_string().as_str() {
                "=" => BinaryOp::Eq,
                "<>" | "!=" => BinaryOp::Ne,
                "<" => BinaryOp::Lt,
                "<=" => BinaryOp::Le,
                ">" => BinaryOp::Gt,
                ">=" => BinaryOp::Ge,
                "==" => BinaryOp::ExactEq,
                "!==" => BinaryOp::ExactNe,
                o => return exec_err(format!("ANY・ALL に演算子 {o} は使えません")),
            };
            quantified(&vals[0], op, matches!(vals[2], Value::Bool(true)), &vals[3..])
        }
        "MD5" | "SHA" | "SHA1" | "SHA2" | "CRC32" => {
            arg_count(name, &vals, if name == "SHA2" { 2 } else { 1 }, if name == "SHA2" { 2 } else { 1 })?;
            if any_null {
                return Ok(Value::Null);
            }
            let text;
            let b: &[u8] = match &vals[0] {
                Value::Blob(b) => b,
                v => {
                    text = v.to_string();
                    text.as_bytes()
                }
            };
            let hex = |h: &[u8]| Value::Text(crate::sha::hex(h));
            Ok(match name {
                "MD5" => hex(&crate::sha::md5(b)),
                "SHA" | "SHA1" => hex(&crate::sha::sha1(b)),
                "CRC32" => Value::Int(crate::sha::crc32(b) as i64),
                _ => match to_num(vals[1].clone())? {
                    Value::Int(0 | 256) => hex(&crate::sha::sha256(b)),
                    Value::Int(224) => hex(&crate::sha::sha224(b)),
                    Value::Int(384) => hex(&crate::sha::sha384(b)),
                    Value::Int(512) => hex(&crate::sha::sha512(b)),
                    _ => Value::Null,
                },
            })
        }
        "MATCH" | "__MATCH" => {
            // MATCH(モード, 語, 列...)・__MATCH(モード, 重み, 表, インデックス, 語, 列...)
            let resolved = name == "__MATCH";
            let boolean = vals[0].to_string() == "BOOLEAN";
            let (weights, text, cols) = if resolved {
                (crate::fulltext::decode_weights(&vals[1].to_string()), vals[4].to_string(), &vals[5..])
            } else {
                (std::collections::HashMap::new(), if vals[1].is_null() { String::new() } else { vals[1].to_string() }, &vals[2..])
            };
            let q = crate::fulltext::Query { terms: crate::fulltext::parse_query(&text, boolean), weights };
            let texts: Vec<String> = cols.iter().filter(|v| !v.is_null()).map(|v| v.to_string()).collect();
            Ok(Value::Real(crate::fulltext::score(&q, &texts)))
        }
        "IS_TRUTH" => {
            let t = truth(&vals[0])?;
            let hit = match vals[1].to_string().as_str() {
                "TRUE" => t == Some(true),
                "FALSE" => t == Some(false),
                _ => t.is_none(),
            };
            Ok(Value::Bool(hit != matches!(vals[2], Value::Bool(true))))
        }
        "UPPER" | "UCASE" | "LOWER" | "LCASE" | "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" | "OCTET_LENGTH"
        | "TRIM" | "LTRIM" | "RTRIM" | "REVERSE" | "ASCII" | "ORD" | "HEX" | "UNHEX" | "BIT_LENGTH"
        | "TO_BASE64" | "FROM_BASE64" | "QUOTE" | "SPACE" => {
            arg_count(name, &vals, 1, 1)?;
            let v = &vals[0];
            if v.is_null() {
                return Ok(Value::Null);
            }
            let s = v.to_string();
            Ok(match name {
                "UPPER" | "UCASE" => Value::Text(s.to_uppercase()),
                "LOWER" | "LCASE" => Value::Text(s.to_lowercase()),
                // KuraSQL の LENGTH は文字数（MySQL はバイト数）。バイト数は OCTET_LENGTH
                "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" => match v {
                    Value::Blob(b) => Value::Int(b.len() as i64),
                    _ => Value::Int(s.chars().count() as i64),
                },
                "OCTET_LENGTH" => Value::Int(match v {
                    Value::Blob(b) => b.len(),
                    _ => s.len(),
                } as i64),
                "BIT_LENGTH" => Value::Int(s.len() as i64 * 8),
                "TRIM" => Value::Text(s.trim_matches(' ').into()),
                "LTRIM" => Value::Text(s.trim_start_matches(' ').into()),
                "RTRIM" => Value::Text(s.trim_end_matches(' ').into()),
                "REVERSE" => Value::Text(s.chars().rev().collect()),
                "ASCII" => Value::Int(s.bytes().next().unwrap_or(0) as i64),
                // 先頭の文字の UTF-8 のバイトを並べた値（MySQL と同じ：ORD('あ') = 0xE38182）
                "ORD" => Value::Int(s.chars().next().map(|c| {
                    let mut b = [0u8; 4];
                    c.encode_utf8(&mut b).bytes().fold(0i64, |a, x| a * 256 + x as i64)
                }).unwrap_or(0)),
                "HEX" => match v {
                    Value::Int(i) => Value::Text(format!("{:X}", i)),
                    Value::Blob(b) => Value::Text(b.iter().map(|x| format!("{x:02X}")).collect()),
                    _ => Value::Text(s.bytes().map(|x| format!("{x:02X}")).collect()),
                },
                "UNHEX" => {
                    let h = if s.len() % 2 == 1 { format!("0{s}") } else { s };
                    match (0..h.len()).step_by(2).map(|k| u8::from_str_radix(&h[k..k + 2], 16)).collect::<std::result::Result<Vec<u8>, _>>() {
                        Ok(b) => Value::Blob(b),
                        Err(_) => Value::Null,
                    }
                }
                "TO_BASE64" => Value::Text(base64_encode(match v {
                    Value::Blob(b) => b,
                    _ => s.as_bytes(),
                })),
                "FROM_BASE64" => match base64_decode(&s) {
                    Some(b) => Value::Blob(b),
                    None => Value::Null,
                },
                "QUOTE" => Value::Text(format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))),
                "SPACE" => Value::Text(" ".repeat(int_arg(name, v)?.clamp(0, 1_000_000) as usize)),
                _ => Value::Text(s),
            })
        }
        "TRIM_MODE" => {
            if any_null {
                return Ok(Value::Null);
            }
            let (s, w, mode) = (vals[0].to_string(), vals[1].to_string(), vals[2].to_string());
            if w.is_empty() {
                return Ok(Value::Text(s));
            }
            let mut t = s.as_str();
            if mode != "TRAILING" {
                while let Some(r) = t.strip_prefix(w.as_str()) {
                    t = r;
                }
            }
            if mode != "LEADING" {
                while let Some(r) = t.strip_suffix(w.as_str()) {
                    t = r;
                }
            }
            Ok(Value::Text(t.into()))
        }
        "SUBSTRING" | "SUBSTR" | "MID" => {
            arg_count(name, &vals, 2, 3)?;
            if any_null {
                return Ok(Value::Null);
            }
            let cs: Vec<char> = vals[0].to_string().chars().collect();
            let n = cs.len() as i64;
            let pos = int_arg(name, &vals[1])?;
            let start = if pos > 0 {
                pos - 1
            } else if pos < 0 {
                n + pos
            } else {
                return Ok(Value::Text(String::new()));
            };
            if start < 0 || start >= n {
                return Ok(Value::Text(String::new()));
            }
            let len = match vals.get(2) {
                Some(l) => int_arg(name, l)?.max(0),
                None => n,
            };
            let end = (start.saturating_add(len)).min(n);
            Ok(Value::Text(cs[start as usize..end as usize].iter().collect()))
        }
        "SUBSTRING_INDEX" => {
            arg_count(name, &vals, 3, 3)?;
            if any_null {
                return Ok(Value::Null);
            }
            let (s, d) = (vals[0].to_string(), vals[1].to_string());
            let k = int_arg(name, &vals[2])?;
            if d.is_empty() || k == 0 {
                return Ok(Value::Text(String::new()));
            }
            let parts: Vec<&str> = s.split(d.as_str()).collect();
            let k = k.unsigned_abs() as usize;
            Ok(Value::Text(if int_arg(name, &vals[2])? > 0 {
                parts[..k.min(parts.len())].join(&d)
            } else {
                parts[parts.len().saturating_sub(k)..].join(&d)
            }))
        }
        "LEFT" | "RIGHT" => {
            arg_count(name, &vals, 2, 2)?;
            if any_null {
                return Ok(Value::Null);
            }
            let cs: Vec<char> = vals[0].to_string().chars().collect();
            let k = (int_arg(name, &vals[1])?.max(0) as usize).min(cs.len());
            Ok(Value::Text(if name == "LEFT" { cs[..k].iter().collect() } else { cs[cs.len() - k..].iter().collect() }))
        }
        "INSERT" => {
            arg_count(name, &vals, 4, 4)?;
            if any_null {
                return Ok(Value::Null);
            }
            let cs: Vec<char> = vals[0].to_string().chars().collect();
            let pos = int_arg(name, &vals[1])?;
            let len = int_arg(name, &vals[2])?.max(0) as usize;
            if pos < 1 || pos as usize > cs.len() {
                return Ok(Value::Text(cs.iter().collect()));
            }
            let st = pos as usize - 1;
            let end = (st + len).min(cs.len());
            Ok(Value::Text(format!(
                "{}{}{}",
                cs[..st].iter().collect::<String>(),
                vals[3],
                cs[end..].iter().collect::<String>()
            )))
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
        "INSTR" | "LOCATE" => {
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
            // 比べる形にして探し、元の文字の位置で返す
            let n_chars = hay.chars().count();
            if from > n_chars {
                return Ok(Value::Int(0));
            }
            let (hc, map) = crate::value::fold_with_map(&hay);
            let nc: Vec<char> = crate::value::fold_chars(&needle).collect();
            let start = map.iter().position(|&o| o >= from).unwrap_or(hc.len());
            let hit = (start..=hc.len().saturating_sub(nc.len())).find(|&i| i + nc.len() <= hc.len() && hc[i..i + nc.len()] == nc[..]);
            Ok(Value::Int(match hit {
                Some(i) if i < map.len() => map[i] as i64 + 1,
                Some(_) => n_chars as i64 + 1,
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
            // MySQL と同じく、結果が max_allowed_packet（64MB）を超えるなら NULL
            let n = int_arg(name, &vals[1])?.max(0) as usize;
            let s = vals[0].to_string();
            if s.len().saturating_mul(n) > crate::heap::MAX_ROW {
                return Ok(Value::Null);
            }
            Ok(Value::Text(s.repeat(n)))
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
        "FIELD" => {
            if vals.is_empty() || vals[0].is_null() {
                return Ok(Value::Int(0));
            }
            for (i, v) in vals[1..].iter().enumerate() {
                if is_true(&binary(BinaryOp::Eq, vals[0].clone(), v.clone())?) {
                    return Ok(Value::Int(i as i64 + 1));
                }
            }
            Ok(Value::Int(0))
        }
        "ELT" => {
            if vals.is_empty() {
                return exec_err("ELT には引数が必要です");
            }
            let k = int_arg(name, &vals[0])?;
            Ok(if k >= 1 && (k as usize) < vals.len() { vals[k as usize].clone() } else { Value::Null })
        }
        "FIND_IN_SET" => {
            arg_count(name, &vals, 2, 2)?;
            if any_null {
                return Ok(Value::Null);
            }
            let needle = vals[0].to_string();
            let list = vals[1].to_string();
            Ok(Value::Int(
                list.split(',').position(|x| x.eq_ignore_ascii_case(&needle)).map(|p| p as i64 + 1).unwrap_or(0),
            ))
        }
        "STRCMP" => {
            arg_count(name, &vals, 2, 2)?;
            if any_null {
                return Ok(Value::Null);
            }
            Ok(Value::Int(match crate::value::text_cmp(&vals[0].to_string(), &vals[1].to_string()) {
                Ordering::Less => -1,
                Ordering::Equal => 0,
                Ordering::Greater => 1,
            }))
        }
        // CHAR(n, ...)：数をバイトにして並べる（MySQL と同じ：CHAR(65, 66) は 'AB'、CHAR(0xE38182) は 'あ'）。
        // UTF-8 として読めなければバイト列のまま
        "CHAR" => {
            let mut b: Vec<u8> = Vec::new();
            for v in &vals {
                let x = match v {
                    Value::Null => continue,
                    Value::Blob(bs) => bs.iter().fold(0u64, |a, x| (a << 8) | *x as u64),
                    v => match bits(v)? {
                        Some(x) => x as u64,
                        None => continue,
                    },
                } as u32;
                let bytes = x.to_be_bytes();
                let skip = bytes.iter().take(3).take_while(|y| **y == 0).count();
                b.extend_from_slice(&bytes[skip..]);
            }
            Ok(match String::from_utf8(b) {
                Ok(s) => Value::Text(s),
                Err(e) => Value::Blob(e.into_bytes()),
            })
        }
        "FORMAT" => {
            arg_count(name, &vals, 2, 3)?;
            if vals[0].is_null() || vals[1].is_null() {
                return Ok(Value::Null);
            }
            let d = int_arg(name, &vals[1])?.clamp(0, 30) as i32;
            let x = match to_num(vals[0].clone())? {
                Value::Decimal(x) => x,
                Value::Int(i) => Decimal::from_i64(i),
                Value::Real(r) => Decimal::from_f64(r).ok_or_else(overflow)?,
                _ => Decimal::from_i64(0),
            };
            let r = x.round_to(d, false).ok_or_else(overflow)?.rescale(d as u8).ok_or_else(overflow)?;
            let s = r.abs().to_string();
            let (ip, fp) = match s.split_once('.') {
                Some((a, b)) => (a.to_string(), Some(b.to_string())),
                None => (s, None),
            };
            let mut grouped = String::new();
            for (i, ch) in ip.chars().enumerate() {
                if i > 0 && (ip.len() - i) % 3 == 0 {
                    grouped.push(',');
                }
                grouped.push(ch);
            }
            Ok(Value::Text(format!(
                "{}{}{}",
                if r.m < 0 { "-" } else { "" },
                grouped,
                fp.map(|f| format!(".{f}")).unwrap_or_default()
            )))
        }
        "REGEXP_LIKE" => {
            arg_count(name, &vals, 2, 3)?;
            if vals[0].is_null() || vals[1].is_null() {
                return Ok(Value::Null);
            }
            Ok(Value::Bool(regex_of(name, &vals[1], vals.get(2))?.is_match(&vals[0].to_string())))
        }
        "REGEXP_INSTR" | "REGEXP_SUBSTR" => {
            // (文字, 型 [, 開始位置 [, 何番目 [, (INSTR だけ) 0=始まり 1=終わりの次 ] [, 区別]]])
            let instr = name == "REGEXP_INSTR";
            arg_count(name, &vals, 2, if instr { 6 } else { 5 })?;
            if any_null {
                return Ok(Value::Null);
            }
            let int_at = |k: usize, min: i64| -> Result<i64> {
                match vals.get(k) {
                    None => Ok(min.max(1)),
                    Some(v) => match to_num(v.clone())? {
                        Value::Int(i) if i >= min => Ok(i),
                        _ => exec_err(format!("{name} の {} 番目の引数が正しくありません", k + 1)),
                    },
                }
            };
            let start = (int_at(2, 1)? - 1) as usize;
            let nth = int_at(3, 1)?.max(1) as usize;
            let ret_end = instr && int_at(4, 0).map(|x| vals.get(4).is_some() && x == 1)?;
            let mode = vals.get(if instr { 5 } else { 4 });
            let cs: Vec<char> = vals[0].to_string().chars().collect();
            let re = regex_of(name, &vals[1], mode)?;
            let mut found = None;
            let mut pos = start.min(cs.len());
            for _ in 0..nth {
                found = re.find(&cs, pos);
                match found {
                    Some((a, b)) => pos = if b > a { b } else { a + 1 },
                    None => break,
                }
                if pos > cs.len() {
                    break;
                }
            }
            Ok(match (name, found) {
                ("REGEXP_INSTR", Some((_, b))) if ret_end => Value::Int(b as i64 + 1),
                ("REGEXP_INSTR", Some((a, _))) => Value::Int(a as i64 + 1),
                ("REGEXP_INSTR", None) => Value::Int(0),
                (_, Some((a, b))) => Value::Text(cs[a..b].iter().collect()),
                (_, None) => Value::Null,
            })
        }
        "REGEXP_REPLACE" => {
            // REGEXP_REPLACE(文字, 型, 置き換え [, 開始位置 [, 何番目（0 は全部） [, 区別]]])
            arg_count(name, &vals, 3, 6)?;
            if any_null {
                return Ok(Value::Null);
            }
            let cs: Vec<char> = vals[0].to_string().chars().collect();
            let re = regex_of(name, &vals[1], vals.get(5))?;
            let rep: Vec<char> = vals[2].to_string().chars().collect();
            let start = match vals.get(3) {
                Some(v) => match to_num(v.clone())? {
                    Value::Int(i) if i >= 1 => (i - 1) as usize,
                    _ => return exec_err("REGEXP_REPLACE の開始位置は 1 以上にしてください"),
                },
                None => 0,
            };
            let nth = match vals.get(4) {
                Some(v) => match to_num(v.clone())? {
                    Value::Int(i) if i >= 0 => i as usize,
                    _ => return exec_err("REGEXP_REPLACE の何番目は 0 以上にしてください"),
                },
                None => 0,
            };
            // 置き換えの $1・\1 はかっこの中身
            let expand = |caps: &[Option<(usize, usize)>], out: &mut String| {
                let mut i = 0;
                while i < rep.len() {
                    let c = rep[i];
                    if (c == '$' || c == '\\') && i + 1 < rep.len() && rep[i + 1].is_ascii_digit() {
                        let g = rep[i + 1] as usize - '0' as usize;
                        if let Some(Some((a, b))) = caps.get(g) {
                            out.extend(&cs[*a..*b]);
                        }
                        i += 2;
                    } else if c == '\\' && i + 1 < rep.len() {
                        out.push(rep[i + 1]);
                        i += 2;
                    } else {
                        out.push(c);
                        i += 1;
                    }
                }
            };
            let start = start.min(cs.len());
            let mut out: String = cs[..start].iter().collect();
            let mut pos = start;
            let mut count = 0;
            while let Some(caps) = re.captures(&cs, pos) {
                let (a, b) = caps[0].unwrap();
                count += 1;
                out.extend(&cs[pos..a]);
                if nth == 0 || count == nth {
                    expand(&caps, &mut out);
                } else {
                    out.extend(&cs[a..b]);
                }
                if b == a {
                    if a < cs.len() {
                        out.push(cs[a]);
                    }
                    pos = a + 1;
                } else {
                    pos = b;
                }
                if pos > cs.len() {
                    break;
                }
            }
            if pos <= cs.len() {
                out.extend(&cs[pos..]);
            }
            Ok(Value::Text(out))
        }
        "NULLIF" => {
            arg_count(name, &vals, 2, 2)?;
            if is_true(&binary(BinaryOp::Eq, vals[0].clone(), vals[1].clone())?) {
                Ok(Value::Null)
            } else {
                Ok(vals[0].clone())
            }
        }
        "ISNULL" => {
            arg_count(name, &vals, 1, 1)?;
            Ok(Value::Int(vals[0].is_null() as i64))
        }
        "ABS" | "SIGN" | "FLOOR" | "CEIL" | "CEILING" => {
            arg_count(name, &vals, 1, 1)?;
            let v = to_num(vals[0].clone())?;
            Ok(match v {
                Value::Null => Value::Null,
                Value::Int(i) => match name {
                    "ABS" => Value::Int(i.checked_abs().ok_or_else(overflow)?),
                    "SIGN" => Value::Int(i.signum()),
                    _ => Value::Int(i),
                },
                Value::Decimal(d) => match name {
                    "ABS" => Value::Decimal(d.abs()),
                    "SIGN" => Value::Int(d.m.signum() as i64),
                    "FLOOR" => Value::Int(i64::try_from(d.floor()).map_err(|_| overflow())?),
                    _ => Value::Int(i64::try_from(d.ceil()).map_err(|_| overflow())?),
                },
                Value::Real(x) => match name {
                    "ABS" => Value::Real(x.abs()),
                    "SIGN" => Value::Int(if x > 0.0 { 1 } else if x < 0.0 { -1 } else { 0 }),
                    "FLOOR" => Value::Real(x.floor()),
                    _ => Value::Real(x.ceil()),
                },
                _ => unreachable!(),
            })
        }
        "SQRT" | "EXP" | "LN" | "LOG10" | "LOG2" | "SIN" | "COS" | "TAN" | "ASIN" | "ACOS" | "ATAN" | "ATAN2" | "COT"
        | "DEGREES" | "RADIANS" | "LOG" => {
            arg_count(name, &vals, 1, 2)?;
            if any_null {
                return Ok(Value::Null);
            }
            let f = |v: &Value| -> Result<f64> {
                match to_num(v.clone())?.coerce(DataType::Real) {
                    Some(Value::Real(r)) => Ok(r),
                    _ => exec_err(format!("{name} は数に使います")),
                }
            };
            let x = f(&vals[0])?;
            let r = match name {
                "SQRT" => x.sqrt(),
                "EXP" => x.exp(),
                "LN" => x.ln(),
                "LOG10" => x.log10(),
                "LOG2" => x.log2(),
                "LOG" => match vals.get(1) {
                    Some(b) => f(b)?.ln() / x.ln(),
                    None => x.ln(),
                },
                "SIN" => x.sin(),
                "COS" => x.cos(),
                "TAN" => x.tan(),
                "ASIN" => x.asin(),
                "ACOS" => x.acos(),
                "ATAN" | "ATAN2" => match vals.get(1) {
                    Some(b) => x.atan2(f(b)?),
                    None => x.atan(),
                },
                "COT" => 1.0 / x.tan(),
                "DEGREES" => x.to_degrees(),
                _ => x.to_radians(),
            };
            Ok(if r.is_finite() { Value::Real(r) } else { Value::Null })
        }
        "ROUND" | "TRUNCATE" => {
            arg_count(name, &vals, if name == "ROUND" { 1 } else { 2 }, 2)?;
            if any_null {
                return Ok(Value::Null);
            }
            let d = match vals.get(1) {
                None => 0,
                Some(v) => int_arg(name, v)?.clamp(-38, 30) as i32,
            };
            let trunc = name == "TRUNCATE";
            match to_num(vals[0].clone())? {
                Value::Int(i) if d >= 0 => Ok(Value::Int(i)),
                Value::Int(i) => {
                    let r = Decimal::from_i64(i).round_to(d, trunc).ok_or_else(overflow)?;
                    Ok(Value::Int(r.round_i64().ok_or_else(overflow)?))
                }
                Value::Decimal(x) => Ok(Value::Decimal(x.round_to(d, trunc).ok_or_else(overflow)?)),
                Value::Real(x) => {
                    let m = 10f64.powi(d);
                    let y = x * m;
                    Ok(Value::Real(if trunc { y.trunc() } else { y.round() } / m))
                }
                _ => unreachable!(),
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
            let f = |v: &Value| match to_num(v.clone()).ok().and_then(|x| x.coerce(DataType::Real)) {
                Some(Value::Real(r)) => Ok(r),
                _ => exec_err("POW は数に使います"),
            };
            Ok(Value::Real(f(&vals[0])?.powf(f(&vals[1])?)))
        }
        "PI" => {
            arg_count(name, &vals, 0, 0)?;
            Ok(Value::Real(std::f64::consts::PI))
        }
        "RAND" => Ok(Value::Real((rand_u64() >> 11) as f64 / (1u64 << 53) as f64)),
        "UUID" => {
            let a = rand_u64();
            let b = rand_u64();
            let h = format!("{a:016x}{b:016x}");
            Ok(Value::Text(format!(
                "{}-{}-4{}-{:x}{}-{}",
                &h[0..8],
                &h[8..12],
                &h[13..16],
                8 | (b & 3),
                &h[17..20],
                &h[20..32]
            )))
        }
        // BIN・OCT・CONV（数の書き方を変える。MySQL と同じく 64 ビットの符号なし）
        "BIN" | "OCT" | "CONV" => {
            let (from, to) = match name {
                "BIN" => {
                    arg_count(name, &vals, 1, 1)?;
                    (10, 2)
                }
                "OCT" => {
                    arg_count(name, &vals, 1, 1)?;
                    (10, 8)
                }
                _ => {
                    arg_count(name, &vals, 3, 3)?;
                    let b = |v: &Value| match v.clone().coerce(DataType::Int) {
                        Some(Value::Int(i)) => i.unsigned_abs() as u32,
                        _ => 0,
                    };
                    (b(&vals[1]), b(&vals[2]))
                }
            };
            if any_null || !(2..=36).contains(&from) || !(2..=36).contains(&to) {
                return Ok(Value::Null);
            }
            let text = vals[0].to_string();
            let t = text.trim();
            let (neg, digits) = match t.strip_prefix('-') {
                Some(d) => (true, d),
                None => (false, t),
            };
            // 読める先頭の部分だけ（MySQL と同じ）
            let mut n: u64 = 0;
            for c in digits.chars() {
                match c.to_digit(from) {
                    Some(d) => n = n.wrapping_mul(from as u64).wrapping_add(d as u64),
                    None => break,
                }
            }
            if neg {
                n = n.wrapping_neg();
            }
            let mut out = Vec::new();
            loop {
                out.push(std::char::from_digit((n % to as u64) as u32, to).unwrap().to_ascii_uppercase());
                n /= to as u64;
                if n == 0 {
                    break;
                }
            }
            Ok(Value::Text(out.iter().rev().collect()))
        }
        // UUID の文字列 ⇔ 16 バイト（2 つ目が真なら時刻の部分を前に入れ替える。MySQL と同じ）
        "UUID_TO_BIN" => {
            arg_count(name, &vals, 1, 2)?;
            if vals[0].is_null() {
                return Ok(Value::Null);
            }
            let hex: String = vals[0].to_string().chars().filter(|c| *c != '-' && *c != '{' && *c != '}').collect();
            let mut b = base_hex(&hex).filter(|b| b.len() == 16).ok_or_else(|| DbError::Exec(format!("Incorrect string value: '{}' for function uuid_to_bin（UUID ではありません）", vals[0])))?;
            if vals.get(1).is_some_and(is_true) {
                let mut s = Vec::with_capacity(16);
                s.extend_from_slice(&b[6..8]);
                s.extend_from_slice(&b[4..6]);
                s.extend_from_slice(&b[0..4]);
                s.extend_from_slice(&b[8..]);
                b = s;
            }
            Ok(Value::Blob(b))
        }
        "BIN_TO_UUID" => {
            arg_count(name, &vals, 1, 2)?;
            let b = match &vals[0] {
                Value::Null => return Ok(Value::Null),
                Value::Blob(b) => b.clone(),
                v => v.to_string().into_bytes(),
            };
            if b.len() != 16 {
                return exec_err("BIN_TO_UUID には 16 バイトの値を渡してください");
            }
            let b = if vals.get(1).is_some_and(is_true) {
                let mut s = Vec::with_capacity(16);
                s.extend_from_slice(&b[4..8]);
                s.extend_from_slice(&b[2..4]);
                s.extend_from_slice(&b[0..2]);
                s.extend_from_slice(&b[8..]);
                s
            } else {
                b
            };
            let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
            Ok(Value::Text(format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])))
        }
        "BIT_COUNT" => {
            arg_count(name, &vals, 1, 1)?;
            Ok(match bits(&vals[0])? {
                None => Value::Null,
                Some(x) => Value::Int((x as u64).count_ones() as i64),
            })
        }
        "ROW" => exec_err(format!("Operand should contain 1 column(s)（行 ({} 列) は比較・IN でだけ使えます）", vals.len())),
        // ANY_VALUE(x)：どれかの行の値（GROUP BY の確かめを外す）
        "ANY_VALUE" => {
            arg_count(name, &vals, 1, 1)?;
            Ok(vals[0].clone())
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
                let o = v.compare(&best).ok_or_else(|| DbError::Exec(format!("{name}: 型の違う値は比べられません")))?;
                if (name == "GREATEST" && o == Ordering::Greater) || (name == "LEAST" && o == Ordering::Less) {
                    best = v.clone();
                }
            }
            Ok(best)
        }
        "DATABASE" | "SCHEMA" => Ok(crate::infoschema::sys_var("database").unwrap_or(Value::Null)),
        "ROW_COUNT" => Ok(Value::Int(ROW_COUNT.with(|c| c.get()))),
        "FOUND_ROWS" => Ok(Value::Int(FOUND_ROWS.with(|c| c.get()))),
        "VERSION" => Ok(crate::infoschema::sys_var("version").unwrap_or(Value::Null)),
        "CURRENT_USER" => Ok(crate::infoschema::sys_var("current_user").unwrap_or(Value::Text("root@localhost".into()))),
        // USER() などは実際の接続元（CURRENT_USER() はアカウント。MySQL と同じ）
        "USER" | "SESSION_USER" | "SYSTEM_USER" => Ok(crate::infoschema::sys_var("session_user").unwrap_or(Value::Text("root@localhost".into()))),
        "CONNECTION_ID" => Ok(crate::infoschema::sys_var("pseudo_thread_id").unwrap_or(Value::Int(0))),
        "CURRENT_ROLE" => Ok(crate::infoschema::sys_var("current_role").unwrap_or(Value::Text("NONE".into()))),
        "LAST_INSERT_ID" => Ok(Value::Int(LAST_INSERT_ID.with(|c| c.get()))),
        _ if crate::ast::WINDOW_ONLY.contains(&name) => exec_err(format!("{name} は窓関数です。{name}() OVER (...) の形で使ってください")),
        _ => exec_err(format!("関数 {name} はありません")),
    }
}

/// 16 進の文字列をバイトに（読めなければ None）
fn base_hex(h: &str) -> Option<Vec<u8>> {
    if !h.is_ascii() || h.len() % 2 == 1 {
        return None;
    }
    (0..h.len()).step_by(2).map(|k| u8::from_str_radix(&h[k..k + 2], 16).ok()).collect()
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(b: &[u8]) -> String {
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            if k <= c.len() {
                out.push(B64[(n >> (18 - 6 * k) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=') {
        let v = B64.iter().position(|x| *x == c)? as u32;
        buf = buf << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits & 0xFF) as u8);
        }
    }
    Some(out)
}
