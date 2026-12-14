//! 表の定義：CREATE・DROP・ALTER・RENAME・TRUNCATE・インデックス・SHOW。
use crate::ast::{AlterAction, ColumnDef, ColumnPos, ConstraintKind, CreateTable, RefAction, TableConstraint};
use crate::btree;
use crate::catalog::{Check, Column, FkAction, ForeignKey, IndexMeta, TableMeta, PRIMARY};
use crate::decimal::Decimal;
use crate::error::{exec_err, DbError, Result};
use crate::eval::{eval, Ctx};
use crate::executor::{check_constraints, default_value, encode_version, index_add, table_scope, Version, CURRENT, SINCE, UNTIL};
use crate::heap;
use crate::parser::parse_expr;
use crate::value::{DataType, TypeInfo, Value};
use crate::{Database, Output};

fn fk_action(a: RefAction) -> FkAction {
    match a {
        RefAction::Restrict => FkAction::Restrict,
        RefAction::NoAction => FkAction::NoAction,
        RefAction::Cascade => FkAction::Cascade,
        RefAction::SetNull => FkAction::SetNull,
    }
}

/// 列の定義から列を作る（既定値の検査もする）
fn column_from_def(d: &ColumnDef) -> Result<Column> {
    if d.name.eq_ignore_ascii_case(SINCE) || d.name.eq_ignore_ascii_case(UNTIL) {
        return exec_err(format!("列名 {} は履歴用に使うので付けられません", d.name));
    }
    let mut c = Column::new(&d.name, d.ty, d.info.clone());
    c.not_null = d.not_null || d.primary_key;
    c.auto_increment = d.auto_increment;
    if c.auto_increment && c.ty != DataType::Int {
        return exec_err(format!("AUTO_INCREMENT は整数の列だけに付けられます（列 {}）", c.name));
    }
    if let Some(e) = &d.default
        && uses_sequence(e)
    {
        // DEFAULT NEXT VALUE FOR s：行を入れるときに番号を出す（ここでは出さない）
        c.default = Some(e.to_string());
    } else if let Some(e) = &d.default {
        let v = eval(e, &Ctx::none()).map_err(|x| DbError::Exec(format!("列 {} の既定値：{x}", c.name)))?;
        if v.is_null() {
            if c.not_null {
                return exec_err(format!("NOT NULL の列 {} の既定値に NULL は使えません", c.name));
            }
        } else {
            v.fit(c.ty, &c.info).map_err(|m| DbError::Exec(format!("列 {} の既定値：{m}", c.name)))?;
        }
        c.default = Some(e.to_string());
    }
    if let Some(e) = &d.on_update {
        if c.ty != DataType::DateTime {
            return exec_err(format!("ON UPDATE は DATETIME・TIMESTAMP の列だけに付けられます（列 {}）", c.name));
        }
        c.on_update = Some(e.to_string());
    }
    c.comment = d.comment.clone().unwrap_or_default();
    if let Some((e, stored)) = &d.generated {
        if d.default.is_some() || d.auto_increment || d.on_update.is_some() {
            return exec_err(format!("生成列 {} には DEFAULT・AUTO_INCREMENT・ON UPDATE を付けられません", c.name));
        }
        if e.has_subquery() {
            return exec_err(format!("生成列 {} の式にサブクエリは使えません", c.name));
        }
        if let Some(f) = nondeterministic(e) {
            return exec_err(format!("生成列 {} の式に {f} は使えません（毎回値が変わる関数）", c.name));
        }
        c.generated = Some(e.to_string());
        c.stored = *stored;
    }
    Ok(c)
}

/// 型名を MySQL の SHOW CREATE TABLE と同じく小文字にする（'...' の中はそのまま）
pub(crate) fn mysql_type_name(display: &str) -> String {
    let mut out = String::with_capacity(display.len());
    let mut in_str = false;
    for ch in display.chars() {
        if ch == '\'' {
            in_str = !in_str;
        }
        out.push(if in_str { ch } else { ch.to_ascii_lowercase() });
    }
    out
}

/// 式の中の列名を `` で囲む（SHOW CREATE TABLE の CHECK・生成列）
pub(crate) fn quote_columns(text: &str) -> String {
    fn walk(e: &mut crate::ast::Expr) {
        if let crate::ast::Expr::Column { table, name } = e {
            *name = quote(name);
            if let Some(t) = table {
                *t = quote(t);
            }
            return;
        }
        for c in e.children_mut() {
            walk(c);
        }
    }
    match parse_expr(text) {
        Ok(mut e) => {
            walk(&mut e);
            e.to_string()
        }
        Err(_) => text.to_string(),
    }
}

/// シーケンスの関数を使う式か
fn uses_sequence(e: &crate::ast::Expr) -> bool {
    matches!(e, crate::ast::Expr::Function { name, .. } if matches!(name.as_str(), "NEXTVAL" | "LASTVAL" | "SETVAL"))
        || e.children().into_iter().any(uses_sequence)
}

/// 生成列に使えない（呼ぶたびに値が変わる）関数を探す
fn nondeterministic(e: &crate::ast::Expr) -> Option<String> {
    const BAD: [&str; 25] = [
        "NOW", "CURRENT_TIMESTAMP", "LOCALTIME", "LOCALTIMESTAMP", "SYSDATE", "CURDATE", "CURRENT_DATE", "CURTIME",
        "CURRENT_TIME", "UTC_DATE", "UTC_TIME", "UTC_TIMESTAMP", "UNIX_TIMESTAMP", "RAND", "UUID", "UUID_SHORT",
        "CONNECTION_ID", "LAST_INSERT_ID", "ROW_COUNT", "USER", "CURRENT_USER", "DATABASE", "NEXTVAL", "LASTVAL", "SETVAL",
    ];
    match e {
        crate::ast::Expr::Function { name, args, .. }
            if BAD.contains(&name.as_str()) && !(name == "UNIX_TIMESTAMP" && !args.is_empty()) =>
        {
            Some(name.clone())
        }
        crate::ast::Expr::UserVar(_) | crate::ast::Expr::AssignVar(..) => Some("@変数".into()),
        crate::ast::Expr::Param(_) => Some("?".into()),
        _ => e.children().into_iter().find_map(nondeterministic),
    }
}

/// 生成列の式が参照する列を確かめる（ある列か・自分より後ろの生成列でないか・AUTO_INCREMENT でないか）
fn check_generated(t: &TableMeta) -> Result<()> {
    fn cols<'a>(e: &'a crate::ast::Expr, out: &mut Vec<&'a str>) {
        if let crate::ast::Expr::Column { name, .. } = e {
            out.push(name);
        }
        for c in e.children() {
            cols(c, out);
        }
    }
    for (i, c) in t.columns.iter().enumerate() {
        let Some(g) = &c.generated else { continue };
        let e = parse_expr(g)?;
        let mut refs = Vec::new();
        cols(&e, &mut refs);
        for r in refs {
            let j = t.col_index(r).ok_or_else(|| DbError::Exec(format!("生成列 {} の式の列 {r} がありません", c.name)))?;
            if j == i {
                return exec_err(format!("生成列 {} の式が自分自身を参照しています", c.name));
            }
            if t.columns[j].generated.is_some() && j > i {
                return exec_err(format!("生成列 {} の式は、後ろにある生成列 {} を使えません", c.name, t.columns[j].name));
            }
            if t.columns[j].auto_increment {
                return exec_err(format!("生成列 {} の式に AUTO_INCREMENT の列 {} は使えません", c.name, t.columns[j].name));
            }
        }
    }
    Ok(())
}

/// 列に書いた PRIMARY KEY・UNIQUE・CHECK・REFERENCES を表の制約にする
fn column_constraints(d: &ColumnDef) -> Vec<TableConstraint> {
    let mut v = Vec::new();
    let one = || vec![d.name.clone()];
    if d.primary_key {
        v.push(TableConstraint { name: None, kind: ConstraintKind::PrimaryKey(one()) });
    }
    if d.unique {
        v.push(TableConstraint { name: None, kind: ConstraintKind::Unique { index: None, columns: one() } });
    }
    if let Some(e) = &d.check {
        v.push(TableConstraint { name: None, kind: ConstraintKind::Check(e.clone()) });
    }
    if let Some(r) = &d.references {
        v.push(TableConstraint { name: None, kind: ConstraintKind::ForeignKey { columns: one(), refs: r.clone() } });
    }
    v
}

fn constraint_order(c: &TableConstraint) -> u8 {
    match c.kind {
        ConstraintKind::PrimaryKey(_) => 0,
        ConstraintKind::Unique { .. } | ConstraintKind::Index { .. } | ConstraintKind::Fulltext { .. } => 1,
        ConstraintKind::ForeignKey { .. } => 2,
        ConstraintKind::Check(_) => 3,
    }
}

/// 重ならないインデックス名
fn free_index_name(t: &TableMeta, base: &str) -> String {
    let used = |n: &str| t.index_pos(n).is_some() || t.fulltext.iter().any(|f| f.name.eq_ignore_ascii_case(n));
    if !used(base) {
        return base.to_string();
    }
    (2..).map(|n| format!("{base}_{n}")).find(|n| !used(n)).unwrap()
}

/// NOT NULL の列を後から足したときに、今ある行に入れる値（MySQL と同じ）
fn implicit_zero(c: &Column) -> Result<Value> {
    Ok(match c.ty {
        DataType::Int => Value::Int(0),
        DataType::Real => Value::Real(0.0),
        DataType::Decimal => Value::Decimal(Decimal::new(0, c.info.scale)),
        DataType::Text => Value::Text(c.info.enums.first().cloned().unwrap_or_default()),
        DataType::Bool => Value::Bool(false),
        DataType::Blob => Value::Blob(Vec::new()),
        _ => return exec_err(format!("列 {} は NOT NULL です。既定値（DEFAULT）を指定してください", c.name)),
    })
}

