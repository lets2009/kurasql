//! 複合文（BEGIN ... END）を動かす：トリガー（・ストアドプロシージャ）の本文。
//!
//! - DECLARE した変数と、トリガーの NEW・OLD の行は、このスレッドの「枠」に持つ（トリガーから別のトリガーが動いても入れ子になる）
//! - SQL 文は、動かす直前に NEW.列・OLD.列・DECLARE した変数を値に置き換えてから、ふつうに動かす
//!   （DECLARE した変数は、同じ名前の列より先に見る。MySQL と同じ）
//! - トリガーを動かしている表を、その本文から書き換えるとエラー 1442（MySQL と同じ）
use crate::ast::{Expr, PStmt, RTarget, Select, SetTarget, Source, Statement};
use crate::error::{exec_err, DbError, Result};
use crate::eval::{eval, is_true, Ctx, Scope};
use crate::value::{DataType, Value};
use crate::Database;
use std::cell::RefCell;

/// 動いている本文 1 つ分の状態
#[derive(Default)]
struct Frame {
    /// DECLARE した変数（名前は小文字, 型, 値）。ブロックを出るときに入った時の数へ戻す
    vars: Vec<(String, Option<DataType>, Value)>,
    /// トリガーの行（NEW・OLD）と、表の列名
    new: Option<Vec<Value>>,
    old: Option<Vec<Value>>,
    cols: Vec<String>,
    /// BEFORE のトリガー（NEW を書き換えられる）
    before: bool,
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
}

/// ブロック・繰り返しの抜け方
enum Flow {
    Next,
    Leave(String),
    Iterate(String),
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

/// 一番内側の枠で、式の中の NEW.列・OLD.列・変数を値に置き換える
fn subst_expr(e: &mut Expr) -> Result<()> {
    FRAMES.with(|f| match f.borrow().last() {
        Some(fr) => subst_in(e, fr),
        None => Ok(()),
    })
}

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
            return Ok(());
        }
        Expr::Column { table: None, name } => {
            if let Some(v) = fr.var(name) {
                *e = Expr::Literal(v.clone());
            }
            return Ok(());
        }
        Expr::Subquery(q) | Expr::Exists(q) => return subst_select(q, fr),
        Expr::InSubquery { expr, query, .. } => {
            subst_in(expr, fr)?;
            return subst_select(query, fr);
        }
        _ => {}
    }
    for c in e.children_mut() {
        subst_in(c, fr)?;
    }
    Ok(())
}

fn subst_select(s: &mut Select, fr: &Frame) -> Result<()> {
    for c in &mut s.with {
        subst_select(&mut c.query, fr)?;
    }
    for e in s.exprs_mut() {
        subst_in(e, fr)?;
    }
    for f in &mut s.from {
        match &mut f.source {
            Source::Subquery(q) | Source::Lateral(q) => subst_select(q, fr)?,
            Source::JsonTable(j) => subst_in(&mut j.expr, fr)?,
            Source::Table { .. } => {}
        }
    }
    for (_, _, q) in &mut s.compound {
        subst_select(q, fr)?;
    }
    Ok(())
}

fn subst_statement(st: &mut Statement) -> Result<()> {
    FRAMES.with(|f| {
        let f = f.borrow();
        let Some(fr) = f.last() else { return Ok(()) };
        subst_stmt_in(st, fr)
    })
}

