//! ビューへの INSERT・UPDATE・DELETE。
//! 1 つの表から列を選ぶだけのビュー（集計・DISTINCT・UNION・JOIN なし）なら、
//! 元の表への文に書き換えて実行する（MySQL の「更新可能なビュー」と同じ考え方）。
use crate::ast::{Expr, Insert, SelectItem, Source, Statement, VersionSpec};
use crate::error::{exec_err, DbError, Result};
use crate::Database;

/// ビューの中身（書き換えに使う）
struct ViewDef {
    view: String,
    /// 元の表（さらにビューのこともある）
    table: String,
    /// ビューの列名 → 元の表での式
    cols: Vec<(String, Expr)>,
    /// ビューの WHERE（元の表の列名で）
    where_: Option<Expr>,
    check: bool,
}

impl ViewDef {
    fn col(&self, name: &str) -> Result<&Expr> {
        self.cols
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, e)| e)
            .ok_or_else(|| DbError::Exec(format!("列 {name} はビュー {} にありません", self.view)))
    }

    /// 代入・挿入できる列なら元の表の列名
    fn target(&self, name: &str) -> Result<String> {
        match self.col(name)? {
            Expr::Column { name: n, .. } => Ok(n.clone()),
            _ => exec_err(format!("ビュー {} の列 {name} は式なので、値を入れられません", self.view)),
        }
    }

    /// 式の中のビューの列を、元の表の式に置き換える
    fn map(&self, e: &mut Expr) -> Result<()> {
        if let Expr::Column { table, name } = e {
            if table.as_deref().is_none_or(|t| t.eq_ignore_ascii_case(&self.view)) {
                *e = self.col(name)?.clone();
            }
            return Ok(());
        }
        for c in e.children_mut() {
            self.map(c)?;
        }
        Ok(())
    }

    fn and_where(&self, w: Option<Expr>) -> Result<Option<Expr>> {
        let w = match w {
            Some(mut w) => {
                self.map(&mut w)?;
                Some(w)
            }
            None => None,
        };
        Ok(match (w, self.where_.clone()) {
            (Some(a), Some(b)) => Some(Expr::binary(crate::ast::BinaryOp::And, a, b)),
            (a, b) => a.or(b),
        })
    }
}

/// 元の表の列を、別名を外した素の列にする
fn strip_alias(e: &mut Expr, alias: &str) {
    if let Expr::Column { table, .. } = e {
        if table.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(alias)) {
            *table = None;
        }
        return;
    }
    for c in e.children_mut() {
        strip_alias(c, alias);
    }
}

