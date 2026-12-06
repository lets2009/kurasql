//! 実行部：構文木を受け取って、カタログ・ヒープ・インデックスを操作する。
//!
//! 行は「版」として保存する：[有効になった時刻 8][終わった時刻 8][値...]
//! 終わった時刻が CURRENT の版が今の行。UPDATE・DELETE は古い版を消さずに終わらせる。
//! インデックスには今の版だけを入れる。
use crate::ast::{BinaryOp, ColumnDef, Expr, InsertSource, Statement};
use crate::btree;
use crate::catalog::{Column, IndexMeta, TableMeta, PRIMARY};
use crate::error::{exec_err, DbError, Result};
use crate::eval::{eval, is_true, Ctx, Scope, ScopeCol};
use crate::heap::{self, RowId};
use crate::pager::Pager;
use crate::time;
use crate::value::{decode_row, encode_row, DataType, Value};
use crate::{Database, Output};
use std::cmp::Ordering;

/// 「今も有効」を表す終わりの時刻
pub const CURRENT: i64 = i64::MAX;
/// 履歴を見るための見えない列
pub const SINCE: &str = "_since";
pub const UNTIL: &str = "_until";

/// 1 つの版
pub(crate) struct VRow {
    pub rid: RowId,
    pub since: i64,
    pub until: i64,
    pub vals: Vec<Value>,
}

fn encode_version(since: i64, until: i64, vals: &[Value]) -> Vec<u8> {
    let mut b = Vec::with_capacity(16 + vals.len() * 9);
    b.extend_from_slice(&since.to_le_bytes());
    b.extend_from_slice(&until.to_le_bytes());
    b.extend_from_slice(&encode_row(vals));
    b
}

fn decode_version(rid: RowId, b: &[u8], ncols: usize) -> Result<VRow> {
    if b.len() < 16 {
        return Err(DbError::Corrupt("行の版の情報が足りません".into()));
    }
    Ok(VRow {
        rid,
        since: i64::from_le_bytes(b[0..8].try_into().unwrap()),
        until: i64::from_le_bytes(b[8..16].try_into().unwrap()),
        vals: decode_row(&b[16..], ncols)?,
    })
}

pub(crate) enum Version {
    Current,
    AsOf(i64),
    All,
}

impl Version {
    fn sees(&self, r: &VRow) -> bool {
        match self {
            Version::Current => r.until == CURRENT,
            Version::AsOf(t) => r.since <= *t && *t < r.until,
            Version::All => true,
        }
    }
}

pub(crate) fn scan_versions(pager: &mut Pager, t: &TableMeta, ver: &Version) -> Result<Vec<VRow>> {
    let mut out = Vec::new();
    for (rid, bytes) in heap::scan(pager, t.first_page)? {
        let r = decode_version(rid, &bytes, t.columns.len())?;
        if ver.sees(&r) {
            out.push(r);
        }
    }
    Ok(out)
}

/// 1 つの表の列（history なら見えない列 _since・_until も付ける）
pub(crate) fn table_scope(t: &TableMeta, history: bool) -> Scope {
    let mut scope = Scope::named(Some(&t.name), t.columns.iter().map(|c| c.name.clone()));
    if history {
        for n in [SINCE, UNTIL] {
            scope.cols.push(ScopeCol {
                table: Some(t.name.clone()),
                name: n.into(),
                hidden: true,
                using_dup: false,
            });
        }
    }
    scope
}

pub(crate) fn ext_values(r: &VRow) -> Vec<Value> {
    let mut v = r.vals.clone();
    v.push(Value::Text(time::format(r.since)));
    v.push(if r.until == CURRENT {
        Value::Null
    } else {
        Value::Text(time::format(r.until))
    });
    v
}

fn mentions_history(e: &Expr) -> bool {
    e.refers(Some(SINCE)) || e.refers(Some(UNTIL))
}