/// CREATE TABLE ... AS SELECT の列の型を値から決める
fn infer_type<'a>(vals: impl Iterator<Item = &'a Value>) -> (DataType, TypeInfo) {
    let mut kind: Option<DataType> = None;
    let (mut ip, mut sc) = (1u32, 0u8);
    for v in vals {
        let k = match v {
            Value::Null => continue,
            Value::Int(_) => DataType::Int,
            Value::Real(_) => DataType::Real,
            Value::Decimal(d) => {
                ip = ip.max(d.int_digits());
                sc = sc.max(d.s);
                DataType::Decimal
            }
            Value::Text(_) => DataType::Text,
            Value::Bool(_) => DataType::Bool,
            Value::Date(_) => DataType::Date,
            Value::DateTime(_) => DataType::DateTime,
            Value::Time(_) => DataType::Time,
            Value::Blob(_) => DataType::Blob,
            Value::Json(_) => DataType::Json,
        };
        kind = Some(match (kind, k) {
            (None, k) => k,
            (Some(a), b) if a == b => a,
            (Some(DataType::Int), DataType::Decimal) | (Some(DataType::Decimal), DataType::Int) => DataType::Decimal,
            (Some(DataType::Int | DataType::Decimal | DataType::Real), DataType::Int | DataType::Decimal | DataType::Real) => {
                DataType::Real
            }
            _ => DataType::Text,
        });
    }
    let (name, nums): (&str, Vec<i64>) = match kind.unwrap_or(DataType::Text) {
        DataType::Int => ("BIGINT", vec![]),
        DataType::Real => ("DOUBLE", vec![]),
        DataType::Decimal => ("DECIMAL", vec![(ip + sc as u32).clamp(1, 38) as i64, sc as i64]),
        DataType::Bool => ("BOOL", vec![]),
        DataType::Date => ("DATE", vec![]),
        DataType::DateTime => ("DATETIME", vec![6]),
        DataType::Time => ("TIME", vec![6]),
        DataType::Blob => ("BLOB", vec![]),
        DataType::Json => ("JSON", vec![]),
        DataType::Text => ("TEXT", vec![]),
    };
    TypeInfo::from_parts(name, &nums, &[], false).unwrap()
}

fn quote(n: &str) -> String {
    format!("`{}`", n.replace('`', "``"))
}

fn quote_list(names: &[String]) -> String {
    names.iter().map(|n| quote(n)).collect::<Vec<_>>().join(",")
}

/// CHECK の式の中の列名を変える
fn rename_in_expr(text: &str, old: &str, new: &str) -> Result<String> {
    fn walk(e: &mut crate::ast::Expr, old: &str, new: &str) {
        if let crate::ast::Expr::Column { name, .. } = e
            && name.eq_ignore_ascii_case(old)
        {
            *name = new.to_string();
        }
        for c in e.children_mut() {
            walk(c, old, new);
        }
    }
    let mut e = parse_expr(text)?;
    walk(&mut e, old, new);
    Ok(e.to_string())
}

/// 列の番号が変わったとき、インデックス・外部キーの列の番号を直す（None は消えた列）
fn remap_columns(t: &mut TableMeta, f: impl Fn(usize) -> Option<usize>) {
    for ix in &mut t.indexes {
        // 前の部分の長さ・DESC も残った列に合わせる
        let kept: Vec<(usize, u32, bool)> = ix.columns.iter().enumerate().filter_map(|(k, &c)| f(c).map(|n| (n, ix.prefix_of(k), ix.desc_of(k)))).collect();
        let marked = !ix.prefix.is_empty() || !ix.desc.is_empty();
        ix.columns = kept.iter().map(|x| x.0).collect();
        ix.prefix = if marked { kept.iter().map(|x| x.1).collect() } else { Vec::new() };
        ix.desc = if marked { kept.iter().map(|x| x.2).collect() } else { Vec::new() };
    }
    t.indexes.retain(|ix| !ix.columns.is_empty());
    for ft in &mut t.fulltext {
        ft.columns = ft.columns.iter().filter_map(|&c| f(c)).collect();
    }
    t.fulltext.retain(|f| !f.columns.is_empty());
    for fk in &mut t.fks {
        fk.columns = fk.columns.iter().filter_map(|&c| f(c)).collect();
    }
}

fn position(t: &TableMeta, pos: &ColumnPos) -> Result<usize> {
    Ok(match pos {
        ColumnPos::End => t.columns.len(),
        ColumnPos::First => 0,
        ColumnPos::After(n) => t.col_index(n).ok_or_else(|| DbError::Exec(format!("列 {n} がありません")))? + 1,
    })
}

impl Database {
    /// 表の制約を 1 つ足す（インデックスは root = 0 で足し、後で fill_new_indexes が作る）
    fn apply_constraint(&self, t: &mut TableMeta, c: TableConstraint) -> Result<()> {
        // 列名に付いた印（前の部分の長さ・DESC）を分ける
        let marks = |names: &[String]| -> (Vec<u32>, Vec<bool>) {
            let v: Vec<(u32, bool)> = names.iter().map(|n| {
                let (_, l, d) = crate::catalog::split_index_col(n);
                (l, d)
            }).collect();
            if v.iter().all(|(l, d)| *l == 0 && !*d) {
                return (Vec::new(), Vec::new());
            }
            v.into_iter().unzip()
        };
        let cols = |t: &TableMeta, names: &[String]| -> Result<Vec<usize>> {
            let mut v = Vec::new();
            for n in names {
                let n = crate::catalog::split_index_col(n).0;
                let i = t.col_index(n).ok_or_else(|| DbError::Exec(format!("列 {n} は表 {} にありません", t.name)))?;
                if v.contains(&i) {
                    return exec_err(format!("列 {n} が 2 回書かれています"));
                }
                v.push(i);
            }
            Ok(v)
        };
        let is_unique = matches!(c.kind, ConstraintKind::Unique { .. });
        match c.kind {
            ConstraintKind::PrimaryKey(names) => {
                if t.primary().is_some() {
                    return exec_err("主キーは 1 つだけです（既にあります）");
                }
                let cs = cols(t, &names)?;
                for &i in &cs {
                    t.columns[i].primary_key = true;
                    t.columns[i].not_null = true;
                }
                let (prefix, desc) = marks(&names);
                t.indexes.insert(0, IndexMeta { name: PRIMARY.into(), columns: cs, unique: true, root: 0, prefix, desc });
            }
            ConstraintKind::Unique { index, columns } | ConstraintKind::Index { index, columns } => {
                let unique = is_unique;
                let cs = cols(t, &columns)?;
                let base = index.or(c.name).unwrap_or_else(|| t.columns[cs[0]].name.clone());
                if base.eq_ignore_ascii_case(PRIMARY) {
                    return exec_err("インデックス名 PRIMARY は主キーにしか使えません");
                }
                let name = free_index_name(t, &base);
                let (prefix, desc) = marks(&columns);
                t.indexes.push(IndexMeta { name, columns: cs, unique, root: 0, prefix, desc });
            }
            ConstraintKind::Fulltext { index, columns } => {
                let cs = cols(t, &columns)?;
                for &c in &cs {
                    if t.columns[c].ty != crate::value::DataType::Text {
                        return exec_err(format!("FULLTEXT インデックスは文字の列だけに付けられます（列 {}）", t.columns[c].name));
                    }
                }
                let base = index.or(c.name).unwrap_or_else(|| t.columns[cs[0]].name.clone());
                let name = free_index_name(t, &base);
                t.fulltext.push(crate::catalog::FtIndex { name, columns: cs, root: 0, docs: 0 });
            }
            ConstraintKind::ForeignKey { columns, refs } => {
                let cs = cols(t, &columns)?;
                let name = c.name.unwrap_or_else(|| format!("{}_ibfk_{}", t.name, t.fks.len() + 1));
                if t.fks.iter().any(|f| f.name.eq_ignore_ascii_case(&name)) {
                    return exec_err(format!("外部キー {name} は既にあります"));
                }
                let ref_name = self.norm_table(&refs.table)?;
                // FOREIGN_KEY_CHECKS=0 なら、参照先がまだ無くても作れる（MySQL と同じ。
                // mysqldump の写しは表を名前順に作るので、参照先が後から来る）
                if !self.session.fk_checks
                    && !ref_name.eq_ignore_ascii_case(&t.name)
                    && self.catalog.find(&ref_name).is_none()
                {
                    if refs.columns.len() != cs.len() {
                        return exec_err(format!("外部キー {name}：列の数が参照先と合いません"));
                    }
                    if t.index_on(&cs).is_none() {
                        let iname = free_index_name(t, &name);
                        t.indexes.push(IndexMeta { name: iname, columns: cs.clone(), unique: false, root: 0, ..Default::default() });
                    }
                    t.fks.push(ForeignKey {
                        name,
                        columns: cs,
                        ref_table: ref_name,
                        ref_columns: refs.columns.clone(),
                        on_delete: fk_action(refs.on_delete),
                        on_update: fk_action(refs.on_update),
                    });
                    return Ok(());
                }
                let parent: TableMeta = if ref_name.eq_ignore_ascii_case(&t.name) {
                    t.clone()
                } else {
                    self.catalog.tables[self.table_index(&refs.table)?].clone()
                };
                if refs.columns.len() != cs.len() {
                    return exec_err(format!("外部キー {name}：列の数が参照先と合いません"));
                }
                let pcols = cols(&parent, &refs.columns)?;
                for (&a, &b) in cs.iter().zip(&pcols) {
                    let (ca, cb) = (&t.columns[a], &parent.columns[b]);
                    if ca.ty != cb.ty {
                        return exec_err(format!(
                            "外部キー {name}：列 {}（{}）と参照先 {}.{}（{}）の型が違います",
                            ca.name, ca.info.display, parent.name, cb.name, cb.info.display
                        ));
                    }
                }
                if parent.index_on(&pcols).is_none() {
                    return exec_err(format!(
                        "外部キー {name}：参照先 {}（{}）にインデックスがありません（主キーか UNIQUE にしてください）",
                        parent.name,
                        refs.columns.join(", ")
                    ));
                }
                // 子の側にもインデックスを作る（MySQL と同じ）
                if t.index_on(&cs).is_none() {
                    let iname = free_index_name(t, &name);
                    t.indexes.push(IndexMeta { name: iname, columns: cs.clone(), unique: false, root: 0, ..Default::default() });
                }
                t.fks.push(ForeignKey {
                    name,
                    columns: cs,
                    ref_table: parent.name.clone(),
                    ref_columns: parent.col_names(&pcols),
                    on_delete: fk_action(refs.on_delete),
                    on_update: fk_action(refs.on_update),
                });
            }
            ConstraintKind::Check(e) => {
                let scope = table_scope(t, false);
                fn cols_ok(e: &crate::ast::Expr, s: &crate::eval::Scope) -> Result<()> {
                    if let crate::ast::Expr::Column { table, name } = e {
                        s.find(table.as_deref(), name)?;
                    }
                    if e.has_subquery() || e.has_aggregate() {
                        return exec_err("CHECK にサブクエリや集計関数は使えません");
                    }
                    for c in e.children() {
                        cols_ok(c, s)?;
                    }
                    Ok(())
                }
                cols_ok(&e, &scope)?;
                let name = c.name.unwrap_or_else(|| format!("{}_chk_{}", t.name, t.checks.len() + 1));
                if t.checks.iter().any(|x| x.name.eq_ignore_ascii_case(&name)) {
                    return exec_err(format!("CHECK 制約 {name} は既にあります"));
                }
                t.checks.push(Check { name, expr: e.to_string() });
            }
        }
        Ok(())
    }

