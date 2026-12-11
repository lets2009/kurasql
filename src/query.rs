//! SELECT の実行：結合・絞り込み・集計・並べ替え・UNION・WITH・サブクエリ。
//!
//! 流れ：
//!   1. FROM の各表（またはサブクエリ・WITH）を用意する
//!   2. 外側の列を参照しないサブクエリは先に 1 回だけ実行して値に置き換える
//!   3. WHERE のうち 1 つの表だけに関わる条件は、結合の前に絞り込む（インデックスも使う）
//!   4. 左から順に結合する（等号の条件があればハッシュ結合）
//!   5. 残りの WHERE → GROUP BY → HAVING → ORDER BY → 列を作る → DISTINCT → LIMIT
use crate::ast::*;
use crate::error::{exec_err, DbError, Result};
use crate::eval::{eval, first_column, is_true, scalar, Ctx, Scope, ScopeCol, Sub, SubRunner};
use crate::executor::{ext_values, plan, plan_hinted, describe_plan, scan_versions, Plan, Version, ROWID, SINCE, UNTIL};
use crate::value::{sort_cmp, DataType, Value};
use crate::Database;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// WITH で作った一時的な表
pub(crate) struct CteData {
    pub name: String,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

pub(crate) type Rows = Vec<Vec<Value>>;

/// 外側の列を参照するサブクエリを、外側の値を埋め込んで実行する
pub(crate) struct Runner<'d> {
    db: &'d mut Database,
    cache: HashMap<(usize, Vec<u8>), Rows>,
    /// サブクエリごとの「まとめて 1 回で済ませる」準備（None = できない）
    decor: HashMap<usize, Option<Decor>>,
}

/// 外側との条件が「内側の式 = 外側の式」だけのサブクエリは、
/// 条件を外して 1 回だけ実行し、内側の式の値で引ける表にしておく（準結合）
struct Decor {
    outer_keys: Vec<Expr>,
    map: HashMap<Vec<u8>, Rows>,
    /// 当たる行が無いときの結果（集計なら COUNT = 0 などの 1 行）
    empty: Rows,
}

impl SubRunner for Runner<'_> {
    fn run(&mut self, q: &Select, scope: &Scope, row: &[Value]) -> Result<Rows> {
        let id = q as *const Select as usize;
        if !self.decor.contains_key(&id) {
            let d = self.db.decorrelate(q, scope).map_err(wrap_sub)?;
            self.decor.insert(id, d);
        }
        if let Some(Some(d)) = self.decor.get(&id) {
            let vals = d
                .outer_keys
                .iter()
                .map(|e| eval(e, &Ctx::row(scope, row, None)))
                .collect::<Result<Vec<_>>>()?;
            return Ok(match join_key(&vals).and_then(|k| d.map.get(&k)) {
                Some(r) => r.clone(),
                None => d.empty.clone(),
            });
        }
        let mut q2 = q.clone();
        let mut used = Vec::new();
        self.db.bind_outer(&mut q2, scope, row, &mut Vec::new(), &mut used)?;
        let key = (q as *const Select as usize, cache_key(&used));
        if let Some(r) = self.cache.get(&key) {
            return Ok(r.clone());
        }
        // 行ごとの実行で EXPLAIN のメモが増えないようにする
        let notes = self.db.notes.take();
        let res = self.db.query(q2);
        self.db.notes = notes;
        let (_, rows) = res.map_err(wrap_sub)?;
        self.cache.insert(key, rows.clone());
        Ok(rows)
    }
}

/// 相関サブクエリの結果を使い回すときのキー。文字はそのままも含める
/// （== や kurasql_exact_compare では「りんご」と「リンゴ」で結果が違うため）
fn cache_key(vals: &[Value]) -> Vec<u8> {
    let mut k = key_of(vals);
    for v in vals {
        if let Value::Text(t) = v {
            k.extend_from_slice(t.as_bytes());
            k.push(0);
        }
    }
    k
}

fn wrap_sub(e: DbError) -> DbError {
    match e {
        DbError::Exec(m) if !m.starts_with("サブクエリ") => DbError::Exec(format!("サブクエリ：{m}")),
        e => e,
    }
}

pub(crate) fn key_of(vals: &[Value]) -> Vec<u8> {
    let mut k = Vec::with_capacity(32);
    for v in vals {
        crate::eval::value_key_into(v, &mut k);
    }
    k
}

/// 結合用のキーを buf に作る（NULL があれば false = 一致しない）。列そのものは値をコピーしない
fn join_key_into(keys: &[Expr], scope: &Scope, row: &[Value], buf: &mut Vec<u8>) -> Result<bool> {
    buf.clear();
    for e in keys {
        match e {
            Expr::ColumnAt { idx, .. } => {
                let v = &row[*idx];
                if v.is_null() {
                    return Ok(false);
                }
                crate::eval::value_key_into(v, buf);
            }
            e => {
                let v = eval(e, &Ctx::row(scope, row, None))?;
                if v.is_null() {
                    return Ok(false);
                }
                crate::eval::value_key_into(&v, buf);
            }
        }
    }
    Ok(true)
}

/// 結合用のキー（NULL があれば一致しない）
fn join_key(vals: &[Value]) -> Option<Vec<u8>> {
    if vals.iter().any(|v| v.is_null()) {
        None
    } else {
        Some(key_of(vals))
    }
}

fn split_and(e: Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            split_and(*left, out);
            split_and(*right, out);
        }
        e => out.push(e),
    }
}

fn and_all(v: Vec<Expr>) -> Option<Expr> {
    v.into_iter().reduce(|a, b| Expr::binary(BinaryOp::And, a, b))
}

/// 式が MATCH ... AGAINST（中では __MATCH）を含むか
fn has_match(e: &Expr) -> bool {
    matches!(e, Expr::Function { name, .. } if name == "__MATCH" || name == "MATCH") || e.children().into_iter().any(has_match)
}

fn col_refs(e: &Expr, scope: &Scope, out: &mut Vec<usize>) -> Result<()> {
    if let Expr::Column { table, name } = e {
        out.push(scope.find(table.as_deref(), name)?);
    }
    for c in e.children() {
        col_refs(c, scope, out)?;
    }
    Ok(())
}

/// 見出し：列そのものなら列名だけ（e.name → name）
fn header_of(e: &Expr) -> String {
    match e {
        Expr::Column { name, .. } => name.clone(),
        e => e.to_string(),
    }
}

/// 式の列がすべてその範囲にあるか（列が 1 つも無ければ false）
fn refs_only(e: &Expr, scope: &Scope) -> bool {
    let mut any = false;
    fn walk(e: &Expr, scope: &Scope, any: &mut bool) -> bool {
        if let Expr::Column { table, name } = e {
            *any = true;
            return scope.has(table.as_deref(), name);
        }
        e.children().into_iter().all(|c| walk(c, scope, any))
    }
    walk(e, scope, &mut any) && any
}

fn mentions_history(e: &Expr) -> bool {
    e.refers(Some(SINCE)) || e.refers(Some(UNTIL))
}

fn dedupe(rows: Rows) -> Rows {
    let mut seen = HashSet::new();
    rows.into_iter().filter(|r| seen.insert(key_of(r))).collect()
}

/// UNION・INTERSECT・EXCEPT（ALL なら重複も数える）
fn set_op(op: SetOp, all: bool, a: Rows, b: Rows) -> Rows {
    match op {
        SetOp::Union => {
            let mut v = a;
            v.extend(b);
            if all { v } else { dedupe(v) }
        }
        SetOp::Intersect | SetOp::Except => {
            let mut counts: crate::fxhash::FxHashMap<Vec<u8>, usize> = Default::default();
            for r in &b {
                *counts.entry(key_of(r)).or_default() += 1;
            }
            let mut out = Vec::new();
            for r in a {
                let k = key_of(&r);
                let c = counts.get_mut(&k);
                let in_b = c.as_ref().is_some_and(|c| **c > 0);
                if all
                    && in_b
                    && let Some(c) = c
                {
                    *c -= 1;
                }
                if (op == SetOp::Intersect) == in_b {
                    out.push(r);
                }
            }
            if all { out } else { dedupe(out) }
        }
    }
}

fn apply_limit<T>(v: Vec<T>, offset: u64, limit: Option<u64>) -> Vec<T> {
    let it = v.into_iter().skip(offset as usize);
    match limit {
        Some(n) => it.take(n as usize).collect(),
        None => it.collect(),
    }
}

/// 並べ替える。keep があれば、先頭の keep 件だけを正しく並べて返す（ORDER BY ... LIMIT）。
/// 同じ値どうしは元の順（安定な並べ替えと同じ結果）
fn sort_by_keys<T>(items: Vec<T>, keys: Vec<Vec<Value>>, desc: &[bool], keep: Option<u64>) -> Vec<T> {
    // 文字は比べる形を先に 1 回だけ作る（比べるたびに作らない）
    let folded: Vec<Vec<Option<String>>> = keys
        .iter()
        .map(|k| k.iter().map(|v| if let Value::Text(s) = v { Some(crate::value::fold(s)) } else { None }).collect())
        .collect();
    let cmp = |a: usize, b: usize| -> Ordering {
        for (i, d) in desc.iter().enumerate() {
            let o = match (&folded[a][i], &folded[b][i]) {
                (Some(x), Some(y)) => x.cmp(y),
                _ => sort_cmp(&keys[a][i], &keys[b][i]),
            };
            let o = if *d { o.reverse() } else { o };
            if o != Ordering::Equal {
                return o;
            }
        }
        a.cmp(&b)
    };
    let n = items.len();
    let mut idx: Vec<usize> = (0..n).collect();
    match keep {
        Some(k) if (k as usize) < n / 2 => {
            let k = k as usize;
            if k == 0 {
                return Vec::new();
            }
            idx.select_nth_unstable_by(k - 1, |&a, &b| cmp(a, b));
            idx.truncate(k);
            idx.sort_unstable_by(|&a, &b| cmp(a, b));
        }
        _ => idx.sort_unstable_by(|&a, &b| cmp(a, b)),
    }
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    idx.into_iter().map(|i| slots[i].take().unwrap()).collect()
}

/// ORDER BY が、あるインデックスの左の列そのままで、向きもそろっているなら（インデックス, 大きい順か）。
/// 文字の列は並べ方（照合順序）がインデックスと違うことがあるので使わない
fn order_index(t: &crate::catalog::TableMeta, order: &[(Expr, bool)]) -> Option<(usize, bool)> {
    let desc = order.first()?.1;
    let mut cols = Vec::new();
    for (e, d) in order {
        if *d != desc {
            return None;
        }
        let Expr::Column { name, .. } = e else { return None };
        let c = t.col_index(name)?;
        if matches!(t.columns[c].ty, DataType::Text | DataType::Json | DataType::Blob | DataType::Real) {
            return None;
        }
        cols.push(c);
    }
    t.indexes.iter().position(|ix| ix.columns.len() >= cols.len() && ix.columns[..cols.len()] == cols[..]).map(|ix| (ix, desc))
}

/// ORDER BY 3・GROUP BY 3 の番号が列の数を超えていればエラー（MySQL と同じ 1054）
fn check_positions(s: &Select, n: usize) -> Result<()> {
    for (e, clause) in s.order_by.iter().map(|(e, _)| (e, "order clause")).chain(s.group_by.iter().map(|g| (g, "group statement"))) {
        if let Expr::Literal(Value::Int(k)) = e
            && (*k < 1 || *k as usize > n)
        {
            return exec_err(format!("Unknown column '{k}' in '{clause}'（列は {n} 個です）"));
        }
    }
    Ok(())
}

/// SELECT DISTINCT では、ORDER BY の列は選んだ列の中に無ければならない（MySQL と同じ 3065）
fn check_distinct_order(s: &Select, order: &[Expr], outs: &[(String, Expr)]) -> Result<()> {
    if !s.distinct {
        return Ok(());
    }
    let shown: Vec<String> = outs.iter().map(|(_, e)| e.to_string()).collect();
    fn cols(e: &Expr, out: &mut Vec<String>) {
        match e {
            Expr::Column { .. } | Expr::ColumnAt { .. } => out.push(e.to_string()),
            Expr::Function { name, .. } if AGGREGATES.contains(&name.as_str()) => {}
            Expr::Subquery(_) | Expr::Exists(_) => {}
            _ => e.children().into_iter().for_each(|c| cols(c, out)),
        }
    }
    let plain: Vec<String> = outs
        .iter()
        .filter_map(|(_, e)| match e {
            Expr::Column { name, .. } | Expr::ColumnAt { name, .. } => Some(name.to_lowercase()),
            _ => None,
        })
        .collect();
    for (k, e) in order.iter().enumerate() {
        if shown.contains(&e.to_string()) {
            continue;
        }
        let mut cs = Vec::new();
        cols(e, &mut cs);
        for c in cs {
            let bare = c.rsplit('.').next().unwrap_or(&c).trim_matches('`').to_lowercase();
            if !shown.contains(&c) && !plain.contains(&bare) {
                return exec_err(format!(
                    "Expression #{} of ORDER BY clause is not in SELECT list, references column '{c}' which is not in SELECT list; this is incompatible with DISTINCT",
                    k + 1
                ));
            }
        }
    }
    Ok(())
}

/// ORDER BY 2・ORDER BY 別名・GROUP BY 別名 を元の式に直す
fn resolve_ref(e: &Expr, outs: &[(String, Expr)], scope: &Scope) -> Expr {
    match e {
        Expr::Literal(Value::Int(n)) if *n >= 1 && (*n as usize) <= outs.len() => outs[*n as usize - 1].1.clone(),
        Expr::Column { table: None, name } if !scope.has(None, name) => outs
            .iter()
            .find(|(h, _)| h.eq_ignore_ascii_case(name))
            .map(|(_, e)| e.clone())
            .unwrap_or_else(|| e.clone()),
        _ => e.clone(),
    }
}

