//! 結果の列が、どの表のどの列から来たか（MySQL の通信で、列の型・長さ・NOT NULL・主キーの印を表の定義どおりに返す）。
//!
//! SELECT の列が表の列そのもの（`a`・`t.a`・`*`・`t.*`）なら表の定義を返す。式などは None（値から型を決める）。
use crate::ast::{Expr, Select, SelectItem, Source, Statement};
use crate::catalog::TableMeta;
use crate::value::{DataType, TypeInfo};
use crate::Database;
use std::cell::RefCell;

/// 結果の列の元
#[derive(Debug, Clone)]
pub struct ColumnOrigin {
    pub table: String,
    pub column: String,
    pub ty: DataType,
    pub info: TypeInfo,
    pub not_null: bool,
    pub primary_key: bool,
    pub auto_increment: bool,
    /// 1 列だけの一意のインデックスがある
    pub unique_key: bool,
    /// 一意でないインデックスの先頭の列
    pub multiple_key: bool,
    /// どれかのインデックスに入っている
    pub part_key: bool,
    /// SUM(...) の結果：値が整数なら DECIMAL として返す（MySQL は整数の SUM を DECIMAL で返す。中では整数のまま計算する）
    pub sum: bool,
}

thread_local! {
    static ORIGINS: RefCell<Vec<Option<ColumnOrigin>>> = const { RefCell::new(Vec::new()) };
}

/// 直前にこのスレッドで実行した SELECT の列の元（列の数と合わなければ使わないこと）
pub fn take_result_origins() -> Vec<Option<ColumnOrigin>> {
    ORIGINS.with(|o| std::mem::take(&mut *o.borrow_mut()))
}

pub(crate) fn set(v: Vec<Option<ColumnOrigin>>) {
    ORIGINS.with(|o| *o.borrow_mut() = v);
}

fn origin(t: &TableMeta, i: usize) -> ColumnOrigin {
    let c = &t.columns[i];
    let ix = || t.indexes.iter().filter(|x| x.name != crate::catalog::PRIMARY);
    ColumnOrigin {
        table: t.name.clone(),
        column: c.name.clone(),
        ty: c.ty,
        info: c.info.clone(),
        not_null: c.not_null,
        primary_key: c.primary_key,
        auto_increment: c.auto_increment,
        unique_key: ix().any(|x| x.unique && x.columns == [i]),
        multiple_key: ix().any(|x| !x.unique && x.columns.first() == Some(&i)),
        part_key: c.primary_key || ix().any(|x| x.columns.contains(&i)),
        sum: false,
    }
}

/// SUM(...)（副問い合わせ・IFNULL・COALESCE で包んだものも）か
fn is_sum(e: &Expr) -> bool {
    match e {
        Expr::Function { name, .. } if name == "SUM" => true,
        Expr::Function { name, args, .. } if matches!(name.as_str(), "IFNULL" | "COALESCE") => args.first().is_some_and(is_sum),
        Expr::Subquery(q) => q.compound.is_empty() && matches!(q.items.as_slice(), [SelectItem::Expr { expr, .. }] if is_sum(expr)),
        _ => false,
    }
}

impl Database {
    /// 文の結果の列の元（分からなければ空）
    pub(crate) fn statement_origins(&self, st: &Statement) -> Vec<Option<ColumnOrigin>> {
        match st {
            Statement::Select(s) => self.select_origins(s),
            _ => Vec::new(),
        }
    }

    fn select_origins(&self, s: &Select) -> Vec<Option<ColumnOrigin>> {
        // FROM の表（別名, 定義）。サブクエリ・ビュー・WITH の表などは None
        let mut from: Vec<(String, Option<&TableMeta>)> = Vec::new();
        let mut plain_join = true;
        for f in &s.from {
            plain_join &= f.using.is_empty() && !f.natural;
            let (name, meta) = match &f.source {
                Source::Table { name, .. } => {
                    let n = self.norm_table(name).unwrap_or_else(|_| name.clone());
                    let cte = s.with.iter().any(|c| c.name.eq_ignore_ascii_case(&n)) || self.catalog.find_view(&n).is_some();
                    let meta = if cte { None } else { self.catalog.find(&n).map(|i| &self.catalog.tables[i]) };
                    (n, meta)
                }
                _ => (String::new(), None),
            };
            from.push((f.alias.clone().unwrap_or(name), meta));
        }
        // 集計・DISTINCT の結果は作り直した表なので、キーの印は付かない（MySQL と同じ）
        let grouped = s.distinct || !s.group_by.is_empty() || s.items.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if expr.has_aggregate()));
        let mut out = self.item_origins(s, &from, plain_join);
        if grouped {
            for o in out.iter_mut().flatten() {
                o.primary_key = false;
                o.auto_increment = false;
                o.unique_key = false;
                o.multiple_key = false;
                o.part_key = false;
            }
        }
        out
    }

    fn item_origins(&self, s: &Select, from: &[(String, Option<&TableMeta>)], plain_join: bool) -> Vec<Option<ColumnOrigin>> {
        let mut out = Vec::new();
        for it in &s.items {
            match it {
                SelectItem::Wildcard => {
                    if !plain_join {
                        return Vec::new();
                    }
                    for (_, m) in from {
                        let Some(t) = m else { return Vec::new() };
                        out.extend((0..t.columns.len()).map(|i| Some(origin(t, i))));
                    }
                }
                SelectItem::TableWildcard(a) => {
                    let Some((_, Some(t))) = from.iter().find(|(x, _)| x.eq_ignore_ascii_case(a)) else { return Vec::new() };
                    out.extend((0..t.columns.len()).map(|i| Some(origin(t, i))));
                }
                SelectItem::Expr { expr: Expr::Column { table, name }, .. } => {
                    let hits: Vec<(&TableMeta, usize)> = from
                        .iter()
                        .filter(|(a, _)| table.as_deref().is_none_or(|t| t.eq_ignore_ascii_case(a)))
                        .filter_map(|(_, m)| {
                            let t = (*m)?;
                            t.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)).map(|i| (t, i))
                        })
                        .collect();
                    // どの表にも無い列があり得るのは、FROM に定義の分からない表があるとき
                    let unknown = from.iter().any(|(a, m)| m.is_none() && table.as_deref().is_none_or(|t| t.eq_ignore_ascii_case(a)));
                    out.push(match (hits.as_slice(), unknown) {
                        ([(t, i)], false) => Some(origin(t, *i)),
                        _ => None,
                    });
                }
                SelectItem::Expr { expr, .. } if is_sum(expr) => out.push(Some(ColumnOrigin {
                    table: String::new(),
                    column: String::new(),
                    ty: DataType::Decimal,
                    info: TypeInfo::default(),
                    not_null: false,
                    primary_key: false,
                    auto_increment: false,
                    unique_key: false,
                    multiple_key: false,
                    part_key: false,
                    sum: true,
                })),
                SelectItem::Expr { .. } => out.push(None),
            }
        }
        out
    }
}
