//! 複合文（BEGIN ... END）を動かす：トリガー・ストアドプロシージャ・ストアド関数の本文。
//!
//! - DECLARE した変数と、トリガーの NEW・OLD の行は、このスレッドの「枠」に持つ（トリガー・CALL・関数が入れ子になっても積む）
//! - SQL 文は、動かす直前に NEW.列・OLD.列・DECLARE した変数を値に置き換えてから、ふつうに動かす
//!   （DECLARE した変数は、同じ名前の列より先に見る。MySQL と同じ）
//! - トリガーを動かしている表を、その本文から書き換えるとエラー 1442（MySQL と同じ）
//! - ハンドラー（DECLARE ... HANDLER）は、それを書いたブロックの中のエラー・警告を受け持つ
use crate::ast::{Expr, HandlerCond, PStmt, RTarget, Select, SetTarget, Source, Statement};
use crate::error::{exec_err, DbError, Result};
use crate::eval::{eval, is_true, Ctx, Scope};
use crate::value::{DataType, Value};
use crate::{Database, Output};
use std::cell::RefCell;

/// 本文の種類
#[derive(Clone, Copy, PartialEq, Default)]
enum Kind {
    #[default]
    Trigger,
    Procedure,
    Function,
}

/// 動いている本文 1 つ分の状態
#[derive(Default)]
struct Frame {
    kind: Kind,
    /// DECLARE した変数（名前は小文字, 型, 値）。ブロックを出るときに入った時の数へ戻す
    vars: Vec<(String, Option<DataType>, Value)>,
    /// トリガーの行（NEW・OLD）と、表の列名
    new: Option<Vec<Value>>,
    old: Option<Vec<Value>>,
    cols: Vec<String>,
    /// BEFORE のトリガー（NEW を書き換えられる）
    before: bool,
    /// DECLARE 名前 CONDITION で付けた名前
    conds: Vec<(String, HandlerCond)>,
    /// カーソル（名前, 問い合わせ, 開いていれば（行, 次の位置））
    cursors: Vec<Cursor>,
    /// プロシージャの中の SELECT の結果（CALL で返す）
    results: Vec<Output>,
    /// 関数の RETURN の値
    returned: Option<Value>,
}

impl Frame {
    fn var(&self, name: &str) -> Option<&Value> {
        self.vars.iter().rev().find(|(n, _, _)| n.eq_ignore_ascii_case(name)).map(|(_, _, v)| v)
    }
}