/// GROUP BY ... WITH ROLLUP：グループの列の順に並べ、前の列が変わるところに小計、最後に総計の行を足す。
/// 小計の行では、まとめた列は NULL、GROUPING(列) は 1（集計は元の値で計算する）
#[allow(clippy::too_many_arguments)]
fn rollup_rows(
    s: &Select,
    scope: &Scope,
    sub: Sub,
    groups: Vec<Rows>,
    gexprs: &[Expr],
    outs: &[(String, Expr)],
    having: Option<&Expr>,
    order: &[Expr],
    desc: &[bool],
) -> Result<Rows> {
    let n = gexprs.len();
    let gb: Vec<Expr> = gexprs.iter().map(|g| crate::eval::bind(g, scope)).collect();
    // グループの値（並べる用）と比べる形
    let mut keys = Vec::with_capacity(groups.len());
    let mut cmp = Vec::with_capacity(groups.len());
    for g in &groups {
        let vals = gb.iter().map(|e| eval(e, &Ctx::row(scope, &g[0], sub))).collect::<Result<Vec<_>>>()?;
        cmp.push(
            vals.iter()
                .map(|v| {
                    let mut k = Vec::new();
                    crate::eval::value_key_into(v, &mut k);
                    k
                })
                .collect::<Vec<_>>(),
        );
        keys.push(vals);
    }
    let sorted = sort_by_keys(groups.into_iter().zip(cmp).collect(), keys, &vec![false; n], None);
    // (行, 残す列の数)。小計は前の列が変わったところで出す
    let mut entries: Vec<(Rows, usize)> = Vec::new();
    let mut acc: Vec<Rows> = vec![Vec::new(); n];
    let mut prev: Option<Vec<Vec<u8>>> = None;
    for (g, k) in sorted {
        if let Some(p) = &prev {
            let d = (0..n).find(|&i| p[i] != k[i]).unwrap_or(n);
            for l in (d + 1..n).rev() {
                entries.push((std::mem::take(&mut acc[l]), l));
            }
        }
        for a in acc.iter_mut() {
            a.extend(g.iter().cloned());
        }
        entries.push((g, n));
        prev = Some(k);
    }
    if prev.is_some() {
        for l in (0..n).rev() {
            entries.push((std::mem::take(&mut acc[l]), l));
        }
    }
    // 残す列の数ごとの式（まとめた列は NULL、GROUPING は定数に）
    let lv = |e: &Expr, l: usize| crate::eval::bind(&rollup_expr(e, gexprs, l), scope);
    let outs_l: Vec<Vec<Expr>> = (0..=n).map(|l| outs.iter().map(|(_, e)| lv(e, l)).collect()).collect();
    let having_l: Vec<Option<Expr>> = (0..=n).map(|l| having.map(|h| lv(h, l))).collect();
    let order_l: Vec<Vec<Expr>> = (0..=n).map(|l| order.iter().map(|e| lv(e, l)).collect()).collect();
    let mut kept = Vec::new();
    for (g, l) in entries {
        if let Some(h) = &having_l[l]
            && !is_true(&eval(h, &Ctx::group(scope, &g, sub))?)
        {
            continue;
        }
        kept.push((g, l));
    }
    if !order.is_empty() {
        let keys = kept
            .iter()
            .map(|(g, l)| order_l[*l].iter().map(|e| eval(e, &Ctx::group(scope, g, sub))).collect::<Result<Vec<_>>>())
            .collect::<Result<Vec<_>>>()?;
        let keep = if s.distinct { None } else { s.limit.map(|l| l.saturating_add(s.offset)) };
        kept = sort_by_keys(kept, keys, desc, keep);
    }
    kept.iter()
        .map(|(g, l)| outs_l[*l].iter().map(|e| eval(e, &Ctx::group(scope, g, sub))).collect::<Result<Vec<_>>>())
        .collect()
}

/// 小計の行の式：まとめた（level 番目から後の）グループの列を NULL に、GROUPING(...) を定数にする。集計関数の中は変えない
fn rollup_expr(e: &Expr, gexprs: &[Expr], level: usize) -> Expr {
    let same = |a: &Expr, b: &Expr| match (a, b) {
        (Expr::Column { name: x, .. }, Expr::Column { name: y, .. }) => x.eq_ignore_ascii_case(y),
        _ => a.to_string() == b.to_string(),
    };
    let rolled = |x: &Expr| gexprs.iter().skip(level).any(|g| same(x, g));
    if let Expr::Function { name, args, .. } = e {
        if name == "GROUPING" {
            // GROUPING(a, b) は (a のしるし << 1) | b のしるし（MySQL と同じ）
            let m = args.iter().fold(0i64, |m, a| (m << 1) | rolled(a) as i64);
            return Expr::Literal(Value::Int(m));
        }
        if AGGREGATES.contains(&name.as_str()) {
            return e.clone();
        }
    }
    if rolled(e) {
        return Expr::Literal(Value::Null);
    }
    let mut c = e.clone();
    for ch in c.children_mut() {
        *ch = rollup_expr(ch, gexprs, level);
    }
    c
}

/// ORDER BY 2・ORDER BY 別名 が指す列の番号
fn out_ref(e: &Expr, outs: &[(String, Expr)], scope: &Scope) -> Option<usize> {
    match e {
        Expr::Literal(Value::Int(n)) if *n >= 1 && (*n as usize) <= outs.len() => Some(*n as usize - 1),
        Expr::Column { table: None, name } if !scope.has(None, name) => outs.iter().position(|(h, _)| h.eq_ignore_ascii_case(name)),
        _ => None,
    }
}

/// 呼ぶたびに値が変わる関数を含むか
fn volatile(e: &Expr) -> bool {
    matches!(e, Expr::Function { name, .. } if matches!(name.as_str(), "NEXTVAL" | "SETVAL" | "RAND" | "UUID" | "UUID_SHORT"))
        || e.children().into_iter().any(volatile)
}

/// HAVING の中の別名を元の式に直す
fn subst_alias(e: &mut Expr, outs: &[(String, Expr)], scope: &Scope) {
    if let Expr::Column { table: None, name } = e
        && !scope.has(None, name)
        && let Some((_, x)) = outs.iter().find(|(h, _)| h.eq_ignore_ascii_case(name))
    {
        *e = x.clone();
        return;
    }
    for c in e.children_mut() {
        subst_alias(c, outs, scope);
    }
}

