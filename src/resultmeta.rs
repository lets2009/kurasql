//! 結果の列が、どの表のどの列から来たか（MySQL の通信で、列の型・長さ・NOT NULL・主キーの印を表の定義どおりに返す）。
//!
//! SELECT の列が表の列そのもの（`a`・`t.a`・`*`・`t.*`）なら表の定義を返す。式などは None（値から型を決める）。
use crate::ast::{BinaryOp, Expr, Select, SelectItem, Source, Statement};
use crate::value::Value;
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
                // 整数の定数（長さは符号の分＋桁数）と COUNT（長さ 21）：NULL にならない BIGINT（MySQL と同じ。
                // 0 行でも型が決まり、mysql コマンドの表示の幅もそろう）
                SelectItem::Expr { expr: e @ (Expr::Literal(Value::Int(_)) | Expr::Function { .. }), .. } if int_len(e).is_some() => out.push(Some(ColumnOrigin {
                    table: String::new(),
                    column: String::new(),
                    ty: DataType::Int,
                    info: TypeInfo { int_bits: 64, len: int_len(e), display: "BIGINT".into(), ..Default::default() },
                    not_null: true,
                    primary_key: false,
                    auto_increment: false,
                    unique_key: false,
                    multiple_key: false,
                    part_key: false,
                    sum: false,
                })),
                // 日時の式：型と秒の小数の桁数（MAX(列)・NOW(3)・CAST(... AS DATETIME(2))・列 + INTERVAL など）
                SelectItem::Expr { expr, .. } if temporal_of(expr, from).is_some() => {
                    let (ty, fsp) = temporal_of(expr, from).unwrap();
                    let name = if ty == DataType::Time { "TIME" } else { "DATETIME" };
                    out.push(Some(ColumnOrigin {
                        table: String::new(),
                        column: String::new(),
                        ty,
                        info: TypeInfo { fsp, display: if fsp > 0 { format!("{name}({fsp})") } else { name.into() }, ..Default::default() },
                        not_null: false,
                        primary_key: false,
                        auto_increment: false,
                        unique_key: false,
                        multiple_key: false,
                        part_key: false,
                        sum: false,
                    }));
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

/// NULL にならない整数の定数・COUNT の長さ（MySQL と同じ）
fn int_len(e: &Expr) -> Option<u32> {
    match e {
        Expr::Literal(Value::Int(n)) => Some(n.unsigned_abs().to_string().len() as u32 + 1),
        Expr::Function { name, .. } if name == "COUNT" => Some(21),
        _ => None,
    }
}

/// 式が日時（DATETIME・TIMESTAMP・TIME）なら、型と秒の小数の桁数（MySQL の型の決め方に合わせる）。分からなければ None
fn temporal_of(e: &Expr, from: &[(String, Option<&TableMeta>)]) -> Option<(DataType, u8)> {
    // 引数の数（定数）を桁数として読む
    let lit_fsp = |args: &[Expr]| -> Option<u8> {
        match args.first() {
            None => Some(0),
            Some(Expr::Literal(Value::Int(n))) if (0..=6).contains(n) => Some(*n as u8),
            _ => None,
        }
    };
    // どれも同じ日時の型なら、桁数のいちばん大きいもの（NULL は数えない）
    let combine = |xs: &[&Expr]| -> Option<(DataType, u8)> {
        let mut out: Option<(DataType, u8)> = None;
        for x in xs {
            if matches!(x, Expr::Literal(Value::Null)) {
                continue;
            }
            let (t, f) = temporal_of(x, from)?;
            out = match out {
                None => Some((t, f)),
                Some((t0, f0)) if t0 == t => Some((t, f0.max(f))),
                _ => return None,
            };
        }
        out
    };
    match e {
        Expr::Column { table, name } | Expr::ColumnAt { table, name, .. } => {
            let mut hits = from
                .iter()
                .filter(|(a, _)| table.as_deref().is_none_or(|t| t.eq_ignore_ascii_case(a)))
                .filter_map(|(_, m)| (*m)?.columns.iter().find(|c| c.name.eq_ignore_ascii_case(name)));
            let c = hits.next()?;
            if hits.next().is_some() {
                return None;
            }
            matches!(c.ty, DataType::DateTime | DataType::Time).then_some((c.ty, c.info.fsp))
        }
        Expr::Function { name, args, .. } => match name.as_str() {
            "NOW" | "CURRENT_TIMESTAMP" | "LOCALTIME" | "LOCALTIMESTAMP" | "SYSDATE" | "UTC_TIMESTAMP" => Some((DataType::DateTime, lit_fsp(args)?)),
            "CURTIME" | "CURRENT_TIME" | "UTC_TIME" => Some((DataType::Time, lit_fsp(args)?)),
            "CAST" | "CONVERT" if args.len() == 2 => {
                let ty = args[1].to_string().trim_matches('\'').to_ascii_uppercase();
                let digits = |s: &str| s.trim_start_matches('(').trim_end_matches(')').trim().parse::<u8>().ok().filter(|n| *n <= 6);
                if let Some(rest) = ty.strip_prefix("DATETIME") {
                    Some((DataType::DateTime, if rest.is_empty() { 0 } else { digits(rest)? }))
                } else if let Some(rest) = ty.strip_prefix("TIME").filter(|r| !r.starts_with("STAMP")) {
                    Some((DataType::Time, if rest.is_empty() { 0 } else { digits(rest)? }))
                } else {
                    None
                }
            }
            "MAX" | "MIN" | "ANY_VALUE" | "IFNULL" | "COALESCE" => combine(&args.iter().collect::<Vec<_>>()),
            "NULLIF" => args.first().and_then(|a| temporal_of(a, from)),
            // TIME(日時)・TIMESTAMP(日時) は元の秒の小数の桁を引き継ぐ（MySQL と同じ）
            "TIME" if args.len() == 1 => args.first().and_then(|a| temporal_of(a, from)).map(|(_, f)| (DataType::Time, f)),
            "TIMESTAMP" if args.len() == 1 => args.first().and_then(|a| temporal_of(a, from)).map(|(_, f)| (DataType::DateTime, f)),
            "ADDTIME" | "SUBTIME" => args.first().and_then(|a| temporal_of(a, from)),
            "IF" if args.len() == 3 => combine(&[&args[1], &args[2]]),
            "DATE_ADD" | "DATE_SUB" | "ADDDATE" | "SUBDATE" => args.first().and_then(|a| temporal_of(a, from)).filter(|(t, _)| *t == DataType::DateTime),
            _ => None,
        },
        // 日時 ± INTERVAL は元の日時の型（秒の小数の桁数もそのまま）
        Expr::Binary { op: BinaryOp::Add | BinaryOp::Sub, left, right } if crate::eval::as_interval(right).is_some() => {
            temporal_of(left, from).filter(|(t, _)| *t == DataType::DateTime)
        }
        Expr::Case { whens, else_, .. } => {
            let mut xs: Vec<&Expr> = whens.iter().map(|(_, r)| r).collect();
            if let Some(e) = else_ {
                xs.push(e);
            }
            combine(&xs)
        }
        _ => None,
    }
}