/// 列の型に合わせ、NOT NULL を確かめる
fn check_row(t: &TableMeta, vals: Vec<Value>) -> Result<Vec<Value>> {
    t.columns
        .iter()
        .zip(vals)
        .map(|(c, v)| {
            let shown = v.to_sql();
            let v = v.coerce(c.ty).ok_or_else(|| {
                DbError::Exec(format!("列 {} は {} 型です。{} は入れられません", c.name, c.ty, shown))
            })?;
            if v.is_null() && c.not_null {
                return exec_err(format!("列 {} は NULL にできません", c.name));
            }
            Ok(v)
        })
        .collect()
}

// ---------- インデックスの更新 ----------

fn dup_error(t: &TableMeta, ix: &IndexMeta, v: &Value) -> DbError {
    let col = &t.columns[ix.column].name;
    if ix.name == PRIMARY {
        DbError::Exec(format!("主キー {col} に {} は既にあります", v.to_sql()))
    } else {
        DbError::Exec(format!(
            "一意インデックス {}（列 {col}）に {} は既にあります",
            ix.name,
            v.to_sql()
        ))
    }
}

/// 新しい版を入れ、インデックスにも足す
fn insert_version(pager: &mut Pager, t: &mut TableMeta, ts: i64, vals: &[Value]) -> Result<RowId> {
    let rid = heap::insert(pager, t, &encode_version(ts, CURRENT, vals))?;
    for i in 0..t.indexes.len() {
        let v = &vals[t.indexes[i].column];
        if t.indexes[i].unique && !v.is_null() && btree::contains_value(pager, t.indexes[i].root, v)? {
            return Err(dup_error(t, &t.indexes[i], v));
        }
        btree::insert(pager, &mut t.indexes[i].root, btree::index_key(v, rid))?;
    }
    Ok(rid)
}

/// 今の版を終わらせる（同じトランザクションで作った版なら跡形なく消す）
fn close_version(pager: &mut Pager, t: &TableMeta, r: &VRow, ts: i64) -> Result<()> {
    for ix in &t.indexes {
        btree::remove(pager, ix.root, &btree::index_key(&r.vals[ix.column], r.rid))?;
    }
    if r.since >= ts {
        heap::delete(pager, r.rid)
    } else {
        heap::write_at(pager, r.rid, 8, &ts.to_le_bytes())
    }
}

// ---------- 検索の計画 ----------

type Bound = Option<(Value, bool)>; // (値, その値を含むか)

pub(crate) enum Plan {
    Full,
    Index {
        ix: usize,
        lo: Bound,
        hi: Bound,
    },
}

fn split_and<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary {
        op: BinaryOp::And,
        left,
        right,
    } = e
    {
        split_and(left, out);
        split_and(right, out);
    } else {
        out.push(e);
    }
}

/// 列の型と比べて、インデックスで正しく探せる値に直す
fn compatible(v: Value, ty: DataType) -> Option<Value> {
    match (v, ty) {
        (Value::Int(i), DataType::Int) => Some(Value::Int(i)),
        (Value::Real(r), DataType::Int)
            if r.fract() == 0.0 && r >= i64::MIN as f64 && r <= i64::MAX as f64 =>
        {
            Some(Value::Int(r as i64))
        }
        (Value::Int(i), DataType::Real) => Some(Value::Real(i as f64)),
        (Value::Real(r), DataType::Real) if !r.is_nan() => Some(Value::Real(r)),
        (Value::Text(s), DataType::Text) => Some(Value::Text(s)),
        (Value::Bool(b), DataType::Bool) => Some(Value::Bool(b)),
        _ => None,
    }
}

/// 「列 比較 定数」の形なら (比較, 値) を返す
fn match_cond(e: &Expr, col: &str, ty: DataType) -> Option<(BinaryOp, Value)> {
    let Expr::Binary { op, left, right } = e else {
        return None;
    };
    let is_col = |x: &Expr| matches!(x, Expr::Column { name, .. } if name.eq_ignore_ascii_case(col));
    let is_const = |x: &Expr| !x.refers(None) && !x.has_aggregate() && !x.has_subquery();
    let (op, c) = if is_col(left) && is_const(right) {
        (*op, right)
    } else if is_col(right) && is_const(left) {
        let flipped = match op {
            BinaryOp::Lt => BinaryOp::Gt,
            BinaryOp::Le => BinaryOp::Ge,
            BinaryOp::Gt => BinaryOp::Lt,
            BinaryOp::Ge => BinaryOp::Le,
            o => *o,
        };
        (flipped, left)
    } else {
        return None;
    };
    if !matches!(op, BinaryOp::Eq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge) {
        return None;
    }
    let v = compatible(eval(c, &Ctx::none()).ok()?, ty)?;
    Some((op, v))
}