    /// root が 0 のインデックスを作り、今の行を入れる（一意も確かめる）
    fn fill_new_indexes(&mut self, ti: usize) -> Result<()> {
        let pending: Vec<usize> = (0..self.catalog.tables[ti].indexes.len()).filter(|&i| self.catalog.tables[ti].indexes[i].root == 0).collect();
        let ft_pending: Vec<usize> = (0..self.catalog.tables[ti].fulltext.len()).filter(|&i| self.catalog.tables[ti].fulltext[i].root == 0).collect();
        if pending.is_empty() && ft_pending.is_empty() {
            return self.ensure_history_index(ti);
        }
        // 行の場所だけを集め、少しずつ読み戻して索引に入れる（全部の行をメモリに並べない）
        let t = self.catalog.tables[ti].clone();
        let rids = crate::executor::scan_rids(&mut self.pager, &t, &mut |_| Ok(true))?;
        for &i in &pending {
            let root = btree::create(&mut self.pager)?;
            self.catalog.tables[ti].indexes[i].root = root;
        }
        for &k in &ft_pending {
            let root = btree::create(&mut self.pager)?;
            self.catalog.tables[ti].fulltext[k].root = root;
            self.catalog.tables[ti].fulltext[k].docs = 0;
        }
        for c in rids.chunks(crate::executor::CHUNK_ROWS) {
            let t = self.catalog.tables[ti].clone();
            for r in crate::executor::load_rows(&mut self.pager, &t, c)? {
                for &i in &pending {
                    index_add(&mut self.pager, &mut self.catalog.tables[ti], i, &r.vals, r.rid)?;
                }
                for &k in &ft_pending {
                    crate::fulltext::add(&mut self.pager, &mut self.catalog.tables[ti], k, &r.vals, r.rid)?;
                }
            }
        }
        self.ensure_history_index(ti)
    }

