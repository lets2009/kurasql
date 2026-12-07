//! 窓関数（ROW_NUMBER・RANK・LAG・SUM(...) OVER (...) など）
//!
//! WHERE・GROUP BY・HAVING の後の行（またはグループ）を PARTITION BY で分け、ORDER BY で並べて、
//! 行ごとに値を計算する。累計（先頭から今の行まで）の集計は 1 行ずつ足していく。
use crate::ast::{Expr, Frame, FrameBound, FrameUnits, WindowSpec, AGGREGATES, WINDOW_ONLY};
use crate::error::{exec_err, Result};
use crate::eval::{eval, value_key, Ctx, Scope, Sub};
use crate::value::{sort_cmp, DataType, Value};
use std::cmp::Ordering;
use std::collections::HashMap;

/// 計算の単位：普通は行、GROUP BY があればグループ
pub(crate) enum Units<'a> {
    Rows(&'a [Vec<Value>]),
    Groups(&'a [Vec<Vec<Value>>]),
}

impl<'a> Units<'a> {
    fn len(&self) -> usize {
        match self {
            Units::Rows(r) => r.len(),
            Units::Groups(g) => g.len(),
        }
    }
    fn ctx<'s>(&self, i: usize, scope: &'a Scope, sub: Sub<'s>) -> Ctx<'a, 's> {
        match self {
            Units::Rows(r) => Ctx::row(scope, &r[i], sub),
            Units::Groups(g) => Ctx::group(scope, &g[i], sub),
        }
    }
}

/// WINDOW 句の名前を使った指定を展開する
pub(crate) fn resolve_spec(spec: &WindowSpec, named: &[(String, WindowSpec)], depth: usize) -> Result<WindowSpec> {
    let Some(base) = &spec.base else { return Ok(spec.clone()) };
    if depth > 10 {
        return exec_err("WINDOW の指定が循環しています");
    }
    let Some((_, b)) = named.iter().find(|(n, _)| n.eq_ignore_ascii_case(base)) else {
        return exec_err(format!("WINDOW {base} がありません"));
    };
    let b = resolve_spec(b, named, depth + 1)?;
    if !spec.partition_by.is_empty() || (!spec.order_by.is_empty() && !b.order_by.is_empty()) {
        return exec_err(format!("WINDOW {base} の PARTITION BY・ORDER BY は上書きできません"));
    }
    Ok(WindowSpec {
        base: None,
        partition_by: b.partition_by,
        order_by: if spec.order_by.is_empty() { b.order_by } else { spec.order_by.clone() },
        frame: spec.frame.clone().or(b.frame),
    })
}

/// 集計する範囲（パーティションの中の位置、両端を含む）。空なら None
fn frame_of(f: Option<&Frame>, has_order: bool, p: usize, m: usize, peer_start: &[usize], peer_end: &[usize]) -> Option<(usize, usize)> {
    let f = match f {
        Some(f) => f.clone(),
        None if has_order => Frame { units: FrameUnits::Range, start: FrameBound::UnboundedPreceding, end: FrameBound::CurrentRow },
        None => return Some((0, m - 1)),
    };
    let (p, m) = (p as i64, m as i64);
    let rows = f.units == FrameUnits::Rows;
    let pos = |b: FrameBound, is_start: bool| -> i64 {
        match b {
            FrameBound::UnboundedPreceding => if is_start { 0 } else { -1 },
            FrameBound::UnboundedFollowing => if is_start { m } else { m - 1 },
            FrameBound::Preceding(k) => p - k as i64,
            FrameBound::Following(k) => p + k as i64,
            FrameBound::CurrentRow if rows => p,
            FrameBound::CurrentRow if is_start => peer_start[p as usize] as i64,
            FrameBound::CurrentRow => peer_end[p as usize] as i64,
        }
    };
    let s = pos(f.start, true).max(0);
    let e = pos(f.end, false).min(m - 1);
    if s > e { None } else { Some((s as usize, e as usize)) }
}

/// 累計を 1 行ずつ足していく
#[derive(Default)]
struct Running {
    count: i64,
    sum: Option<Value>,
    best: Option<Value>,
}