thread_local! {
    static FRAMES: RefCell<Vec<Frame>> = const { RefCell::new(Vec::new()) };
    /// いまトリガーを動かしている表（小文字）
    static FIRING: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// いま動いているプロシージャ・関数の名前（小文字。再帰の深さを数える）
    static CALLS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// カーソル（名前, 問い合わせ, 開いていれば（行, 次の位置））
type Cursor = (String, Select, Option<(Vec<Vec<Value>>, usize)>);

/// ブロック・繰り返しの抜け方
enum Flow {
    Next,
    Leave(String),
    Iterate(String),
    /// 関数の RETURN
    Return,
}

/// DECLARE した変数に入れる（SELECT ... INTO 変数 から）。複合文の外なら、または無い変数ならエラー
pub(crate) fn set_local(name: &str, v: Value) -> Result<()> {
    FRAMES.with(|f| {
        let mut f = f.borrow_mut();
        let Some(fr) = f.last_mut() else { return exec_err(format!("Undeclared variable: {name}")) };
        match fr.vars.iter_mut().rev().find(|(n, _, _)| n.eq_ignore_ascii_case(name)) {
            Some((_, ty, slot)) => {
                *slot = fit(v, *ty);
                Ok(())
            }
            None => exec_err(format!("Undeclared variable: {name}")),
        }
    })
}

/// 変数の型に合わせる（合わなければそのまま）
fn fit(v: Value, ty: Option<DataType>) -> Value {
    match ty {
        Some(t) if !v.is_null() => v.clone().coerce(t).unwrap_or(v),
        _ => v,
    }
}

/// トリガー・関数の中か（そこから呼んだプロシージャも。呼んだ文の一部なので、途中で確定できない）
fn inside_statement() -> bool {
    FRAMES.with(|f| f.borrow().iter().any(|fr| fr.kind != Kind::Procedure))
}

/// 複合文の本文を動かしている間か（中の文は作った人の権限で動く：SQL SECURITY DEFINER）
pub(crate) fn in_routine() -> bool {
    FRAMES.with(|f| !f.borrow().is_empty())
}

thread_local! {
    /// 列を引数に取る BEGIN ... END の関数の値（文ごと。関数名（小文字）と引数 → 値）。入れ子の文ごとに積む
    static SF_MEMO: RefCell<Vec<std::collections::HashMap<String, Value>>> = const { RefCell::new(Vec::new()) };
    /// 値がまだ無かった呼び出し（関数名, 引数）。文をやり直す前に呼んで SF_MEMO に入れる
    static SF_PENDING: RefCell<Vec<(String, Vec<Value>)>> = const { RefCell::new(Vec::new()) };
    /// 文の中に、後で呼ぶ関数の呼び出し（__SF__）を作ったか
    static SF_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn memo_key(name: &str, vals: &[Value]) -> String {
    format!("{name}\u{1}{vals:?}")
}

/// 式の中の __SF__(関数名, 引数...) の値：覚えていればその値、無ければ書き留めて NULL（文をやり直したときに入る）
pub(crate) fn deferred_function_value(name: &str, vals: Vec<Value>) -> Value {
    let key = memo_key(name, &vals);
    if let Some(v) = SF_MEMO.with(|m| m.borrow().last().and_then(|x| x.get(&key).cloned())) {
        return v;
    }
    SF_PENDING.with(|p| p.borrow_mut().push((name.to_string(), vals)));
    Value::Null
}

thread_local! {
    /// この CALL の中で確定・取り消しをしたか（したら CALL 全体の取り消し・やり直しはできない）
    static CALL_COMMITTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// いちばん外の CALL を始める
pub(crate) fn begin_call() {
    CALL_COMMITTED.with(|c| c.set(false));
}

/// この CALL の中で確定・取り消しをしたか
pub(crate) fn call_committed() -> bool {
    CALL_COMMITTED.with(|c| c.get())
}

/// 途中で確定した後のロック待ちは待てない（CALL をやり直すと、確定した分がもう一度動く）：時間切れのエラーにする
fn no_wait(e: DbError) -> DbError {
    match e {
        DbError::LockWait(_) if call_committed() => DbError::Exec("Lock wait timeout exceeded; try restarting transaction".into()),
        e => e,
    }
}

fn top<T>(f: impl FnOnce(&mut Frame) -> T) -> Option<T> {
    FRAMES.with(|fs| fs.borrow_mut().last_mut().map(f))
}

// ---------- 文の中の式をたどる ----------

/// 文の中のすべての式（WITH・FROM の副問い合わせ・式の中の副問い合わせも）に f を当てる
pub(crate) fn walk_stmt(st: &mut Statement, f: &mut dyn FnMut(&mut Expr) -> Result<()>) -> Result<()> {
    match st {
        Statement::Select(s) => walk_select(s, f),
        Statement::Insert(i) => {
            match &mut i.source {
                crate::ast::InsertSource::Values(rows) => {
                    for r in rows {
                        for e in r {
                            walk_expr(e, f)?;
                        }
                    }
                }
                crate::ast::InsertSource::Select(q) => walk_select(q, f)?,
            }
            if let Some((_, assigns)) = &mut i.on_dup {
                for (_, e) in assigns {
                    walk_expr(e, f)?;
                }
            }
            Ok(())
        }
        Statement::Update { assignments, where_, order_by, .. } => {
            for (_, e) in assignments {
                walk_expr(e, f)?;
            }
            for e in where_.iter_mut().chain(order_by.iter_mut().map(|(e, _)| e)) {
                walk_expr(e, f)?;
            }
            Ok(())
        }
        Statement::Delete { where_, order_by, .. } => {
            for e in where_.iter_mut().chain(order_by.iter_mut().map(|(e, _)| e)) {
                walk_expr(e, f)?;
            }
            Ok(())
        }
        Statement::UpdateMulti { from, assignments, where_ } => {
            for (_, _, e) in assignments {
                walk_expr(e, f)?;
            }
            for e in where_.iter_mut().chain(from.iter_mut().filter_map(|x| x.on.as_mut())) {
                walk_expr(e, f)?;
            }
            Ok(())
        }
        Statement::DeleteMulti { from, where_, .. } => {
            for e in where_.iter_mut().chain(from.iter_mut().filter_map(|x| x.on.as_mut())) {
                walk_expr(e, f)?;
            }
            Ok(())
        }
        Statement::Set(items) => {
            for (_, e) in items {
                walk_expr(e, f)?;
            }
            Ok(())
        }
        Statement::Call { args, .. } => {
            for e in args {
                walk_expr(e, f)?;
            }
            Ok(())
        }
        Statement::WithDml { with, stmt, .. } => {
            for c in with {
                walk_select(&mut c.query, f)?;
            }
            walk_stmt(stmt, f)
        }
        Statement::Explain(inner) => walk_stmt(inner, f),
        // PREPARE s FROM 変数（プロシージャの中の変数も使える）
        Statement::Prepare { source, .. } => walk_expr(source, f),
        _ => Ok(()),
    }
}

fn walk_select(s: &mut Select, f: &mut dyn FnMut(&mut Expr) -> Result<()>) -> Result<()> {
    for c in &mut s.with {
        walk_select(&mut c.query, f)?;
    }
    for e in s.exprs_mut() {
        walk_expr(e, f)?;
    }
    for x in &mut s.from {
        match &mut x.source {
            Source::Subquery(q) | Source::Lateral(q) => walk_select(q, f)?,
            Source::JsonTable(j) => walk_expr(&mut j.expr, f)?,
            Source::Table { .. } => {}
        }
    }
    for (_, _, q) in &mut s.compound {
        walk_select(q, f)?;
    }
    Ok(())
}

/// 式に f を当てる。f は自分で子をたどる（置き換えたら止められるように）。副問い合わせの中はここでたどる
fn walk_expr(e: &mut Expr, f: &mut dyn FnMut(&mut Expr) -> Result<()>) -> Result<()> {
    f(e)
}

/// 式の子（副問い合わせの中も）に f を当てる
fn walk_children(e: &mut Expr, f: &mut dyn FnMut(&mut Expr) -> Result<()>) -> Result<()> {
    match e {
        Expr::Subquery(q) | Expr::Exists(q) => return walk_select(std::sync::Arc::make_mut(q), f),
        Expr::InSubquery { expr, query, .. } => {
            f(expr)?;
            return walk_select(std::sync::Arc::make_mut(query), f);
        }
        _ => {}
    }
    for c in e.children_mut() {
        f(c)?;
    }
    Ok(())
}

// ---------- NEW・OLD・変数の置き換え ----------

fn subst_in(e: &mut Expr, fr: &Frame) -> Result<()> {
    match e {
        Expr::Column { table: Some(t), name } if t.eq_ignore_ascii_case("NEW") || t.eq_ignore_ascii_case("OLD") => {
            let new = t.eq_ignore_ascii_case("NEW");
            let which = if new { "NEW" } else { "OLD" };
            let row = if new { &fr.new } else { &fr.old };
            let Some(row) = row else {
                return exec_err(if new { "There is no NEW row in on DELETE trigger" } else { "There is no OLD row in on INSERT trigger" });
            };
            let i = fr
                .cols
                .iter()
                .position(|c| c.eq_ignore_ascii_case(name))
                .ok_or_else(|| DbError::Exec(format!("Unknown column '{name}' in '{which}'（列 {name} がありません）")))?;
            *e = Expr::Literal(row[i].clone());
            Ok(())
        }
        Expr::Column { table: None, name } => {
            if let Some(v) = fr.var(name) {
                *e = Expr::Literal(v.clone());
            }
            Ok(())
        }
        _ => walk_children(e, &mut |c| subst_in(c, fr)),
    }
}

fn subst_stmt_in(st: &mut Statement, fr: &Frame) -> Result<()> {
    walk_stmt(st, &mut |e| subst_in(e, fr))
}

/// 一番内側の枠で、式の中の NEW.列・OLD.列・変数を値に置き換える
fn subst_expr(e: &mut Expr) -> Result<()> {
    FRAMES.with(|f| match f.borrow().last() {
        Some(fr) => subst_in(e, fr),
        None => Ok(()),
    })
}

fn subst_statement(st: &mut Statement) -> Result<()> {
    FRAMES.with(|f| match f.borrow().last() {
        Some(fr) => subst_stmt_in(st, fr),
        None => Ok(()),
    })
}

/// 文が書き換える表（小文字）。複数表の UPDATE・DELETE は FROM の表を全部（別名は元の名前に）
fn written_tables(st: &Statement) -> Vec<String> {
    let base = |n: &str| n.rsplit('.').next().unwrap_or(n).to_lowercase();
    match st {
        Statement::Insert(i) => vec![base(&i.table)],
        Statement::Update { table, .. } | Statement::Delete { table, .. } | Statement::Truncate(table) => vec![base(table)],
        Statement::LoadData(l) => vec![base(&l.table)],
        Statement::UpdateMulti { from, .. } | Statement::DeleteMulti { from, .. } => from
            .iter()
            .filter_map(|f| match &f.source {
                Source::Table { name, .. } => Some(base(name)),
                _ => None,
            })
            .collect(),
        Statement::WithDml { stmt, .. } => written_tables(stmt),
        _ => Vec::new(),
    }
}

// ---------- ハンドラー ----------

/// ハンドラーの状態が、このエラー（番号, SQLSTATE）に当たるか。当たれば具体さ（大きいほど優先）
fn cond_matches(c: &HandlerCond, code: u16, state: &str, conds: &[(String, HandlerCond)]) -> Option<u8> {
    let class = state.get(..2).unwrap_or("");
    match c {
        HandlerCond::Errno(n) => (*n == code).then_some(3),
        HandlerCond::SqlState(s) => (s == state).then_some(2),
        HandlerCond::NotFound => (class == "02").then_some(1),
        HandlerCond::SqlWarning => (class == "01").then_some(1),
        HandlerCond::SqlException => (!matches!(class, "00" | "01" | "02")).then_some(1),
        HandlerCond::Named(n) => {
            let found = conds.iter().rev().find(|(x, _)| x.eq_ignore_ascii_case(n)).map(|(_, c)| c.clone())?;
            cond_matches(&found, code, state, &[])
        }
    }
}

/// 警告の番号と SQLSTATE（1329 は '02000'、ほかは '01000'）
fn warning_state(msg: &str) -> (u16, String) {
    let (code, state) = crate::server::error_code(&DbError::Exec(msg.to_string()));
    let state = if code == 1329 { "02000".to_string() } else if state.starts_with("01") { state.to_string() } else { "01000".to_string() };
    (code, state)
}

impl Database {
    /// 表 ti のトリガー（timing・event）を、作った順に動かす。BEFORE は new を書き換えられる
    pub(crate) fn fire_triggers(&mut self, ti: usize, timing: &str, event: &str, old: Option<&[Value]>, new: Option<&mut Vec<Value>>) -> Result<()> {
        let bodies = self.trigger_bodies(ti, timing, event)?;
        if bodies.is_empty() {
            return Ok(());
        }
        let t = &self.catalog.tables[ti];
        let cols: Vec<String> = t.columns.iter().map(|c| c.name.clone()).collect();
        let tname = t.name.to_lowercase();
        let before = timing == "BEFORE";
        let mut cur = new.as_ref().map(|n| n.to_vec());
        FIRING.with(|f| f.borrow_mut().push(tname));
        let mut res = Ok(());
        for body in bodies {
            FRAMES.with(|f| {
                f.borrow_mut().push(Frame {
                    kind: Kind::Trigger,
                    new: cur.take(),
                    old: old.map(|o| o.to_vec()),
                    cols: cols.clone(),
                    before,
                    ..Default::default()
                })
            });
            let r = self.run_list(&body);
            cur = FRAMES.with(|f| f.borrow_mut().pop()).and_then(|fr| fr.new);
            if let Err(e) = r {
                res = Err(e);
                break;
            }
        }
        FIRING.with(|f| f.borrow_mut().pop());
        res?;
        if before && let (Some(n), Some(c)) = (new, cur) {
            *n = c;
        }
        Ok(())
    }

    /// 文の並びを動かす（中で DECLARE した変数・CONDITION・カーソルは、出るときに消す）。
    /// ここで DECLARE したハンドラーは、この並びの中のエラー・警告を受け持つ
    fn run_list(&mut self, body: &[PStmt]) -> Result<Flow> {
        let marks = top(|fr| (fr.vars.len(), fr.conds.len(), fr.cursors.len())).unwrap_or((0, 0, 0));
        let mut handlers: Vec<(bool, &[HandlerCond], &PStmt)> = Vec::new();
        let mut r = Ok(Flow::Next);
        for s in body {
            if let PStmt::Handler { exit, conds, body } = s {
                handlers.push((*exit, conds, body));
                continue;
            }
            let warn_before = crate::eval::warning_count();
            let mut res = self.run_pstmt(s);
            // 受け持つハンドラーを探す：エラー、または文の警告（0 行の SELECT ... INTO の 1329 など）
            let raised = match &res {
                _ if handlers.is_empty() => None,
                // ロック待ちの合図・KILL・デッドロック・壊れたファイルは受け止めない
                Err(e) if !matches!(e, DbError::Io(_) | DbError::Corrupt(_) | DbError::LockWait(_) | DbError::Interrupted { .. } | DbError::Deadlock) => {
                    let (code, state) = crate::server::error_code(e);
                    Some((code, state.to_string()))
                }
                Ok(Flow::Next) => crate::eval::WARNINGS.with(|w| w.borrow().get(warn_before..).and_then(|ws| ws.first().cloned())).map(|m| warning_state(&m)),
                _ => None,
            };
            if let Some((code, state)) = raised {
                let conds = top(|fr| fr.conds.clone()).unwrap_or_default();
                let hit = handlers
                    .iter()
                    .filter_map(|(exit, cs, b)| cs.iter().filter_map(|c| cond_matches(c, code, &state, &conds)).max().map(|sc| (sc, *exit, *b)))
                    .max_by_key(|(sc, _, _)| *sc);
                if let Some((_, exit, hb)) = hit {
                    // 受け止めた：ハンドラーの文を動かし、CONTINUE なら次の文へ、EXIT ならこの並びを抜ける
                    res = match self.run_pstmt(hb) {
                        Ok(Flow::Next) if exit => {
                            r = Ok(Flow::Next);
                            break;
                        }
                        other => other,
                    };
                }
            }
            match res {
                Ok(Flow::Next) => {}
                other => {
                    r = other;
                    break;
                }
            }
        }
        top(|fr| {
            fr.vars.truncate(marks.0);
            fr.conds.truncate(marks.1);
            fr.cursors.truncate(marks.2);
        });
        r
    }

    /// 本文の中の式の値（NEW・OLD・変数を入れ、副問い合わせも計算する）
    fn routine_eval(&mut self, e: &Expr) -> Result<Value> {
        let mut e = e.clone();
        subst_expr(&mut e)?;
        self.expand_functions_in(&mut e, 0)?;
        self.resolve_subqueries(&mut e, &Scope::default())?;
        eval(&e, &Ctx::none())
    }

    fn truthy(&mut self, e: &Expr) -> Result<bool> {
        let v = self.routine_eval(e)?;
        Ok(is_true(&v))
    }

    fn run_pstmt(&mut self, s: &PStmt) -> Result<Flow> {
        match s {
            PStmt::Sql(st) => {
                let mut st = (**st).clone();
                let kind = top(|fr| fr.kind).unwrap_or_default();
                let txn_control = matches!(
                    st,
                    Statement::Begin { .. } | Statement::Commit | Statement::Rollback | Statement::Savepoint(_) | Statement::RollbackTo(_) | Statement::ReleaseSavepoint(_)
                );
                if crate::txn::is_ddl(&st) || txn_control {
                    // トリガー・関数（と、それから呼んだプロシージャ）の中では、確定・表の形の変更はできない（MySQL と同じ）
                    if inside_statement() {
                        return exec_err("Explicit or implicit commit is not allowed in stored function or trigger.（トリガー・関数の中では確定・表の形の変更はできません）");
                    }
                    subst_statement(&mut st)?;
                    self.procedure_txn_statement(st)?;
                    return Ok(Flow::Next);
                }
                let firing = FIRING.with(|f| f.borrow().clone());
                if let Some(t) = written_tables(&st).into_iter().find(|t| firing.contains(t)) {
                    return exec_err(format!(
                        "Can't update table '{t}' in stored function/trigger because it is already used by statement which invoked this stored function/trigger."
                    ));
                }
                // CALL の引数は CALL が呼んだ側の枠で計算する（OUT・INOUT の行き先の変数を残すため、ここでは置き換えない）
                if !matches!(st, Statement::Call { .. }) {
                    subst_statement(&mut st)?;
                }
                // プロシージャの文は 1 文ずつ：失敗したらその文だけを取り消す（それより前の文は残る。MySQL と同じ）
                let out = if kind == Kind::Procedure { self.run_one_in_procedure(st)? } else { self.run(st)? };
                // 結果の表：プロシージャは CALL で返す。トリガー・関数は返せない（MySQL と同じ）
                let mut rows: Vec<Output> = match out {
                    o @ Output::Rows { .. } => vec![o],
                    Output::Results(v) => v.into_iter().filter(|o| matches!(o, Output::Rows { .. })).collect(),
                    _ => Vec::new(),
                };
                if !rows.is_empty() {
                    match kind {
                        Kind::Procedure => {
                            top(|fr| fr.results.append(&mut rows));
                        }
                        Kind::Trigger => return exec_err("Not allowed to return a result set from a trigger"),
                        Kind::Function => return exec_err("Not allowed to return a result set from a function"),
                    }
                }
                Ok(Flow::Next)
            }
            PStmt::Block { label, body } => match self.run_list(body)? {
                Flow::Leave(l) if label.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(&l)) => Ok(Flow::Next),
                f => Ok(f),
            },
            PStmt::Declare { names, ty, default } => {
                let v = match default {
                    Some(e) => self.routine_eval(e)?,
                    None => Value::Null,
                };
                let v = fit(v, *ty);
                top(|fr| {
                    for n in names {
                        fr.vars.push((n.to_lowercase(), *ty, v.clone()));
                    }
                });
                Ok(Flow::Next)
            }
            PStmt::Handler { .. } => Ok(Flow::Next),
            PStmt::Condition { name, cond } => {
                top(|fr| fr.conds.push((name.clone(), cond.clone())));
                Ok(Flow::Next)
            }
            PStmt::Cursor { name, query } => {
                top(|fr| fr.cursors.push((name.to_lowercase(), (**query).clone(), None)));
                Ok(Flow::Next)
            }
            PStmt::Open(name) => {
                let q = top(|fr| fr.cursors.iter().rev().find(|c| c.0.eq_ignore_ascii_case(name)).map(|c| (c.1.clone(), c.2.is_some()))).flatten();
                let Some((q, open)) = q else { return exec_err(format!("Undefined CURSOR: {name}")) };
                if open {
                    return exec_err("Cursor is already open");
                }
                let mut st = Statement::Select(Box::new(q));
                subst_statement(&mut st)?;
                let rows = match self.run(st)? {
                    Output::Rows { rows, .. } => rows,
                    _ => Vec::new(),
                };
                top(|fr| {
                    if let Some(c) = fr.cursors.iter_mut().rev().find(|c| c.0.eq_ignore_ascii_case(name)) {
                        c.2 = Some((rows, 0));
                    }
                });
                Ok(Flow::Next)
            }
            PStmt::Fetch { name, into } => {
                let row = top(|fr| -> Result<Option<Vec<Value>>> {
                    let Some(c) = fr.cursors.iter_mut().rev().find(|c| c.0.eq_ignore_ascii_case(name)) else {
                        return exec_err(format!("Undefined CURSOR: {name}"));
                    };
                    let Some((rows, pos)) = c.2.as_mut() else { return exec_err("Cursor is not open") };
                    let r = rows.get(*pos).cloned();
                    *pos += 1;
                    Ok(r)
                })
                .unwrap_or(Ok(None))?;
                // 尽きたら 1329（NOT FOUND のハンドラーで受け止める。MySQL と同じ）
                let Some(row) = row else { return exec_err("No data - zero rows fetched, selected, or processed") };
                if row.len() != into.len() {
                    return exec_err("Incorrect number of FETCH variables");
                }
                for (n, v) in into.iter().zip(row) {
                    set_local(n, v)?;
                }
                Ok(Flow::Next)
            }
            PStmt::Close(name) => {
                top(|fr| -> Result<()> {
                    let Some(c) = fr.cursors.iter_mut().rev().find(|c| c.0.eq_ignore_ascii_case(name)) else {
                        return exec_err(format!("Undefined CURSOR: {name}"));
                    };
                    if c.2.take().is_none() {
                        return exec_err("Cursor is not open");
                    }
                    Ok(())
                })
                .unwrap_or(Ok(()))?;
                Ok(Flow::Next)
            }
            PStmt::Return(e) => {
                let v = self.routine_eval(e)?;
                top(|fr| fr.returned = Some(v));
                Ok(Flow::Return)
            }
            PStmt::Set(items) => {
                for (target, e) in items {
                    let v = self.routine_eval(e)?;
                    match target {
                        RTarget::Name(n) => {
                            if top(|fr| fr.var(n).is_some()).unwrap_or(false) {
                                set_local(n, v)?;
                            } else {
                                self.run(Statement::Set(vec![(SetTarget::System(n.clone()), Expr::Literal(v))]))?;
                            }
                        }
                        RTarget::New(c) => top(|fr| -> Result<()> {
                            if !fr.before {
                                return exec_err("Updating of NEW row is not allowed in after trigger");
                            }
                            let i = fr
                                .cols
                                .iter()
                                .position(|x| x.eq_ignore_ascii_case(c))
                                .ok_or_else(|| DbError::Exec(format!("Unknown column '{c}' in 'NEW'（列 {c} がありません）")))?;
                            let Some(row) = fr.new.as_mut() else { return exec_err("There is no NEW row in on DELETE trigger") };
                            row[i] = v.clone();
                            Ok(())
                        })
                        .unwrap_or_else(|| exec_err("There is no NEW row in on DELETE trigger"))?,
                        RTarget::Old(_) => return exec_err("Updating of OLD row is not allowed in trigger"),
                        RTarget::User(n) => crate::eval::USER_VARS.with(|m| {
                            m.borrow_mut().insert(n.to_lowercase(), v);
                        }),
                        RTarget::System(n) => {
                            self.run(Statement::Set(vec![(SetTarget::System(n.clone()), Expr::Literal(v))]))?;
                        }
                    }
                }
                Ok(Flow::Next)
            }
            PStmt::If { branches, else_ } => {
                for (c, body) in branches {
                    if self.truthy(c)? {
                        return self.run_list(body);
                    }
                }
                match else_ {
                    Some(b) => self.run_list(b),
                    None => Ok(Flow::Next),
                }
            }
            PStmt::Case { operand, whens, else_ } => {
                let base = match operand {
                    Some(o) => Some(self.routine_eval(o)?),
                    None => None,
                };
                for (w, body) in whens {
                    let hit = match &base {
                        Some(b) => {
                            let v = self.routine_eval(w)?;
                            !b.is_null() && b.compare(&v) == Some(std::cmp::Ordering::Equal)
                        }
                        None => self.truthy(w)?,
                    };
                    if hit {
                        return self.run_list(body);
                    }
                }
                match else_ {
                    Some(b) => self.run_list(b),
                    None => exec_err("Case not found for CASE statement"),
                }
            }
            PStmt::While { label, cond, body } => {
                while self.truthy(cond)? {
                    match self.run_list(body)? {
                        Flow::Next => {}
                        f => {
                            if let Some(done) = loop_flow(f, label) {
                                return done;
                            }
                        }
                    }
                }
                Ok(Flow::Next)
            }
            PStmt::Repeat { label, body, until } => loop {
                match self.run_list(body)? {
                    Flow::Next => {}
                    f => {
                        if let Some(done) = loop_flow(f, label) {
                            return done;
                        }
                    }
                }
                if self.truthy(until)? {
                    return Ok(Flow::Next);
                }
            },
            PStmt::Loop { label, body } => loop {
                match self.run_list(body)? {
                    Flow::Next => {}
                    f => {
                        if let Some(done) = loop_flow(f, label) {
                            return done;
                        }
                    }
                }
            },
            PStmt::Leave(l) => Ok(Flow::Leave(l.clone())),
            PStmt::Iterate(l) => Ok(Flow::Iterate(l.clone())),
            PStmt::Signal { state, message, errno } => {
                let msg = match message {
                    Some(m) => self.routine_eval(m)?.to_string(),
                    None => "Unhandled user-defined exception condition".into(),
                };
                // '01' で始まるのは警告（文は続ける。MySQL と同じ）
                if state.starts_with("01") {
                    crate::eval::push_warning(msg);
                    return Ok(Flow::Next);
                }
                let code = match errno {
                    Some(e) => match self.routine_eval(e)? {
                        Value::Int(n) if (1..=65535).contains(&n) => n as u16,
                        _ => return exec_err("MYSQL_ERRNO には 1〜65535 の数を指定してください"),
                    },
                    None => 1644,
                };
                Err(DbError::Signal { code, state: state.clone(), msg })
            }
        }
    }
}

impl Database {
    /// プロシージャの中の文を 1 つ動かす。失敗したらその文の変更だけを取り消す
    fn run_one_in_procedure(&mut self, st: Statement) -> Result<Output> {
        let outer = self.pager.begin_nested();
        let marks = (self.session.txn.touches.len(), self.session.txn.rows.len());
        let committed_before = call_committed();
        let out = self.run(st);
        // 途中で確定したら、確定した分はもう戻さない
        let ok = out.is_ok() || (!committed_before && call_committed());
        self.pager.end_nested(outer, ok);
        if !ok {
            self.reload_catalog()?;
            self.session.txn.touches.truncate(marks.0);
            self.session.txn.rows.truncate(marks.1);
        }
        out.map_err(no_wait)
    }

    /// プロシージャの中の START TRANSACTION・COMMIT・ROLLBACK・SAVEPOINT・表の形の変更（MySQL と同じ動き）
    fn procedure_txn_statement(&mut self, st: Statement) -> Result<()> {
        let ddl = crate::txn::is_ddl(&st);
        let begin = matches!(st, Statement::Begin { .. });
        // 表の形の変更・START TRANSACTION は、その前の変更を確定する（自動確定の CALL の途中の変更も）
        if (ddl || begin) && self.session.txn.id != 0 && !self.session.txn.in_txn {
            self.commit_txn()?;
        }
        if ddl && self.session.txn.in_txn {
            self.commit_txn()?;
        }
        CALL_COMMITTED.with(|c| c.set(true));
        self.pager.end_statement();
        if ddl {
            // 表の形の変更は、ふつうの文と同じく 1 文で確定する
            self.execute_inner(st).map_err(no_wait)?;
        } else {
            self.execute_inner(st)?;
        }
        // CALL の残りの文のために、文の取り消しの控えと番号を用意し直す
        self.pager.begin_statement();
        if self.session.txn.id == 0 {
            self.prepare_write(false).map_err(no_wait)?;
        }
        Ok(())
    }
}

/// 繰り返しの中から返ってきた抜け方：この繰り返しを続けるなら None、外へ返すなら Some
fn loop_flow(f: Flow, label: &Option<String>) -> Option<Result<Flow>> {
    let mine = |l: &str| label.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(l));
    match f {
        Flow::Leave(l) if mine(&l) => Some(Ok(Flow::Next)),
        Flow::Iterate(l) if mine(&l) => None,
        f => Some(Ok(f)),
    }
}

// ---------- トリガーの定義 ----------

use crate::ast::CreateTrigger;
use crate::catalog::TriggerMeta;
use std::sync::Arc;

/// 'user@host' を `user`@`host` に
fn definer_sql(d: &str) -> String {
    let (u, h) = d.rsplit_once('@').unwrap_or((d, "%"));
    format!("`{u}`@`{h}`")
}

impl Database {
    /// この表にその操作のトリガーがあるか
    pub(crate) fn has_triggers(&self, ti: usize, event: &str) -> bool {
        !self.catalog.triggers.is_empty() && {
            let t = &self.catalog.tables[ti].name;
            self.catalog.triggers.iter().any(|x| x.event == event && x.table.eq_ignore_ascii_case(t))
        }
    }

    /// 動かすトリガーの本文（読んだものは覚えておく）
    fn trigger_bodies(&mut self, ti: usize, timing: &str, event: &str) -> Result<Vec<Arc<Vec<PStmt>>>> {
        if self.catalog.triggers.is_empty() {
            return Ok(Vec::new());
        }
        let tname = self.catalog.tables[ti].name.clone();
        let metas: Vec<TriggerMeta> = self
            .catalog
            .triggers
            .iter()
            .filter(|x| x.timing == timing && x.event == event && x.table.eq_ignore_ascii_case(&tname))
            .cloned()
            .collect();
        let mut out = Vec::with_capacity(metas.len());
        for m in metas {
            let key = m.name.to_lowercase();
            if let Some((text, body)) = self.trigger_cache.get(&key)
                && *text == m.body
            {
                out.push(body.clone());
                continue;
            }
            let sql = format!("CREATE TRIGGER t {} {} ON t FOR EACH ROW {}", m.timing, m.event, m.body);
            let body = match crate::parser::parse(&sql)?.pop() {
                Some(Statement::CreateTrigger(ct)) => Arc::new(ct.body),
                _ => return exec_err(format!("トリガー {} の本文を読めません", m.name)),
            };
            self.trigger_cache.insert(key, (m.body.clone(), body.clone()));
            out.push(body);
        }
        Ok(out)
    }

    pub(crate) fn create_trigger(&mut self, ct: CreateTrigger) -> Result<Output> {
        let name = ct.name.rsplit('.').next().unwrap_or(&ct.name).to_string();
        let table = self.norm_table(&ct.table)?;
        let Some(ti) = self.catalog.find(&table) else {
            if self.catalog.find_view(&table).is_some() {
                return exec_err(format!("'{}.{table}' is not BASE TABLE（ビューにはトリガーを付けられません）", self.db_name));
            }
            return exec_err(format!("テーブル {table} がありません"));
        };
        let table = self.catalog.tables[ti].name.clone();
        if self.catalog.triggers.iter().any(|t| t.name.eq_ignore_ascii_case(&name)) {
            if ct.if_not_exists {
                crate::eval::push_warning("Trigger already exists".into());
                return Ok(Output::Affected(0));
            }
            return exec_err("Trigger already exists");
        }
        let same = |t: &TriggerMeta| t.table.eq_ignore_ascii_case(&table) && t.timing == ct.timing && t.event == ct.event;
        // FOLLOWS・PRECEDES：同じ表・時・操作のほかのトリガーの後か前。無ければ、それらの最後
        let pos = match &ct.order {
            Some((follows, other)) => {
                let Some(i) = self.catalog.triggers.iter().position(|t| same(t) && t.name.eq_ignore_ascii_case(other)) else {
                    return exec_err(format!("Referenced trigger '{other}' for the given action time and event type does not exist."));
                };
                if *follows { i + 1 } else { i }
            }
            None => self.catalog.triggers.len(),
        };
        // 本文が使う NEW・OLD・列を、作る時点で確かめる（MySQL と同じく、作れないものはここでエラー）
        let cols: Vec<String> = self.catalog.tables[ti].columns.iter().map(|c| c.name.clone()).collect();
        let dummy = || Some(vec![Value::Null; cols.len()]);
        let fr = Frame {
            kind: Kind::Trigger,
            new: if ct.event == "DELETE" { None } else { dummy() },
            old: if ct.event == "INSERT" { None } else { dummy() },
            cols: cols.clone(),
            before: ct.timing == "BEFORE",
            ..Default::default()
        };
        check_body(&ct.body, &fr)?;
        let definer = if self.session.login.is_empty() { "root@%".to_string() } else { self.session.login.clone() };
        let meta = TriggerMeta {
            name,
            table,
            timing: ct.timing,
            event: ct.event,
            body: ct.body_text,
            created: crate::time::now_micros(),
            definer,
        };
        self.catalog.triggers.insert(pos, meta);
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(0))
    }

    pub(crate) fn drop_trigger(&mut self, name: &str, if_exists: bool) -> Result<Output> {
        let name = name.rsplit('.').next().unwrap_or(name);
        match self.catalog.triggers.iter().position(|t| t.name.eq_ignore_ascii_case(name)) {
            Some(i) => {
                self.catalog.triggers.remove(i);
                self.trigger_cache.remove(&name.to_lowercase());
                self.catalog.save(&mut self.pager)?;
            }
            // MySQL と同じく Note 1360
            None if if_exists => crate::eval::push_warning("Trigger does not exist".into()),
            None => return exec_err("Trigger does not exist"),
        }
        Ok(Output::Affected(0))
    }

    /// 表を消したら、その表のトリガーも消す
    pub(crate) fn drop_table_triggers(&mut self, table: &str) {
        self.catalog.triggers.retain(|t| !t.table.eq_ignore_ascii_case(table));
    }

    /// 表の名前を変えたら、トリガーも付け替える
    pub(crate) fn rename_table_triggers(&mut self, from: &str, to: &str) {
        for t in &mut self.catalog.triggers {
            if t.table.eq_ignore_ascii_case(from) {
                t.table = to.to_string();
            }
        }
    }

    fn trigger_created(t: &TriggerMeta) -> Value {
        // 作った時刻は 1/100 秒まで（MySQL の TIMESTAMP(2) と同じ）
        let v = Value::DateTime(t.created - t.created.rem_euclid(10_000));
        crate::value::temporal_text(&v, 2).map(Value::Text).unwrap_or(v)
    }

    /// 表示の順：表、操作（INSERT・UPDATE・DELETE）、時（BEFORE・AFTER）、動く順（MySQL と同じ）
    fn triggers_in_order(&self) -> Vec<&TriggerMeta> {
        let ev = |e: &str| ["INSERT", "UPDATE", "DELETE"].iter().position(|x| *x == e).unwrap_or(3);
        let mut v: Vec<(usize, &TriggerMeta)> = self.catalog.triggers.iter().enumerate().collect();
        v.sort_by(|(i, a), (j, b)| {
            (a.table.to_lowercase(), ev(&a.event), a.timing != "BEFORE", *i).cmp(&(b.table.to_lowercase(), ev(&b.event), b.timing != "BEFORE", *j))
        });
        v.into_iter().map(|(_, t)| t).collect()
    }

    /// SHOW TRIGGERS [LIKE '表名']
    pub(crate) fn show_triggers(&self, like: Option<&str>) -> Result<Output> {
        let tx = |s: &str| Value::Text(s.to_string());
        let mut rows = Vec::new();
        for t in self.triggers_in_order() {
            if let Some(p) = like {
                let e = Expr::Like { expr: Box::new(Expr::Literal(tx(&t.table))), pattern: Box::new(Expr::Literal(tx(p))), negated: false };
                if !is_true(&eval(&e, &Ctx::none())?) {
                    continue;
                }
            }
            rows.push(vec![
                tx(&t.name),
                tx(&t.event),
                tx(&t.table),
                tx(&t.body),
                tx(&t.timing),
                Self::trigger_created(t),
                tx(SQL_MODE),
                tx(&definer_sql(&t.definer).replace('`', "")),
                tx("utf8mb4"),
                tx("utf8mb4_0900_ai_ci"),
                tx("utf8mb4_0900_ai_ci"),
            ]);
        }
        let columns = [
            "Trigger", "Event", "Table", "Statement", "Timing", "Created", "sql_mode", "Definer", "character_set_client", "collation_connection",
            "Database Collation",
        ];
        Ok(Output::Rows { columns: columns.iter().map(|s| s.to_string()).collect(), rows })
    }

    /// SHOW CREATE TRIGGER 名前
    pub(crate) fn show_create_trigger(&self, name: &str) -> Result<Output> {
        let name = name.rsplit('.').next().unwrap_or(name);
        let Some(t) = self.catalog.triggers.iter().find(|t| t.name.eq_ignore_ascii_case(name)) else {
            return exec_err("Trigger does not exist");
        };
        let tx = |s: &str| Value::Text(s.to_string());
        let sql = format!(
            "CREATE DEFINER={} TRIGGER `{}` {} {} ON `{}` FOR EACH ROW {}",
            definer_sql(&t.definer),
            t.name,
            t.timing,
            t.event,
            t.table,
            t.body
        );
        let columns = ["Trigger", "sql_mode", "SQL Original Statement", "character_set_client", "collation_connection", "Database Collation", "Created"];
        Ok(Output::Rows {
            columns: columns.iter().map(|s| s.to_string()).collect(),
            rows: vec![vec![
                tx(&t.name),
                tx(SQL_MODE),
                tx(&sql),
                tx("utf8mb4"),
                tx("utf8mb4_0900_ai_ci"),
                tx("utf8mb4_0900_ai_ci"),
                Self::trigger_created(t),
            ]],
        })
    }

    /// information_schema.TRIGGERS の行
    pub(crate) fn info_schema_triggers(&self) -> (Vec<String>, Vec<Vec<Value>>) {
        let tx = |s: &str| Value::Text(s.to_string());
        let columns = [
            "TRIGGER_CATALOG", "TRIGGER_SCHEMA", "TRIGGER_NAME", "EVENT_MANIPULATION", "EVENT_OBJECT_CATALOG", "EVENT_OBJECT_SCHEMA",
            "EVENT_OBJECT_TABLE", "ACTION_ORDER", "ACTION_CONDITION", "ACTION_STATEMENT", "ACTION_ORIENTATION", "ACTION_TIMING",
            "ACTION_REFERENCE_OLD_TABLE", "ACTION_REFERENCE_NEW_TABLE", "ACTION_REFERENCE_OLD_ROW", "ACTION_REFERENCE_NEW_ROW", "CREATED",
            "SQL_MODE", "DEFINER", "CHARACTER_SET_CLIENT", "COLLATION_CONNECTION", "DATABASE_COLLATION",
        ];
        let mut rows = Vec::new();
        for t in self.triggers_in_order() {
            // 同じ表・時・操作の中での順番（1 から）
            let order = self
                .catalog
                .triggers
                .iter()
                .filter(|x| x.table.eq_ignore_ascii_case(&t.table) && x.timing == t.timing && x.event == t.event)
                .position(|x| x.name == t.name)
                .unwrap_or(0) as i64
                + 1;
            rows.push(vec![
                tx("def"),
                tx(&self.db_name),
                tx(&t.name),
                tx(&t.event),
                tx("def"),
                tx(&self.db_name),
                tx(&t.table),
                Value::Int(order),
                Value::Null,
                tx(&t.body),
                tx("ROW"),
                tx(&t.timing),
                Value::Null,
                Value::Null,
                tx("OLD"),
                tx("NEW"),
                Self::trigger_created(t),
                tx(SQL_MODE),
                tx(&definer_sql(&t.definer).replace('`', "")),
                tx("utf8mb4"),
                tx("utf8mb4_0900_ai_ci"),
                tx("utf8mb4_0900_ai_ci"),
            ]);
        }
        (columns.iter().map(|s| s.to_string()).collect(), rows)
    }
}