fn subst_stmt_in(st: &mut Statement, fr: &Frame) -> Result<()> {
    let exprs = |v: &mut [&mut Expr], fr: &Frame| -> Result<()> {
        for e in v.iter_mut() {
            subst_in(e, fr)?;
        }
        Ok(())
    };
    match st {
        Statement::Select(s) => subst_select(s, fr),
        Statement::Insert(i) => {
            match &mut i.source {
                crate::ast::InsertSource::Values(rows) => {
                    for r in rows {
                        for e in r {
                            subst_in(e, fr)?;
                        }
                    }
                }
                crate::ast::InsertSource::Select(q) => subst_select(q, fr)?,
            }
            if let Some((_, assigns)) = &mut i.on_dup {
                for (_, e) in assigns {
                    subst_in(e, fr)?;
                }
            }
            Ok(())
        }
        Statement::Update { assignments, where_, order_by, .. } => {
            let mut v: Vec<&mut Expr> = assignments.iter_mut().map(|(_, e)| e).collect();
            v.extend(where_.iter_mut());
            v.extend(order_by.iter_mut().map(|(e, _)| e));
            exprs(&mut v, fr)
        }
        Statement::Delete { where_, order_by, .. } => {
            let mut v: Vec<&mut Expr> = where_.iter_mut().collect();
            v.extend(order_by.iter_mut().map(|(e, _)| e));
            exprs(&mut v, fr)
        }
        Statement::UpdateMulti { from, assignments, where_ } => {
            let mut v: Vec<&mut Expr> = assignments.iter_mut().map(|(_, _, e)| e).collect();
            v.extend(where_.iter_mut());
            v.extend(from.iter_mut().filter_map(|f| f.on.as_mut()));
            exprs(&mut v, fr)
        }
        Statement::DeleteMulti { from, where_, .. } => {
            let mut v: Vec<&mut Expr> = where_.iter_mut().collect();
            v.extend(from.iter_mut().filter_map(|f| f.on.as_mut()));
            exprs(&mut v, fr)
        }
        Statement::Set(items) => {
            for (_, e) in items {
                subst_in(e, fr)?;
            }
            Ok(())
        }
        Statement::WithDml { with, stmt, .. } => {
            for c in with {
                subst_select(&mut c.query, fr)?;
            }
            subst_stmt_in(stmt, fr)
        }
        _ => Ok(()),
    }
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
                f.borrow_mut().push(Frame { vars: Vec::new(), new: cur.take(), old: old.map(|o| o.to_vec()), cols: cols.clone(), before })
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

    /// 文の並びを動かす（中で DECLARE した変数は、出るときに消す）
    fn run_list(&mut self, body: &[PStmt]) -> Result<Flow> {
        let mark = FRAMES.with(|f| f.borrow().last().map_or(0, |fr| fr.vars.len()));
        let mut r = Ok(Flow::Next);
        for s in body {
            match self.run_pstmt(s) {
                Ok(Flow::Next) => {}
                other => {
                    r = other;
                    break;
                }
            }
        }
        FRAMES.with(|f| {
            if let Some(fr) = f.borrow_mut().last_mut() {
                fr.vars.truncate(mark);
            }
        });
        r
    }

    /// 本文の中の式の値（NEW・OLD・変数を入れ、副問い合わせも計算する）
    fn routine_eval(&mut self, e: &Expr) -> Result<Value> {
        let mut e = e.clone();
        subst_expr(&mut e)?;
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
                // 確定・表の形の変更は本文では使えない（MySQL と同じ）
                if crate::txn::is_ddl(&st) || matches!(st, Statement::Begin { .. } | Statement::Commit | Statement::Rollback) {
                    return exec_err("Explicit or implicit commit is not allowed in stored function or trigger.（トリガーの中では確定・表の形の変更はできません）");
                }
                let firing = FIRING.with(|f| f.borrow().clone());
                if let Some(t) = written_tables(&st).into_iter().find(|t| firing.contains(t)) {
                    return exec_err(format!(
                        "Can't update table '{t}' in stored function/trigger because it is already used by statement which invoked this stored function/trigger."
                    ));
                }
                subst_statement(&mut st)?;
                self.run(st)?;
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
                FRAMES.with(|f| {
                    if let Some(fr) = f.borrow_mut().last_mut() {
                        for n in names {
                            fr.vars.push((n.to_lowercase(), *ty, v.clone()));
                        }
                    }
                });
                Ok(Flow::Next)
            }
            PStmt::Set(items) => {
                for (target, e) in items {
                    let v = self.routine_eval(e)?;
                    match target {
                        RTarget::Name(n) => {
                            let local = FRAMES.with(|f| f.borrow().last().is_some_and(|fr| fr.var(n).is_some()));
                            if local {
                                set_local(n, v)?;
                            } else {
                                self.run(Statement::Set(vec![(SetTarget::System(n.clone()), Expr::Literal(v))]))?;
                            }
                        }
                        RTarget::New(c) => FRAMES.with(|f| -> Result<()> {
                            let mut f = f.borrow_mut();
                            let Some(fr) = f.last_mut() else { return exec_err("There is no NEW row in on DELETE trigger") };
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
                        })?,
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
            PStmt::Repeat { label, body, until } => {
                loop {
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
                }
            }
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
use crate::Output;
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
            vars: Vec::new(),
            new: if ct.event == "DELETE" { None } else { dummy() },
            old: if ct.event == "INSERT" { None } else { dummy() },
            cols: cols.clone(),
            before: ct.timing == "BEFORE",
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
            PStmt::Sql(st) => subst_stmt_in(&mut (**st).clone(), fr)?,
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