impl Running {
    fn add(&mut self, name: &str, v: &Value) -> Result<()> {
        if v.is_null() {
            return Ok(());
        }
        self.count += 1;
        match name {
            "SUM" | "AVG" => {
                self.sum = Some(match self.sum.take() {
                    None => v.clone(),
                    Some(s) => crate::eval::add_values(s, v.clone())?,
                })
            }
            "MIN" | "MAX" => {
                let take = match &self.best {
                    None => true,
                    Some(b) => {
                        let o = v.compare(b).unwrap_or(Ordering::Equal);
                        if name == "MIN" { o == Ordering::Less } else { o == Ordering::Greater }
                    }
                };
                if take {
                    self.best = Some(v.clone());
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn value(&self, name: &str, rows: i64, star: bool) -> Result<Value> {
        Ok(match name {
            "COUNT" if star => Value::Int(rows),
            "COUNT" => Value::Int(self.count),
            "SUM" => self.sum.clone().unwrap_or(Value::Null),
            "AVG" => match &self.sum {
                None => Value::Null,
                Some(s) => crate::eval::avg_of(s.clone(), self.count)?,
            },
            _ => self.best.clone().unwrap_or(Value::Null),
        })
    }
}

/// 窓関数の値を、単位ごとに計算する
pub(crate) fn compute(func: &Expr, spec: &WindowSpec, scope: &Scope, units: &Units, sub: Sub) -> Result<Vec<Value>> {
    let Expr::Function { name, args, star, distinct } = func else {
        return exec_err("OVER の前には関数を書いてください");
    };
    let name = name.as_str();
    if !WINDOW_ONLY.contains(&name) && !AGGREGATES.contains(&name) {
        return exec_err(format!("{name} は窓関数（OVER）として使えません"));
    }
    let n = units.len();
    let mut part_of: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut parts: Vec<Vec<usize>> = Vec::new();
    let mut okeys: Vec<Vec<Value>> = Vec::with_capacity(n);
    let mut avals: Vec<Vec<Value>> = Vec::with_capacity(n);
    for i in 0..n {
        let c = units.ctx(i, scope, sub);
        let mut pk = Vec::new();
        for e in &spec.partition_by {
            pk.extend(value_key(&eval(e, &c)?));
        }
        let pi = *part_of.entry(pk).or_insert_with(|| {
            parts.push(Vec::new());
            parts.len() - 1
        });
        parts[pi].push(i);
        okeys.push(spec.order_by.iter().map(|(e, _)| eval(e, &c)).collect::<Result<_>>()?);
        avals.push(args.iter().map(|a| eval(a, &c)).collect::<Result<_>>()?);
    }
    let cmp = |a: usize, b: usize| -> Ordering {
        for (k, (_, desc)) in spec.order_by.iter().enumerate() {
            let o = sort_cmp(&okeys[a][k], &okeys[b][k]);
            let o = if *desc { o.reverse() } else { o };
            if o != Ordering::Equal {
                return o;
            }
        }
        Ordering::Equal
    };
    let has_order = !spec.order_by.is_empty();
    let frame = spec.frame.as_ref();
    let int_arg = |i: usize, k: usize, default: i64| -> Result<i64> {
        match avals[i].get(k) {
            None => Ok(default),
            Some(v) => match v.clone().coerce(DataType::Int) {
                Some(Value::Int(x)) if x >= 0 => Ok(x),
                _ => exec_err(format!("{name} の引数 {} は 0 以上の整数にしてください", v.to_sql())),
            },
        }
    };
    // 集計関数を、範囲の行に対して計算するための形（引数を __a0, __a1 ... の列にする）
    let agg_scope = Scope::named(None, (0..args.len()).map(|k| format!("__a{k}")));
    let agg_func = Expr::Function {
        name: name.to_string(),
        args: args
            .iter()
            .enumerate()
            .map(|(k, a)| if matches!(a, Expr::Literal(_)) { a.clone() } else { Expr::col(&format!("__a{k}")) })
            .collect(),
        star: *star,
        distinct: *distinct,
    };
    let runnable = matches!(name, "SUM" | "COUNT" | "AVG" | "MIN" | "MAX") && !distinct;

    let mut out = vec![Value::Null; n];
    for part in &mut parts {
        part.sort_by(|&a, &b| cmp(a, b));
        let m = part.len();
        // 並びが同じ値の行（ピア）のはじめと終わり。ORDER BY が無ければ全部がピア
        let mut peer_start = vec![0; m];
        let mut peer_end = vec![0; m];
        let mut groups = vec![0usize; m];
        let (mut p, mut g) = (0, 0);
        while p < m {
            let mut q = p;
            if has_order {
                while q + 1 < m && cmp(part[q], part[q + 1]) == Ordering::Equal {
                    q += 1;
                }
            } else {
                q = m - 1;
            }
            for r in p..=q {
                peer_start[r] = p;
                peer_end[r] = q;
                groups[r] = g;
            }
            g += 1;
            p = q + 1;
        }
        let mut running = Running::default();
        let mut run_end: Option<usize> = None;
        let mut last: Option<((usize, usize), Value)> = None;
        for p in 0..m {
            let i = part[p];
            let v = match name {
                "ROW_NUMBER" => Value::Int(p as i64 + 1),
                "RANK" => Value::Int(peer_start[p] as i64 + 1),
                "DENSE_RANK" => Value::Int(groups[p] as i64 + 1),
                "PERCENT_RANK" => Value::Real(if m > 1 { peer_start[p] as f64 / (m - 1) as f64 } else { 0.0 }),
                "CUME_DIST" => Value::Real((peer_end[p] + 1) as f64 / m as f64),
                "NTILE" => {
                    let k = int_arg(i, 0, 1)?.max(1) as usize;
                    let (size, extra) = (m / k, m % k);
                    // 先頭の extra 個の組は 1 つ多い
                    let big = extra * (size + 1);
                    Value::Int(if p < big { p / (size + 1) } else { extra + (p - big) / size.max(1) } as i64 + 1)
                }
                "LAG" | "LEAD" => {
                    let off = int_arg(i, 1, 1)? as usize;
                    let target = if name == "LAG" { p.checked_sub(off) } else { Some(p + off).filter(|t| *t < m) };
                    match target {
                        Some(t) => avals[part[t]].first().cloned().unwrap_or(Value::Null),
                        None => avals[i].get(2).cloned().unwrap_or(Value::Null),
                    }
                }
                "FIRST_VALUE" | "LAST_VALUE" | "NTH_VALUE" => match frame_of(frame, has_order, p, m, &peer_start, &peer_end) {
                    None => Value::Null,
                    Some((fs, fe)) => {
                        let t = match name {
                            "FIRST_VALUE" => Some(fs),
                            "LAST_VALUE" => Some(fe),
                            _ => {
                                let k = int_arg(i, 1, 1)?;
                                if k == 0 {
                                    return exec_err("NTH_VALUE の番号は 1 以上にしてください");
                                }
                                Some(fs + k as usize - 1).filter(|t| *t <= fe)
                            }
                        };
                        match t {
                            Some(t) => avals[part[t]].first().cloned().unwrap_or(Value::Null),
                            None => Value::Null,
                        }
                    }
                },
                _ => {
                    // 集計関数
                    let fr = frame_of(frame, has_order, p, m, &peer_start, &peer_end);
                    match fr {
                        None => {
                            let empty: Vec<Vec<Value>> = Vec::new();
                            eval(&agg_func, &Ctx::group(&agg_scope, &empty, None))?
                        }
                        Some(f) if last.as_ref().is_some_and(|(lf, _)| *lf == f) => last.as_ref().unwrap().1.clone(),
                        Some((fs, fe)) if runnable && fs == 0 && run_end.is_none_or(|r| r <= fe) => {
                            let from = run_end.map(|r| r + 1).unwrap_or(0);
                            for q in from..=fe {
                                if let Some(a) = avals[part[q]].first() {
                                    running.add(name, a)?;
                                } else {
                                    running.count += 1;
                                }
                            }
                            run_end = Some(fe);
                            let v = running.value(name, fe as i64 + 1, *star)?;
                            last = Some(((fs, fe), v.clone()));
                            v
                        }
                        Some((fs, fe)) => {
                            let rows: Vec<Vec<Value>> = (fs..=fe).map(|q| avals[part[q]].clone()).collect();
                            let v = eval(&agg_func, &Ctx::group(&agg_scope, &rows, None))?;
                            last = Some(((fs, fe), v.clone()));
                            v
                        }
                    }
                }
            };
            out[i] = v;
        }
    }
    Ok(out)
}

/// 式の中の窓関数を取り出して __win0 などの列に置き換える
pub(crate) fn extract(e: &mut Expr, found: &mut Vec<Expr>) {
    if let Expr::Window { .. } = e {
        let i = found.len();
        found.push(std::mem::replace(e, Expr::col(&format!("__win{i}"))));
        return;
    }
    for c in e.children_mut() {
        extract(c, found);
    }
}