/// トリガーに記録する sql_mode（MySQL 8 の既定と同じ）
const SQL_MODE: &str = "ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION";

/// トリガーの本文を、動かすときと同じ置き換えで一度なめて確かめる（NEW・OLD・列の名前・NEW への代入）
fn check_body(body: &[PStmt], fr: &Frame) -> Result<()> {
    let ex = |e: &Expr| -> Result<()> { subst_in(&mut e.clone(), fr) };
    for s in body {
        match s {
            PStmt::Sql(st) => {
                // 結果を返す SELECT はトリガー・関数では書けない（MySQL と同じく作る時点でエラー）
                if fr.kind != Kind::Procedure && matches!(&**st, Statement::Select(s) if s.into.is_empty()) {
                    return exec_err(if fr.kind == Kind::Trigger {
                        "Not allowed to return a result set from a trigger"
                    } else {
                        "Not allowed to return a result set from a function"
                    });
                }
                if fr.kind == Kind::Trigger || fr.kind == Kind::Function {
                    subst_stmt_in(&mut (**st).clone(), fr)?;
                }
            }
            PStmt::Return(e) => {
                if fr.kind != Kind::Function {
                    return exec_err("RETURN is only allowed in a FUNCTION");
                }
                ex(e)?;
            }
            PStmt::Handler { body, .. } => check_body(std::slice::from_ref(&**body), fr)?,
            PStmt::Cursor { .. } | PStmt::Open(_) | PStmt::Fetch { .. } | PStmt::Close(_) | PStmt::Condition { .. } => {}
            PStmt::Block { body, .. } | PStmt::Loop { body, .. } => check_body(body, fr)?,
            PStmt::While { cond, body, .. } => {
                ex(cond)?;
                check_body(body, fr)?;
            }
            PStmt::Repeat { body, until, .. } => {
                check_body(body, fr)?;
                ex(until)?;
            }
            PStmt::Declare { default, .. } => {
                if let Some(d) = default {
                    ex(d)?;
                }
            }
            PStmt::Set(items) => {
                for (t, e) in items {
                    match t {
                        RTarget::New(c) => {
                            if fr.new.is_none() {
                                return exec_err("There is no NEW row in on DELETE trigger");
                            }
                            if !fr.before {
                                return exec_err("Updating of NEW row is not allowed in after trigger");
                            }
                            if !fr.cols.iter().any(|x| x.eq_ignore_ascii_case(c)) {
                                return exec_err(format!("Unknown column '{c}' in 'NEW'（列 {c} がありません）"));
                            }
                        }
                        RTarget::Old(_) => return exec_err("Updating of OLD row is not allowed in trigger"),
                        _ => {}
                    }
                    ex(e)?;
                }
            }
            PStmt::If { branches, else_ } => {
                for (c, b) in branches {
                    ex(c)?;
                    check_body(b, fr)?;
                }
                if let Some(b) = else_ {
                    check_body(b, fr)?;
                }
            }
            PStmt::Case { operand, whens, else_ } => {
                if let Some(o) = operand {
                    ex(o)?;
                }
                for (w, b) in whens {
                    ex(w)?;
                    check_body(b, fr)?;
                }
                if let Some(b) = else_ {
                    check_body(b, fr)?;
                }
            }
            PStmt::Signal { message, errno, .. } => {
                for e in message.iter().chain(errno.iter()) {
                    ex(e)?;
                }
            }
            PStmt::Leave(_) | PStmt::Iterate(_) => {}
        }
    }
    Ok(())
}