    /// AUTO_INCREMENT の列がキーになっているか、今の行が CHECK・外部キーに合うか
    fn validate_table(&mut self, ti: usize, data: bool) -> Result<()> {
        let t = &self.catalog.tables[ti];
        check_generated(t)?;
        let autos: Vec<usize> = (0..t.columns.len()).filter(|&i| t.columns[i].auto_increment).collect();
        if autos.len() > 1 {
            return exec_err("AUTO_INCREMENT の列は 1 つだけです");
        }
        if let Some(&ai) = autos.first()
            && !t.indexes.iter().any(|ix| ix.columns.first() == Some(&ai))
        {
            return exec_err(format!(
                "AUTO_INCREMENT の列 {} は主キーか、インデックスの最初の列にしてください",
                t.columns[ai].name
            ));
        }
        if data {
            let t = self.catalog.tables[ti].clone();
            let rids = crate::executor::scan_rids(&mut self.pager, &t, &mut |_| Ok(true))?;
            for c in rids.chunks(crate::executor::CHUNK_ROWS) {
                for r in crate::executor::load_rows(&mut self.pager, &t, c)? {
                    check_constraints(&self.catalog.tables[ti], &r.vals)?;
                    self.check_fk_child(ti, &r.vals)?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn create_table(&mut self, ct: CreateTable) -> Result<Output> {
        let name = self.norm_table(&ct.name)?;
        if self.catalog.find_view(&name).is_some() {
            return exec_err(format!("{name} という名前のビューがあります"));
        }
        if self.catalog.find_sequence(&name).is_some() {
            return exec_err(format!("Table '{name}' already exists（{name} という名前のシーケンスがあります）"));
        }
        if self.catalog.find(&name).is_some() {
            if ct.if_not_exists {
                // MySQL と同じく Note 1050
                crate::eval::push_warning(format!("Table '{name}' already exists"));
                return Ok(Output::Message(format!("テーブル {name} は既にあります（作りませんでした）")));
            }
            return exec_err(format!("テーブル {name} は既にあります"));
        }
        if let Some(src) = &ct.like {
            let mut t = self.catalog.tables[self.table_index(src)?].clone();
            t.name = name.clone();
            t.first_page = 0;
            t.space.clear();
            t.hist_first = 0;
            t.hist_last = 0;
            t.hist_space.clear();
            t.last_page = 0;
            t.auto_inc = 0;
            t.fks.clear();
            // 元の表のページを共有しないよう、索引・全文検索の索引・履歴の索引はすべて作り直す
            // （履歴の索引を共有していて、片方を消すともう片方の索引のページまで空きに戻していた）
            for ix in &mut t.indexes {
                ix.root = 0;
            }
            for f in &mut t.fulltext {
                f.root = 0;
                f.docs = 0;
            }
            t.hist_root = 0;
            self.catalog.tables.push(t);
            let ti = self.catalog.tables.len() - 1;
            self.fill_new_indexes(ti)?;
            self.catalog.save(&mut self.pager)?;
            return Ok(Output::Message(format!("テーブル {name} を作りました（{src} と同じ形）")));
        }
        let mut columns: Vec<Column> = Vec::new();
        let mut constraints = Vec::new();
        for d in &ct.columns {
            if columns.iter().any(|c| c.name.eq_ignore_ascii_case(&d.name)) {
                return exec_err(format!("列 {} が 2 回書かれています", d.name));
            }
            columns.push(column_from_def(d)?);
            constraints.extend(column_constraints(d));
        }
        constraints.extend(ct.constraints);
        let mut select_rows = None;
        if let Some(q) = ct.as_select {
            // 表の列をそのまま選んだ列は、元の列の型と NOT NULL を引き継ぐ（MySQL と同じ）。式は値から決める
            let origins = self.statement_origins(&crate::ast::Statement::Select(q.clone()));
            let (h, rows) = self.query(*q)?;
            for (k, hn) in h.iter().enumerate() {
                if columns.iter().any(|c| c.name.eq_ignore_ascii_case(hn)) {
                    continue;
                }
                match origins.get(k).filter(|_| origins.len() == h.len()).cloned().flatten() {
                    Some(o) => {
                        let mut c = Column::new(hn, o.ty, o.info);
                        c.not_null = o.not_null;
                        columns.push(c);
                    }
                    None => {
                        let (ty, info) = infer_type(rows.iter().map(|r| &r[k]));
                        columns.push(Column::new(hn, ty, info));
                    }
                }
            }
            select_rows = Some((h, rows));
        }
        if columns.is_empty() {
            return exec_err("列が 1 つもありません");
        }
        let mut t = TableMeta {
            name: name.clone(),
            columns,
            first_page: 0,
            last_page: 0,
            indexes: Vec::new(),
            auto_inc: ct.auto_increment.map(|n| n - 1).unwrap_or(0).max(0),
            checks: Vec::new(),
            fks: Vec::new(),
            comment: ct.comment.unwrap_or_default(),
            fulltext: Vec::new(),
            hist_root: 0,
            no_history: ct.no_history,
            space: Vec::new(),
            retention: ct.history_retention,
            hist_first: 0,
            hist_last: 0,
            hist_space: Vec::new(),
        };
        constraints.sort_by_key(constraint_order);
        for c in constraints {
            self.apply_constraint(&mut t, c)?;
        }
        self.catalog.tables.push(t);
        let ti = self.catalog.tables.len() - 1;
        self.fill_new_indexes(ti)?;
        self.validate_table(ti, false)?;
        self.catalog.save(&mut self.pager)?;
        if let Some((h, rows)) = select_rows {
            let targets: Vec<usize> = h.iter().map(|n| self.catalog.tables[ti].col_index(n).unwrap()).collect();
            let n = rows.len();
            self.insert_rows(ti, &targets, rows.into_iter().map(|r| r.into_iter().map(Some).collect()).collect())?;
            return Ok(Output::Message(format!("テーブル {name} を作りました（{n} 行）")));
        }
        Ok(Output::Message(format!("テーブル {name} を作りました")))
    }

    fn free_table_storage(&mut self, t: &TableMeta) -> Result<()> {
        heap::free_chain(&mut self.pager, t.first_page)?;
        heap::free_chain(&mut self.pager, t.hist_first)?;
        // インデックスのページは、先に全部読めることを確かめてから空きに戻す。
        // 読めないページがある（壊れた）ときは、途中まで戻すとほかの表のページを戻しかねないので、
        // どれも戻さずに表だけ消す（ページは使われないまま残る。OPTIMIZE・BACKUP で詰まる）
        let roots: Vec<crate::pager::PageId> = t
            .indexes
            .iter()
            .map(|ix| ix.root)
            .chain(t.fulltext.iter().map(|f| f.root))
            .chain(std::iter::once(t.hist_root))
            .filter(|r| *r != 0)
            .collect();
        let mut pages = Vec::new();
        for r in roots {
            if let Err(e) = btree::collect_pages(&mut self.pager, r, &mut pages) {
                if !matches!(e, DbError::Corrupt(_)) {
                    return Err(e);
                }
                crate::eval::push_warning(format!(
                    "表 {} のインデックスのページが壊れていたので、インデックスのページは空きに戻さずに消しました（{e}）",
                    t.name
                ));
                return Ok(());
            }
        }
        for p in pages {
            self.pager.free(p)?;
        }
        Ok(())
    }

    /// 前の形式のファイル：文字のキーの作り方が変わったので、すべてのインデックスを作り直す
    pub(crate) fn reindex_all(&mut self) -> Result<()> {
        for ti in 0..self.catalog.tables.len() {
            let t = self.catalog.tables[ti].clone();
            for ix in &t.indexes {
                btree::free_all(&mut self.pager, ix.root)?;
            }
            for f in &t.fulltext {
                btree::free_all(&mut self.pager, f.root)?;
            }
            if t.hist_root != 0 {
                btree::free_all(&mut self.pager, t.hist_root)?;
            }
            let tm = &mut self.catalog.tables[ti];
            tm.indexes.iter_mut().for_each(|ix| ix.root = 0);
            tm.fulltext.iter_mut().for_each(|f| f.root = 0);
            tm.hist_root = 0;
            self.fill_new_indexes(ti).map_err(|e| {
                DbError::Exec(format!(
                    "表 {} のインデックスを作り直せません（前の形式のファイルを今の形に直すため）：{e}",
                    t.name
                ))
            })?;
        }
        self.catalog.needs_reindex = false;
        self.catalog.save(&mut self.pager)?;
        self.pager.commit()
    }

    /// 前の形式の履歴のインデックス（キーに時刻が無い）を作り直す
    pub(crate) fn rebuild_history_indexes(&mut self) -> Result<()> {
        for ti in 0..self.catalog.tables.len() {
            let root = self.catalog.tables[ti].hist_root;
            if root != 0 {
                btree::free_all(&mut self.pager, root)?;
                self.catalog.tables[ti].hist_root = 0;
                self.ensure_history_index(ti)?;
            }
        }
        self.catalog.old_hist_keys = false;
        self.catalog.save(&mut self.pager)?;
        self.pager.commit()
    }

    /// 履歴のインデックス（主キー → 終わった版）を、主キーがあれば作る・無ければ消す
    pub(crate) fn ensure_history_index(&mut self, ti: usize) -> Result<()> {
        let t = &self.catalog.tables[ti];
        // 履歴を残さない表は、履歴のインデックスを持たない
        let pk = if t.no_history { None } else { t.primary().map(|p| p.columns.clone()) };
        match (pk, t.hist_root) {
            (None, 0) | (Some(_), 1..) => Ok(()),
            (None, root) => {
                // 差分の版は、履歴のインデックスが無いと戻せないので、先に元の行に戻す
                crate::executor::expand_deltas(&mut self.pager, &mut self.catalog.tables[ti])?;
                // 戻すときに入れ直した行があれば根が変わっている
                let _ = root;
                let root = self.catalog.tables[ti].hist_root;
                btree::free_all(&mut self.pager, root)?;
                self.catalog.tables[ti].hist_root = 0;
                Ok(())
            }
            (Some(cols), 0) => {
                // 終わった版のキーだけを集める（行の中身は溜めない）。集め終わってから索引に入れる
                // （読んでいる間は同じ pager に書けない）
                let mut keys = Vec::new();
                let t = self.catalog.tables[ti].clone();
                crate::executor::scan_select_each(&mut self.pager, &t, &Version::Raw, None, &mut |_| Ok(true), &mut |r| {
                    if r.since >= 0 && r.until >= 0 && r.until != CURRENT {
                        keys.push(crate::executor::hist_key(&r.vals, &cols, r.since, r.rid));
                    }
                    Ok(())
                })?;
                let mut root = btree::create(&mut self.pager)?;
                for k in keys {
                    btree::insert(&mut self.pager, &mut root, k)?;
                }
                self.catalog.tables[ti].hist_root = root;
                Ok(())
            }
        }
    }

    pub(crate) fn drop_tables(&mut self, names: Vec<String>, if_exists: bool) -> Result<Output> {
        let mut idx = Vec::new();
        for n in &names {
            match self.catalog.find(&self.norm_table(n)?) {
                Some(i) => idx.push(i),
                // MySQL と同じく Note 1051
                None if if_exists => crate::eval::push_warning(format!("Unknown table '{}.{n}'", self.db_name)),
                None => return exec_err(format!("テーブル {n} がありません")),
            }
        }
        if self.session.fk_checks {
            for &i in &idx {
                let name = self.catalog.tables[i].name.clone();
                for (cti, fk) in self.referencing(&name) {
                    if !idx.contains(&cti) {
                        return exec_err(format!(
                            "テーブル {name} は {} の外部キー {} から参照されているので削除できません",
                            self.catalog.tables[cti].name, fk.name
                        ));
                    }
                }
            }
        }
        idx.sort_unstable();
        idx.dedup();
        let mut dropped = Vec::new();
        for &i in idx.iter().rev() {
            let t = self.catalog.tables.remove(i);
            self.free_table_storage(&t)?;
            self.drop_table_triggers(&t.name);
            dropped.push(t.name);
        }
        self.catalog.save(&mut self.pager)?;
        if dropped.is_empty() {
            return Ok(Output::Message("削除するテーブルはありませんでした".into()));
        }
        dropped.reverse();
        Ok(Output::Message(format!("テーブル {} を削除しました（履歴も消えます）", dropped.join("、"))))
    }

    pub(crate) fn truncate(&mut self, name: &str) -> Result<Output> {
        let ti = self.table_index(name)?;
        let tname = self.catalog.tables[ti].name.clone();
        if self.session.fk_checks
            && let Some((cti, fk)) = self.referencing(&tname).into_iter().find(|(c, _)| *c != ti)
        {
            return exec_err(format!(
                "テーブル {tname} は {} の外部キー {} から参照されているので空にできません",
                self.catalog.tables[cti].name, fk.name
            ));
        }
        let t = self.catalog.tables[ti].clone();
        self.free_table_storage(&t)?;
        let t = &mut self.catalog.tables[ti];
        t.first_page = 0;
        t.space.clear();
        t.hist_first = 0;
        t.hist_last = 0;
        t.hist_space.clear();
        t.last_page = 0;
        t.auto_inc = 0;
        for ix in &mut t.indexes {
            ix.root = 0;
        }
        for f in &mut t.fulltext {
            f.root = 0;
        }
        t.hist_root = 0;
        self.fill_new_indexes(ti)?;
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!("テーブル {tname} を空にしました（履歴も消えます）")))
    }

    pub(crate) fn create_view(
        &mut self,
        name: &str,
        columns: Option<Vec<String>>,
        query: crate::ast::Select,
        sql: String,
        or_replace: bool,
        check_option: bool,
    ) -> Result<Output> {
        let name = self.norm_table(name)?;
        if self.catalog.find(&name).is_some() {
            return exec_err(format!("{name} という名前のテーブルがあります"));
        }
        let existing = self.catalog.find_view(&name);
        if existing.is_some() && !or_replace {
            return exec_err(format!("ビュー {name} は既にあります（CREATE OR REPLACE VIEW で置き換えられます）"));
        }
        // 一度実行して、誤りが無いかと列の名前を確かめる
        let notes = self.notes.take();
        let r = self.query(query);
        self.notes = notes;
        let (h, _) = r?;
        let names = match &columns {
            Some(c) if c.len() != h.len() => {
                return exec_err(format!("ビュー {name} の列名の数（{}）が SELECT の列の数（{}）と合いません", c.len(), h.len()))
            }
            Some(c) => c.clone(),
            None => h,
        };
        for (i, n) in names.iter().enumerate() {
            if names[..i].iter().any(|x| x.eq_ignore_ascii_case(n)) {
                return exec_err(format!("ビュー {name} の列 {n} が 2 回あります（別名を付けてください）"));
            }
        }
        let v = crate::catalog::ViewMeta { name: name.clone(), columns, sql, check_option };
        match existing {
            Some(i) => self.catalog.views[i] = v,
            None => self.catalog.views.push(v),
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!("ビュー {name} を作りました")))
    }

    pub(crate) fn drop_views(&mut self, names: Vec<String>, if_exists: bool) -> Result<Output> {
        let mut dropped = Vec::new();
        for n in &names {
            let n = self.norm_table(n)?;
            match self.catalog.find_view(&n) {
                Some(i) => dropped.push(self.catalog.views.remove(i).name),
                None if self.catalog.find(&n).is_some() => return exec_err(format!("{n} はビューではなくテーブルです")),
                None if if_exists => crate::eval::push_warning(format!("Unknown table '{}.{n}'", self.db_name)),
                None => return exec_err(format!("ビュー {n} がありません")),
            }
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!("ビュー {} を削除しました", dropped.join("、"))))
    }

    pub(crate) fn show_create_view(&self, name: &str) -> Result<Output> {
        let n = self.norm_table(name)?;
        let v = self
            .catalog
            .find_view(&n)
            .map(|i| &self.catalog.views[i])
            .ok_or_else(|| DbError::Exec(format!("ビュー {name} がありません")))?;
        let cols = match &v.columns {
            Some(c) => format!(" ({})", quote_list(c)),
            None => String::new(),
        };
        let opt = if v.check_option { " WITH CASCADED CHECK OPTION" } else { "" };
        let sql = format!("CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW {}{cols} AS {}{opt}", quote(&v.name), v.sql);
        Ok(Output::Rows {
            columns: ["View", "Create View", "character_set_client", "collation_connection"].iter().map(|s| s.to_string()).collect(),
            rows: vec![vec![Value::Text(v.name.clone()), Value::Text(sql), Value::Text("utf8mb4".into()), Value::Text("utf8mb4_0900_ai_ci".into())]],
        })
    }