/// 下限・上限を狭いほうにそろえる
fn tighten(cur: Bound, new: (Value, bool), lower: bool) -> Bound {
    let Some(c) = cur else { return Some(new) };
    match new.0.compare(&c.0) {
        Some(Ordering::Equal) => Some((c.0, c.1 && new.1)),
        Some(Ordering::Greater) if lower => Some(new),
        Some(Ordering::Less) if !lower => Some(new),
        _ => Some(c),
    }
}

pub(crate) fn plan(t: &TableMeta, where_: Option<&Expr>) -> Plan {
    let Some(w) = where_ else { return Plan::Full };
    let mut conj = Vec::new();
    split_and(w, &mut conj);
    let mut best: Option<(u8, Plan)> = None;
    for (i, ix) in t.indexes.iter().enumerate() {
        let col = &t.columns[ix.column];
        let (mut lo, mut hi, mut eq): (Bound, Bound, bool) = (None, None, false);
        for c in &conj {
            if let Some((op, v)) = match_cond(c, &col.name, col.ty) {
                match op {
                    BinaryOp::Eq => {
                        lo = tighten(lo, (v.clone(), true), true);
                        hi = tighten(hi, (v, true), false);
                        eq = true;
                    }
                    BinaryOp::Gt => lo = tighten(lo, (v, false), true),
                    BinaryOp::Ge => lo = tighten(lo, (v, true), true),
                    BinaryOp::Lt => hi = tighten(hi, (v, false), false),
                    _ => hi = tighten(hi, (v, true), false),
                }
            }
        }
        let score = match (eq, lo.is_some(), hi.is_some()) {
            (true, _, _) if ix.unique => 4,
            (true, _, _) => 3,
            (_, true, true) => 2,
            (_, true, _) | (_, _, true) => 1,
            _ => continue,
        };
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, Plan::Index { ix: i, lo, hi }));
        }
    }
    best.map(|(_, p)| p).unwrap_or(Plan::Full)
}

pub(crate) fn describe_plan(t: &TableMeta, p: &Plan) -> String {
    match p {
        Plan::Full => format!("テーブル {} を全件読む", t.name),
        Plan::Index { ix, lo, hi } => {
            let ix = &t.indexes[*ix];
            let col = &t.columns[ix.column].name;
            let cond = match (lo, hi) {
                (Some((a, true)), Some((b, true))) if a.compare(b) == Some(Ordering::Equal) => {
                    format!("{col} = {}", a.to_sql())
                }
                _ => {
                    let mut parts = Vec::new();
                    if let Some((v, inc)) = lo {
                        parts.push(format!("{col} {} {}", if *inc { ">=" } else { ">" }, v.to_sql()));
                    }
                    if let Some((v, inc)) = hi {
                        parts.push(format!("{col} {} {}", if *inc { "<=" } else { "<" }, v.to_sql()));
                    }
                    parts.join(" AND ")
                }
            };
            format!("インデックス {} で {cond} を探す", ix.name)
        }
    }
}