// ---------- ストアドプロシージャ・関数 ----------

use crate::ast::CreateRoutine;
use crate::catalog::RoutineMeta;

/// 関数の戻り値・引数の型にそろえる CAST の型（式の中に埋め込むとき）
fn cast_target(ty: DataType, info: &crate::value::TypeInfo) -> String {
    match ty {
        DataType::Int | DataType::Bool => if info.unsigned { "UNSIGNED" } else { "SIGNED" }.into(),
        DataType::Decimal => format!("DECIMAL({},{})", info.prec.max(1), info.scale),
        DataType::Real => "DOUBLE".into(),
        DataType::Date => "DATE".into(),
        DataType::DateTime => if info.fsp > 0 { format!("DATETIME({})", info.fsp) } else { "DATETIME".into() },
        DataType::Time => if info.fsp > 0 { format!("TIME({})", info.fsp) } else { "TIME".into() },
        DataType::Json => "JSON".into(),
        DataType::Blob => "BINARY".into(),
        DataType::Text => "CHAR".into(),
    }
}

fn cast(e: Expr, ty: DataType, info: &crate::value::TypeInfo) -> Expr {
    Expr::Function { name: "CAST".into(), args: vec![e, Expr::Literal(Value::Text(cast_target(ty, info)))], star: false, distinct: false }
}