    pub(crate) fn rename_tables(&mut self, pairs: Vec<(String, String)>) -> Result<Output> {
        for (a, b) in &pairs {
            if let Some(vi) = self.catalog.find_view(&self.norm_table(a)?) {
                let nb = self.norm_table(b)?;
                if self.catalog.find(&nb).is_some() || self.catalog.find_view(&nb).is_some() {
                    return exec_err(format!("{nb} は既にあります"));
                }
                self.catalog.views[vi].name = nb;
                continue;
            }
            let ti = self.table_index(a)?;
            let b = &self.norm_table(b)?;
            if self.catalog.find(b).is_some_and(|x| x != ti) {
                return exec_err(format!("テーブル {b} は既にあります"));
            }
            let old = std::mem::replace(&mut self.catalog.tables[ti].name, b.clone());
            self.rename_table_triggers(&old, b);
            self.session.txn.renames.push((old.clone(), b.clone()));
            for t in &mut self.catalog.tables {
                for fk in &mut t.fks {
                    if fk.ref_table.eq_ignore_ascii_case(&old) {
                        fk.ref_table = b.clone();
                    }
                }
            }
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!(
            "テーブルの名前を変えました（{}）",
            pairs.iter().map(|(a, b)| format!("{a} → {b}")).collect::<Vec<_>>().join("、")
        )))
    }

    pub(crate) fn create_index(&mut self, name: String, table: &str, columns: Vec<String>, unique: bool) -> Result<Output> {
        let ti = self.table_index(table)?;
        let mut t = self.catalog.tables[ti].clone();
        if t.index_pos(&name).is_some() {
            return exec_err(format!("インデックス {name} は既にあります"));
        }
        let kind = if unique {
            ConstraintKind::Unique { index: Some(name.clone()), columns }
        } else {
            ConstraintKind::Index { index: Some(name.clone()), columns }
        };
        self.apply_constraint(&mut t, TableConstraint { name: None, kind })?;
        self.catalog.tables[ti] = t;
        self.fill_new_indexes(ti)?;
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!("インデックス {name} を作りました")))
    }

    /// インデックスを外す（外部キーが使っていれば断る）。外した木の根を返す
    fn remove_index(&self, t: &mut TableMeta, name: &str) -> Result<u32> {
        if let Some(k) = t.fulltext.iter().position(|f| f.name.eq_ignore_ascii_case(name)) {
            return Ok(t.fulltext.remove(k).root);
        }
        let i = t.index_pos(name).ok_or_else(|| DbError::Exec(format!("インデックス {name} がありません")))?;
        let ix = t.indexes[i].clone();
        let covered_elsewhere = |cols: &[usize]| {
            t.indexes.iter().enumerate().any(|(j, o)| j != i && o.columns.len() >= cols.len() && o.columns[..cols.len()] == *cols)
        };
        let starts_with = |cols: &[usize]| ix.columns.len() >= cols.len() && ix.columns[..cols.len()] == *cols;
        for fk in &t.fks {
            if starts_with(&fk.columns) && !covered_elsewhere(&fk.columns) {
                return exec_err(format!("外部キー {} がインデックス {} を使っています", fk.name, ix.name));
            }
        }
        for (_, fk) in self.referencing(&t.name) {
            let pcols: Vec<usize> = fk.ref_columns.iter().filter_map(|c| t.col_index(c)).collect();
            if starts_with(&pcols) && !covered_elsewhere(&pcols) {
                return exec_err(format!("外部キー {} がインデックス {} を参照に使っています", fk.name, ix.name));
            }
        }
        if ix.name == PRIMARY {
            for &c in &ix.columns {
                t.columns[c].primary_key = false;
            }
        }
        t.indexes.remove(i);
        Ok(ix.root)
    }

    pub(crate) fn drop_index(&mut self, name: &str, table: Option<&str>) -> Result<Output> {
        let ti = match table {
            Some(tn) => self.table_index(tn)?,
            None => self
                .catalog
                .tables
                .iter()
                .position(|t| t.index_pos(name).is_some())
                .ok_or_else(|| DbError::Exec(format!("インデックス {name} がありません")))?,
        };
        let mut t = self.catalog.tables[ti].clone();
        let root = self.remove_index(&mut t, name)?;
        self.catalog.tables[ti] = t;
        self.validate_table(ti, false)?;
        btree::free_all(&mut self.pager, root)?;
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!("インデックス {name} を削除しました")))
    }

    pub(crate) fn alter_table(&mut self, table: &str, actions: Vec<AlterAction>) -> Result<Output> {
        let ti = self.table_index(table)?;
        let orig = self.catalog.tables[ti].clone();
        let mut t = orig.clone();
        // 新しい列ごとに、元の何番目の列か（None は新しく足した列）
        let mut src: Vec<Option<usize>> = (0..t.columns.len()).map(Some).collect();
        let mut rebuild = false;
        let mut freed = Vec::new();
        let mut added = Vec::new();
        let mut new_name = None;
        let mut renamed_cols: Vec<(String, String)> = Vec::new();
        let mut set_ai = None;
        for a in actions {
            match a {
                AlterAction::AddColumn(d, pos) => {
                    if t.col_index(&d.name).is_some() {
                        return exec_err(format!("列 {} は既にあります", d.name));
                    }
                    let c = column_from_def(&d)?;
                    added.extend(column_constraints(&d));
                    let at = position(&t, &pos)?;
                    t.columns.insert(at, c);
                    src.insert(at, None);
                    remap_columns(&mut t, |c| Some(if c >= at { c + 1 } else { c }));
                    rebuild = true;
                }
                AlterAction::DropColumn(name) => {
                    let i = t.col_index(&name).ok_or_else(|| DbError::Exec(format!("列 {name} がありません")))?;
                    if t.columns.len() == 1 {
                        return exec_err("最後の 1 列は削除できません（DROP TABLE を使ってください）");
                    }
                    for ch in &t.checks {
                        if parse_expr(&ch.expr)?.refers(Some(&t.columns[i].name)) {
                            return exec_err(format!("CHECK 制約 {} が列 {name} を使っています（先に DROP CHECK）", ch.name));
                        }
                    }
                    if let Some(fk) = t.fks.iter().find(|f| f.columns.contains(&i)) {
                        return exec_err(format!("外部キー {} が列 {name} を使っています（先に DROP FOREIGN KEY）", fk.name));
                    }
                    for (_, fk) in self.referencing(&t.name) {
                        if fk.ref_columns.iter().any(|c| c.eq_ignore_ascii_case(&name)) {
                            return exec_err(format!("外部キー {} が列 {name} を参照しています", fk.name));
                        }
                    }
                    t.columns.remove(i);
                    src.remove(i);
                    remap_columns(&mut t, |c| match c.cmp(&i) {
                        std::cmp::Ordering::Less => Some(c),
                        std::cmp::Ordering::Equal => None,
                        std::cmp::Ordering::Greater => Some(c - 1),
                    });
                    rebuild = true;
                }
                AlterAction::ChangeColumn(old, d, pos) => {
                    let i = t.col_index(&old).ok_or_else(|| DbError::Exec(format!("列 {old} がありません")))?;
                    let mut c = column_from_def(&d)?;
                    let was_pk = t.columns[i].primary_key;
                    c.primary_key = was_pk;
                    if was_pk {
                        c.not_null = true;
                    }
                    if !c.name.eq_ignore_ascii_case(&t.columns[i].name) {
                        if t.col_index(&c.name).is_some() {
                            return exec_err(format!("列 {} は既にあります", c.name));
                        }
                        let from = t.columns[i].name.clone();
                        for ch in &mut t.checks {
                            ch.expr = rename_in_expr(&ch.expr, &from, &c.name)?;
                        }
                        renamed_cols.push((from, c.name.clone()));
                    }
                    let mut cons = column_constraints(&d);
                    if was_pk {
                        cons.retain(|x| !matches!(x.kind, ConstraintKind::PrimaryKey(_)));
                    }
                    added.extend(cons);
                    t.columns[i] = c;
                    if !matches!(pos, ColumnPos::End) {
                        // 列の位置を動かす
                        let col = t.columns.remove(i);
                        let s = src.remove(i);
                        let at = position(&t, &pos)?;
                        t.columns.insert(at, col);
                        src.insert(at, s);
                        remap_columns(&mut t, |c| {
                            let c2 = if c == i {
                                return Some(at);
                            } else if c > i {
                                c - 1
                            } else {
                                c
                            };
                            Some(if c2 >= at { c2 + 1 } else { c2 })
                        });
                    }
                    rebuild = true;
                }
                AlterAction::RenameColumn(a, b) => {
                    let i = t.col_index(&a).ok_or_else(|| DbError::Exec(format!("列 {a} がありません")))?;
                    if t.col_index(&b).is_some_and(|j| j != i) {
                        return exec_err(format!("列 {b} は既にあります"));
                    }
                    let from = std::mem::replace(&mut t.columns[i].name, b.clone());
                    for ch in &mut t.checks {
                        ch.expr = rename_in_expr(&ch.expr, &from, &b)?;
                    }
                    renamed_cols.push((from, b));
                }
                AlterAction::SetDefault(col, e) => {
                    let i = t.col_index(&col).ok_or_else(|| DbError::Exec(format!("列 {col} がありません")))?;
                    let c = &t.columns[i];
                    let mut d = ColumnDef::new(c.name.clone(), c.ty, c.info.clone());
                    d.not_null = c.not_null;
                    d.default = e;
                    t.columns[i].default = column_from_def(&d)?.default;
                }
                AlterAction::RenameTable(n) => new_name = Some(n),
                AlterAction::AddConstraint(c) => added.push(c),
                AlterAction::DropIndex(name) => freed.push(self.remove_index(&mut t, &name)?),
                AlterAction::RenameIndex(from, to) => {
                    if from.eq_ignore_ascii_case(PRIMARY) || to.eq_ignore_ascii_case(PRIMARY) {
                        return exec_err("PRIMARY という名前のインデックスは名前を変えられません");
                    }
                    if !from.eq_ignore_ascii_case(&to)
                        && (t.indexes.iter().any(|ix| ix.name.eq_ignore_ascii_case(&to)) || t.fulltext.iter().any(|f| f.name.eq_ignore_ascii_case(&to)))
                    {
                        return exec_err(format!("インデックス {to} は既にあります"));
                    }
                    // FULLTEXT のインデックスも名前を変えられる
                    if let Some(f) = t.fulltext.iter_mut().find(|f| f.name.eq_ignore_ascii_case(&from)) {
                        f.name = to;
                    } else {
                        let ix = t
                            .indexes
                            .iter_mut()
                            .find(|ix| ix.name.eq_ignore_ascii_case(&from))
                            .ok_or_else(|| DbError::Exec(format!("インデックス {from} がありません")))?;
                        ix.name = to;
                    }
                }
                AlterAction::DropPrimaryKey => {
                    if t.primary().is_none() {
                        return exec_err("主キーがありません");
                    }
                    freed.push(self.remove_index(&mut t, PRIMARY)?);
                }
                AlterAction::DropForeignKey(name) => {
                    let before = t.fks.len();
                    t.fks.retain(|f| !f.name.eq_ignore_ascii_case(&name));
                    if t.fks.len() == before {
                        return exec_err(format!("外部キー {name} がありません"));
                    }
                }
                AlterAction::DropCheck(name) => {
                    let before = t.checks.len();
                    t.checks.retain(|c| !c.name.eq_ignore_ascii_case(&name));
                    if t.checks.len() == before {
                        return exec_err(format!("CHECK 制約 {name} がありません"));
                    }
                }
                AlterAction::DropConstraint(name) => {
                    let (nf, nc) = (t.fks.len(), t.checks.len());
                    t.fks.retain(|f| !f.name.eq_ignore_ascii_case(&name));
                    t.checks.retain(|c| !c.name.eq_ignore_ascii_case(&name));
                    if t.fks.len() == nf && t.checks.len() == nc {
                        match t.index_pos(&name) {
                            Some(i) if t.indexes[i].unique => freed.push(self.remove_index(&mut t, &name)?),
                            _ => return exec_err(format!("制約 {name} がありません")),
                        }
                    }
                }
                AlterAction::AutoIncrement(n) => set_ai = Some(n),
                AlterAction::Comment(s) => t.comment = s,
                AlterAction::History(on) => t.no_history = !on,
                AlterAction::HistoryRetention(r) => t.retention = r,
            }
        }
        let mut check_data = false;
        added.sort_by_key(constraint_order);
        for c in added {
            if matches!(c.kind, ConstraintKind::Check(_) | ConstraintKind::ForeignKey { .. } | ConstraintKind::PrimaryKey(_)) {
                check_data = true;
            }
            self.apply_constraint(&mut t, c)?;
        }
        let old_name = t.name.clone();
        if let Some(n) = new_name {
            if self.catalog.find(&n).is_some_and(|x| x != ti) {
                return exec_err(format!("テーブル {n} は既にあります"));
            }
            self.session.txn.renames.push((t.name.clone(), n.clone()));
            self.rename_table_triggers(&t.name, &n);
            t.name = n;
        }
        let tname = t.name.clone();
        self.catalog.tables[ti] = t;
        // ほかの表の外部キーの参照先も直す
        for tt in &mut self.catalog.tables {
            for fk in &mut tt.fks {
                if fk.ref_table.eq_ignore_ascii_case(&old_name) {
                    fk.ref_table = tname.clone();
                    for (a, b) in &renamed_cols {
                        for rc in &mut fk.ref_columns {
                            if rc.eq_ignore_ascii_case(a) {
                                *rc = b.clone();
                            }
                        }
                    }
                }
            }
        }
        // 主キーが変わったら、履歴のインデックスも作り直す
        let pk_of = |t: &TableMeta| t.primary().map(|p| t.col_names(&p.columns));
        if !rebuild && pk_of(&orig) != pk_of(&self.catalog.tables[ti]) && self.catalog.tables[ti].hist_root != 0 {
            // 差分の版は古い主キーでつながっているので、先に元の行に戻す
            {
                let mut tmp = self.catalog.tables[ti].clone();
                tmp.indexes = orig.indexes.clone();
                tmp.columns = orig.columns.clone();
                crate::executor::expand_deltas(&mut self.pager, &mut tmp)?;
                self.catalog.tables[ti].hist_root = tmp.hist_root;
                self.catalog.tables[ti].last_page = tmp.last_page;
                self.catalog.tables[ti].first_page = tmp.first_page;
            }
            let r = self.catalog.tables[ti].hist_root;
            btree::free_all(&mut self.pager, r)?;
            self.catalog.tables[ti].hist_root = 0;
        }
        if rebuild {
            self.rebuild_table(ti, &orig, &src)?;
        } else {
            for r in freed {
                btree::free_all(&mut self.pager, r)?;
            }
            self.fill_new_indexes(ti)?;
        }
        if let Some(n) = set_ai {
            let t = &self.catalog.tables[ti];
            let max = match t.auto_col() {
                Some(ai) => {
                    let t = t.clone();
                    let mut m = 0;
                    crate::executor::scan_select_each(&mut self.pager, &t, &Version::Current, None, &mut |_| Ok(true), &mut |r| {
                        if let Value::Int(i) = r.vals[ai] {
                            m = m.max(i);
                        }
                        Ok(())
                    })?;
                    m
                }
                None => 0,
            };
            self.catalog.tables[ti].auto_inc = (n - 1).max(max);
        }
        // 履歴を残さないことにした：今ある終わった版は、だれも読まなくなったら消す（確定のとき）
        if self.catalog.tables[ti].no_history && !orig.no_history {
            let t = &self.catalog.tables[ti];
            let name = t.name.clone();
            let t = t.clone();
            let mut old = Vec::new();
            crate::executor::scan_select_each(&mut self.pager, &t, &Version::All, None, &mut |_| Ok(true), &mut |r| {
                if r.until >= 0 && r.until != CURRENT {
                    old.push((r.rid, r.until));
                }
                Ok(())
            })?;
            for (rid, until) in old {
                self.txns.purge.push((name.clone(), rid, until));
            }
        }
        self.validate_table(ti, check_data || rebuild)?;
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!("テーブル {tname} を変更しました")))
    }

    /// OPTIMIZE・ANALYZE・CHECK TABLE、VACUUM
    pub(crate) fn maintain(&mut self, op: &str, tables: Vec<String>) -> Result<Output> {
        let names: Vec<String> = if tables.is_empty() { self.catalog.tables.iter().map(|t| t.name.clone()).collect() } else { tables };
        let mut rows = Vec::new();
        for n in names {
            let ti = self.table_index(&n)?;
            let name = format!("{}.{}", self.db_name, self.catalog.tables[ti].name);
            let msg = if op == "OPTIMIZE" {
                // 過去の版も含めて詰め直す（消した行の空きを戻す）
                let orig = self.catalog.tables[ti].clone();
                let src: Vec<Option<usize>> = (0..orig.columns.len()).map(Some).collect();
                self.rebuild_table(ti, &orig, &src)?;
                "OK"
            } else {
                "OK"
            };
            rows.push(vec![Value::Text(name), Value::Text(op.to_lowercase()), Value::Text("status".into()), Value::Text(msg.into())]);
        }
        if op == "OPTIMIZE" {
            // 空きページを番号の順に並べ、通知の置き場とカタログを前の方の空きへ移してから、ファイルの終わりの空きを切り詰める
            self.relocate_changes()?;
            self.pager.tidy_free_pages()?;
            self.catalog.save_fresh(&mut self.pager)?;
            self.pager.tidy_free_pages()?;
            self.catalog.save(&mut self.pager)?;
        }
        Ok(Output::Rows { columns: ["Table", "Op", "Msg_type", "Msg_text"].iter().map(|s| s.to_string()).collect(), rows })
    }

    /// 列の形が変わったので、過去の版も含めて行を作り直し、インデックスも作り直す
    fn rebuild_table(&mut self, ti: usize, orig: &TableMeta, src: &[Option<usize>]) -> Result<()> {
        // 全部の版（今の版・履歴）を、メモリに並べずに作業用のファイル（<データファイル>-rebuild）へ順に書き出す。
        // 古い置き場を空けてから、ファイルを頭から読み戻して入れ直す（大きな表でもメモリは増えない）
        let path = self.pager.side_path("-rebuild").ok_or_else(|| DbError::Exec("読み取り専用の接続では表を作り直せません".into()))?;
        let res = self.rebuild_via_file(ti, orig, src, &path);
        let _ = std::fs::remove_file(&path);
        res
    }

    fn rebuild_via_file(&mut self, ti: usize, orig: &TableMeta, src: &[Option<usize>], path: &std::path::Path) -> Result<()> {
        use std::io::{Read, Write};
        let mut count = 0u64;
        {
            let f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
            let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
            crate::executor::scan_select_each(&mut self.pager, orig, &Version::Raw, None, &mut |_| Ok(true), &mut |v| {
                let b = encode_version(v.since, v.until, &v.vals);
                w.write_all(&(b.len() as u32).to_le_bytes())?;
                w.write_all(&b)?;
                count += 1;
                Ok(())
            })?;
            w.flush()?;
        }
        let ncols_orig = orig.columns.len();
        let mut r = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(path)?);
        let mut next_version = move || -> Result<Option<crate::executor::VRow>> {
            if count == 0 {
                return Ok(None);
            }
            count -= 1;
            let mut l = [0u8; 4];
            r.read_exact(&mut l)?;
            let mut b = vec![0u8; u32::from_le_bytes(l) as usize];
            r.read_exact(&mut b)?;
            let since = i64::from_le_bytes(b[0..8].try_into().unwrap());
            let until = i64::from_le_bytes(b[8..16].try_into().unwrap());
            let mut vals = Vec::with_capacity(ncols_orig);
            crate::value::decode_row_into(&b[16..], ncols_orig, None, &mut vals)?;
            Ok(Some(crate::executor::VRow { rid: heap::RowId { page: 0, slot: 0 }, since, until, vals }))
        };
        self.free_table_storage(orig)?;
        self.catalog.tables[ti].hist_root = 0;
        // 空いたページの小さい番号から使う（ファイルの前の方に詰める）
        self.pager.tidy_free_pages()?;
        {
            let t = &mut self.catalog.tables[ti];
            t.first_page = 0;
            t.space.clear();
            t.hist_first = 0;
            t.hist_last = 0;
            t.hist_space.clear();
            t.last_page = 0;
        }
        for i in 0..self.catalog.tables[ti].indexes.len() {
            self.catalog.tables[ti].indexes[i].root = btree::create(&mut self.pager)?;
        }
        for k in 0..self.catalog.tables[ti].fulltext.len() {
            self.catalog.tables[ti].fulltext[k].root = btree::create(&mut self.pager)?;
            self.catalog.tables[ti].fulltext[k].docs = 0;
        }
        // 履歴を残さない表の終わった版：もうだれも見ていなければ運ばずに捨てる
        // （運ぶと、消す予定の一覧の場所と合わなくなって、ずっと残る）。見ている接続があれば運んで、新しい場所で消す予定に入れる
        let me = self.session.txn.snap_key;
        let oldest = self.txns.snapshots.iter().filter(|(k, _)| **k != me).map(|(_, s)| *s).min();
        let cols = self.catalog.tables[ti].columns.clone();
        let defaults: Vec<Value> = cols
            .iter()
            .zip(src)
            .map(|(c, s)| if s.is_none() { Ok(default_value(c)?.unwrap_or(Value::Null)) } else { Ok(Value::Null) })
            .collect::<Result<_>>()?;
        while let Some(v) = next_version()? {
            // 今の版（確定していないトランザクションが終わらせた版も、確定まではインデックスに入れる）
            let current = v.until == CURRENT || v.until < 0;
            let ended_no_hist = !current && self.catalog.tables[ti].no_history;
            if ended_no_hist && oldest.is_none_or(|s| v.until <= s) {
                continue;
            }
            let mut vals = Vec::with_capacity(cols.len());
            for (ni, (c, s)) in cols.iter().zip(src).enumerate() {
                let raw = match s {
                    Some(oi) => v.vals[*oi].clone(),
                    None if c.auto_increment && current => {
                        let t = &mut self.catalog.tables[ti];
                        t.auto_inc += 1;
                        Value::Int(t.auto_inc)
                    }
                    None => defaults[ni].clone(),
                };
                let mut x = match raw.fit(c.ty, &c.info) {
                    Ok(x) => x,
                    Err(m) if current => return exec_err(format!("列 {}：{m}", c.name)),
                    Err(_) => Value::Null,
                };
                if x.is_null() && c.not_null {
                    if s.is_none() {
                        x = implicit_zero(c)?;
                    } else if current {
                        return exec_err(format!("Invalid use of NULL value（列 {} に NULL の行があるので NOT NULL にできません）", c.name));
                    }
                }
                vals.push(x);
            }
            if let Err(e) = crate::executor::fill_generated(&self.catalog.tables[ti], &mut vals)
                && current
            {
                return Err(e);
            }
            // 終わった版は履歴の置き場へ（主キーがあり、履歴を残す表）
            let tm = &self.catalog.tables[ti];
            let to_hist = !current && v.since >= 0 && !tm.no_history && tm.primary().is_some();
            let bytes = encode_version(v.since, v.until, &vals);
            let rid = if to_hist {
                heap::insert_hist(&mut self.pager, &mut self.catalog.tables[ti], &bytes)?
            } else {
                heap::insert(&mut self.pager, &mut self.catalog.tables[ti], &bytes)?
            };
            if ended_no_hist {
                let name = self.catalog.tables[ti].name.clone();
                self.txns.purge.push((name, rid, v.until));
            }
            if current {
                for i in 0..self.catalog.tables[ti].indexes.len() {
                    index_add(&mut self.pager, &mut self.catalog.tables[ti], i, &vals, rid)?;
                }
                for k in 0..self.catalog.tables[ti].fulltext.len() {
                    crate::fulltext::add(&mut self.pager, &mut self.catalog.tables[ti], k, &vals, rid)?;
                }
            }
        }
        self.ensure_history_index(ti)
    }

    // ---------- 表の情報 ----------

    fn key_kind(t: &TableMeta, i: usize) -> &'static str {
        if t.columns[i].primary_key {
            "PRI"
        } else if t.indexes.iter().any(|x| x.unique && x.columns.first() == Some(&i)) {
            "UNI"
        } else if t.indexes.iter().any(|x| x.columns.first() == Some(&i)) {
            "MUL"
        } else {
            ""
        }
    }

    fn default_shown(c: &Column) -> Value {
        match &c.default {
            None => Value::Null,
            Some(d) => match parse_expr(d) {
                Ok(crate::ast::Expr::Literal(Value::Bool(b))) => Value::Text((b as i32).to_string()),
                Ok(crate::ast::Expr::Literal(v)) if !v.is_null() => Value::Text(v.to_string()),
                Ok(crate::ast::Expr::Literal(_)) => Value::Null,
                _ => Value::Text(d.trim_end_matches("()").to_string()),
            },
        }
    }

    pub(crate) fn extra(c: &Column) -> String {
        let mut v = Vec::new();
        if c.auto_increment {
            v.push("auto_increment".to_string());
        }
        // 既定値が式（CURRENT_TIMESTAMP・(式)）なら DEFAULT_GENERATED（MySQL 8 と同じ）
        if c.default.as_deref().is_some_and(|d| !matches!(parse_expr(d), Ok(crate::ast::Expr::Literal(_)))) {
            v.push("DEFAULT_GENERATED".to_string());
        }
        if let Some(u) = &c.on_update {
            v.push(format!("on update {}", u.trim_end_matches("()")));
        }
        if c.generated.is_some() {
            v.push(if c.stored { "STORED GENERATED" } else { "VIRTUAL GENERATED" }.to_string());
        }
        v.join(" ")
    }

    /// SHOW FULL COLUMNS：Collation・Privileges・Comment も（MySQL と同じ並び）
    pub(crate) fn show_columns_full(&self, name: &str, full: bool) -> Result<Output> {
        if !full {
            return self.show_columns(name);
        }
        let t = &self.catalog.tables[self.table_index(name)?];
        let rows = t
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                vec![
                    Value::Text(c.name.clone()),
                    Value::Text(c.info.display.to_lowercase()),
                    if c.ty == DataType::Text { Value::Text("utf8mb4_0900_ai_ci".into()) } else { Value::Null },
                    Value::Text(if c.not_null { "NO" } else { "YES" }.into()),
                    Value::Text(Self::key_kind(t, i).into()),
                    Self::default_shown(c),
                    Value::Text(Self::extra(c)),
                    Value::Text("select,insert,update,references".into()),
                    Value::Text(c.comment.clone()),
                ]
            })
            .collect();
        Ok(Output::Rows {
            columns: ["Field", "Type", "Collation", "Null", "Key", "Default", "Extra", "Privileges", "Comment"].iter().map(|s| s.to_string()).collect(),
            rows,
        })
    }

    pub(crate) fn show_columns(&self, name: &str) -> Result<Output> {
        let t = &self.catalog.tables[self.table_index(name)?];
        let rows = t
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| {
                vec![
                    Value::Text(c.name.clone()),
                    Value::Text(c.info.display.to_lowercase()),
                    Value::Text(if c.not_null { "NO" } else { "YES" }.into()),
                    Value::Text(Self::key_kind(t, i).into()),
                    Self::default_shown(c),
                    Value::Text(Self::extra(c)),
                ]
            })
            .collect();
        Ok(Output::Rows {
            columns: ["Field", "Type", "Null", "Key", "Default", "Extra"].iter().map(|s| s.to_string()).collect(),
            rows,
        })
    }

    /// ビューの列（SHOW COLUMNS）。型は、同じ名前の表の列があればその型、無ければ値から決める
    pub(crate) fn show_view_columns(&mut self, name: &str) -> Result<Output> {
        let q = crate::parser::parse(&format!("SELECT * FROM `{}` LIMIT 1", name.replace('`', "``")))?;
        let Some(crate::ast::Statement::Select(s)) = q.into_iter().next() else {
            return exec_err("ビューを読めません");
        };
        let (cols, rows) = self.query(*s)?;
        let out = cols
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let from_table = self
                    .catalog
                    .tables
                    .iter()
                    .flat_map(|t| t.columns.iter())
                    .find(|x| x.name.eq_ignore_ascii_case(c))
                    .map(|x| x.info.display.to_lowercase());
                let ty = from_table.unwrap_or_else(|| {
                    match rows.first().map(|r| &r[i]) {
                        Some(Value::Int(_)) | Some(Value::Bool(_)) => "bigint",
                        Some(Value::Decimal(_)) => "decimal(65,30)",
                        Some(Value::Real(_)) => "double",
                        Some(Value::Date(_)) => "date",
                        Some(Value::Blob(_)) => "longblob",
                        Some(Value::Json(_)) => "json",
                        _ => "longtext",
                    }
                    .to_string()
                });
                vec![
                    Value::Text(c.clone()),
                    Value::Text(ty),
                    Value::Text("YES".into()),
                    Value::Text(String::new()),
                    Value::Null,
                    Value::Text(String::new()),
                ]
            })
            .collect();
        Ok(Output::Rows {
            columns: ["Field", "Type", "Null", "Key", "Default", "Extra"].iter().map(|s| s.to_string()).collect(),
            rows: out,
        })
    }

    pub(crate) fn show_index(&self, name: &str) -> Result<Output> {
        let t = &self.catalog.tables[self.table_index(name)?];
        let mut rows = Vec::new();
        for ix in &t.indexes {
            for (k, &c) in ix.columns.iter().enumerate() {
                rows.push(vec![
                    Value::Text(t.name.clone()),
                    Value::Int(!ix.unique as i64),
                    Value::Text(ix.name.clone()),
                    Value::Int(k as i64 + 1),
                    Value::Text(t.columns[c].name.clone()),
                    Value::Text(if ix.desc_of(k) { "D" } else { "A" }.into()),
                    Value::Null,
                    if ix.prefix_of(k) > 0 { Value::Int(ix.prefix_of(k) as i64) } else { Value::Null },
                    Value::Null,
                    Value::Text(if t.columns[c].not_null { "" } else { "YES" }.into()),
                    Value::Text("BTREE".into()),
                    Value::Text(String::new()),
                    Value::Text(String::new()),
                    Value::Text("YES".into()),
                    Value::Null,
                ]);
            }
        }
        for f in &t.fulltext {
            for (k, &c) in f.columns.iter().enumerate() {
                rows.push(vec![
                    Value::Text(t.name.clone()),
                    Value::Int(1),
                    Value::Text(f.name.clone()),
                    Value::Int(k as i64 + 1),
                    Value::Text(t.columns[c].name.clone()),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Text(if t.columns[c].not_null { "" } else { "YES" }.into()),
                    Value::Text("FULLTEXT".into()),
                    Value::Text(String::new()),
                    Value::Text(String::new()),
                    Value::Text("YES".into()),
                    Value::Null,
                ]);
            }
        }
        let cols = [
            "Table", "Non_unique", "Key_name", "Seq_in_index", "Column_name", "Collation", "Cardinality", "Sub_part", "Packed",
            "Null", "Index_type", "Comment", "Index_comment", "Visible", "Expression",
        ];
        Ok(Output::Rows { columns: cols.iter().map(|s| s.to_string()).collect(), rows })
    }

    pub(crate) fn show_create_table(&self, name: &str) -> Result<Output> {
        let t = &self.catalog.tables[self.table_index(name)?];
        let mut lines = Vec::new();
        for c in &t.columns {
            let mut l = format!("  {} {}", quote(&c.name), mysql_type_name(&c.info.display));
            if c.not_null {
                l.push_str(" NOT NULL");
            } else if c.info.display.to_ascii_uppercase().starts_with("TIMESTAMP") {
                // NULL を許す TIMESTAMP は NULL と書く（MySQL と同じ）
                l.push_str(" NULL");
            }
            match (&c.default, &c.generated) {
                (_, Some(g)) => l.push_str(&format!(" GENERATED ALWAYS AS ({g}) {}", if c.stored { "STORED" } else { "VIRTUAL" })),
                (Some(d), _) => l.push_str(&format!(" DEFAULT {}", show_default(d, c))),
                (None, _) if !c.not_null && !c.auto_increment => l.push_str(" DEFAULT NULL"),
                (None, _) => {}
            }
            if c.auto_increment {
                l.push_str(" AUTO_INCREMENT");
            }
            if let Some(u) = &c.on_update {
                l.push_str(&format!(" ON UPDATE {}", u.trim_end_matches("()")));
            }
            if !c.comment.is_empty() {
                l.push_str(&format!(" COMMENT '{}'", c.comment.replace('\'', "''")));
            }
            lines.push(l);
        }
        for ix in &t.indexes {
            // 列ごとに `name`(10)・DESC を付ける（MySQL と同じ形）
            let cols = ix
                .columns
                .iter()
                .enumerate()
                .map(|(k, &c)| {
                    let mut s = quote(&t.columns[c].name);
                    if ix.prefix_of(k) > 0 {
                        s.push_str(&format!("({})", ix.prefix_of(k)));
                    }
                    if ix.desc_of(k) {
                        s.push_str(" DESC");
                    }
                    s
                })
                .collect::<Vec<_>>()
                .join(",");
            lines.push(if ix.name == PRIMARY {
                format!("  PRIMARY KEY ({cols})")
            } else if ix.unique {
                format!("  UNIQUE KEY {} ({cols})", quote(&ix.name))
            } else {
                format!("  KEY {} ({cols})", quote(&ix.name))
            });
        }
        for f in &t.fulltext {
            lines.push(format!("  FULLTEXT KEY {} ({})", quote(&f.name), quote_list(&t.col_names(&f.columns))));
        }
        for fk in &t.fks {
            let mut l = format!(
                "  CONSTRAINT {} FOREIGN KEY ({}) REFERENCES {} ({})",
                quote(&fk.name),
                quote_list(&t.col_names(&fk.columns)),
                quote(&fk.ref_table),
                quote_list(&fk.ref_columns)
            );
            if fk.on_delete != FkAction::NoAction {
                l.push_str(&format!(" ON DELETE {}", fk.on_delete.sql()));
            }
            if fk.on_update != FkAction::NoAction {
                l.push_str(&format!(" ON UPDATE {}", fk.on_update.sql()));
            }
            lines.push(l);
        }
        // CHECK は名前の順に、列名を `` で囲んで（MySQL と同じ形）
        let mut checks: Vec<_> = t.checks.iter().collect();
        checks.sort_by(|a, b| a.name.cmp(&b.name));
        for ch in checks {
            lines.push(format!("  CONSTRAINT {} CHECK (({}))", quote(&ch.name), quote_columns(&ch.expr)));
        }
        // ENGINE・照合順序は MySQL に戻せるように InnoDB として出す
        // AUTO_INCREMENT= は ENGINE の次（MySQL と同じ並び）
        let ai = if t.auto_inc > 0 { format!(" AUTO_INCREMENT={}", t.auto_inc + 1) } else { String::new() };
        let mut sql = format!(
            "CREATE TABLE {} (\n{}\n) ENGINE=InnoDB{ai} DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci",
            quote(&t.name),
            lines.join(",\n")
        );
        if !t.comment.is_empty() {
            sql.push_str(&format!(" COMMENT='{}'", t.comment.replace('\'', "''")));
        }
        // KuraSQL だけが読む印（MySQL は読み飛ばす）
        if t.no_history {
            sql.push_str(" /*!999999 HISTORY=OFF */");
        }
        if let Some(r) = t.retention {
            sql.push_str(&format!(" /*!999999 HISTORY_RETENTION={r} */"));
        }
        Ok(Output::Rows {
            columns: vec!["Table".into(), "Create Table".into()],
            rows: vec![vec![Value::Text(t.name.clone()), Value::Text(sql)]],
        })
    }
}