impl Database {
    /// name がビューなら、その中身。書き換えられない形ならエラー
    fn view_def(&mut self, name: &str) -> Result<Option<ViewDef>> {
        let n = self.norm_table(name)?;
        if self.catalog.find(&n).is_some() {
            return Ok(None);
        }
        let Some(vi) = self.catalog.find_view(&n) else { return Ok(None) };
        let v = self.catalog.views[vi].clone();
        let q = match crate::parser::parse(&v.sql)?.pop() {
            Some(Statement::Select(q)) => *q,
            _ => return exec_err(format!("ビュー {n} の定義を読めません")),
        };
        let not = |why: &str| exec_err(format!("ビュー {} は{why}ので、INSERT・UPDATE・DELETE に使えません", v.name));
        if !q.compound.is_empty() {
            return not("UNION などを使っている");
        }
        if q.distinct {
            return not("DISTINCT を使っている");
        }
        if !q.group_by.is_empty() || q.having.is_some() || q.items.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if expr.has_aggregate())) {
            return not("集計している");
        }
        if !q.windows.is_empty() || q.items.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if expr.has_window())) {
            return not("窓関数を使っている");
        }
        if !q.with.is_empty() || q.limit.is_some() || q.offset > 0 {
            return not("WITH・LIMIT を使っている");
        }
        if q.items.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if expr.has_subquery())) {
            return not("列にサブクエリがある");
        }
        let [f] = q.from.as_slice() else {
            return not(if q.from.is_empty() { "表を使っていない" } else { "複数の表をつないでいる" });
        };
        let Source::Table { name: base, version: VersionSpec::Current } = &f.source else {
            return not("FROM にサブクエリや履歴の指定がある");
        };
        let alias = f.alias.clone().unwrap_or_else(|| base.clone());
        // 元の表（ビュー）の列名
        let base_cols: Vec<String> = match self.catalog.find(&self.norm_table(base)?) {
            Some(ti) => self.catalog.tables[ti].columns.iter().map(|c| c.name.clone()).collect(),
            None => match self.view_def(base)? {
                Some(inner) => inner.cols.into_iter().map(|(n, _)| n).collect(),
                None => return exec_err(format!("テーブル {base} がありません")),
            },
        };
        let mut cols: Vec<(String, Expr)> = Vec::new();
        for item in &q.items {
            match item {
                SelectItem::Wildcard | SelectItem::TableWildcard(_) => {
                    for c in &base_cols {
                        cols.push((c.clone(), Expr::Column { table: None, name: c.clone() }));
                    }
                }
                SelectItem::Expr { expr, alias: a } => {
                    let mut e = expr.clone();
                    strip_alias(&mut e, &alias);
                    let name = match (a, &e) {
                        (Some(a), _) => a.clone(),
                        (None, Expr::Column { name, .. }) => name.clone(),
                        _ => expr.to_string(),
                    };
                    cols.push((name, e));
                }
            }
        }
        if let Some(names) = &v.columns {
            if names.len() != cols.len() {
                return exec_err(format!("ビュー {} の列名の数が合いません", v.name));
            }
            for (c, n) in cols.iter_mut().zip(names) {
                c.0 = n.clone();
            }
        }
        let mut where_ = q.where_.clone();
        if let Some(w) = &mut where_ {
            if w.has_subquery() {
                return not("WHERE にサブクエリがある");
            }
            strip_alias(w, &alias);
        }
        Ok(Some(ViewDef { view: v.name.clone(), table: base.clone(), cols, where_, check: v.check_option }))
    }

    /// ビューへの INSERT・UPDATE・DELETE を元の表への文に書き換える（ビューの入れ子もたどる）。
    /// WITH CHECK OPTION のビューなら、書いた行が満たすべき条件も返す
    pub(crate) fn rewrite_view_dml(&mut self, mut stmt: Statement) -> Result<(Statement, Vec<Expr>)> {
        let mut checks: Vec<Expr> = Vec::new();
        // CASCADED：CHECK OPTION のビューより内側のビューの条件も確かめる
        let mut cascade = false;
        for _ in 0..16 {
            let name = match &stmt {
                Statement::Insert(i) => i.table.clone(),
                Statement::Update { table, .. } | Statement::Delete { table, .. } => table.clone(),
                _ => return Ok((stmt, checks)),
            };
            let Some(v) = self.view_def(&name)? else { return Ok((stmt, checks)) };
            // 外側のビューの条件も、元の表の列名に直す
            for c in &mut checks {
                v.map(c)?;
            }
            cascade |= v.check;
            if cascade
                && let Some(w) = &v.where_
            {
                checks.push(w.clone());
            }
            stmt = match stmt {
                Statement::Insert(ins) => {
                    let Insert { columns, source, replace, ignore, on_dup, .. } = *ins;
                    let columns = match columns {
                        Some(cs) => cs.iter().map(|c| v.target(c)).collect::<Result<Vec<_>>>()?,
                        None => v.cols.iter().map(|(n, _)| v.target(n)).collect::<Result<Vec<_>>>()?,
                    };
                    let on_dup = match on_dup {
                        Some((alias, assigns)) => {
                            let mut out = Vec::new();
                            for (c, mut e) in assigns {
                                v.map(&mut e)?;
                                out.push((v.target(&c)?, e));
                            }
                            Some((alias, out))
                        }
                        None => None,
                    };
                    Statement::Insert(Box::new(Insert { table: v.table.clone(), columns: Some(columns), source, replace, ignore, on_dup }))
                }
                Statement::Update { assignments, where_, mut order_by, limit, ignore, .. } => {
                    let mut out = Vec::new();
                    for (c, mut e) in assignments {
                        v.map(&mut e)?;
                        out.push((v.target(&c)?, e));
                    }
                    for (e, _) in &mut order_by {
                        v.map(e)?;
                    }
                    Statement::Update { table: v.table.clone(), assignments: out, where_: v.and_where(where_)?, order_by, limit, ignore }
                }
                Statement::Delete { where_, mut order_by, limit, ignore, .. } => {
                    for (e, _) in &mut order_by {
                        v.map(e)?;
                    }
                    Statement::Delete { table: v.table.clone(), where_: v.and_where(where_)?, order_by, limit, ignore }
                }
                s => s,
            };
        }
        exec_err("ビューの入れ子が深すぎます（循環していませんか）")
    }
}