/// 列・? を使っていない（定数の）式か
fn is_constant(e: &Expr) -> bool {
    !matches!(e, Expr::Column { .. } | Expr::ColumnAt { .. } | Expr::Param(_)) && !e.has_aggregate() && e.children().into_iter().all(is_constant)
}

/// 'p'・'f' を表示用に
fn kind_name(function: bool) -> &'static str {
    if function { "FUNCTION" } else { "PROCEDURE" }
}

impl Database {
    fn find_routine(&self, function: bool, name: &str) -> Option<RoutineMeta> {
        let name = name.rsplit('.').next().unwrap_or(name);
        self.catalog.routines.iter().find(|r| r.function == function && r.name.eq_ignore_ascii_case(name)).cloned()
    }

    /// 定義を読む（読んだものは覚えておく）
    fn routine_def(&mut self, m: &RoutineMeta) -> Result<std::sync::Arc<CreateRoutine>> {
        let key = format!("{}:{}", kind_name(m.function), m.name.to_lowercase());
        let sql = m.create_sql();
        if let Some((text, def)) = self.routine_cache.get(&key)
            && *text == sql
        {
            return Ok(def.clone());
        }
        let def = match crate::parser::parse(&sql)?.pop() {
            Some(Statement::CreateRoutine(ct)) => std::sync::Arc::new(*ct),
            _ => return exec_err(format!("{} {} の定義を読めません", kind_name(m.function), m.name)),
        };
        self.routine_cache.insert(key, (sql, def.clone()));
        Ok(def)
    }

