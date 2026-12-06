//! 実行部：構文木を受け取って、カタログとヒープを操作する。
use crate::ast::{ColumnDef, Expr, Select, SelectItem, Statement};
use crate::catalog::{Column, TableMeta};
use crate::error::{exec_err, DbError, Result};
use crate::eval::{eval, is_true, Ctx};
use crate::heap::{self, RowId};
use crate::pager::Pager;
use crate::value::{decode_row, encode_row, sort_cmp, Value};
use crate::{Database, Output};
use std::cmp::Ordering;
use std::collections::HashSet;

/// 主キーの重複を調べるための値
#[derive(Hash, PartialEq, Eq)]
enum Key {
    Null,
    Int(i64),
    Real(u64),
    Text(String),
    Bool(bool),
}

fn key(v: &Value) -> Key {
    match v {
        Value::Null => Key::Null,
        Value::Int(i) => Key::Int(*i),
        Value::Real(r) => Key::Real(r.to_bits()),
        Value::Text(s) => Key::Text(s.clone()),
        Value::Bool(b) => Key::Bool(*b),
    }
}

fn scan_rows(pager: &mut Pager, t: &TableMeta) -> Result<Vec<(RowId, Vec<Value>)>> {
    heap::scan(pager, t.first_page)?
        .into_iter()
        .map(|(rid, bytes)| Ok((rid, decode_row(&bytes, t.columns.len())?)))
        .collect()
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

fn limit<T>(v: Vec<T>, offset: u64, limit: Option<u64>) -> Vec<T> {
    let it = v.into_iter().skip(offset as usize);
    match limit {
        Some(n) => it.take(n as usize).collect(),
        None => it.collect(),
    }
}

impl Database {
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
                rows,
            } => self.insert(&table, columns, rows),
            Statement::Select(s) => self.select(s),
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
            Statement::Describe(name) => {
                let t = &self.catalog.tables[self.table_index(&name)?];
                Ok(Output::Rows {
                    columns: vec!["列".into(), "型".into(), "NULL".into(), "キー".into()],
                    rows: t
                        .columns
                        .iter()
                        .map(|c| {
                            vec![
                                Value::Text(c.name.clone()),
                                Value::Text(c.ty.to_string()),
                                Value::Text(if c.not_null { "不可" } else { "可" }.into()),
                                Value::Text(if c.primary_key { "主キー" } else { "" }.into()),
                            ]
                        })
                        .collect(),
                })
            }
        }
    }

    fn table_index(&self, name: &str) -> Result<usize> {
        self.catalog
            .find(name)
            .ok_or_else(|| DbError::Exec(format!("テーブル {name} がありません")))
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
        }
        if defs.iter().filter(|d| d.primary_key).count() > 1 {
            return exec_err("主キーは 1 列だけです（複数列の主キーはまだ使えません）");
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
                self.catalog.save(&mut self.pager)?;
                Ok(Output::Message(format!("テーブル {} を削除しました", t.name)))
            }
        }
    }

    fn insert(&mut self, table: &str, columns: Option<Vec<String>>, rows: Vec<Vec<Expr>>) -> Result<Output> {
        let ti = self.table_index(table)?;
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

        // 先に全行を確かめてから書く（途中で失敗して半端に入るのを防ぐ）
        let mut new_rows = Vec::with_capacity(rows.len());
        for (ri, row) in rows.iter().enumerate() {
            if row.len() != targets.len() {
                return exec_err(format!(
                    "{} 行目：値の数（{}）が列の数（{}）と合いません",
                    ri + 1,
                    row.len(),
                    targets.len()
                ));
            }
            let mut vals = vec![Value::Null; ncols];
            for (e, &ci) in row.iter().zip(&targets) {
                vals[ci] = eval(e, &Ctx::None)?;
            }
            new_rows.push(check_row(t, vals)?);
        }
        if let Some(pk) = t.pk_index() {
            let mut seen: HashSet<Key> = scan_rows(&mut self.pager, t)?
                .iter()
                .map(|(_, r)| key(&r[pk]))
                .collect();
            for r in &new_rows {
                if !seen.insert(key(&r[pk])) {
                    return exec_err(format!(
                        "主キー {} に {} は既にあります",
                        t.columns[pk].name,
                        r[pk].to_sql()
                    ));
                }
            }
        }

        let n = new_rows.len();
        let t = &mut self.catalog.tables[ti];
        for r in new_rows {
            heap::insert(&mut self.pager, t, &encode_row(&r))?;
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(n))
    }

    fn select(&mut self, s: Select) -> Result<Output> {
        let (cols, mut rows): (Vec<Column>, Vec<Vec<Value>>) = match &s.from {
            Some(name) => {
                let t = &self.catalog.tables[self.table_index(name)?];
                let rows = scan_rows(&mut self.pager, t)?.into_iter().map(|(_, r)| r).collect();
                (t.columns.clone(), rows)
            }
            None => (Vec::new(), vec![Vec::new()]),
        };

        if let Some(w) = &s.where_ {
            let mut kept = Vec::new();
            for r in rows {
                if is_true(&eval(w, &Ctx::Row(&cols, &r))?) {
                    kept.push(r);
                }
            }
            rows = kept;
        }

        // 表示する列を (見出し, 式) に展開する。* は全列になる
        let mut outs: Vec<(String, Expr)> = Vec::new();
        for it in &s.items {
            match it {
                SelectItem::Wildcard => {
                    if s.from.is_none() {
                        return exec_err("* を使うには FROM でテーブルを指定してください");
                    }
                    for c in &cols {
                        outs.push((c.name.clone(), Expr::Column(c.name.clone())));
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    outs.push((alias.clone().unwrap_or_else(|| expr.to_string()), expr.clone()));
                }
            }
        }
        let headers: Vec<String> = outs.iter().map(|(h, _)| h.clone()).collect();

        if outs.iter().any(|(_, e)| e.has_aggregate()) {
            let ctx = Ctx::Agg(&cols, &rows);
            let row = outs.iter().map(|(_, e)| eval(e, &ctx)).collect::<Result<Vec<_>>>()?;
            return Ok(Output::Rows {
                columns: headers,
                rows: limit(vec![row], s.offset, s.limit),
            });
        }

        if !s.order_by.is_empty() {
            // ORDER BY 2 や ORDER BY 別名 も使えるようにする
            let order: Vec<(Expr, bool)> = s
                .order_by
                .iter()
                .map(|(e, desc)| {
                    let e = match e {
                        Expr::Literal(Value::Int(n)) if *n >= 1 && (*n as usize) <= outs.len() => {
                            outs[*n as usize - 1].1.clone()
                        }
                        Expr::Column(name) if !cols.iter().any(|c| c.name.eq_ignore_ascii_case(name)) => outs
                            .iter()
                            .find(|(h, _)| h.eq_ignore_ascii_case(name))
                            .map(|(_, e)| e.clone())
                            .unwrap_or_else(|| e.clone()),
                        _ => e.clone(),
                    };
                    (e, *desc)
                })
                .collect();
            let mut keyed = Vec::with_capacity(rows.len());
            for r in rows {
                let k = order
                    .iter()
                    .map(|(e, _)| eval(e, &Ctx::Row(&cols, &r)))
                    .collect::<Result<Vec<_>>>()?;
                keyed.push((k, r));
            }
            keyed.sort_by(|a, b| {
                for (i, (_, desc)) in order.iter().enumerate() {
                    let o = sort_cmp(&a.0[i], &b.0[i]);
                    let o = if *desc { o.reverse() } else { o };
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                Ordering::Equal
            });
            rows = keyed.into_iter().map(|(_, r)| r).collect();
        }

        let rows = limit(rows, s.offset, s.limit);
        let mut out = Vec::with_capacity(rows.len());
        for r in &rows {
            let ctx = if s.from.is_some() { Ctx::Row(&cols, r) } else { Ctx::None };
            out.push(outs.iter().map(|(_, e)| eval(e, &ctx)).collect::<Result<Vec<_>>>()?);
        }
        Ok(Output::Rows {
            columns: headers,
            rows: out,
        })
    }

    fn update(&mut self, table: &str, assignments: Vec<(String, Expr)>, where_: Option<Expr>) -> Result<Output> {
        let ti = self.table_index(table)?;
        let t = &self.catalog.tables[ti];
        let mut assigns = Vec::new();
        for (c, e) in assignments {
            let i = t
                .col_index(&c)
                .ok_or_else(|| DbError::Exec(format!("列 {c} はテーブル {} にありません", t.name)))?;
            assigns.push((i, e));
        }
        let pk = t.pk_index();
        let mut changes: Vec<(RowId, Vec<Value>)> = Vec::new();
        let mut untouched: HashSet<Key> = HashSet::new();
        for (rid, row) in scan_rows(&mut self.pager, t)? {
            let ctx = Ctx::Row(&t.columns, &row);
            let hit = match &where_ {
                Some(w) => is_true(&eval(w, &ctx)?),
                None => true,
            };
            if hit {
                let mut nr = row.clone();
                for (ci, e) in &assigns {
                    nr[*ci] = eval(e, &ctx)?;
                }
                changes.push((rid, check_row(t, nr)?));
            } else if let Some(pk) = pk {
                untouched.insert(key(&row[pk]));
            }
        }
        if let Some(pk) = pk {
            for (_, r) in &changes {
                if !untouched.insert(key(&r[pk])) {
                    return exec_err(format!(
                        "主キー {} に {} は既にあります",
                        t.columns[pk].name,
                        r[pk].to_sql()
                    ));
                }
            }
        }
        let n = changes.len();
        for (rid, _) in &changes {
            heap::delete(&mut self.pager, *rid)?;
        }
        let t = &mut self.catalog.tables[ti];
        for (_, r) in changes {
            heap::insert(&mut self.pager, t, &encode_row(&r))?;
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(n))
    }

    fn delete(&mut self, table: &str, where_: Option<Expr>) -> Result<Output> {
        let ti = self.table_index(table)?;
        let t = &self.catalog.tables[ti];
        let rows = scan_rows(&mut self.pager, t)?;
        let Some(w) = where_ else {
            // 全件削除：ページごと空きに戻す
            let n = rows.len();
            let t = &mut self.catalog.tables[ti];
            heap::free_chain(&mut self.pager, t.first_page)?;
            t.first_page = 0;
            t.last_page = 0;
            self.catalog.save(&mut self.pager)?;
            return Ok(Output::Affected(n));
        };
        let mut hits = Vec::new();
        for (rid, row) in rows {
            if is_true(&eval(&w, &Ctx::Row(&t.columns, &row))?) {
                hits.push(rid);
            }
        }
        for rid in &hits {
            heap::delete(&mut self.pager, *rid)?;
        }
        Ok(Output::Affected(hits.len()))
    }
}