/// 計画に従って今の版を集める（WHERE の残りの条件は呼び出し側で確かめる）
pub(crate) fn fetch(pager: &mut Pager, t: &TableMeta, p: &Plan) -> Result<Vec<VRow>> {
    let Plan::Index { ix, lo, hi } = p else {
        return scan_versions(pager, t, &Version::Current);
    };
    let ix = &t.indexes[*ix];
    let tag = btree::type_tag(t.columns[ix.column].ty);
    let lo_b = lo.as_ref().map(|(v, inc)| (btree::value_prefix(v), *inc));
    let hi_b = hi.as_ref().map(|(v, inc)| (btree::value_prefix(v), *inc));
    let start = lo_b.as_ref().map(|(b, _)| b.clone()).unwrap_or_else(|| vec![tag]);
    let mut rids = Vec::new();
    btree::scan_from(pager, ix.root, &start, |k| {
        if k[0] != tag {
            return false;
        }
        if let Some((lb, inc)) = &lo_b
            && !inc
            && k.starts_with(lb)
        {
            return true;
        }
        if let Some((hb, inc)) = &hi_b {
            if k.starts_with(hb) {
                if !inc {
                    return false;
                }
            } else if k > hb.as_slice() {
                return false;
            }
        }
        rids.push(btree::rid_of(k));
        true
    })?;
    let mut out = Vec::with_capacity(rids.len());
    for rid in rids {
        let bytes = heap::get(pager, rid)?
            .ok_or_else(|| DbError::Corrupt("インデックスが消えた行を指しています".into()))?;
        let r = decode_version(rid, &bytes, t.columns.len())?;
        if r.until == CURRENT {
            out.push(r);
        }
    }
    Ok(out)
}

impl Database {
    /// この文（トランザクション）で書き込む時刻。前回より必ず後にする。
    fn write_ts(&mut self) -> i64 {
        let ts = *self
            .txn_ts
            .get_or_insert_with(|| time::now_micros().max(self.pager.last_ts() + 1));
        if self.pager.last_ts() < ts {
            self.pager.set_last_ts(ts);
        }
        ts
    }

    pub(crate) fn run(&mut self, stmt: Statement) -> Result<Output> {
        match stmt {
            Statement::CreateTable {
                name,
                columns,
                if_not_exists,
            } => self.create_table(name, columns, if_not_exists),
            Statement::DropTable { name, if_exists } => self.drop_table(name, if_exists),
            Statement::Insert {
                table,
                columns,
                source,
            } => self.insert(&table, columns, source),
            Statement::Select(s) => {
                let (columns, rows) = self.query(*s)?;
                Ok(Output::Rows { columns, rows })
            }
            Statement::Update {
                table,
                assignments,
                where_,
            } => self.update(&table, assignments, where_),
            Statement::Delete { table, where_ } => self.delete(&table, where_),
            Statement::ShowTables => Ok(Output::Rows {
                columns: vec!["テーブル".into()],
                rows: self
                    .catalog
                    .tables
                    .iter()
                    .map(|t| vec![Value::Text(t.name.clone())])
                    .collect(),
            }),
            Statement::Describe(name) => self.describe(&name),
            Statement::CreateIndex {
                name,
                table,
                column,
                unique,
            } => self.create_index(name, &table, &column, unique),
            Statement::DropIndex { name, table } => self.drop_index(&name, table.as_deref()),
            Statement::Explain(inner) => self.explain(*inner),
            Statement::PurgeHistory { table, before } => self.purge_history(&table, before),
            Statement::Begin | Statement::Commit | Statement::Rollback => {
                exec_err("BEGIN・COMMIT・ROLLBACK はここでは扱えません")
            }
        }
    }

    fn table_index(&self, name: &str) -> Result<usize> {
        self.catalog
            .find(name)
            .ok_or_else(|| DbError::Exec(format!("テーブル {name} がありません")))
    }