thread_local! {
    /// いまの SELECT の表ごとの、値が 1 行を決めるキー（主キー・NOT NULL の一意キー）：(別名, キーの列名の並び)
    static GROUP_KEYS: std::cell::RefCell<Vec<(String, Vec<Vec<String>>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// GROUP_KEYS を SELECT の間だけ置く（入れ子の SELECT が終わったら戻す）
struct GroupKeysGuard(Vec<(String, Vec<Vec<String>>)>);
impl Drop for GroupKeysGuard {
    fn drop(&mut self) {
        let prev = std::mem::take(&mut self.0);
        GROUP_KEYS.with(|g| *g.borrow_mut() = prev);
    }
}

/// GROUP BY にある表のキーが全部入っていれば、その表の列はどれも 1 つに決まる（MySQL の関数従属と同じ）。
/// その表の列を GROUP BY に入っている扱いにする
fn extend_by_keys(gidx: &mut Vec<usize>, scope: &Scope) {
    GROUP_KEYS.with(|g| {
        for (alias, keys) in g.borrow().iter() {
            let covered = keys.iter().any(|k| {
                k.iter().all(|c| scope.find(Some(alias), c).is_ok_and(|i| gidx.contains(&i)))
            });
            if covered {
                for (i, c) in scope.cols.iter().enumerate() {
                    if c.table.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(alias)) && !gidx.contains(&i) {
                        gidx.push(i);
                    }
                }
            }
        }
    });
}

/// GROUP BY のとき、集計関数の外の列が GROUP BY に入っているか確かめる
fn check_grouped(e: &Expr, scope: &Scope, gidx: &[usize], gstr: &[String]) -> Result<()> {
    if gstr.contains(&e.to_string()) {
        return Ok(());
    }
    match e {
        Expr::Function { name, .. } if AGGREGATES.contains(&name.as_str()) || name == "ANY_VALUE" => Ok(()),
        Expr::Column { table, name } => {
            let i = scope.find(table.as_deref(), name)?;
            if gidx.contains(&i) {
                Ok(())
            } else {
                exec_err(format!(
                    "列 {e} は GROUP BY に入れるか、集計関数（COUNT・SUM など）の中で使ってください"
                ))
            }
        }
        _ => {
            for c in e.children() {
                check_grouped(c, scope, gidx, gstr)?;
            }
            Ok(())
        }
    }
}

struct Src {
    alias: String,
    scope: Scope,
    data: SrcData,
    join: JoinKind,
    on: Option<Expr>,
    /// 索引の指定（USE・IGNORE・FORCE INDEX）
    hint: crate::ast::IndexHint,
}

enum SrcData {
    Table { ti: usize, ver: Version },
    Rows(Rows),
    /// 左の行ごとに作る（LATERAL・JSON_TABLE）
    Lateral(Source),
}

/// 各表で使う列（false の列は読み飛ばす）。None はその表の列を全部読む。
/// 列の参照をすべて確かめられないとき（* ・相関サブクエリ・窓関数・USING・LATERAL・別名の参照など）は全部読む
fn needed_columns(s: &Select, srcs: &[Src], full: &Scope, all: bool) -> Vec<Option<Vec<bool>>> {
    let n = srcs.len();
    if all || !s.windows.is_empty() || srcs.iter().any(|x| matches!(x.data, SrcData::Lateral(_))) {
        return vec![None; n];
    }
    let mut whole = vec![false; n];
    for it in &s.items {
        match it {
            SelectItem::Wildcard => return vec![None; n],
            SelectItem::TableWildcard(t) => match srcs.iter().position(|x| x.alias.eq_ignore_ascii_case(t)) {
                Some(j) => whole[j] = true,
                None => return vec![None; n],
            },
            SelectItem::Expr { .. } => {}
        }
    }
    let mut refs = Vec::new();
    for e in s.exprs().into_iter().chain(srcs.iter().filter_map(|x| x.on.as_ref())) {
        if e.has_subquery() || e.has_window() || col_refs(e, full, &mut refs).is_err() {
            return vec![None; n];
        }
    }
    let mut out = Vec::with_capacity(n);
    let mut off = 0;
    for (j, src) in srcs.iter().enumerate() {
        let len = src.scope.cols.len();
        out.push((!whole[j]).then(|| (0..len).map(|k| refs.contains(&(off + k))).collect()));
        off += len;
    }
    out
}

/// 2 つの表を結合する
/// 2 つの表を結合する（結果を並べて返す）
#[allow(clippy::too_many_arguments)]
fn join(lscope: &Scope, left: Rows, rscope: &Scope, right: Rows, kind: JoinKind, on: Option<Expr>, note: &mut String) -> Result<Rows> {
    let mut out = Vec::new();
    join_into(lscope, left, rscope, right, kind, on, note, &mut |r| {
        out.push(r);
        Ok(())
    })?;
    Ok(out)
}

/// 2 つの表を結合し、結果の行を 1 行ずつ sink に渡す（並べて溜めない）
#[allow(clippy::too_many_arguments)]
fn join_into(
    lscope: &Scope,
    left: Rows,
    rscope: &Scope,
    right: Rows,
    kind: JoinKind,
    on: Option<Expr>,
    note: &mut String,
    sink: &mut dyn FnMut(Vec<Value>) -> Result<()>,
) -> Result<()> {
    let combined = lscope.concat(rscope);
    let (ln, rn) = (lscope.cols.len(), rscope.cols.len());
    let mut conj = Vec::new();
    if let Some(on) = on {
        split_and(on, &mut conj);
    }
    // 左だけ = 右だけ の形の条件を探す
    let (mut lkeys, mut rkeys, mut rest) = (Vec::new(), Vec::new(), Vec::new());
    for c in conj {
        if let Expr::Binary { op: op @ (BinaryOp::Eq | BinaryOp::ExactEq), left: a, right: b } = &c
            && !c.has_subquery()
        {
            // == と、kurasql_exact_compare の = は、ハッシュで候補を絞り、完全に一致かは残りの条件で確かめる
            let exact = *op == BinaryOp::ExactEq || crate::eval::exact_mode();
            let (mut ai, mut bi) = (Vec::new(), Vec::new());
            col_refs(a, &combined, &mut ai)?;
            col_refs(b, &combined, &mut bi)?;
            let only_left = |v: &[usize]| !v.is_empty() && v.iter().all(|&i| i < ln);
            let only_right = |v: &[usize]| !v.is_empty() && v.iter().all(|&i| i >= ln);
            if only_left(&ai) && only_right(&bi) {
                lkeys.push((**a).clone());
                rkeys.push((**b).clone());
                if exact {
                    rest.push(c.clone());
                }
                continue;
            }
            if only_right(&ai) && only_left(&bi) {
                lkeys.push((**b).clone());
                rkeys.push((**a).clone());
                if exact {
                    rest.push(c.clone());
                }
                continue;
            }
        }
        rest.push(c);
    }
    // 列の位置を先に決めておく
    let lkeys: Vec<Expr> = lkeys.iter().map(|e| crate::eval::bind(e, lscope)).collect();
    let rkeys: Vec<Expr> = rkeys.iter().map(|e| crate::eval::bind(e, rscope)).collect();
    let rest: Vec<Expr> = rest.iter().map(|e| crate::eval::bind(e, &combined)).collect();
    let check_rest = |row: &[Value]| -> Result<bool> {
        for c in &rest {
            if !is_true(&eval(c, &Ctx::row(&combined, row, None))?) {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let concat = |l: &[Value], r: &[Value]| -> Vec<Value> {
        let mut v = Vec::with_capacity(ln + rn);
        v.extend_from_slice(l);
        v.extend_from_slice(r);
        v
    };
    let mut rmatched = vec![false; right.len()];
    let outer_left = matches!(kind, JoinKind::Left | JoinKind::Full);
    if !lkeys.is_empty() {
        *note = format!("ハッシュ結合（{}）", lkeys.iter().zip(&rkeys).map(|(a, b)| format!("{a} = {b}")).collect::<Vec<_>>().join(" AND "));
        let mut map: crate::fxhash::FxHashMap<Vec<u8>, Vec<usize>> = Default::default();
        let mut buf = Vec::with_capacity(32);
        for (i, r) in right.iter().enumerate() {
            if join_key_into(&rkeys, rscope, r, &mut buf)? {
                match map.get_mut(buf.as_slice()) {
                    Some(v) => v.push(i),
                    None => {
                        map.insert(buf.clone(), vec![i]);
                    }
                }
            }
        }
        for l in &left {
            crate::executor::check_interrupt()?;
            let mut matched = false;
            if join_key_into(&lkeys, lscope, l, &mut buf)?
                && let Some(is) = map.get(buf.as_slice())
            {
                for &i in is {
                    let row = concat(l, &right[i]);
                    if check_rest(&row)? {
                        matched = true;
                        rmatched[i] = true;
                        sink(row)?;
                    }
                }
            }
            if !matched && outer_left {
                sink(concat(l, &vec![Value::Null; rn]))?;
            }
        }
    } else {
        *note = if rest.is_empty() { "総当たり（条件なし）".into() } else { "入れ子ループ結合".into() };
        for l in &left {
            let mut matched = false;
            for (i, r) in right.iter().enumerate() {
                crate::executor::check_interrupt()?;
                let row = concat(l, r);
                if check_rest(&row)? {
                    matched = true;
                    rmatched[i] = true;
                    sink(row)?;
                }
            }
            if !matched && outer_left {
                sink(concat(l, &vec![Value::Null; rn]))?;
            }
        }
    }
    if matches!(kind, JoinKind::Right | JoinKind::Full) {
        for (i, r) in right.iter().enumerate() {
            if !rmatched[i] {
                sink(concat(&vec![Value::Null; ln], r))?;
            }
        }
    }
    Ok(())
}

/// 残りの WHERE から LIMIT まで
/// 逐次集計：GROUP BY の集計（COUNT・SUM・AVG・MIN・MAX、DISTINCT なし）を、行を受け取るたびに足し込む。
/// グループごとに残すのは最初の 1 行と集計の途中の値だけ（行を溜めない）。
/// 窓関数・サブクエリ・ほかの集計があれば使わない（None）
struct StreamAgg<'a> {
    s: &'a Select,
    scope: &'a Scope,
    rest: Option<Expr>,
    gexprs: Vec<Expr>,
    /// 集計の引数（位置つき。COUNT(*) は None）と種類
    aggs: Vec<(&'static str, Option<Expr>)>,
    headers: Vec<String>,
    /// 集計を「最初の行 + 集計の値」の列に置き換えた式
    outs: Vec<Expr>,
    having: Option<Expr>,
    order: Vec<Expr>,
    desc: Vec<bool>,
    index: crate::fxhash::FxHashMap<Vec<u8>, usize>,
    groups: Vec<(Vec<Value>, Vec<Acc>)>,
    key: Vec<u8>,
}

/// 集計の途中の値
#[derive(Clone)]
enum Acc {
    Count(i64),
    /// 合計（Int(0) から足していく）と、NULL でない値の数
    Sum(Value, i64),
    /// MIN・MAX
    Best(Option<Value>),
}

const STREAM_AGGS: &[&str] = &["COUNT", "SUM", "AVG", "MIN", "MAX"];

/// 集計の呼び出しを集めて、「最初の行 + 集計の値」の列への参照に置き換える
fn subst_aggs(e: &Expr, base: usize, aggs: &mut Vec<(String, &'static str, Option<Expr>)>) -> Option<Expr> {
    if let Expr::Function { name, args, star, distinct } = e
        && crate::ast::AGGREGATES.contains(&name.as_str())
    {
        let kind = *STREAM_AGGS.iter().find(|k| **k == name.as_str())?;
        if *distinct || (*star && kind != "COUNT") || (!*star && args.len() != 1) {
            return None;
        }
        let arg = if *star { None } else { Some(args[0].clone()) };
        if arg.as_ref().is_some_and(|a| a.has_aggregate() || a.has_subquery() || a.has_window()) {
            return None;
        }
        let text = e.to_string();
        let k = match aggs.iter().position(|(t, _, _)| *t == text) {
            Some(k) => k,
            None => {
                aggs.push((text.clone(), kind, arg));
                aggs.len() - 1
            }
        };
        return Some(Expr::ColumnAt { idx: base + k, table: None, name: text });
    }
    let mut e = e.clone();
    for c in e.children_mut() {
        *c = subst_aggs(c, base, aggs)?;
    }
    Some(e)
}

impl<'a> StreamAgg<'a> {
    fn new(s: &'a Select, scope: &'a Scope, rest: Option<Expr>) -> Result<Option<StreamAgg<'a>>> {
        if s.rollup || !s.windows.is_empty() || rest.as_ref().is_some_and(|e| e.has_window() || e.has_subquery()) {
            return Ok(None);
        }
        let p = prelude(s, scope)?;
        if !p.grouped
            || p.gexprs.iter().any(|e| e.has_window())
            || p.outs.iter().any(|(_, e)| e.has_window() || e.has_subquery())
            || p.order.iter().any(|e| e.has_window() || e.has_subquery())
            || p.having.as_ref().is_some_and(|e| e.has_window() || e.has_subquery())
            || p.gexprs.iter().any(|e| e.has_subquery())
        {
            return Ok(None);
        }
        let base = scope.cols.len();
        let mut aggs = Vec::new();
        let mut sub = |e: &Expr| subst_aggs(e, base, &mut aggs);
        let Some(outs) = p.outs.iter().map(|(_, e)| sub(e)).collect::<Option<Vec<_>>>() else { return Ok(None) };
        let Some(order) = p.order.iter().map(&mut sub).collect::<Option<Vec<_>>>() else { return Ok(None) };
        let having = match &p.having {
            Some(h) => match sub(h) {
                Some(h) => Some(h),
                None => return Ok(None),
            },
            None => None,
        };
        let bind = |e: &Expr| crate::eval::bind(e, scope);
        Ok(Some(StreamAgg {
            s,
            scope,
            rest: rest.map(|r| bind(&r)),
            gexprs: p.gexprs.iter().map(bind).collect(),
            aggs: aggs.into_iter().map(|(_, k, a)| (k, a.map(|a| bind(&a)))).collect(),
            headers: p.headers,
            outs: outs.iter().map(bind).collect(),
            having: having.map(|h| bind(&h)),
            order: order.iter().map(bind).collect(),
            desc: p.desc,
            index: Default::default(),
            groups: Vec::new(),
            key: Vec::with_capacity(32),
        }))
    }

    fn fresh(&self) -> Vec<Acc> {
        self.aggs
            .iter()
            .map(|(k, _)| match *k {
                "COUNT" => Acc::Count(0),
                "SUM" | "AVG" => Acc::Sum(Value::Int(0), 0),
                _ => Acc::Best(None),
            })
            .collect()
    }

    /// 1 行を足し込む
    fn push(&mut self, r: Vec<Value>, sub: Sub) -> Result<()> {
        let scope = self.scope;
        if let Some(w) = &self.rest
            && !is_true(&eval(w, &Ctx::row(scope, &r, sub))?)
        {
            return Ok(());
        }
        self.key.clear();
        for g in &self.gexprs {
            match g {
                Expr::ColumnAt { idx, .. } => crate::eval::value_key_into(&r[*idx], &mut self.key),
                g => crate::eval::value_key_into(&eval(g, &Ctx::row(scope, &r, sub))?, &mut self.key),
            }
        }
        let gi = match self.index.get(self.key.as_slice()) {
            Some(&i) => i,
            None => {
                let i = self.groups.len();
                self.index.insert(self.key.clone(), i);
                let fresh = self.fresh();
                self.groups.push((Vec::new(), fresh));
                i
            }
        };
        for (k, (kind, arg)) in self.aggs.iter().enumerate() {
            let v = match arg {
                None => None,
                Some(Expr::ColumnAt { idx, .. }) => Some(std::borrow::Cow::Borrowed(&r[*idx])),
                Some(a) => Some(std::borrow::Cow::Owned(eval(a, &Ctx::row(scope, &r, sub))?)),
            };
            let acc = &mut self.groups[gi].1[k];
            match (acc, v) {
                (Acc::Count(n), None) => *n += 1,
                (Acc::Count(n), Some(v)) => {
                    if !v.is_null() {
                        *n += 1
                    }
                }
                (Acc::Sum(total, n), Some(v)) if !v.is_null() => {
                    // 合計は sum_values と同じ（整数どうしは整数のまま、あふれたら DECIMAL）
                    let cur = std::mem::replace(total, Value::Null);
                    *total = match (&cur, &*v) {
                        (Value::Int(a), Value::Int(b)) if a.checked_add(*b).is_some() => Value::Int(a + b),
                        _ => crate::eval::add_values(cur, v.into_owned())?,
                    };
                    *n += 1;
                }
                (Acc::Best(best), Some(v)) if !v.is_null() => {
                    let take = match best {
                        None => true,
                        Some(b) => {
                            let o = v.compare(b).ok_or_else(|| crate::error::DbError::Exec(format!("{kind}: 型の違う値は比べられません")))?;
                            if *kind == "MIN" { o == Ordering::Less } else { o == Ordering::Greater }
                        }
                    };
                    if take {
                        *best = Some(v.into_owned());
                    }
                }
                _ => {}
            }
        }
        // 最初の行だけ残す（集計の外の列は、グループの最初の行の値）
        if self.groups[gi].0.is_empty() {
            self.groups[gi].0 = r;
        }
        Ok(())
    }

    fn finish(mut self, sub: Sub) -> Result<(Vec<String>, Rows)> {
        let ncols = self.scope.cols.len();
        if self.gexprs.is_empty() && self.groups.is_empty() {
            let fresh = self.fresh();
            self.groups.push((Vec::new(), fresh));
        }
        // 「最初の行 + 集計の値」の列の範囲
        let mut ext = self.scope.clone();
        for (k, _) in self.aggs.iter().enumerate() {
            ext.cols.push(ScopeCol { table: None, name: format!("__agg{k}"), hidden: true, using_dup: false });
        }
        let mut rows: Rows = Vec::with_capacity(self.groups.len());
        for (mut first, accs) in std::mem::take(&mut self.groups) {
            if first.is_empty() {
                first = vec![Value::Null; ncols];
            }
            for (acc, (kind, _)) in accs.into_iter().zip(&self.aggs) {
                first.push(match acc {
                    Acc::Count(n) => Value::Int(n),
                    Acc::Sum(_, 0) => Value::Null,
                    Acc::Sum(total, n) => {
                        if *kind == "AVG" {
                            crate::eval::avg_of(total, n)?
                        } else {
                            total
                        }
                    }
                    Acc::Best(b) => b.unwrap_or(Value::Null),
                });
            }
            if let Some(h) = &self.having
                && !is_true(&eval(h, &Ctx::row(&ext, &first, sub))?)
            {
                continue;
            }
            rows.push(first);
        }
        let s = self.s;
        if !self.order.is_empty() {
            let keys = rows
                .iter()
                .map(|r| self.order.iter().map(|e| eval(e, &Ctx::row(&ext, r, sub))).collect::<Result<Vec<_>>>())
                .collect::<Result<Vec<_>>>()?;
            let keep = if s.distinct { None } else { s.limit.map(|l| l.saturating_add(s.offset)) };
            rows = sort_by_keys(rows, keys, &self.desc, keep);
        }
        let mut out: Rows = Vec::with_capacity(rows.len());
        for r in &rows {
            out.push(self.outs.iter().map(|e| eval(e, &Ctx::row(&ext, r, sub))).collect::<Result<Vec<_>>>()?);
        }
        if s.distinct {
            out = dedupe(out);
        }
        Ok((self.headers, apply_limit(out, s.offset, s.limit)))
    }
}

/// finish の下ごしらえ：出力の列・見出し・並べ方・HAVING・GROUP BY（ONLY_FULL_GROUP_BY の確かめも）
struct Prelude {
    outs: Vec<(String, Expr)>,
    headers: Vec<String>,
    order: Vec<Expr>,
    desc: Vec<bool>,
    having: Option<Expr>,
    grouped: bool,
    gexprs: Vec<Expr>,
}

fn prelude(s: &Select, scope: &Scope) -> Result<Prelude> {
    // 表示する列を (見出し, 式) に展開する
    let mut outs: Vec<(String, Expr)> = Vec::new();
    for it in &s.items {
        match it {
            SelectItem::Wildcard => {
                if scope.cols.is_empty() {
                    return exec_err("* を使うには FROM でテーブルを指定してください");
                }
                for c in scope.cols.iter().filter(|c| !c.hidden) {
                    outs.push((c.name.clone(), Expr::Column { table: c.table.clone(), name: c.name.clone() }));
                }
            }
            SelectItem::TableWildcard(t) => {
                let cols: Vec<&ScopeCol> = scope
                    .cols
                    .iter()
                    .filter(|c| !c.hidden && c.table.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(t)))
                    .collect();
                if cols.is_empty() {
                    return exec_err(format!("表 {t} がありません（{t}.*）"));
                }
                for c in cols {
                    outs.push((c.name.clone(), Expr::Column { table: c.table.clone(), name: c.name.clone() }));
                }
            }
            SelectItem::Expr { expr, alias } => {
                outs.push((alias.clone().unwrap_or_else(|| header_of(expr)), expr.clone()));
            }
        }
    }
    let headers: Vec<String> = outs.iter().map(|(h, _)| h.clone()).collect();
    check_positions(s, outs.len())?;
    let order: Vec<Expr> = s.order_by.iter().map(|(e, _)| resolve_ref(e, &outs, scope)).collect();
    check_distinct_order(s, &order, &outs)?;
    let desc: Vec<bool> = s.order_by.iter().map(|(_, d)| *d).collect();
    let having = s.having.clone().map(|mut h| {
        subst_alias(&mut h, &outs, scope);
        h
    });
    let grouped = !s.group_by.is_empty()
        || having.is_some()
        || outs.iter().any(|(_, e)| e.has_aggregate())
        || order.iter().any(|e| e.has_aggregate());
    let mut gexprs = Vec::new();
    if grouped {
        gexprs = s.group_by.iter().map(|g| resolve_ref(g, &outs, scope)).collect();
        if gexprs.iter().any(|g| g.has_aggregate()) {
            return exec_err("GROUP BY に集計関数は使えません");
        }
        let gidx: Vec<usize> = gexprs
            .iter()
            .filter_map(|g| match g {
                Expr::Column { table, name } => scope.find(table.as_deref(), name).ok(),
                _ => None,
            })
            .collect();
        let mut gidx = gidx;
        extend_by_keys(&mut gidx, scope);
        let gstr: Vec<String> = gexprs.iter().map(|g| g.to_string()).collect();
        // sql_mode に ONLY_FULL_GROUP_BY が無ければ（mysqldump は '' にする）、MySQL と同じく確かめない
        let strict = crate::infoschema::sys_var("sql_mode").is_none_or(|v| v.to_string().to_uppercase().contains("ONLY_FULL_GROUP_BY"));
        if strict {
            for (_, e) in &outs {
                check_grouped(e, scope, &gidx, &gstr)?;
            }
            if let Some(h) = &having {
                check_grouped(h, scope, &gidx, &gstr)?;
            }
            for e in &order {
                check_grouped(e, scope, &gidx, &gstr)?;
            }
        }
    }
    Ok(Prelude { outs, headers, order, desc, having, grouped, gexprs })
}

fn finish(s: &Select, scope: &Scope, rows: Rows, rest: Option<Expr>, sub: Sub) -> Result<(Vec<String>, Rows)> {
    if rest.as_ref().is_some_and(|e| e.has_window())
        || s.having.as_ref().is_some_and(|e| e.has_window())
        || s.group_by.iter().any(|e| e.has_window())
    {
        return exec_err("窓関数（OVER）は WHERE・GROUP BY・HAVING では使えません（サブクエリにしてください）");
    }
    // 逐次集計できるなら、グループに行を溜めない
    if let Some(mut agg) = StreamAgg::new(s, scope, rest.clone())? {
        for r in rows {
            agg.push(r, sub)?;
        }
        return agg.finish(sub);
    }
    finish_rows(s, scope, rows, rest, sub)
}

fn finish_rows(s: &Select, scope: &Scope, mut rows: Rows, rest: Option<Expr>, sub: Sub) -> Result<(Vec<String>, Rows)> {
    if rest.as_ref().is_some_and(|e| e.has_window())
        || s.having.as_ref().is_some_and(|e| e.has_window())
        || s.group_by.iter().any(|e| e.has_window())
    {
        return exec_err("窓関数（OVER）は WHERE・GROUP BY・HAVING では使えません（サブクエリにしてください）");
    }
    if let Some(w) = &rest {
        let w = &crate::eval::bind(w, scope);
        let mut kept = Vec::new();
        for r in rows {
            if is_true(&eval(w, &Ctx::row(scope, &r, sub))?) {
                kept.push(r);
            }
        }
        rows = kept;
    }

    // 表示する列を (見出し, 式) に展開する
    let mut outs: Vec<(String, Expr)> = Vec::new();
    for it in &s.items {
        match it {
            SelectItem::Wildcard => {
                if scope.cols.is_empty() {
                    return exec_err("* を使うには FROM でテーブルを指定してください");
                }
                for c in scope.cols.iter().filter(|c| !c.hidden) {
                    outs.push((c.name.clone(), Expr::Column { table: c.table.clone(), name: c.name.clone() }));
                }
            }
            SelectItem::TableWildcard(t) => {
                let cols: Vec<&ScopeCol> = scope
                    .cols
                    .iter()
                    .filter(|c| !c.hidden && c.table.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(t)))
                    .collect();
                if cols.is_empty() {
                    return exec_err(format!("表 {t} がありません（{t}.*）"));
                }
                for c in cols {
                    outs.push((c.name.clone(), Expr::Column { table: c.table.clone(), name: c.name.clone() }));
                }
            }
            SelectItem::Expr { expr, alias } => {
                outs.push((alias.clone().unwrap_or_else(|| header_of(expr)), expr.clone()));
            }
        }
    }
    let headers: Vec<String> = outs.iter().map(|(h, _)| h.clone()).collect();
    check_positions(s, outs.len())?;
    let order: Vec<Expr> = s.order_by.iter().map(|(e, _)| resolve_ref(e, &outs, scope)).collect();
    check_distinct_order(s, &order, &outs)?;
    let desc: Vec<bool> = s.order_by.iter().map(|(_, d)| *d).collect();
    let having = s.having.clone().map(|mut h| {
        subst_alias(&mut h, &outs, scope);
        h
    });

    let grouped = !s.group_by.is_empty()
        || having.is_some()
        || outs.iter().any(|(_, e)| e.has_aggregate())
        || order.iter().any(|e| e.has_aggregate());

    // 窓関数：取り出して __win0 などの列に置き換えておく（計算は WHERE・GROUP BY・HAVING の後）
    let mut wins = Vec::new();
    let mut outs_w = outs.clone();
    for (_, e) in &mut outs_w {
        crate::window::extract(e, &mut wins);
    }
    let mut order_w = order.clone();
    for e in &mut order_w {
        crate::window::extract(e, &mut wins);
    }
    let mut wscope = scope.clone();
    let mut specs = Vec::with_capacity(wins.len());
    for (i, w) in wins.iter().enumerate() {
        let Expr::Window { func, spec } = w else { unreachable!() };
        specs.push((func.as_ref().clone(), crate::window::resolve_spec(spec, &s.windows, 0)?));
        wscope.cols.push(ScopeCol { table: None, name: format!("__win{i}"), hidden: true, using_dup: false });
    }
    let calc = |units: crate::window::Units| -> Result<Vec<Vec<Value>>> {
        specs.iter().map(|(f, sp)| crate::window::compute(f, sp, scope, &units, sub)).collect()
    };

    let mut out: Rows;
    if grouped {
        let gexprs: Vec<Expr> = s.group_by.iter().map(|g| resolve_ref(g, &outs, scope)).collect();
        if gexprs.iter().any(|g| g.has_aggregate()) {
            return exec_err("GROUP BY に集計関数は使えません");
        }
        let gidx: Vec<usize> = gexprs
            .iter()
            .filter_map(|g| match g {
                Expr::Column { table, name } => scope.find(table.as_deref(), name).ok(),
                _ => None,
            })
            .collect();
        let mut gidx = gidx;
        extend_by_keys(&mut gidx, scope);
        let gstr: Vec<String> = gexprs.iter().map(|g| g.to_string()).collect();
        // sql_mode に ONLY_FULL_GROUP_BY が無ければ（mysqldump は '' にする）、MySQL と同じく確かめない
        let strict = crate::infoschema::sys_var("sql_mode").is_none_or(|v| v.to_string().to_uppercase().contains("ONLY_FULL_GROUP_BY"));
        if strict {
            for (_, e) in &outs {
                check_grouped(e, scope, &gidx, &gstr)?;
            }
            if let Some(h) = &having {
                check_grouped(h, scope, &gidx, &gstr)?;
            }
            for e in &order {
                check_grouped(e, scope, &gidx, &gstr)?;
            }
        }

        let mut groups: Vec<Rows> = Vec::new();
        if gexprs.is_empty() {
            groups.push(rows);
        } else {
            let mut index: crate::fxhash::FxHashMap<Vec<u8>, usize> = Default::default();
            let gexprs: Vec<Expr> = gexprs.iter().map(|g| crate::eval::bind(g, scope)).collect();
            let mut k = Vec::with_capacity(32);
            for r in rows {
                // 列そのものなら値をコピーせずにキーにする
                k.clear();
                for g in &gexprs {
                    match g {
                        Expr::ColumnAt { idx, .. } => crate::eval::value_key_into(&r[*idx], &mut k),
                        g => crate::eval::value_key_into(&eval(g, &Ctx::row(scope, &r, sub))?, &mut k),
                    }
                }
                match index.get(k.as_slice()) {
                    Some(&i) => groups[i].push(r),
                    None => {
                        index.insert(k.clone(), groups.len());
                        groups.push(vec![r]);
                    }
                }
            }
        }
        if s.rollup {
            if !specs.is_empty() {
                return exec_err("WITH ROLLUP と窓関数（OVER）は一緒に使えません");
            }
            out = rollup_rows(s, scope, sub, groups, &gexprs, &outs, having.as_ref(), &order, &desc)?;
        } else {
            if let Some(h) = &having {
                let mut kept = Vec::new();
                for g in groups {
                    if is_true(&eval(h, &Ctx::group(scope, &g, sub))?) {
                        kept.push(g);
                    }
                }
                groups = kept;
            }
            if !specs.is_empty() {
                let vals = calc(crate::window::Units::Groups(&groups))?;
                for (k, g) in groups.iter_mut().enumerate() {
                    for r in g.iter_mut() {
                        r.extend(vals.iter().map(|w| w[k].clone()));
                    }
                }
            }
            let scope = &wscope;
            let order_w: Vec<Expr> = order_w.iter().map(|e| crate::eval::bind(e, scope)).collect();
            let outs_w: Vec<(String, Expr)> = outs_w.iter().map(|(h, e)| (h.clone(), crate::eval::bind(e, scope))).collect();
            if !order_w.is_empty() {
                let keys = groups
                    .iter()
                    .map(|g| order_w.iter().map(|e| eval(e, &Ctx::group(scope, g, sub))).collect::<Result<Vec<_>>>())
                    .collect::<Result<Vec<_>>>()?;
                let keep = if s.distinct { None } else { s.limit.map(|l| l.saturating_add(s.offset)) };
                groups = sort_by_keys(groups, keys, &desc, keep);
            }
            out = Vec::with_capacity(groups.len());
            for g in &groups {
                out.push(outs_w.iter().map(|(_, e)| eval(e, &Ctx::group(scope, g, sub))).collect::<Result<Vec<_>>>()?);
            }
        }
    } else {
        if !specs.is_empty() {
            let vals = calc(crate::window::Units::Rows(&rows))?;
            for (k, r) in rows.iter_mut().enumerate() {
                r.extend(vals.iter().map(|w| w[k].clone()));
            }
        }
        let scope = &wscope;
        let order_w: Vec<Expr> = order_w.iter().map(|e| crate::eval::bind(e, scope)).collect();
        let outs_w: Vec<(String, Expr)> = outs_w.iter().map(|(h, e)| (h.clone(), crate::eval::bind(e, scope))).collect();
        // 呼ぶたびに値が変わる列（NEXTVAL・RAND など）を ORDER BY 1・別名 で使うときは、
        // 先に列を作り、その値で並べる（並べ替え用にもう一度呼ばない）
        if !order_w.is_empty() && outs_w.iter().any(|(_, e)| volatile(e)) {
            let refs: Vec<Option<usize>> = s.order_by.iter().map(|(e, _)| out_ref(e, &outs, scope)).collect();
            let mut made = Vec::with_capacity(rows.len());
            let mut keys = Vec::with_capacity(rows.len());
            for r in &rows {
                let o = outs_w.iter().map(|(_, e)| eval(e, &Ctx::row(scope, r, sub))).collect::<Result<Vec<_>>>()?;
                let k = order_w
                    .iter()
                    .zip(&refs)
                    .map(|(e, j)| match j {
                        Some(j) => Ok(o[*j].clone()),
                        None => eval(e, &Ctx::row(scope, r, sub)),
                    })
                    .collect::<Result<Vec<_>>>()?;
                made.push(o);
                keys.push(k);
            }
            let keep = if s.distinct { None } else { s.limit.map(|l| l.saturating_add(s.offset)) };
            out = sort_by_keys(made, keys, &desc, keep);
            if s.distinct {
                out = dedupe(out);
            }
            return Ok((headers, apply_limit(out, s.offset, s.limit)));
        }
        if !order_w.is_empty() {
            let keys = rows
                .iter()
                .map(|r| order_w.iter().map(|e| eval(e, &Ctx::row(scope, r, sub))).collect::<Result<Vec<_>>>())
                .collect::<Result<Vec<_>>>()?;
            let keep = if s.distinct { None } else { s.limit.map(|l| l.saturating_add(s.offset)) };
            rows = sort_by_keys(rows, keys, &desc, keep);
        }
        if !s.distinct {
            rows = apply_limit(rows, s.offset, s.limit);
        }
        out = Vec::with_capacity(rows.len());
        // 出力が列そのものだけ（同じ列を 2 度使わない）なら、値をコピーせずに行から移す
        let idxs: Option<Vec<usize>> = outs_w.iter().map(|(_, e)| if let Expr::ColumnAt { idx, .. } = e { Some(*idx) } else { None }).collect();
        let movable = idxs.as_ref().is_some_and(|v| {
            let mut s = v.clone();
            s.sort_unstable();
            s.dedup();
            s.len() == v.len()
        });
        if let (true, Some(idxs)) = (movable, idxs) {
            for mut r in rows {
                out.push(idxs.iter().map(|&i| std::mem::replace(&mut r[i], Value::Null)).collect());
            }
        } else {
            for r in &rows {
                out.push(outs_w.iter().map(|(_, e)| eval(e, &Ctx::row(scope, r, sub))).collect::<Result<Vec<_>>>()?);
            }
        }
        if !s.distinct {
            return Ok((headers, out));
        }
    }
    if s.distinct {
        out = dedupe(out);
    }
    Ok((headers, apply_limit(out, s.offset, s.limit)))
}

impl Database {
    /// サブクエリを動かす役を用意して f を呼ぶ（要らなければ None）
    pub(crate) fn with_sub<R>(&mut self, needed: bool, f: impl for<'s> FnOnce(Sub<'s>) -> R) -> R {
        if needed {
            let r = RefCell::new(Runner {
                db: self,
                cache: HashMap::new(),
                decor: HashMap::new(),
            });
            f(Some(&r))
        } else {
            f(None)
        }
    }

    /// SELECT を実行して (見出し, 行) を返す
    pub(crate) fn query(&mut self, mut s: Select) -> Result<(Vec<String>, Rows)> {
        let base = self.ctes.len();
        let with = std::mem::take(&mut s.with);
        let recursive = s.recursive;
        let res = self.query_inner(&with, recursive, s);
        self.ctes.truncate(base);
        res
    }

    fn query_inner(&mut self, with: &[Cte], recursive: bool, s: Select) -> Result<(Vec<String>, Rows)> {
        for c in with {
            self.materialize_cte(c, recursive)?;
        }
        if s.compound.is_empty() {
            self.select_core(s)
        } else {
            self.compound(s)
        }
    }

    pub(crate) fn materialize_cte(&mut self, c: &Cte, recursive: bool) -> Result<()> {
        let q = (*c.query).clone();
        let rename = |h: Vec<String>| -> Result<Vec<String>> {
            match &c.columns {
                Some(cols) if cols.len() != h.len() => exec_err(format!(
                    "WITH {} の列名の数（{}）が SELECT の列の数（{}）と合いません",
                    c.name,
                    cols.len(),
                    h.len()
                )),
                Some(cols) => Ok(cols.clone()),
                None => Ok(h),
            }
        };
        let refers_self = q.compound.iter().any(|(_, _, p)| {
            p.from
                .iter()
                .any(|f| matches!(&f.source, Source::Table { name, .. } if name.eq_ignore_ascii_case(&c.name)))
        });
        if !(recursive && refers_self) {
            let (h, rows) = self.query(q)?;
            let headers = rename(h)?;
            self.ctes.push(CteData {
                name: c.name.clone(),
                headers,
                rows,
            });
            return Ok(());
        }

        // 再帰：最初の SELECT を出発点に、増えなくなるまで残りを繰り返す
        if q.compound.iter().any(|(op, _, _)| *op != SetOp::Union) {
            return exec_err("再帰する WITH は UNION でつないでください");
        }
        let all = q.compound.iter().all(|(_, a, _)| *a);
        let mut anchor = q.clone();
        anchor.compound.clear();
        anchor.order_by.clear();
        anchor.limit = None;
        anchor.offset = 0;
        let (h, mut result) = self.query(anchor)?;
        let headers = rename(h)?;
        let width = headers.len();
        let mut seen = HashSet::new();
        if !all {
            result.retain(|r| seen.insert(key_of(r)));
        }
        self.ctes.push(CteData {
            name: c.name.clone(),
            headers,
            rows: Vec::new(),
        });
        let idx = self.ctes.len() - 1;
        let mut working = result.clone();
        // 繰り返しの上限（MySQL と同じ cte_max_recursion_depth。既定 1000）
        let depth = crate::infoschema::sys_var("cte_max_recursion_depth").and_then(|v| v.to_string().parse::<u64>().ok()).unwrap_or(1000);
        for round in 0u64.. {
            if round > depth {
                return exec_err(format!(
                    "Recursive query aborted after {round} iterations. Try increasing @@cte_max_recursion_depth to a larger value.（WITH RECURSIVE {} の繰り返しが上限 {depth} を超えました）",
                    c.name
                ));
            }
            self.ctes[idx].rows = working;
            let mut new = Vec::new();
            for (_, _, part) in &q.compound {
                let (_, r) = self.query((**part).clone())?;
                if r.first().is_some_and(|x| x.len() != width) {
                    return exec_err("WITH RECURSIVE の各 SELECT の列の数が合いません");
                }
                new.extend(r);
            }
            if !all {
                new.retain(|r| seen.insert(key_of(r)));
            }
            if new.is_empty() {
                break;
            }
            result.extend(new.iter().cloned());
            if result.len() > 10_000_000 {
                return exec_err("WITH RECURSIVE の結果が大きすぎます");
            }
            working = new;
        }
        self.ctes[idx].rows = result;
        Ok(())
    }

    /// UNION・INTERSECT・EXCEPT
    fn compound(&mut self, s: Select) -> Result<(Vec<String>, Rows)> {
        let mut first = s.clone();
        first.compound.clear();
        first.order_by.clear();
        first.limit = None;
        first.offset = 0;
        let (headers, rows0) = self.select_core(first)?;
        let mut stage: Vec<(Option<(SetOp, bool)>, Rows)> = vec![(None, rows0)];
        for (op, all, q) in &s.compound {
            let (h, rows) = self.query((**q).clone())?;
            if h.len() != headers.len() {
                return exec_err(format!(
                    "UNION などでつなぐ SELECT の列の数が合いません（{} と {}）",
                    headers.len(),
                    h.len()
                ));
            }
            // INTERSECT は先に計算する（UNION・EXCEPT より強く結びつく）
            if *op == SetOp::Intersect {
                let prev = std::mem::take(&mut stage.last_mut().unwrap().1);
                stage.last_mut().unwrap().1 = set_op(SetOp::Intersect, *all, prev, rows);
            } else {
                stage.push((Some((*op, *all)), rows));
            }
        }
        let mut it = stage.into_iter();
        let (_, mut acc) = it.next().unwrap();
        for (op, rows) in it {
            let (op, all) = op.unwrap();
            acc = set_op(op, all, acc, rows);
        }
        if !s.order_by.is_empty() {
            let hscope = Scope::named(None, headers.clone());
            let desc: Vec<bool> = s.order_by.iter().map(|(_, d)| *d).collect();
            let mut keys = Vec::with_capacity(acc.len());
            for r in &acc {
                let mut k = Vec::new();
                for (e, _) in &s.order_by {
                    k.push(match e {
                        Expr::Literal(Value::Int(n)) if *n >= 1 && (*n as usize) <= r.len() => r[*n as usize - 1].clone(),
                        e => eval(e, &Ctx::row(&hscope, r, None))?,
                    });
                }
                keys.push(k);
            }
            acc = sort_by_keys(acc, keys, &desc, s.limit.map(|l| l.saturating_add(s.offset)));
        }
        Ok((headers, apply_limit(acc, s.offset, s.limit)))
    }

    fn version_of(&self, spec: &VersionSpec) -> Result<Version> {
        Ok(match spec {
            VersionSpec::Current => Version::Current,
            VersionSpec::All => Version::All,
            VersionSpec::AsOf(e) => Version::AsOf(crate::executor::history_time(&eval(e, &Ctx::none())?)?),
        })
    }

    fn make_source(&mut self, f: FromItem, history: bool) -> Result<Src> {
        let (alias, scope, data) = match f.source {
            Source::Table { name, version } => {
                let name = if name.contains('.') { self.norm_table(&name)? } else { name };
                if let Some(tb) = name.strip_prefix("information_schema.") {
                    // TABLES の行数・大きさは、ページを読んで数える
                    let sizes = if tb.eq_ignore_ascii_case("tables") { Some(self.table_sizes()?) } else { None };
                    let (h, rows) = self.info_schema_table(tb, sizes.as_ref())?;
                    let alias = f.alias.unwrap_or_else(|| tb.to_string());
                    let scope = Scope::named(Some(&alias), h);
                    return Ok(Src { alias, scope, data: SrcData::Rows(rows), join: f.join, on: f.on, hint: Default::default() });
                }
                if !self.ctes.iter().any(|c| c.name.eq_ignore_ascii_case(&name))
                    && let Some(vi) = self.catalog.find_view(&name)
                {
                    // ビュー：保存した SELECT を実行する
                    if !matches!(version, VersionSpec::Current) {
                        return exec_err(format!("ビュー {name} に履歴の指定は使えません"));
                    }
                    if self.view_depth >= 16 {
                        return exec_err(format!("ビュー {name} の入れ子が深すぎます（循環していませんか）"));
                    }
                    let v = self.catalog.views[vi].clone();
                    let q = match crate::parser::parse(&v.sql)?.pop() {
                        Some(crate::ast::Statement::Select(q)) => *q,
                        _ => return exec_err(format!("ビュー {name} の定義を読めません")),
                    };
                    self.view_depth += 1;
                    let notes = self.notes.take();
                    let r = self.query(q);
                    self.notes = notes;
                    self.view_depth -= 1;
                    let (mut h, rows) = r.map_err(|e| DbError::Exec(format!("ビュー {name}：{e}")))?;
                    if let Some(cols) = v.columns {
                        h = cols;
                    }
                    let alias = f.alias.unwrap_or(v.name);
                    let scope = Scope::named(Some(&alias), h);
                    return Ok(Src { alias, scope, data: SrcData::Rows(rows), join: f.join, on: f.on, hint: Default::default() });
                }
                if let Some(c) = self.ctes.iter().rev().find(|c| c.name.eq_ignore_ascii_case(&name)) {
                    if !matches!(version, VersionSpec::Current) {
                        return exec_err(format!("WITH の表 {name} に履歴の指定は使えません"));
                    }
                    let alias = f.alias.unwrap_or(name);
                    let scope = Scope::named(Some(&alias), c.headers.clone());
                    (alias, scope, SrcData::Rows(c.rows.clone()))
                } else {
                    let ti = self
                        .catalog
                        .find(&name)
                        .ok_or_else(|| DbError::Exec(format!("テーブル {name} がありません")))?;
                    if self.catalog.tables[ti].no_history && !matches!(version, VersionSpec::Current) {
                        return exec_err(format!("表 {name} は履歴を残しません（HISTORY = OFF）。AS OF・ALL VERSIONS は使えません"));
                    }
                    let ver = self.version_of(&version)?;
                    let t = &self.catalog.tables[ti];
                    if let Some(n) = f.hint.names().find(|n| !t.indexes.iter().any(|ix| ix.name.eq_ignore_ascii_case(n))) {
                        return exec_err(format!("Key '{n}' doesn't exist in table '{}'", t.name));
                    }
                    let alias = f.alias.unwrap_or_else(|| t.name.clone());
                    let mut scope = Scope::named(Some(&alias), t.columns.iter().map(|c| c.name.clone()));
                    if history {
                        for n in [SINCE, UNTIL] {
                            scope.cols.push(ScopeCol {
                                table: Some(alias.clone()),
                                name: n.into(),
                                hidden: !matches!(ver, Version::All),
                                using_dup: false,
                            });
                        }
                    }
                    if self.rowid_mode {
                        scope.cols.push(ScopeCol { table: Some(alias.clone()), name: ROWID.into(), hidden: true, using_dup: false });
                    }
                    (alias, scope, SrcData::Table { ti, ver })
                }
            }
            Source::Subquery(q) => {
                let alias = f.alias.unwrap_or_else(|| "サブクエリ".into());
                let (h, rows) = self.query(*q).map_err(wrap_sub)?;
                let scope = Scope::named(Some(&alias), h);
                (alias, scope, SrcData::Rows(rows))
            }
            Source::Lateral(q) => {
                let alias = f.alias.unwrap_or_default();
                let h = self.headers_of(&q, &[]);
                let scope = Scope::named(Some(&alias), h);
                (alias, scope, SrcData::Lateral(Source::Lateral(q)))
            }
            Source::JsonTable(jt) => {
                let alias = f.alias.unwrap_or_default();
                let mut h = Vec::new();
                crate::jsontable::headers(&jt.columns, &mut h);
                let scope = Scope::named(Some(&alias), h);
                (alias, scope, SrcData::Lateral(Source::JsonTable(jt)))
            }
        };
        Ok(Src {
            alias,
            scope,
            data,
            join: f.join,
            on: f.on,
            hint: f.hint,
        })
    }

    /// USING・NATURAL を ON の条件に直す
    fn expand_using(&self, srcs: &mut [Src], usings: &[(Vec<String>, bool)]) -> Result<()> {
        for j in 1..srcs.len() {
            let (using, natural) = &usings[j];
            if using.is_empty() && !natural {
                continue;
            }
            let left = srcs[..j].iter().fold(Scope::default(), |a, s| a.concat(&s.scope));
            let names: Vec<String> = if *natural {
                srcs[j]
                    .scope
                    .cols
                    .iter()
                    .filter(|c| !c.hidden && left.cols.iter().any(|l| !l.hidden && l.name.eq_ignore_ascii_case(&c.name)))
                    .map(|c| c.name.clone())
                    .collect()
            } else {
                using.clone()
            };
            let mut conds = Vec::new();
            for n in &names {
                let li = left.find(None, n)?;
                let ri = srcs[j].scope.find(None, n)?;
                let rc = &mut srcs[j].scope.cols[ri];
                rc.hidden = true;
                rc.using_dup = true;
                conds.push(Expr::binary(
                    BinaryOp::Eq,
                    Expr::Column {
                        table: left.cols[li].table.clone(),
                        name: n.clone(),
                    },
                    Expr::Column {
                        table: Some(srcs[j].alias.clone()),
                        name: n.clone(),
                    },
                ));
            }
            if let Some(on) = srcs[j].on.take() {
                conds.push(on);
            }
            srcs[j].on = and_all(conds);
        }
        Ok(())
    }

    /// SELECT COUNT(*) FROM 表（条件・グループ・並べ替えなし）なら、行の中身を読まずに数える
    fn count_star_fast(&mut self, s: &Select) -> Result<Option<(Vec<String>, Rows)>> {
        let [f] = s.from.as_slice() else { return Ok(None) };
        let [SelectItem::Expr { expr, alias }] = s.items.as_slice() else { return Ok(None) };
        let is_count_star = matches!(expr, Expr::Function { name, args, star: true, distinct: false } if name == "COUNT" && args.is_empty());
        let Source::Table { name, version: VersionSpec::Current } = &f.source else { return Ok(None) };
        if !is_count_star
            || f.on.is_some()
            || !f.using.is_empty()
            || f.natural
            || s.where_.is_some()
            || !s.group_by.is_empty()
            || s.having.is_some()
            || !s.windows.is_empty()
            || !s.compound.is_empty()
            || !s.order_by.is_empty()
            || s.distinct
            || s.locking
            || s.offset > 0
            || s.limit == Some(0)
            || self.rowid_mode
            || name.contains('.')
            || crate::executor::SNAPSHOT.with(|v| v.get()) != 0
            || self.ctes.iter().any(|c| c.name.eq_ignore_ascii_case(name))
            || self.catalog.find_view(name).is_some()
        {
            return Ok(None);
        }
        let Some(ti) = self.catalog.find(name) else { return Ok(None) };
        let t = &self.catalog.tables[ti];
        if let Some(n) = self.notes.as_mut() {
            n.push(format!("テーブル {} の行を数える（中身は読まない）", t.name));
        }
        // 確定していない版が無ければ、いちばん小さい索引の数を数える（本体のページは読まない）
        let clean = if self.pager.is_readonly() { !self.pager.pending() } else { self.txns.active.is_empty() };
        let by_index = if clean { crate::executor::count_by_index(&mut self.pager, t)? } else { None };
        let n = match by_index {
            Some(n) => n,
            None => crate::executor::count_visible(&mut self.pager, t)?,
        };
        Ok(Some((vec![alias.clone().unwrap_or_else(|| header_of(expr))], vec![vec![Value::Int(n)]])))
    }

    /// SELECT MIN(列), MAX(列) FROM 表（条件なし）：インデックスの端から読む（MySQL の「表を読まずに答える」と同じ）
    fn min_max_fast(&mut self, s: &Select) -> Result<Option<(Vec<String>, Rows)>> {
        let [f] = s.from.as_slice() else { return Ok(None) };
        let Source::Table { name, version: VersionSpec::Current } = &f.source else { return Ok(None) };
        if s.items.is_empty()
            || f.on.is_some()
            || !f.using.is_empty()
            || f.natural
            || s.where_.is_some()
            || !s.group_by.is_empty()
            || s.having.is_some()
            || !s.windows.is_empty()
            || !s.compound.is_empty()
            || s.distinct
            || s.locking
            || s.offset > 0
            || s.limit == Some(0)
            || self.rowid_mode
            || name.contains('.')
            || crate::executor::SNAPSHOT.with(|v| v.get()) != 0
            || self.ctes.iter().any(|c| c.name.eq_ignore_ascii_case(name))
            || self.catalog.find_view(name).is_some()
        {
            return Ok(None);
        }
        let Some(ti) = self.catalog.find(name) else { return Ok(None) };
        let t = self.catalog.tables[ti].clone();
        // (見出し, インデックス, 大きい方か, 列)
        let mut plan = Vec::new();
        for it in &s.items {
            let SelectItem::Expr { expr, alias } = it else { return Ok(None) };
            let Expr::Function { name: fname, args, star: false, distinct: _ } = expr else { return Ok(None) };
            if fname != "MIN" && fname != "MAX" {
                return Ok(None);
            }
            let [Expr::Column { name: col, .. }] = args.as_slice() else { return Ok(None) };
            let Some(c) = t.col_index(col) else { return Ok(None) };
            if matches!(t.columns[c].ty, DataType::Text | DataType::Json | DataType::Blob | DataType::Real) {
                return Ok(None);
            }
            let Some(ix) = t.indexes.iter().position(|x| x.columns.first() == Some(&c)) else { return Ok(None) };
            plan.push((alias.clone().unwrap_or_else(|| header_of(expr)), ix, fname == "MAX", c));
        }
        let mut heads = Vec::new();
        let mut row = Vec::new();
        for (h, ix, max, c) in plan {
            let mut found = Value::Null;
            // NULL は MIN・MAX に数えない。小さい順なら NULL のキーが先頭に並ぶので読み飛ばす
            let done = crate::executor::walk_index_ordered(&mut self.pager, &t, ix, max, None, None, usize::MAX, &mut |r| {
                if r.vals[c].is_null() {
                    return Ok(true);
                }
                found = r.vals[c].clone();
                Ok(false)
            })?;
            if !done {
                return Ok(None);
            }
            if let Some(n) = self.notes.as_mut() {
                n.push(format!("インデックス {} の端を読む（表は読まない）", t.indexes[ix].name));
            }
            heads.push(h);
            row.push(found);
        }
        Ok(Some((heads, vec![row])))
    }

    /// ORDER BY の ENUM の列は、定義した順（選択肢の番号）で並べる（MySQL と同じ。文字の順ではない）。
    /// 列を FIELD(列, 選択肢...) に置き換える（NULL はそのまま NULL）
    fn enum_order(&self, s: &mut Select) {
        if s.order_by.is_empty() {
            return;
        }
        let mut tabs: Vec<(String, usize)> = Vec::new();
        for f in &s.from {
            let Source::Table { name, .. } = &f.source else { continue };
            if self.ctes.iter().any(|c| c.name.eq_ignore_ascii_case(name)) {
                continue;
            }
            let Some(ti) = self.norm_table(name).ok().and_then(|n| self.catalog.find(&n)) else { continue };
            tabs.push((f.alias.clone().unwrap_or_else(|| name.rsplit('.').next().unwrap_or(name).to_string()), ti));
        }
        if tabs.is_empty() {
            return;
        }
        for (e, _) in s.order_by.iter_mut() {
            let Expr::Column { table, name } = &*e else { continue };
            // SELECT の別名が同じ名前なら、そちらを指す（列そのままの別名は除く）
            if table.is_none()
                && s.items.iter().any(|it| {
                    matches!(it, SelectItem::Expr { expr, alias: Some(a) } if a.eq_ignore_ascii_case(name)
                        && !matches!(expr, Expr::Column { name: n, .. } if n.eq_ignore_ascii_case(name)))
                })
            {
                continue;
            }
            let hits: Vec<&crate::catalog::Column> = tabs
                .iter()
                .filter(|(q, _)| table.as_ref().is_none_or(|t| t.eq_ignore_ascii_case(q)))
                .filter_map(|(_, ti)| self.catalog.tables[*ti].columns.iter().find(|c| c.name.eq_ignore_ascii_case(name)))
                .collect();
            let [c] = hits[..] else { continue };
            let d = &c.info.display;
            if c.info.enums.is_empty() || !d.get(..5).is_some_and(|x| x.eq_ignore_ascii_case("ENUM(")) {
                continue;
            }
            let col = e.clone();
            let mut args = vec![col.clone()];
            args.extend(c.info.enums.iter().map(|v| Expr::Literal(Value::Text(v.clone()))));
            *e = Expr::Case {
                operand: None,
                whens: vec![(Expr::IsNull { expr: Box::new(col), negated: false }, Expr::Literal(Value::Null))],
                else_: Some(Box::new(Expr::Function { name: "FIELD".into(), args, star: false, distinct: false })),
            };
        }
    }

    fn select_core(&mut self, mut s: Select) -> Result<(Vec<String>, Rows)> {
        self.enum_order(&mut s);
        if let Some(r) = self.count_star_fast(&s)? {
            return Ok(r);
        }
        if let Some(r) = self.min_max_fast(&s)? {
            return Ok(r);
        }
        let history = s.exprs().iter().any(|e| mentions_history(e))
            || s.from.iter().any(|f| matches!(f.source, Source::Table { version: VersionSpec::All, .. }));

        // 1. FROM の各表
        let mut srcs: Vec<Src> = Vec::new();
        let mut usings = Vec::new();
        for f in std::mem::take(&mut s.from) {
            usings.push((f.using.clone(), f.natural));
            let src = self.make_source(f, history)?;
            if srcs.iter().any(|x| x.alias.eq_ignore_ascii_case(&src.alias)) {
                return exec_err(format!("表の名前 {} が 2 回使われています（別名を付けてください）", src.alias));
            }
            srcs.push(src);
        }
        self.expand_using(&mut srcs, &usings)?;
        let full = srcs.iter().fold(Scope::default(), |a, s| a.concat(&s.scope));
        // GROUP BY の確かめ用に、表ごとのキーを置く
        let keys: Vec<(String, Vec<Vec<String>>)> = srcs
            .iter()
            .filter_map(|x| match &x.data {
                SrcData::Table { ti, .. } => {
                    let t = &self.catalog.tables[*ti];
                    let ks: Vec<Vec<String>> = t
                        .indexes
                        .iter()
                        .filter(|ix| ix.unique && ix.columns.iter().all(|&c| t.columns[c].not_null))
                        .map(|ix| ix.columns.iter().map(|&c| t.columns[c].name.clone()).collect())
                        .collect();
                    Some((x.alias.clone(), ks))
                }
                _ => None,
            })
            .collect();
        let _keys_guard = GroupKeysGuard(GROUP_KEYS.with(|g| std::mem::replace(&mut *g.borrow_mut(), keys)));

        // 2. 外側の列を参照しないサブクエリを先に実行する
        for e in s.exprs_mut() {
            self.resolve_subqueries(e, &full)?;
        }
        for src in &mut srcs {
            if let Some(on) = &mut src.on {
                self.resolve_subqueries(on, &full)?;
            }
        }

        // 使う列だけを読む（文字列の列などを作らずに済む）
        let fast = !history && !self.rowid_mode && !s.locking;
        let mut needs = needed_columns(&s, &srcs, &full, !fast || usings.iter().any(|(u, nat)| !u.is_empty() || *nat));

        // 3. 1 つの表だけに関わる条件を、その表に先に当てる
        let n = srcs.len();
        let mut nullable = vec![false; n];
        for j in 0..n {
            // 左の行ごとに作る表には、条件を先に当てない
            if matches!(srcs[j].data, SrcData::Lateral(_)) {
                nullable[j] = true;
            }
            match srcs[j].join {
                JoinKind::Left => nullable[j] = true,
                JoinKind::Right => nullable[..j].iter_mut().for_each(|x| *x = true),
                JoinKind::Full => nullable[..=j].iter_mut().for_each(|x| *x = true),
                _ => {}
            }
        }
        let mut offsets = Vec::with_capacity(n + 1);
        let mut acc = 0;
        for src in &srcs {
            offsets.push(acc);
            acc += src.scope.cols.len();
        }
        offsets.push(acc);
        let owner = |i: usize| (0..n).find(|&j| i >= offsets[j] && i < offsets[j + 1]).unwrap();
        let mut pushed: Vec<Vec<Expr>> = vec![Vec::new(); n];
        let mut rest = Vec::new();
        if let Some(w) = s.where_.take() {
            let mut conj = Vec::new();
            split_and(w, &mut conj);
            for c in conj {
                if c.has_subquery() || c.has_aggregate() {
                    rest.push(c);
                    continue;
                }
                let mut refs = Vec::new();
                col_refs(&c, &full, &mut refs)?;
                if refs.is_empty() {
                    rest.push(c);
                    continue;
                }
                let j = owner(refs[0]);
                if refs.iter().all(|&i| owner(i) == j) && !nullable[j] {
                    pushed[j].push(c);
                } else {
                    rest.push(c);
                }
            }
        }

        // 4. 各表を読んで、先に当てる条件で絞る
        let mut notes = Vec::new();
        // 1 つの表を全件読んで集計するだけなら、読みながらそのまま集計する（行を溜めない。大きな表でメモリを使い切らない）
        if n == 1
            && fast
            && rest.is_empty()
            && (!s.group_by.is_empty() || s.items.iter().any(|it| matches!(it, SelectItem::Expr { expr, .. } if expr.has_aggregate())))
            && !s.items.iter().any(|it| matches!(it, SelectItem::Expr { expr, .. } if expr.has_subquery()))
            && let SrcData::Table { ti, ver: Version::Current } = &srcs[0].data
        {
            {
                let ti = *ti;
                let t = &self.catalog.tables[ti];
                let cond = and_all(pushed[0].clone());
                let snap = crate::executor::SNAPSHOT.with(|v| v.get());
                // FULLTEXT の索引がある表でも、MATCH を使わない問い合わせならそのまま流して集計できる
                let uses_match = cond.as_ref().is_some_and(has_match)
                    || s.items.iter().any(|it| matches!(it, SelectItem::Expr { expr, .. } if has_match(expr)))
                    || s.group_by.iter().any(has_match)
                    || s.having.as_ref().is_some_and(has_match);
                // REPEATABLE READ の読む時点があっても、このトランザクションがまだ書いていなければ、見える版はそのまま流せる
                // （書いた行は、見る時点の古い版を隠す処理が溜めた行に対して要る）
                let plain = (snap == 0 || self.session.txn.rows.is_empty())
                    && (t.fulltext.is_empty() || !uses_match)
                    && cond.as_ref().is_none_or(|c| !c.has_subquery());
                if plain && let Some(mut agg) = StreamAgg::new(&s, &srcs[0].scope, None)? {
                    let hint = &srcs[0].hint;
                    let mut p = plan_hinted(t, cond.as_ref(), hint);
                    let scope = &srcs[0].scope;
                    let c = cond.as_ref().map(|c| crate::eval::bind(c, scope));
                    let need = needs[0].as_deref();
                    // 索引の中身だけで答えられるか（確定していない版が無く、使う列が索引の = で決まる文字以外の列だけ）
                    let clean = if self.pager.is_readonly() { !self.pager.pending() } else { self.txns.active.is_empty() };
                    // WHERE が計画の索引の範囲そのものなら、WHERE にだけ使う列は読まなくてよい（COUNT(*) など）
                    let need_out: Option<Vec<bool>> = match (need, &cond) {
                        (Some(nd), Some(cc)) if crate::executor::plan_covers(t, &p, cc) => {
                            let mut refs = Vec::new();
                            let mut ok = true;
                            let items = s.items.iter().filter_map(|it| match it {
                                SelectItem::Expr { expr, .. } => Some(expr),
                                _ => None,
                            });
                            for e in items.chain(&s.group_by).chain(&s.having).chain(s.order_by.iter().map(|(e, _)| e)) {
                                ok &= col_refs(e, scope, &mut refs).is_ok();
                            }
                            ok.then(|| (0..nd.len()).map(|k| refs.contains(&k)).collect())
                        }
                        _ => None,
                    };
                    let fill: Option<Vec<usize>> = match (&p, need_out.as_deref().or(need), &cond) {
                        (Plan::Index { ix, .. } | Plan::In { ix, .. }, Some(nd), Some(cc)) if clean && crate::executor::plan_covers(t, &p, cc) => {
                            let fixed = match &p {
                                Plan::Index { eq, .. } => eq.len(),
                                _ => 1,
                            };
                            let ixc = &t.indexes[*ix].columns;
                            nd.iter()
                                .enumerate()
                                .filter(|(_, n)| **n)
                                .map(|(col, _)| {
                                    ixc.iter().position(|&c| c == col).filter(|&k| k < fixed)?;
                                    (!matches!(t.columns[col].ty, DataType::Text | DataType::Json | DataType::Blob)).then_some(col)
                                })
                                .collect()
                        }
                        _ => None,
                    };
                    if fill.is_none() && !hint.force {
                        p = crate::executor::prefer_scan(&mut self.pager, t, p);
                    }
                    // 読む時点があるとき：索引は今の版しか持たないので、全件を（終わった版も）読んで見える版を数える
                    let (p, fill) = if snap != 0 { (Plan::Full, None) } else { (p, fill) };
                    notes.push(format!("{}（読みながら集計する。行を溜めない）", describe_plan(t, &p)));
                    match fill {
                        Some(fill) => crate::executor::visit_index_only(&mut self.pager, t, &p, &fill, &mut |vals| agg.push(vals, None))?,
                        None => crate::executor::visit_need(&mut self.pager, t, &p, need, &mut |vals| {
                            if let Some(c) = &c
                                && !is_true(&eval(c, &Ctx::row(scope, &vals, None))?)
                            {
                                return Ok(());
                            }
                            agg.push(vals, None)
                        })?,
                    }
                    if let Some(ns) = self.notes.as_mut() {
                        ns.extend(notes);
                    }
                    return agg.finish(None);
                }
            }
        }
        let mut loaded: Vec<Rows> = Vec::with_capacity(n);
        for (j, src) in srcs.iter_mut().enumerate() {
            let cond = and_all(std::mem::take(&mut pushed[j]));
            // ORDER BY ... LIMIT：1 つの表で、並べ方が表の列だけで決まるなら、
            // 並べる列と条件の列だけを読んで先頭の件数を決め、その行だけを全部読む
            let topk = if n == 1
                && fast
                && rest.is_empty()
                && (crate::executor::SNAPSHOT.with(|v| v.get()) == 0 || self.session.txn.rows.is_empty())
                && s.group_by.is_empty()
                && s.having.is_none()
                && s.windows.is_empty()
                && !s.distinct
                && s.compound.is_empty()
                && !s.order_by.is_empty()
                && !s.items.iter().any(|it| matches!(it, SelectItem::Expr { expr, .. } if expr.has_aggregate() || expr.has_window()))
                && s.order_by.iter().all(|(e, _)| !e.has_aggregate() && !e.has_subquery() && !e.has_window() && refs_only(e, &src.scope))
            {
                s.limit.map(|l| l.saturating_add(s.offset)).filter(|&k| k <= 10_000)
            } else {
                None
            };
            // ORDER BY の無い LIMIT（範囲の条件だけ）：インデックスの範囲を順に読んで k 件で止める
            let limit_only = if n == 1
                && fast
                && rest.is_empty()
                && (crate::executor::SNAPSHOT.with(|v| v.get()) == 0 || self.session.txn.rows.is_empty())
                && s.group_by.is_empty()
                && s.having.is_none()
                && s.windows.is_empty()
                && !s.distinct
                && s.compound.is_empty()
                && s.order_by.is_empty()
                && !s.items.iter().any(|it| matches!(it, SelectItem::Expr { expr, .. } if expr.has_aggregate() || expr.has_window()))
            {
                s.limit.map(|l| l.saturating_add(s.offset)).filter(|&k| k <= 10_000)
            } else {
                None
            };
            let mut cond_applied = false;
            let rows: Rows = match &mut src.data {
                SrcData::Table { ti, ver } => {
                    let ti = *ti;
                    // 主キーの列は、REPEATABLE READ で自分の書いた行を見分けるのに使うので読む
                    let mine_filter = crate::executor::SNAPSHOT.with(|v| v.get()) != 0 && !self.session.txn.rows.is_empty();
                    if let (true, Some(nd), Some(pk)) = (mine_filter, needs[j].as_mut(), self.catalog.tables[ti].primary()) {
                        for &c in &pk.columns {
                            if let Some(x) = nd.get_mut(c) {
                                *x = true;
                            }
                        }
                    }
                    let need = needs[j].as_deref();
                    // REPEATABLE READ で、見る時点より後に変わった表：インデックスには古い版が無いので全件を読む
                    let snap = crate::executor::SNAPSHOT.with(|v| v.get());
                    let stale = snap != 0
                        && self.table_commits.get(&self.catalog.tables[ti].name.to_lowercase()).is_some_and(|&t| t > snap);
                    let ft_rows = if !stale && matches!(ver, Version::Current) && !self.catalog.tables[ti].fulltext.is_empty() {
                        let n0 = self.notes.as_ref().map(|n| n.len());
                        // 候補が多くてもメモリに並べすぎないよう、読みながら絞る：
                        // 1 つの表だけの問い合わせなら、後で使う列（WHERE 以外）だけ残し、並べ替え・集計が無ければ LIMIT 件で止める
                        let simple = n == 1 && !self.rowid_mode && !s.locking && !mine_filter && s.windows.is_empty() && s.compound.is_empty();
                        let keep_cols: Option<Vec<bool>> = if simple && s.items.iter().all(|it| matches!(it, SelectItem::Expr { .. })) {
                            let mut refs = Vec::new();
                            let mut ok = true;
                            for e in s.exprs().into_iter().chain(rest.iter()) {
                                ok &= col_refs(e, &src.scope, &mut refs).is_ok();
                            }
                            ok.then(|| (0..src.scope.cols.len()).map(|k| refs.contains(&k)).collect())
                        } else {
                            None
                        };
                        let stop = if simple
                            && rest.is_empty()
                            && s.group_by.is_empty()
                            && s.having.is_none()
                            && !s.distinct
                            && s.order_by.is_empty()
                            && !s.items.iter().any(|it| matches!(it, SelectItem::Expr { expr, .. } if expr.has_aggregate() || expr.has_window()))
                        {
                            s.limit.map(|l| l.saturating_add(s.offset) as usize)
                        } else {
                            None
                        };
                        let scope = src.scope.clone();
                        let r = self.match_rows(ti, cond.as_ref(), &scope, keep_cols.as_deref(), stop)?;
                        if r.is_some() {
                            cond_applied = true;
                        }
                        if let (Some(n0), Some(ns)) = (n0, &mut self.notes) {
                            notes.extend(ns.drain(n0..));
                        }
                        r
                    } else {
                        None
                    };
                    let t = &self.catalog.tables[ti];
                    let vrows = match ver {
                        Version::Current if ft_rows.is_some() => ft_rows.unwrap(),
                        Version::Current if stale => {
                            // 見る時点より後に変わった表：主キーで引けるなら、今の版と終わった版の両方から探す
                            let p = plan(t, cond.as_ref());
                            match crate::executor::fetch_versions(&mut self.pager, t, &p, ver)? {
                                Some(r) => {
                                    notes.push(format!("{}（履歴のインデックスも見る）", describe_plan(t, &p)));
                                    r
                                }
                                None => {
                                    notes.push(format!("テーブル {} を全件読む（見る時点より後に変わったため）", t.name));
                                    scan_versions(&mut self.pager, t, ver)?
                                }
                            }
                        }
                        Version::Current => {
                            let mut p = plan_hinted(t, cond.as_ref(), &src.hint);
                            // 確定していない版が無ければ、索引の中身 = 見える今の版
                            let clean = if self.pager.is_readonly() { !self.pager.pending() } else { self.txns.active.is_empty() };
                            // 索引だけで答えられるか：使う列が、索引の = で決まる文字以外の列だけ
                            let fixed = match &p {
                                Plan::Index { eq, .. } => eq.len(),
                                Plan::In { .. } => 1,
                                Plan::Full => 0,
                            };
                            let fill: Option<Vec<usize>> = match (&p, need) {
                                (Plan::Index { ix, .. } | Plan::In { ix, .. }, Some(nd)) if fast && clean => {
                                    let ixc = &t.indexes[*ix].columns;
                                    nd.iter()
                                        .enumerate()
                                        .filter(|(_, n)| **n)
                                        .map(|(col, _)| {
                                            ixc.iter().position(|&c| c == col).filter(|&k| k < fixed)?;
                                            (!matches!(t.columns[col].ty, DataType::Text | DataType::Json | DataType::Blob)).then_some(col)
                                        })
                                        .collect()
                                }
                                _ => None,
                            };
                            // ORDER BY がインデックスの左の列と同じ向きなら、インデックスの順に読んで先頭 k 件で止める
                            let mut ordered: Option<Vec<crate::executor::VRow>> = None;
                            let by_limit = match (&p, limit_only) {
                                (Plan::Index { ix, eq, lo: Some(_), .. }, Some(k))
                                    if eq.is_empty()
                                        && !src.hint.force
                                        && !matches!(t.columns[t.indexes[*ix].columns[0]].ty, DataType::Text | DataType::Json | DataType::Blob | DataType::Real) =>
                                {
                                    Some((k, (*ix, false)))
                                }
                                _ => None,
                            };
                            let want = match (topk, order_index(t, &s.order_by)) {
                                (Some(k), Some(o)) => Some((k, o)),
                                _ => by_limit,
                            };
                            if let Some((k, (oix, odesc))) = want {
                                let k = k as usize;
                                let seek = match &p {
                                    Plan::Index { ix, eq, lo, hi } if *ix == oix && eq.is_empty() => {
                                        if odesc { hi.as_ref().map(|(v, _)| v.clone()) } else { lo.as_ref().map(|(v, _)| v.clone()) }
                                    }
                                    _ => None,
                                };
                                let scope = &src.scope;
                                let c = cond.as_ref().map(|c| crate::eval::bind(c, scope));
                                let mut got = Vec::new();
                                if k > 0 {
                                    // 条件で行がなかなか見つからないときは、いつもの読み方に戻す
                                    let done = crate::executor::walk_index_ordered(&mut self.pager, t, oix, odesc, seek.as_ref(), None, 2000 + 50 * k, &mut |r| {
                                        if let Some(c) = &c
                                            && !is_true(&eval(c, &Ctx::row(scope, &r.vals, None))?)
                                        {
                                            return Ok(true);
                                        }
                                        got.push(r);
                                        Ok(got.len() < k)
                                    })?;
                                    if done {
                                        ordered = Some(got);
                                    }
                                } else {
                                    ordered = Some(got);
                                }
                                if ordered.is_some() {
                                    notes.push(format!("インデックス {} の順に読み、先頭 {k} 件で止める", t.indexes[oix].name));
                                }
                            }
                            let covered = fill.is_some() && cond.as_ref().is_some_and(|c| crate::executor::plan_covers(t, &p, c));
                            if !covered && !src.hint.force {
                                p = crate::executor::prefer_scan(&mut self.pager, t, p);
                            }
                            if ordered.is_none() {
                                notes.push(describe_plan(t, &p));
                            }
                            match (&p, &cond) {
                                _ if ordered.is_some() => {
                                    cond_applied = true;
                                    ordered.take().unwrap_or_default()
                                }
                                (Plan::Index { .. } | Plan::In { .. }, Some(c)) if fill.is_some() && crate::executor::plan_covers(t, &p, c) => {
                                    cond_applied = true;
                                    notes.push("（索引の中身だけで答える）".into());
                                    crate::executor::index_only_rows(&mut self.pager, t, &p, fill.as_deref().unwrap_or(&[]))?
                                }
                                (Plan::Full, _) if topk.is_some() => {
                                    cond_applied = true;
                                    let scope = &src.scope;
                                    let order: Vec<Expr> = s.order_by.iter().map(|(e, _)| crate::eval::bind(e, scope)).collect();
                                    let desc: Vec<bool> = s.order_by.iter().map(|(_, d)| *d).collect();
                                    let c = cond.as_ref().map(|c| crate::eval::bind(c, scope));
                                    let mut refs = Vec::new();
                                    for e in s.order_by.iter().map(|(e, _)| e).chain(cond.iter()) {
                                        col_refs(e, scope, &mut refs)?;
                                    }
                                    let mut sel = vec![false; t.columns.len()];
                                    for r in refs {
                                        if let Some(x) = sel.get_mut(r) {
                                            *x = true;
                                        }
                                    }
                                    // 候補：(並べるキー, 比べる形の文字, 読んだ順, 行の位置)。2k 件たまったら k 件に絞る
                                    let k = topk.unwrap_or(0) as usize;
                                    type Cand = (Vec<Value>, Vec<Option<String>>, usize, crate::heap::RowId);
                                    let cmp = |a: &Cand, b: &Cand| -> Ordering {
                                        for (i, d) in desc.iter().enumerate() {
                                            let o = match (&a.1[i], &b.1[i]) {
                                                (Some(x), Some(y)) => x.cmp(y),
                                                _ => sort_cmp(&a.0[i], &b.0[i]),
                                            };
                                            let o = if *d { o.reverse() } else { o };
                                            if o != Ordering::Equal {
                                                return o;
                                            }
                                        }
                                        a.2.cmp(&b.2)
                                    };
                                    let mut cands: Vec<Cand> = Vec::new();
                                    let mut seq = 0usize;
                                    if k > 0 {
                                        crate::executor::scan_visit(&mut self.pager, t, Some(&sel), &mut |rid, vals| {
                                            if let Some(c) = &c
                                                && !is_true(&eval(c, &Ctx::row(scope, &vals, None))?)
                                            {
                                                return Ok(());
                                            }
                                            let keys = order.iter().map(|e| eval(e, &Ctx::row(scope, &vals, None))).collect::<Result<Vec<_>>>()?;
                                            let folded = keys.iter().map(|v| if let Value::Text(s) = v { Some(crate::value::fold(s)) } else { None }).collect();
                                            cands.push((keys, folded, seq, rid));
                                            seq += 1;
                                            if cands.len() >= 2 * k.max(16) {
                                                cands.select_nth_unstable_by(k - 1, cmp);
                                                cands.truncate(k);
                                            }
                                            Ok(())
                                        })?;
                                    }
                                    cands.sort_unstable_by(cmp);
                                    cands.truncate(k);
                                    // 元の順に戻す（同じ値どうしの順を、普通に読んだときと同じにする）
                                    cands.sort_unstable_by_key(|c| c.2);
                                    notes.push(format!("（並べる列だけ読んで先頭 {k} 件を選ぶ）"));
                                    let mut out = Vec::with_capacity(cands.len());
                                    for (_, _, _, rid) in cands {
                                        if let Some(b) = crate::heap::get(&mut self.pager, rid)? {
                                            let (since, until) = (i64::from_le_bytes(b[0..8].try_into().unwrap()), i64::from_le_bytes(b[8..16].try_into().unwrap()));
                                            out.push(crate::executor::VRow { rid, since, until, vals: crate::executor::version_vals(&mut self.pager, t, &b, need)? });
                                        }
                                    }
                                    out
                                }
                                // 全件を読むとき：読みながら条件で絞る（合わない行を並べない）
                                (Plan::Full, Some(c)) if fast => {
                                    cond_applied = true;
                                    let scope = &src.scope;
                                    let c = &crate::eval::bind(c, scope);
                                    crate::executor::scan_select(&mut self.pager, t, &Version::Current, need, &mut |vals| {
                                        Ok(is_true(&eval(c, &Ctx::row(scope, vals, None))?))
                                    })?
                                }
                                // 条件が索引で探す条件そのものなら、読んだ行で確かめ直さない
                                (Plan::Index { .. } | Plan::In { .. }, Some(c)) if crate::executor::plan_covers(t, &p, c) => {
                                    cond_applied = true;
                                    crate::executor::fetch_need(&mut self.pager, t, &p, need)?
                                }
                                _ => crate::executor::fetch_need(&mut self.pager, t, &p, need)?,
                            }
                        }
                        v => {
                            let p = plan(t, cond.as_ref());
                            match crate::executor::fetch_versions(&mut self.pager, t, &p, v)? {
                                Some(r) => {
                                    notes.push(format!("{}（履歴のインデックスも見る）", describe_plan(t, &p)));
                                    r
                                }
                                None => {
                                    notes.push(format!("テーブル {} を履歴も含めて全件読む", t.name));
                                    scan_versions(&mut self.pager, t, v)?
                                }
                            }
                        }
                    };
                    // REPEATABLE READ：自分が書いた行は、見る時点の古い版を見せない（自分の版だけ）
                    let vrows = if snap != 0 && !self.session.txn.rows.is_empty() {
                        let tn = self.catalog.tables[ti].name.to_lowercase();
                        let mine: HashSet<&[u8]> = self.session.txn.rows.iter().filter(|(n, _)| *n == tn).map(|(_, k)| k.as_slice()).collect();
                        match (mine.is_empty(), self.catalog.tables[ti].primary()) {
                            (false, Some(pk)) => {
                                let cols = pk.columns.clone();
                                vrows.into_iter().filter(|r| r.since < 0 || !mine.contains(crate::executor::key_prefix(&r.vals, &cols).as_slice())).collect()
                            }
                            _ => vrows,
                        }
                    } else {
                        vrows
                    };
                    let rowid = self.rowid_mode;
                    let mut out = Vec::with_capacity(vrows.len());
                    for r in vrows {
                        let id = ((r.rid.page as i64) << 16) | r.rid.slot as i64;
                        let rid = r.rid;
                        let mut v = if history { ext_values(&r) } else { r.vals };
                        if rowid {
                            v.push(Value::Int(id));
                        }
                        // FOR UPDATE・FOR SHARE：条件に合う行を押さえる（ほかのトランザクションが使っていれば待つ）
                        if s.locking && cond.as_ref().is_none_or(|c| eval(c, &Ctx::row(&src.scope, &v, None)).is_ok_and(|x| is_true(&x))) {
                            if s.share {
                                self.share_row(ti, rid)?;
                            } else {
                                self.lock_row(ti, rid)?;
                            }
                        }
                        out.push(v);
                    }
                    out
                }
                SrcData::Rows(r) => {
                    notes.push(format!("{} を読む（サブクエリ・WITH）", src.alias));
                    std::mem::take(r)
                }
                SrcData::Lateral(_) => Vec::new(),
            };
            let rows = match &cond {
                None => rows,
                Some(_) if cond_applied => rows,
                Some(c) => {
                    let c = &crate::eval::bind(c, &src.scope);
                    let mut kept = Vec::new();
                    for r in rows {
                        if is_true(&eval(c, &Ctx::row(&src.scope, &r, None))?) {
                            kept.push(r);
                        }
                    }
                    kept
                }
            };
            loaded.push(rows);
        }

        // 6 の準備（残りの条件・サブクエリが要るか）
        let rest = and_all(rest);
        let needs_sub = s.exprs().iter().any(|e| e.has_subquery()) || rest.as_ref().is_some_and(|e| e.has_subquery());
        // 結合して集計するとき：最後の結合の結果を溜めずに、そのまま逐次集計に流す
        let final_scope = srcs.iter().fold(Scope::default(), |a, s| a.concat(&s.scope));
        let mut stream = if n >= 2 && !needs_sub && !srcs.iter().any(|x| matches!(x.data, SrcData::Lateral(_))) {
            StreamAgg::new(&s, &final_scope, rest.clone())?
        } else {
            None
        };

        // 5. 結合
        let mut scope = Scope::default();
        let mut rows: Rows = vec![Vec::new()];
        for (j, right) in loaded.into_iter().enumerate() {
            let src = &mut srcs[j];
            let kind = if src.join == JoinKind::Inner && src.on.is_none() { JoinKind::Cross } else { src.join };
            if let SrcData::Lateral(ls) = &src.data {
                if matches!(kind, JoinKind::Right | JoinKind::Full) {
                    return exec_err(format!("{} には RIGHT JOIN・FULL JOIN は使えません（LEFT JOIN か , で）", src.alias));
                }
                let ls = ls.clone();
                rows = self.lateral_join(&scope, rows, &src.scope, &ls, kind, src.on.take())?;
                notes.push(format!("{} を左の行ごとに作る", src.alias));
            } else if j == 0 {
                rows = right;
            } else if j + 1 == n
                && let Some(agg) = stream.as_mut()
            {
                let mut note = String::new();
                join_into(&scope, std::mem::take(&mut rows), &src.scope, right, kind, src.on.take(), &mut note, &mut |r| agg.push(r, None))?;
                notes.push(format!("{} と結合：{note}（結果を溜めずに集計する）", src.alias));
            } else {
                let mut note = String::new();
                rows = join(&scope, rows, &src.scope, right, kind, src.on.take(), &mut note)?;
                notes.push(format!("{} と結合：{note}", src.alias));
            }
            scope = scope.concat(&src.scope);
        }
        if let Some(ns) = &mut self.notes {
            ns.extend(notes);
        }
        if let Some(agg) = stream {
            return agg.finish(None);
        }

        // 6. 残り（外側の列を参照するサブクエリはここで行ごとに動かす）
        self.with_sub(needs_sub, |sub| finish(&s, &scope, rows, rest, sub))
    }

    /// MATCH (列) AGAINST (語) を、FULLTEXT インデックスから語の重みを求めた __MATCH にする
    /// __MATCH(モード, 重み, 表の番号, インデックスの番号, 語, 列...)
    fn resolve_match(&mut self, e: &mut Expr) -> Result<()> {
        let Expr::Function { args, .. } = e else { return Ok(()) };
        let boolean = matches!(&args[0], Expr::Literal(Value::Text(m)) if m == "BOOLEAN");
        let q = eval(&args[1], &Ctx::none()).map_err(|_| DbError::Exec("AGAINST の中は定数にしてください（列は使えません）".into()))?;
        let mut names = Vec::new();
        let mut qual = None;
        for c in &args[2..] {
            match c {
                Expr::Column { table, name } => {
                    names.push(name.clone());
                    if let Some(t) = table {
                        qual = Some(t.clone());
                    }
                }
                _ => return exec_err("MATCH の中には列を書いてください"),
            }
        }
        // 列の並びに合う FULLTEXT インデックスを持つ表を探す
        let mut hits = Vec::new();
        for (ti, t) in self.catalog.tables.iter().enumerate() {
            if qual.as_ref().is_some_and(|q| !q.eq_ignore_ascii_case(&t.name)) && self.catalog.find(qual.as_deref().unwrap_or("")).is_some() {
                continue;
            }
            let cols: Option<Vec<usize>> = names.iter().map(|n| t.col_index(n)).collect();
            if let Some(cols) = cols
                && let Some(k) = crate::fulltext::find_index(t, &cols)
            {
                hits.push((ti, k));
            }
        }
        let (ti, k) = match hits.as_slice() {
            [one] => (one.0 as i64, one.1 as i64),
            [] if !boolean => {
                crate::fulltext::not_found(&names.join(", "))?;
                unreachable!()
            }
            _ => (-1, -1),
        };
        let text = if q.is_null() { String::new() } else { q.to_string() };
        let terms = crate::fulltext::parse_query(&text, boolean);
        let weights = if ti >= 0 {
            let f = self.catalog.tables[ti as usize].fulltext[k as usize].clone();
            crate::fulltext::weights(&mut self.pager, &f, &terms)?
        } else {
            HashMap::new()
        };
        let mut new_args = vec![
            args[0].clone(),
            Expr::Literal(Value::Text(crate::fulltext::encode_weights(&weights))),
            Expr::Literal(Value::Int(ti)),
            Expr::Literal(Value::Int(k)),
            Expr::Literal(Value::Text(text)),
        ];
        new_args.extend(args[2..].iter().cloned());
        *e = Expr::Function { name: "__MATCH".into(), args: new_args, star: false, distinct: false };
        Ok(())
    }

    /// WHERE の __MATCH から、FULLTEXT インデックスで当たりうる行だけを読む（None は使えない）
    /// FULLTEXT の候補の行を読む。読みながら cond を当て（合わない行は残さない）、keep_cols が false の列は空にし、
    /// stop 件そろったら止める（候補が多いときに、全部の行を全部の列ごとメモリに並べない）
    fn match_rows(
        &mut self,
        ti: usize,
        cond: Option<&Expr>,
        scope: &Scope,
        keep_cols: Option<&[bool]>,
        stop: Option<usize>,
    ) -> Result<Option<Vec<crate::executor::VRow>>> {
        let Some(c) = cond else { return Ok(None) };
        let mut conj = Vec::new();
        split_and(c.clone(), &mut conj);
        for x in &conj {
            let m = match x {
                Expr::Function { name, args, .. } if name == "__MATCH" => args,
                Expr::Binary { op: BinaryOp::Gt, left, right } if matches!(&**right, Expr::Literal(Value::Int(0))) => match &**left {
                    Expr::Function { name, args, .. } if name == "__MATCH" => args,
                    _ => continue,
                },
                _ => continue,
            };
            let (Expr::Literal(Value::Int(t)), Expr::Literal(Value::Int(k))) = (&m[2], &m[3]) else { continue };
            if *t != ti as i64 || *k < 0 {
                continue;
            }
            let boolean = matches!(&m[0], Expr::Literal(Value::Text(s)) if s == "BOOLEAN");
            let text = match &m[4] {
                Expr::Literal(Value::Text(s)) => s.clone(),
                _ => continue,
            };
            let q = crate::fulltext::Query { terms: crate::fulltext::parse_query(&text, boolean), weights: HashMap::new() };
            let f = self.catalog.tables[ti].fulltext[*k as usize].clone();
            let Some(rids) = crate::fulltext::candidates(&mut self.pager, &f, &q)? else { continue };
            let name = self.catalog.tables[ti].name.clone();
            if let Some(ns) = &mut self.notes {
                ns.push(format!("FULLTEXT インデックス {} で {name} の候補 {} 行を読む", f.name, rids.len()));
            }
            let bound = crate::eval::bind(c, scope);
            let mut out = Vec::new();
            for r in rids {
                crate::executor::check_interrupt()?;
                let Some(mut v) = self.current_row(ti, r)? else { continue };
                if !is_true(&eval(&bound, &Ctx::row(scope, &v.vals, None))?) {
                    continue;
                }
                if let Some(k) = keep_cols {
                    for (i, x) in v.vals.iter_mut().enumerate() {
                        if !k.get(i).copied().unwrap_or(true) {
                            *x = Value::Null;
                        }
                    }
                }
                out.push(v);
                if stop.is_some_and(|k| out.len() >= k) {
                    break;
                }
            }
            return Ok(Some(out));
        }
        Ok(None)
    }

    /// LATERAL・JSON_TABLE：左の行ごとに右の行を作ってつなぐ
    fn lateral_join(&mut self, lscope: &Scope, left: Rows, rscope: &Scope, src: &Source, kind: JoinKind, on: Option<Expr>) -> Result<Rows> {
        let combined = lscope.concat(rscope);
        let rn = rscope.cols.len();
        let mut cache: HashMap<Vec<u8>, Rows> = HashMap::new();
        let mut out = Vec::new();
        for l in left {
            crate::executor::check_interrupt()?;
            let right: Rows = match src {
                Source::JsonTable(jt) => {
                    let doc = eval(&jt.expr, &Ctx::row(lscope, &l, None))?;
                    crate::jsontable::rows(&doc, jt)?
                }
                Source::Lateral(q) => {
                    let mut q2 = (**q).clone();
                    let mut used = Vec::new();
                    self.bind_outer(&mut q2, lscope, &l, &mut Vec::new(), &mut used)?;
                    let key = cache_key(&used);
                    match cache.get(&key) {
                        Some(r) => r.clone(),
                        None => {
                            let notes = self.notes.take();
                            let r = self.query(q2);
                            self.notes = notes;
                            let rows = r.map_err(wrap_sub)?.1;
                            cache.insert(key, rows.clone());
                            rows
                        }
                    }
                }
                _ => unreachable!(),
            };
            let mut matched = false;
            for r in right {
                let mut row = l.clone();
                row.extend(r);
                if let Some(c) = &on
                    && !is_true(&eval(c, &Ctx::row(&combined, &row, None))?)
                {
                    continue;
                }
                matched = true;
                out.push(row);
            }
            if !matched && kind == JoinKind::Left {
                let mut row = l;
                row.extend(vec![Value::Null; rn]);
                out.push(row);
            }
        }
        Ok(out)
    }

    // ---------- サブクエリ ----------

    /// 外側の列を参照しないサブクエリを実行して値に置き換える
    pub(crate) fn resolve_subqueries(&mut self, e: &mut Expr, scope: &Scope) -> Result<()> {
        if matches!(e, Expr::Function { name, .. } if name == "MATCH") {
            return self.resolve_match(e);
        }
        let q = match e {
            Expr::Subquery(q) | Expr::Exists(q) => q,
            Expr::InSubquery { query, .. } => query,
            _ => {
                for c in e.children_mut() {
                    self.resolve_subqueries(c, scope)?;
                }
                return Ok(());
            }
        };
        let mut probe = (**q).clone();
        let mut used = Vec::new();
        let dummy = vec![Value::Null; scope.cols.len()];
        self.bind_outer(&mut probe, scope, &dummy, &mut Vec::new(), &mut used)?;
        if !used.is_empty() {
            // 外側の列を参照している → 行ごとに実行する
            if let Expr::InSubquery { expr, .. } = e {
                self.resolve_subqueries(expr, scope)?;
            }
            return Ok(());
        }
        let old = std::mem::replace(e, Expr::Literal(Value::Null));
        *e = match old {
            Expr::Subquery(q) => Expr::Literal(scalar(self.sub_rows(std::sync::Arc::unwrap_or_clone(q))?)?),
            Expr::Exists(q) => Expr::Literal(Value::Bool(!self.sub_rows(std::sync::Arc::unwrap_or_clone(q))?.is_empty())),
            Expr::InSubquery {
                expr,
                query,
                negated,
                quant,
            } => {
                let mut ex = *expr;
                self.resolve_subqueries(&mut ex, scope)?;
                let list = first_column(self.sub_rows(std::sync::Arc::unwrap_or_clone(query))?)?;
                match quant {
                    None => Expr::InList {
                        expr: Box::new(ex),
                        list: list.into_iter().map(Expr::Literal).collect(),
                        negated,
                    },
                    Some((op, all)) => {
                        let mut args = vec![ex, Expr::Literal(Value::Text(op.to_string())), Expr::Literal(Value::Bool(all))];
                        args.extend(list.into_iter().map(Expr::Literal));
                        Expr::Function {
                            name: "__QUANT".into(),
                            args,
                            star: false,
                            distinct: false,
                        }
                    }
                }
            }
            _ => unreachable!(),
        };
        Ok(())
    }

    /// 外側の列を参照するサブクエリを、1 回の実行で済む形に直せるか調べて準備する
    fn decorrelate(&mut self, q: &Select, outer: &Scope) -> Result<Option<Decor>> {
        // 完全に一致で比べる設定では、比べる形のキーで引く準結合は使わない（行ごとに実行する）
        if crate::eval::exact_mode() {
            return Ok(None);
        }
        if !q.compound.is_empty()
            || !q.with.is_empty()
            || q.limit.is_some()
            || q.offset > 0
            || q.having.is_some()
            || !q.group_by.is_empty()
        {
            return Ok(None);
        }
        let Some(w) = q.where_.clone() else { return Ok(None) };
        let inner = self.scope_of_from(&q.from, &[]);
        let dummy = vec![Value::Null; outer.cols.len()];
        let refs_outer = |db: &Database, e: &Expr| -> Result<bool> {
            let mut e = e.clone();
            let mut used = Vec::new();
            db.bind_expr(&mut e, outer, &dummy, &mut vec![inner.clone()], &mut used)?;
            Ok(!used.is_empty())
        };
        let mut conj = Vec::new();
        split_and(w, &mut conj);
        let (mut inner_keys, mut outer_keys, mut rest) = (Vec::new(), Vec::new(), Vec::new());
        for c in conj {
            if !refs_outer(self, &c)? {
                rest.push(c);
                continue;
            }
            let Expr::Binary { op: BinaryOp::Eq, left, right } = &c else { return Ok(None) };
            let (lo, ro) = (refs_outer(self, left)?, refs_outer(self, right)?);
            let only_inner = |e: &Expr| refs_only(e, &inner);
            if !lo && ro && only_inner(left) && !left.has_subquery() {
                inner_keys.push((**left).clone());
                outer_keys.push((**right).clone());
            } else if lo && !ro && only_inner(right) && !right.has_subquery() {
                inner_keys.push((**right).clone());
                outer_keys.push((**left).clone());
            } else {
                return Ok(None);
            }
        }
        // 外側の式は外側の列だけでできていること
        if outer_keys.iter().any(|e| !refs_only(e, outer) || e.has_subquery()) {
            return Ok(None);
        }
        let mut q2 = q.clone();
        q2.where_ = and_all(rest);
        // ほかの場所（列・ON・ORDER BY・入れ子のサブクエリ）で外側を参照していたら諦める
        let mut probe = q2.clone();
        let mut used = Vec::new();
        self.bind_outer(&mut probe, outer, &dummy, &mut Vec::new(), &mut used)?;
        if !used.is_empty() {
            return Ok(None);
        }
        let aggregate = q2.items.iter().any(|it| matches!(it, SelectItem::Expr { expr, .. } if expr.has_aggregate()));
        let nk = inner_keys.len();
        let mut keyed = q2.clone();
        let mut items: Vec<SelectItem> = inner_keys
            .iter()
            .map(|e| SelectItem::Expr { expr: e.clone(), alias: None })
            .collect();
        items.append(&mut keyed.items);
        keyed.items = items;
        let empty = if aggregate {
            keyed.group_by = inner_keys.clone();
            // 当たる行が無いときの集計結果（COUNT は 0、SUM は NULL など）
            let mut none = q2.clone();
            none.where_ = Some(Expr::Literal(Value::Bool(false)));
            self.query(none)?.1
        } else {
            Vec::new()
        };
        let notes = self.notes.take();
        let res = self.query(keyed);
        self.notes = notes;
        let (_, rows) = res?;
        let mut map: HashMap<Vec<u8>, Rows> = HashMap::new();
        for mut r in rows {
            let rest = r.split_off(nk);
            if let Some(k) = join_key(&r) {
                map.entry(k).or_default().push(rest);
            }
        }
        if let Some(ns) = &mut self.notes {
            ns.push(format!(
                "外側の列を参照するサブクエリを準結合に直した（{}）",
                inner_keys.iter().zip(&outer_keys).map(|(a, b)| format!("{a} = {b}")).collect::<Vec<_>>().join(" AND ")
            ));
        }
        Ok(Some(Decor { outer_keys, map, empty }))
    }

    fn sub_rows(&mut self, q: Select) -> Result<Rows> {
        self.query(q).map(|(_, r)| r).map_err(wrap_sub)
    }

    /// サブクエリの中の「外側の列」を値に置き換える。置き換えた値は used に入る。
    pub(crate) fn bind_outer(
        &self,
        q: &mut Select,
        outer: &Scope,
        row: &[Value],
        inner: &mut Vec<Scope>,
        used: &mut Vec<Value>,
    ) -> Result<()> {
        let local: Vec<(String, Vec<String>)> = q
            .with
            .iter()
            .map(|c| (c.name.clone(), c.columns.clone().unwrap_or_else(|| self.headers_of(&c.query, &[]))))
            .collect();
        for c in &mut q.with {
            self.bind_outer(&mut c.query, outer, row, inner, used)?;
        }
        for f in &mut q.from {
            if let Source::Subquery(sq) = &mut f.source {
                self.bind_outer(sq, outer, row, inner, used)?;
            }
        }
        inner.push(self.scope_of_from(&q.from, &local));
        for f in &mut q.from {
            match &mut f.source {
                Source::Lateral(sq) => self.bind_outer(sq, outer, row, inner, used)?,
                Source::JsonTable(jt) => self.bind_expr(&mut jt.expr, outer, row, inner, used)?,
                _ => {}
            }
        }
        for e in q.exprs_mut() {
            self.bind_expr(e, outer, row, inner, used)?;
        }
        inner.pop();
        for (_, _, p) in &mut q.compound {
            self.bind_outer(p, outer, row, inner, used)?;
        }
        Ok(())
    }

    fn bind_expr(
        &self,
        e: &mut Expr,
        outer: &Scope,
        row: &[Value],
        inner: &mut Vec<Scope>,
        used: &mut Vec<Value>,
    ) -> Result<()> {
        match e {
            Expr::Column { table, name } => {
                if inner.iter().any(|s| s.has(table.as_deref(), name)) {
                    return Ok(());
                }
                if let Ok(i) = outer.find(table.as_deref(), name) {
                    used.push(row[i].clone());
                    *e = Expr::Literal(row[i].clone());
                }
                Ok(())
            }
            Expr::Subquery(q) | Expr::Exists(q) => self.bind_outer(std::sync::Arc::make_mut(q), outer, row, inner, used),
            Expr::InSubquery { expr, query, .. } => {
                self.bind_expr(expr, outer, row, inner, used)?;
                self.bind_outer(std::sync::Arc::make_mut(query), outer, row, inner, used)
            }
            _ => {
                for c in e.children_mut() {
                    self.bind_expr(c, outer, row, inner, used)?;
                }
                Ok(())
            }
        }
    }

    /// FROM に並んだ表の列（実行せずに分かる範囲で）
    fn scope_of_from(&self, from: &[FromItem], local: &[(String, Vec<String>)]) -> Scope {
        let mut scope = Scope::default();
        for f in from {
            let (alias, names): (String, Vec<String>) = match &f.source {
                Source::Table { name, .. } => {
                    let alias = f.alias.clone().unwrap_or_else(|| name.clone());
                    let names = if let Some((_, h)) = local.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
                        h.clone()
                    } else if let Some(c) = self.ctes.iter().rev().find(|c| c.name.eq_ignore_ascii_case(name)) {
                        c.headers.clone()
                    } else if let Some(vi) = self.catalog.find_view(name) {
                        let v = &self.catalog.views[vi];
                        match (&v.columns, crate::parser::parse(&v.sql).ok().and_then(|mut s| s.pop())) {
                            (Some(c), _) => c.clone(),
                            (None, Some(crate::ast::Statement::Select(q))) => self.headers_of(&q, &[]),
                            _ => Vec::new(),
                        }
                    } else if let Some(ti) = self.catalog.find(name) {
                        let mut v: Vec<String> = self.catalog.tables[ti].columns.iter().map(|c| c.name.clone()).collect();
                        v.push(SINCE.into());
                        v.push(UNTIL.into());
                        v
                    } else {
                        Vec::new()
                    };
                    (alias, names)
                }
                Source::Subquery(q) | Source::Lateral(q) => (f.alias.clone().unwrap_or_default(), self.headers_of(q, local)),
                Source::JsonTable(jt) => {
                    let mut h = Vec::new();
                    crate::jsontable::headers(&jt.columns, &mut h);
                    (f.alias.clone().unwrap_or_default(), h)
                }
            };
            scope = scope.concat(&Scope::named(Some(&alias), names));
        }
        scope
    }

    /// SELECT の列名（実行せずに分かる範囲で。プリペアド文用）
    pub(crate) fn select_headers(&self, q: &Select) -> Vec<String> {
        let local: Vec<(String, Vec<String>)> = q
            .with
            .iter()
            .map(|c| (c.name.clone(), c.columns.clone().unwrap_or_else(|| self.headers_of(&c.query, &[]))))
            .collect();
        self.headers_of(q, &local)
    }

    fn headers_of(&self, q: &Select, local: &[(String, Vec<String>)]) -> Vec<String> {
        let mut out = Vec::new();
        for it in &q.items {
            match it {
                SelectItem::Expr { expr, alias } => out.push(alias.clone().unwrap_or_else(|| header_of(expr))),
                SelectItem::Wildcard => out.extend(
                    self.scope_of_from(&q.from, local)
                        .cols
                        .into_iter()
                        .filter(|c| c.name != SINCE && c.name != UNTIL)
                        .map(|c| c.name),
                ),
                SelectItem::TableWildcard(t) => out.extend(
                    self.scope_of_from(&q.from, local)
                        .cols
                        .into_iter()
                        .filter(|c| c.table.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(t)))
                        .map(|c| c.name),
                ),
            }
        }
        out
    }
}