impl Database {
    /// CREATE [OR REPLACE] SEQUENCE
    pub(crate) fn create_sequence(&mut self, name: &str, opts: crate::sequence::SeqOptions, or_replace: bool, if_not_exists: bool) -> Result<Output> {
        let n = self.norm_table(name)?;
        if self.catalog.find(&n).is_some() || self.catalog.find_view(&n).is_some() {
            return exec_err(format!("Table '{n}' already exists（{n} という表・ビューがあります）"));
        }
        let q = crate::sequence::build(&self.db_name, &n, &opts, None)?;
        match self.catalog.find_sequence(&n) {
            Some(_) if if_not_exists => return Ok(Output::Affected(0)),
            Some(i) if or_replace => {
                self.catalog.sequences.remove(i);
            }
            Some(_) => return exec_err(format!("Table '{n}' already exists（シーケンス {n} は既にあります）")),
            None => {}
        }
        self.catalog.sequences.push(q);
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(0))
    }

    /// ALTER SEQUENCE（RESTART なら番号を最初から。それ以外は今の番号から続ける）
    pub(crate) fn alter_sequence(&mut self, name: &str, opts: crate::sequence::SeqOptions, if_exists: bool) -> Result<Output> {
        let n = self.norm_table(name)?;
        let Some(i) = self.catalog.find_sequence(&n) else {
            if if_exists {
                return Ok(Output::Affected(0));
            }
            return exec_err(format!("Unknown SEQUENCE: '{n}'（シーケンス {n} がありません）"));
        };
        let base = self.catalog.sequences[i].clone();
        let q = crate::sequence::build(&self.db_name, &base.name, &opts, Some(&base))?;
        self.seqs.lock().unwrap_or_else(|e| e.into_inner()).altered(&q);
        self.catalog.sequences[i] = q;
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(0))
    }

    pub(crate) fn drop_sequences(&mut self, names: Vec<String>, if_exists: bool) -> Result<Output> {
        for name in &names {
            let n = self.norm_table(name)?;
            match self.catalog.find_sequence(&n) {
                Some(i) => {
                    self.catalog.sequences.remove(i);
                }
                None if if_exists => {}
                None => return exec_err(format!("Unknown SEQUENCE: '{n}'（シーケンス {n} がありません）")),
            }
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(0))
    }

    pub(crate) fn show_create_sequence(&self, name: &str) -> Result<Output> {
        let n = self.norm_table(name)?;
        let q = self
            .catalog
            .find_sequence(&n)
            .map(|i| &self.catalog.sequences[i])
            .ok_or_else(|| DbError::Exec(format!("Unknown SEQUENCE: '{n}'（シーケンス {n} がありません）")))?;
        Ok(Output::Rows {
            columns: vec!["Table".into(), "Create Table".into()],
            rows: vec![vec![Value::Text(q.name.clone()), Value::Text(crate::sequence::create_sql(q))]],
        })
    }
}

/// SHOW CREATE TABLE の既定値：数も '0' のように引用符で囲む（MySQL と同じ。DECIMAL は列の桁にそろえる）
fn show_default(d: &str, c: &Column) -> String {
    let d = d.trim_end_matches("()");
    let up = d.to_ascii_uppercase();
    if up == "TRUE" || up == "FALSE" {
        return format!("'{}'", (up == "TRUE") as i32);
    }
    match crate::value::parse_number(d) {
        Some(n) if !d.starts_with('\'') => {
            let shown = match n.coerce(c.ty) {
                Some(Value::Decimal(x)) => x.rescale(c.info.scale).map(|x| x.to_string()).unwrap_or_else(|| d.to_string()),
                _ => d.to_string(),
            };
            format!("'{shown}'")
        }
        _ => d.to_string(),
    }
}