    fn describe(&self, name: &str) -> Result<Output> {
        let t = &self.catalog.tables[self.table_index(name)?];
        let rows = t
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let ixs: Vec<&IndexMeta> = t.indexes.iter().filter(|x| x.column == i).collect();
                let key = if c.primary_key {
                    "主キー".to_string()
                } else if ixs.iter().any(|x| x.unique) {
                    "一意".to_string()
                } else if !ixs.is_empty() {
                    "索引".to_string()
                } else {
                    String::new()
                };
                vec![
                    Value::Text(c.name.clone()),
                    Value::Text(c.ty.to_string()),
                    Value::Text(if c.not_null { "不可" } else { "可" }.into()),
                    Value::Text(key),
                ]
            })
            .collect();
        Ok(Output::Rows {
            columns: vec!["列".into(), "型".into(), "NULL".into(), "キー".into()],
            rows,
        })
    }

    fn create_table(&mut self, name: String, defs: Vec<ColumnDef>, if_not_exists: bool) -> Result<Output> {
        if self.catalog.find(&name).is_some() {
            if if_not_exists {
                return Ok(Output::Message(format!("テーブル {name} は既にあります（作りませんでした）")));
            }
            return exec_err(format!("テーブル {name} は既にあります"));
        }
        for (i, d) in defs.iter().enumerate() {
            if defs[..i].iter().any(|e| e.name.eq_ignore_ascii_case(&d.name)) {
                return exec_err(format!("列 {} が 2 回書かれています", d.name));
            }
            if d.name.eq_ignore_ascii_case(SINCE) || d.name.eq_ignore_ascii_case(UNTIL) {
                return exec_err(format!("列名 {} は履歴用に使うので付けられません", d.name));
            }
        }
        if defs.iter().filter(|d| d.primary_key).count() > 1 {
            return exec_err("主キーは 1 列だけです（複数列の主キーはまだ使えません）");
        }
        let mut indexes = Vec::new();
        if let Some(pk) = defs.iter().position(|d| d.primary_key) {
            indexes.push(IndexMeta {
                name: PRIMARY.into(),
                column: pk,
                unique: true,
                root: btree::create(&mut self.pager)?,
            });
        }
        let columns = defs
            .into_iter()
            .map(|d| Column {
                name: d.name,
                ty: d.ty,
                primary_key: d.primary_key,
                not_null: d.not_null,
            })
            .collect();
        self.catalog.tables.push(TableMeta {
            name: name.clone(),
            columns,
            first_page: 0,
            last_page: 0,
            indexes,
        });
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!("テーブル {name} を作りました")))
    }

    fn drop_table(&mut self, name: String, if_exists: bool) -> Result<Output> {
        match self.catalog.find(&name) {
            None if if_exists => Ok(Output::Message(format!("テーブル {name} はありません（何もしませんでした）"))),
            None => exec_err(format!("テーブル {name} がありません")),
            Some(i) => {
                let t = self.catalog.tables.remove(i);
                heap::free_chain(&mut self.pager, t.first_page)?;
                for ix in &t.indexes {
                    btree::free_all(&mut self.pager, ix.root)?;
                }
                self.catalog.save(&mut self.pager)?;
                Ok(Output::Message(format!("テーブル {} を削除しました（履歴も消えます）", t.name)))
            }
        }
    }

    fn create_index(&mut self, name: String, table: &str, column: &str, unique: bool) -> Result<Output> {
        let ti = self.table_index(table)?;
        let t = &self.catalog.tables[ti];
        if t.index_pos(&name).is_some() {
            return exec_err(format!("インデックス {name} は既にあります"));
        }
        let col = t
            .col_index(column)
            .ok_or_else(|| DbError::Exec(format!("列 {column} はテーブル {} にありません", t.name)))?;
        let rows = scan_versions(&mut self.pager, t, &Version::Current)?;
        let mut ix = IndexMeta {
            name: name.clone(),
            column: col,
            unique,
            root: btree::create(&mut self.pager)?,
        };
        for r in &rows {
            let v = &r.vals[col];
            if unique && !v.is_null() && btree::contains_value(&mut self.pager, ix.root, v)? {
                return Err(dup_error(t, &ix, v));
            }
            btree::insert(&mut self.pager, &mut ix.root, btree::index_key(v, r.rid))?;
        }
        self.catalog.tables[ti].indexes.push(ix);
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!(
            "インデックス {name} を作りました（{} 行）",
            rows.len()
        )))
    }

    fn drop_index(&mut self, name: &str, table: Option<&str>) -> Result<Output> {
        let found = match table {
            Some(tn) => {
                let ti = self.table_index(tn)?;
                self.catalog.tables[ti].index_pos(name).map(|i| (ti, i))
            }
            None => self
                .catalog
                .tables
                .iter()
                .enumerate()
                .find_map(|(ti, t)| t.index_pos(name).map(|i| (ti, i))),
        };
        let Some((ti, i)) = found else {
            return exec_err(format!("インデックス {name} がありません"));
        };
        if self.catalog.tables[ti].indexes[i].name == PRIMARY {
            return exec_err("主キーのインデックスは消せません");
        }
        let ix = self.catalog.tables[ti].indexes.remove(i);
        btree::free_all(&mut self.pager, ix.root)?;
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!("インデックス {} を削除しました", ix.name)))
    }

    fn explain(&mut self, stmt: Statement) -> Result<Output> {
        let notes: Vec<String> = match stmt {
            Statement::Select(s) => {
                self.notes = Some(Vec::new());
                let r = self.query(*s);
                let notes = self.notes.take().unwrap_or_default();
                r?;
                if notes.is_empty() {
                    vec!["テーブルを読まない".to_string()]
                } else {
                    notes
                }
            }
            Statement::Update { table, where_, .. } | Statement::Delete { table, where_ } => {
                let t = &self.catalog.tables[self.table_index(&table)?];
                vec![describe_plan(t, &plan(t, where_.as_ref()))]
            }
            _ => return exec_err("EXPLAIN は SELECT・UPDATE・DELETE に使えます"),
        };
        Ok(Output::Rows {
            columns: vec!["計画".into()],
            rows: notes.into_iter().map(|n| vec![Value::Text(n)]).collect(),
        })
    }

    fn insert(&mut self, table: &str, columns: Option<Vec<String>>, source: InsertSource) -> Result<Output> {
        let ti = self.table_index(table)?;
        // 値を先に計算する
        let rows: Vec<Vec<Value>> = match source {
            InsertSource::Values(mut rows) => {
                let mut out = Vec::with_capacity(rows.len());
                for r in &mut rows {
                    let mut vals = Vec::with_capacity(r.len());
                    for e in r.iter_mut() {
                        self.resolve_subqueries(e, &Scope::default())?;
                        vals.push(eval(e, &Ctx::none())?);
                    }
                    out.push(vals);
                }
                out
            }
            InsertSource::Select(s) => self.query(*s)?.1,
        };
        let ts = self.write_ts();
        let t = &self.catalog.tables[ti];
        let ncols = t.columns.len();
        let targets: Vec<usize> = match &columns {
            Some(cs) => {
                let mut v = Vec::new();
                for c in cs {
                    let i = t.col_index(c).ok_or_else(|| {
                        DbError::Exec(format!("列 {c} はテーブル {} にありません", t.name))
                    })?;
                    if v.contains(&i) {
                        return exec_err(format!("列 {c} が 2 回書かれています"));
                    }
                    v.push(i);
                }
                v
            }
            None => (0..ncols).collect(),
        };
        let mut new_rows = Vec::with_capacity(rows.len());
        for (ri, row) in rows.into_iter().enumerate() {
            if row.len() != targets.len() {
                return exec_err(format!(
                    "{} 行目：値の数（{}）が列の数（{}）と合いません",
                    ri + 1,
                    row.len(),
                    targets.len()
                ));
            }
            let mut vals = vec![Value::Null; ncols];
            for (v, &ci) in row.into_iter().zip(&targets) {
                vals[ci] = v;
            }
            new_rows.push(check_row(t, vals)?);
        }
        // 途中で失敗したら文ごと取り消されるので、そのまま入れていく
        let n = new_rows.len();
        let t = &mut self.catalog.tables[ti];
        for r in &new_rows {
            insert_version(&mut self.pager, t, ts, r)?;
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(n))
    }

    /// UPDATE・DELETE の対象の行と、UPDATE なら新しい値を計算する
    fn plan_changes(
        &mut self,
        ti: usize,
        mut where_: Option<Expr>,
        mut assigns: Vec<(usize, Expr)>,
    ) -> Result<Vec<(VRow, Vec<Value>)>> {
        let t = self.catalog.tables[ti].clone();
        let history = where_.as_ref().is_some_and(mentions_history) || assigns.iter().any(|(_, e)| mentions_history(e));
        let scope = table_scope(&t, history);
        if let Some(w) = &mut where_ {
            self.resolve_subqueries(w, &scope)?;
        }
        for (_, e) in &mut assigns {
            self.resolve_subqueries(e, &scope)?;
        }
        let rows = fetch(&mut self.pager, &t, &plan(&t, where_.as_ref()))?;
        let needs_sub = where_.as_ref().is_some_and(|w| w.has_subquery()) || assigns.iter().any(|(_, e)| e.has_subquery());
        self.with_sub(needs_sub, |sub| {
            let mut out = Vec::new();
            for r in rows {
                let vals = if history { ext_values(&r) } else { r.vals.clone() };
                let ctx = Ctx::row(&scope, &vals, sub);
                if let Some(w) = &where_
                    && !is_true(&eval(w, &ctx)?)
                {
                    continue;
                }
                let mut nr = r.vals.clone();
                for (ci, e) in &assigns {
                    nr[*ci] = eval(e, &ctx)?;
                }
                let nr = check_row(&t, nr)?;
                out.push((r, nr));
            }
            Ok(out)
        })
    }

    fn update(&mut self, table: &str, assignments: Vec<(String, Expr)>, where_: Option<Expr>) -> Result<Output> {
        let ti = self.table_index(table)?;
        let mut assigns = Vec::new();
        {
            let t = &self.catalog.tables[ti];
            for (c, e) in assignments {
                let i = t
                    .col_index(&c)
                    .ok_or_else(|| DbError::Exec(format!("列 {c} はテーブル {} にありません", t.name)))?;
                assigns.push((i, e));
            }
        }
        let changes: Vec<(VRow, Vec<Value>)> = self
            .plan_changes(ti, where_, assigns)?
            .into_iter()
            .filter(|(r, nr)| *nr != r.vals)
            .collect();
        if changes.is_empty() {
            return Ok(Output::Affected(0));
        }
        let ts = self.write_ts();
        // 先に古い版をすべて終わらせてから新しい版を入れる（主キーの入れ替えもできる）
        let t = &self.catalog.tables[ti];
        for (r, _) in &changes {
            close_version(&mut self.pager, t, r, ts)?;
        }
        let t = &mut self.catalog.tables[ti];
        for (_, nr) in &changes {
            insert_version(&mut self.pager, t, ts, nr)?;
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(changes.len()))
    }

    fn delete(&mut self, table: &str, where_: Option<Expr>) -> Result<Output> {
        let ti = self.table_index(table)?;
        let hits = self.plan_changes(ti, where_, Vec::new())?;
        if hits.is_empty() {
            return Ok(Output::Affected(0));
        }
        let ts = self.write_ts();
        let t = &self.catalog.tables[ti];
        for (r, _) in &hits {
            close_version(&mut self.pager, t, r, ts)?;
        }
        Ok(Output::Affected(hits.len()))
    }

    fn purge_history(&mut self, table: &str, before: Option<Expr>) -> Result<Output> {
        let ti = self.table_index(table)?;
        let limit = match before {
            None => CURRENT,
            Some(e) => {
                let v = eval(&e, &Ctx::none())?;
                let parsed = match &v {
                    Value::Text(x) => time::parse(x),
                    _ => None,
                };
                parsed.ok_or_else(|| {
                    DbError::Exec(format!("時刻 {} を読めません（例：'2026-12-01 10:00:00'）", v.to_sql()))
                })?
            }
        };
        let t = &self.catalog.tables[ti];
        let old: Vec<RowId> = scan_versions(&mut self.pager, t, &Version::All)?
            .into_iter()
            .filter(|r| r.until != CURRENT && r.until <= limit)
            .map(|r| r.rid)
            .collect();
        for rid in &old {
            heap::delete(&mut self.pager, *rid)?;
        }
        Ok(Output::Affected(old.len()))
    }
}