    pub(crate) fn create_routine(&mut self, ct: CreateRoutine) -> Result<Output> {
        let name = ct.name.rsplit('.').next().unwrap_or(&ct.name).to_string();
        let kind = kind_name(ct.function);
        if self.find_routine(ct.function, &name).is_some() {
            if ct.if_not_exists {
                crate::eval::push_warning(format!("{kind} {name} already exists"));
                return Ok(Output::Affected(0));
            }
            return exec_err(format!("{kind} {name} already exists"));
        }
        // 本文を作る時点で確かめる（MySQL と同じ）
        let fr = Frame { kind: if ct.function { Kind::Function } else { Kind::Procedure }, ..Default::default() };
        check_body(&ct.body, &fr)?;
        if ct.function && !has_return(&ct.body) {
            return exec_err(format!("No RETURN found in FUNCTION {}.{name}", self.db_name));
        }
        let returns = match &ct.returns {
            Some((ty, info)) => {
                let t = crate::ddl::mysql_type_name(&info.display);
                if matches!(ty, DataType::Text) { format!("{t} CHARSET utf8mb4") } else { t }
            }
            None => String::new(),
        };
        let definer = if self.session.login.is_empty() { "root@%".to_string() } else { self.session.login.clone() };
        self.catalog.routines.push(RoutineMeta {
            name,
            function: ct.function,
            params: ct.params_text,
            returns,
            characteristics: ct.characteristics,
            comment: ct.comment,
            body: ct.body_text,
            created: crate::time::now_micros(),
            definer,
        });
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(0))
    }

    pub(crate) fn drop_routine(&mut self, function: bool, name: &str, if_exists: bool) -> Result<Output> {
        let n = name.rsplit('.').next().unwrap_or(name);
        let kind = kind_name(function);
        match self.catalog.routines.iter().position(|r| r.function == function && r.name.eq_ignore_ascii_case(n)) {
            Some(i) => {
                self.catalog.routines.remove(i);
                self.catalog.save(&mut self.pager)?;
            }
            // MySQL と同じく Note 1305
            None if if_exists => crate::eval::push_warning(format!("{kind} {}.{n} does not exist", self.db_name)),
            None => return exec_err(format!("{kind} {}.{n} does not exist", self.db_name)),
        }
        Ok(Output::Affected(0))
    }

    /// CALL 名前(引数, ...)
    pub(crate) fn call_procedure(&mut self, name: &str, args: Vec<Expr>) -> Result<Output> {
        let Some(m) = self.find_routine(false, name) else {
            return exec_err(format!("PROCEDURE {}.{} does not exist", self.db_name, name.rsplit('.').next().unwrap_or(name)));
        };
        let def = self.routine_def(&m)?;
        if args.len() != def.params.len() {
            return exec_err(format!(
                "Incorrect number of arguments for PROCEDURE {}.{}; expected {}, got {}",
                self.db_name,
                m.name,
                def.params.len(),
                args.len()
            ));
        }
        // 引数：IN・INOUT は呼んだ側で計算し、OUT・INOUT の行き先は変数でなければならない
        let mut vars = Vec::new();
        let mut outs: Vec<(usize, Expr)> = Vec::new();
        for (i, (p, a)) in def.params.iter().zip(&args).enumerate() {
            if p.mode != "IN" {
                let is_var = match a {
                    Expr::UserVar(_) => true,
                    Expr::Column { table: None, name } => top(|fr| fr.var(name).is_some()).unwrap_or(false),
                    _ => false,
                };
                if !is_var {
                    return exec_err(format!(
                        "OUT or INOUT argument {} for routine {}.{} is not a variable or NEW pseudo-variable in BEFORE trigger",
                        i + 1,
                        self.db_name,
                        m.name
                    ));
                }
                outs.push((i, a.clone()));
            }
            let v = if p.mode == "OUT" { Value::Null } else { fit(self.routine_eval(a)?, Some(p.ty)) };
            vars.push((p.name.to_lowercase(), Some(p.ty), v));
        }
        let out = self.run_routine(&m, &def, Kind::Procedure, vars)?;
        // OUT・INOUT を呼んだ側の変数へ
        for (i, target) in outs {
            let v = out.vars[i].2.clone();
            match target {
                Expr::UserVar(u) => crate::eval::USER_VARS.with(|mm| {
                    mm.borrow_mut().insert(u.to_lowercase(), v);
                }),
                Expr::Column { name, .. } => set_local(&name, v)?,
                _ => {}
            }
        }
        let mut results = out.results;
        if results.is_empty() {
            return Ok(Output::Affected(0));
        }
        results.push(Output::Affected(0));
        Ok(Output::Results(results))
    }

    /// 本文を新しい枠で動かす（再帰の深さを確かめる）。動き終わった枠を返す
    fn run_routine(&mut self, m: &RoutineMeta, def: &CreateRoutine, kind: Kind, vars: Vec<(String, Option<DataType>, Value)>) -> Result<Frame> {
        let key = format!("{}:{}", kind_name(m.function), m.name.to_lowercase());
        let depth = CALLS.with(|c| c.borrow().iter().filter(|x| **x == key).count());
        if depth > 0 {
            // 関数は再帰できない。プロシージャは max_sp_recursion_depth まで（既定 0。MySQL と同じ）
            if m.function {
                return exec_err("Recursive stored functions and triggers are not allowed.");
            }
            let max = crate::infoschema::sys_var("max_sp_recursion_depth").and_then(|v| v.to_string().parse::<usize>().ok()).unwrap_or(0);
            if depth > max {
                return exec_err(format!(
                    "Recursive limit {max} (as set by the max_sp_recursion_depth variable) was exceeded for routine {}",
                    m.name
                ));
            }
        }
        CALLS.with(|c| c.borrow_mut().push(key));
        FRAMES.with(|f| f.borrow_mut().push(Frame { kind, vars, ..Default::default() }));
        let r = self.run_list(&def.body);
        let fr = FRAMES.with(|f| f.borrow_mut().pop()).unwrap_or_default();
        CALLS.with(|c| c.borrow_mut().pop());
        match r? {
            Flow::Next | Flow::Leave(_) | Flow::Iterate(_) => {}
            Flow::Return => {}
        }
        Ok(fr)
    }

    /// ストアド関数を値で呼ぶ
    fn call_function(&mut self, m: &RoutineMeta, args: Vec<Value>) -> Result<Value> {
        let def = self.routine_def(m)?;
        if args.len() != def.params.len() {
            return exec_err(format!(
                "Incorrect number of arguments for FUNCTION {}.{}; expected {}, got {}",
                self.db_name,
                m.name,
                def.params.len(),
                args.len()
            ));
        }
        let vars = def.params.iter().zip(args).map(|(p, v)| (p.name.to_lowercase(), Some(p.ty), fit(v, Some(p.ty)))).collect();
        let fr = self.run_routine(m, &def, Kind::Function, vars)?;
        let Some(v) = fr.returned else { return exec_err(format!("FUNCTION {} ended without RETURN", m.name)) };
        let (ty, _) = def.returns.clone().unwrap_or((DataType::Text, Default::default()));
        Ok(fit(v, Some(ty)))
    }

    /// 文の中のストアド関数の呼び出しを、本文の式に置き換える（RETURN 式 だけの関数）か、
    /// 引数が定数なら呼んだ値に置き換える（文を動かす前に呼ぶ）
    /// 戻り値：後で呼ぶ印（__SF__）を作ったか（作ったら run_deferred で動かす）
    pub(crate) fn expand_functions(&mut self, st: &mut Statement) -> Result<bool> {
        if !self.catalog.routines.iter().any(|r| r.function) {
            return Ok(false);
        }
        let prev = SF_DEFERRED.with(|d| d.replace(false));
        let r = walk_stmt(st, &mut |e| self.expand_functions_with(e, 0, true));
        let made = SF_DEFERRED.with(|d| d.replace(prev));
        r.map(|_| made)
    }

    /// 後で呼ぶ関数（__SF__）のある文を動かす：動かしながら値の要る組を集め、あれば書き込みを取り消し、
    /// 関数を呼んで覚えてからやり直す（同じ文の中で同じ引数なら 1 回だけ呼ぶ）
    pub(crate) fn run_deferred(&mut self, stmt: Statement) -> Result<Output> {
        SF_MEMO.with(|m| m.borrow_mut().push(Default::default()));
        let saved_pending = SF_PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
        let r = self.run_deferred_passes(stmt);
        SF_PENDING.with(|p| *p.borrow_mut() = saved_pending);
        SF_MEMO.with(|m| m.borrow_mut().pop());
        r
    }

    fn run_deferred_passes(&mut self, stmt: Statement) -> Result<Output> {
        for _ in 0..64 {
            let outer = self.pager.begin_nested();
            let marks = (self.session.txn.touches.len(), self.session.txn.rows.len());
            let res = self.run_dispatch(stmt.clone());
            let mut pending = SF_PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
            let done = pending.is_empty();
            let ok = res.is_ok() && done;
            self.pager.end_nested(outer, ok);
            if !ok {
                self.reload_catalog()?;
                self.session.txn.touches.truncate(marks.0);
                self.session.txn.rows.truncate(marks.1);
            }
            if done {
                return res;
            }
            // 値の要る組を呼んで覚える
            let mut keyed: Vec<(String, String, Vec<Value>)> = pending.drain(..).map(|(n, v)| (memo_key(&n, &v), n, v)).collect();
            keyed.sort_by(|a, b| a.0.cmp(&b.0));
            keyed.dedup_by(|a, b| a.0 == b.0);
            for (_, name, vals) in keyed {
                let Some(m) = self.find_routine(true, &name) else { return exec_err(format!("FUNCTION {name} does not exist")) };
                let v = self.call_function(&m, vals.clone())?;
                SF_MEMO.with(|mm| {
                    if let Some(x) = mm.borrow_mut().last_mut() {
                        x.insert(memo_key(&name, &vals), v);
                    }
                });
            }
        }
        exec_err("ストアド関数の呼び出しが多すぎます（文を 64 回やり直しても値がそろいませんでした）")
    }

    fn expand_functions_in(&mut self, e: &mut Expr, depth: usize) -> Result<()> {
        self.expand_functions_with(e, depth, false)
    }

    /// allow_deferred：引数に列のある BEGIN ... END の関数を、後で呼ぶ印（__SF__）にしてよいか（文を動かすときだけ）
    fn expand_functions_with(&mut self, e: &mut Expr, depth: usize, allow_deferred: bool) -> Result<()> {
        if self.catalog.routines.is_empty() {
            return Ok(());
        }
        if depth > 32 {
            return exec_err("ストアド関数の呼び出しが深すぎます");
        }
        // 先に中（引数・副問い合わせ）を置き換える
        walk_children(e, &mut |c| self.expand_functions_with(c, depth, allow_deferred))?;
        let Expr::Function { name, args, .. } = e else { return Ok(()) };
        // 組み込みの関数が先（MySQL と同じ）
        if crate::eval::is_builtin_function(name) {
            return Ok(());
        }
        let Some(m) = self.find_routine(true, name) else { return Ok(()) };
        let def = self.routine_def(&m)?;
        if args.len() != def.params.len() {
            return exec_err(format!(
                "Incorrect number of arguments for FUNCTION {}.{}; expected {}, got {}",
                self.db_name,
                m.name,
                def.params.len(),
                args.len()
            ));
        }
        let (rty, rinfo) = def.returns.clone().unwrap_or((DataType::Text, Default::default()));
        // RETURN 式 だけの本文：式を埋め込む（行ごとの値でも使える）
        if let [PStmt::Return(body)] = def.body.as_slice() {
            let params: Vec<(String, Expr)> =
                def.params.iter().zip(args.iter()).map(|(p, a)| (p.name.clone(), cast(a.clone(), p.ty, &p.info))).collect();
            let mut b = body.clone();
            fn put(e: &mut Expr, params: &[(String, Expr)]) -> Result<()> {
                if let Expr::Column { table: None, name } = e
                    && let Some((_, a)) = params.iter().find(|(p, _)| p.eq_ignore_ascii_case(name))
                {
                    *e = a.clone();
                    return Ok(());
                }
                walk_children(e, &mut |c| put(c, params))
            }
            put(&mut b, &params)?;
            let mut b = cast(b, rty, &rinfo);
            self.expand_functions_with(&mut b, depth + 1, allow_deferred)?;
            *e = b;
            return Ok(());
        }
        // 複合文の本文：引数に列があれば、文を動かしながら値の要る組を集め、呼んでから文をやり直す（__SF__）
        if !args.iter().all(is_constant) {
            if !allow_deferred {
                return exec_err(format!("ストアド関数 {} の引数に、ここでは列を使えません", m.name));
            }
            let mut a = vec![Expr::Literal(Value::Text(m.name.to_lowercase()))];
            a.extend(std::mem::take(args).into_iter().zip(&def.params).map(|(x, p)| cast(x, p.ty, &p.info)));
            *e = Expr::Function { name: "__SF__".into(), args: a, star: false, distinct: false };
            SF_DEFERRED.with(|d| d.set(true));
            return Ok(());
        }
        let mut vals = Vec::new();
        for a in args.iter() {
            let mut a = a.clone();
            self.resolve_subqueries(&mut a, &Scope::default())?;
            vals.push(eval(&a, &Ctx::none())?);
        }
        let v = self.call_function(&m, vals)?;
        *e = Expr::Literal(v);
        Ok(())
    }

    /// 文がストアド関数を呼ぶか（サーバーは、そういう文を読み取り専用の窓口でなく書き込み側で動かす）
    pub fn uses_stored_functions(&self, st: &Statement) -> bool {
        let names: Vec<String> = self.catalog.routines.iter().filter(|r| r.function).map(|r| r.name.to_lowercase()).collect();
        if names.is_empty() {
            return false;
        }
        fn find(e: &mut Expr, names: &[String], found: &mut bool) -> Result<()> {
            if let Expr::Function { name, .. } = e
                && names.iter().any(|n| n.eq_ignore_ascii_case(name))
            {
                *found = true;
            }
            walk_children(e, &mut |c| find(c, names, found))
        }
        let mut found = false;
        let mut st = st.clone();
        let _ = walk_stmt(&mut st, &mut |e| find(e, &names, &mut found));
        found
    }

    /// SHOW CREATE PROCEDURE・FUNCTION
    pub(crate) fn show_create_routine(&self, function: bool, name: &str) -> Result<Output> {
        let kind = kind_name(function);
        let Some(m) = self.find_routine(function, name) else {
            return exec_err(format!("{kind} {} does not exist", name.rsplit('.').next().unwrap_or(name)));
        };
        let sql = m.create_sql().replacen("CREATE ", &format!("CREATE DEFINER={} ", definer_sql(&m.definer)), 1);
        let tx = |s: &str| Value::Text(s.to_string());
        let title = if function { "Function" } else { "Procedure" };
        Ok(Output::Rows {
            columns: [title, "sql_mode", &format!("Create {title}"), "character_set_client", "collation_connection", "Database Collation"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            rows: vec![vec![tx(&m.name), tx(SQL_MODE), tx(&sql), tx("utf8mb4"), tx("utf8mb4_0900_ai_ci"), tx("utf8mb4_0900_ai_ci")]],
        })
    }

    fn routine_created(m: &RoutineMeta) -> Value {
        let v = Value::DateTime(m.created - m.created.rem_euclid(1_000_000));
        crate::value::temporal_text(&v, 0).map(Value::Text).unwrap_or(v)
    }

    /// SHOW PROCEDURE STATUS・SHOW FUNCTION STATUS [LIKE '名前']
    pub(crate) fn show_routine_status(&self, function: bool, like: Option<&str>) -> Result<Output> {
        let tx = |s: &str| Value::Text(s.to_string());
        let mut list: Vec<&RoutineMeta> = self.catalog.routines.iter().filter(|r| r.function == function).collect();
        list.sort_by_key(|r| r.name.to_lowercase());
        let mut rows = Vec::new();
        for m in list {
            if let Some(p) = like {
                let e = Expr::Like { expr: Box::new(Expr::Literal(tx(&m.name))), pattern: Box::new(Expr::Literal(tx(p))), negated: false };
                if !is_true(&eval(&e, &Ctx::none())?) {
                    continue;
                }
            }
            let security = if m.characteristics.iter().any(|c| c.to_ascii_uppercase().contains("INVOKER")) { "INVOKER" } else { "DEFINER" };
            rows.push(vec![
                tx(&self.db_name),
                tx(&m.name),
                tx(kind_name(function)),
                tx(&definer_sql(&m.definer).replace('`', "")),
                Self::routine_created(m),
                Self::routine_created(m),
                tx(security),
                tx(&m.comment),
                tx("utf8mb4"),
                tx("utf8mb4_0900_ai_ci"),
                tx("utf8mb4_0900_ai_ci"),
            ]);
        }
        let columns = [
            "Db", "Name", "Type", "Definer", "Modified", "Created", "Security_type", "Comment", "character_set_client", "collation_connection",
            "Database Collation",
        ];
        Ok(Output::Rows { columns: columns.iter().map(|s| s.to_string()).collect(), rows })
    }

    /// information_schema.ROUTINES の行
    pub(crate) fn info_schema_routines(&self) -> (Vec<String>, Vec<Vec<Value>>) {
        let tx = |s: &str| Value::Text(s.to_string());
        let columns = [
            "SPECIFIC_NAME", "ROUTINE_CATALOG", "ROUTINE_SCHEMA", "ROUTINE_NAME", "ROUTINE_TYPE", "DATA_TYPE", "DTD_IDENTIFIER", "ROUTINE_BODY",
            "ROUTINE_DEFINITION", "EXTERNAL_NAME", "EXTERNAL_LANGUAGE", "PARAMETER_STYLE", "IS_DETERMINISTIC", "SQL_DATA_ACCESS", "SQL_PATH",
            "SECURITY_TYPE", "CREATED", "LAST_ALTERED", "SQL_MODE", "ROUTINE_COMMENT", "DEFINER", "CHARACTER_SET_CLIENT", "COLLATION_CONNECTION",
            "DATABASE_COLLATION",
        ];
        let mut rows = Vec::new();
        for m in &self.catalog.routines {
            let up: Vec<String> = m.characteristics.iter().map(|c| c.to_ascii_uppercase()).collect();
            let det = up.iter().any(|c| c == "DETERMINISTIC");
            let access = up
                .iter()
                .find(|c| c.contains("SQL") && !c.contains("SECURITY") && !c.starts_with("LANGUAGE"))
                .cloned()
                .unwrap_or_else(|| "CONTAINS SQL".into());
            let security = if up.iter().any(|c| c.contains("INVOKER")) { "INVOKER" } else { "DEFINER" };
            let base = m.returns.split(['(', ' ']).next().unwrap_or("").to_string();
            rows.push(vec![
                tx(&m.name),
                tx("def"),
                tx(&self.db_name),
                tx(&m.name),
                tx(kind_name(m.function)),
                tx(&base),
                // DTD_IDENTIFIER には CHARSET を付けない（MySQL と同じ）
                if m.function { tx(m.returns.split(" CHARSET").next().unwrap_or(&m.returns)) } else { Value::Null },
                tx("SQL"),
                tx(&m.body),
                Value::Null,
                tx("SQL"),
                tx("SQL"),
                tx(if det { "YES" } else { "NO" }),
                tx(&access),
                Value::Null,
                tx(security),
                Self::routine_created(m),
                Self::routine_created(m),
                tx(SQL_MODE),
                tx(&m.comment),
                tx(&definer_sql(&m.definer).replace('`', "")),
                tx("utf8mb4"),
                tx("utf8mb4_0900_ai_ci"),
                tx("utf8mb4_0900_ai_ci"),
            ]);
        }
        (columns.iter().map(|s| s.to_string()).collect(), rows)
    }
}

/// 本文に RETURN があるか
fn has_return(body: &[PStmt]) -> bool {
    body.iter().any(|s| match s {
        PStmt::Return(_) => true,
        PStmt::Block { body, .. } | PStmt::Loop { body, .. } | PStmt::While { body, .. } | PStmt::Repeat { body, .. } => has_return(body),
        PStmt::If { branches, else_ } => branches.iter().any(|(_, b)| has_return(b)) || else_.as_deref().is_some_and(has_return),
        PStmt::Case { whens, else_, .. } => whens.iter().any(|(_, b)| has_return(b)) || else_.as_deref().is_some_and(has_return),
        PStmt::Handler { body, .. } => has_return(std::slice::from_ref(&**body)),
        _ => false,
    })
}
