//! 実行部：追加・更新・削除と、インデックスを使う検索の計画。表の定義は ddl.rs。
//!
//! 行は「版」として保存する：[有効になった時刻 8][終わった時刻 8][値...]
//! 終わった時刻が CURRENT の版が今の行。UPDATE・DELETE は古い版を消さずに終わらせる。
//!
//! 確定していないトランザクションの版は、時刻の代わりに「-トランザクション番号」を書く。
//!   since = -T：T が入れた版（T 以外には見えない）
//!   until = -T：T が終わらせた版（T 以外にはまだ今の行。ほかのトランザクションが触ると T を待つ＝行のロック）
//! 確定のときに -T を確定の時刻に書き換える。取り消しは T の版を消す・戻す。
//! インデックスには今の版（と、確定していないトランザクションが終わらせた版）を入れる。古い版の分は確定のときに消す。
use crate::ast::{BinaryOp, Expr, Insert, InsertSource, Statement};
use crate::btree;
use crate::catalog::{Column, FkAction, ForeignKey, IndexMeta, TableMeta, PRIMARY};
use crate::error::{exec_err, DbError, Result};
use crate::eval::{eval, is_true, Ctx, Scope, ScopeCol};
use crate::heap::{self, RowId};
use crate::pager::Pager;
use crate::parser::parse_expr;
use crate::time;
use crate::value::{decode_row, encode_row, DataType, Value};
use crate::{Database, Output};
use std::cmp::Ordering;

/// 「今も有効」を表す終わりの時刻
pub const CURRENT: i64 = i64::MAX;

thread_local! {
    /// 今の文を実行しているトランザクションの番号（0 = 書き込みをしていない・読み取り専用）
    pub(crate) static VIEWER: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
    /// REPEATABLE READ の SELECT：この時刻までに確定した版を見る（0 = 最新）
    pub(crate) static SNAPSHOT: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// この版が、今のトランザクションから見て「今の行」か
pub(crate) fn visible_now(since: i64, until: i64) -> bool {
    let me = VIEWER.with(|v| v.get());
    let snap = SNAPSHOT.with(|v| v.get());
    let born = if since < 0 { me != 0 && -since == me } else { snap == 0 || since <= snap };
    let open = if until == CURRENT {
        true
    } else if until < 0 {
        -until != me
    } else {
        // 見る時点より後に終わった版は、その時点ではまだ今の行
        snap != 0 && until > snap
    };
    born && open
}
/// 履歴を見るための見えない列
pub const SINCE: &str = "_since";
pub const UNTIL: &str = "_until";
/// 複数表の UPDATE・DELETE で使う見えない列（行の内部の位置）
pub const ROWID: &str = "_rowid";
/// 外部キーの連鎖の深さの上限（MySQL と同じ）
const MAX_CASCADE: usize = 15;

/// INSERT の種類
#[derive(Default)]
pub(crate) struct InsertMode {
    pub replace: bool,
    pub ignore: bool,
    /// ON DUPLICATE KEY UPDATE（別名, 代入）
    pub on_dup: Option<ColumnAssigns>,
}

/// （別名, 列の番号と式）
pub(crate) type ColumnAssigns = (Option<String>, Vec<(usize, Expr)>);

/// ON DUPLICATE KEY UPDATE の式の VALUES(列)・別名.列 を、入れようとした値に置き換える
fn bind_new_values(e: &mut Expr, t: &TableMeta, new: &[Value], alias: Option<&str>) {
    let col_of = |name: &str| t.col_index(name);
    match e {
        Expr::Function { name, args, .. } if name == "VALUES" && args.len() == 1 => {
            if let Expr::Column { name: c, .. } = &args[0]
                && let Some(i) = col_of(c)
            {
                *e = Expr::Literal(new[i].clone());
                return;
            }
        }
        Expr::Column { table: Some(tb), name } if alias.is_some_and(|a| a.eq_ignore_ascii_case(tb)) => {
            if let Some(i) = col_of(name) {
                *e = Expr::Literal(new[i].clone());
            }
            return;
        }
        _ => {}
    }
    for c in e.children_mut() {
        bind_new_values(c, t, new, alias);
    }
}

/// 1 つの版
#[derive(Debug, Clone)]
pub(crate) struct VRow {
    pub rid: RowId,
    pub since: i64,
    pub until: i64,
    pub vals: Vec<Value>,
}

pub(crate) fn encode_version(since: i64, until: i64, vals: &[Value]) -> Vec<u8> {
    let mut b = Vec::with_capacity(16 + vals.len() * 9);
    b.extend_from_slice(&since.to_le_bytes());
    b.extend_from_slice(&until.to_le_bytes());
    b.extend_from_slice(&encode_row(vals));
    b
}

// ---------- 履歴の差分 ----------
//
// 終わった版のうち、同じ主キーの次の版（その版が終わった時刻に始まった版）があるものは、
// 「主キーの列と、次の版と違う列の、この版の値」だけを残す（差分）。
// 読むときは、次の版の値（それも差分なら、さらに次の版から）にこの値を当てて元の行に戻す。
// 次の版は主キーのインデックス（今の版）と履歴のインデックス（終わった版）から探す。

/// 差分の印（行の先頭の値の型の印は 0〜10 なので、ぶつからない）
const DELTA_TAG: u8 = 0xD0;

/// 版の中身が差分か
pub(crate) fn is_delta(b: &[u8]) -> bool {
    b.get(16) == Some(&DELTA_TAG)
}

/// 差分を作る：old（この版）と newer（次の版）で違う列と、主キーの列を残す。小さくならなければ None
pub(crate) fn encode_delta(since: i64, until: i64, old: &[Value], newer: &[Value], pk: &[usize]) -> Option<Vec<u8>> {
    let mut cols = Vec::new();
    for (i, (a, b)) in old.iter().zip(newer).enumerate() {
        // 型まで同じときだけ同じとみなす（1 と 1.0 などを区別する）
        if pk.contains(&i) || a != b || std::mem::discriminant(a) != std::mem::discriminant(b) {
            cols.push(i);
        }
    }
    if cols.len() >= old.len() {
        return None;
    }
    let mut out = Vec::with_capacity(32 + cols.len() * 12);
    out.extend_from_slice(&since.to_le_bytes());
    out.extend_from_slice(&until.to_le_bytes());
    out.push(DELTA_TAG);
    out.extend_from_slice(&(old.len() as u16).to_le_bytes());
    out.extend_from_slice(&(cols.len() as u16).to_le_bytes());
    for i in cols {
        let v = encode_row(std::slice::from_ref(&old[i]));
        out.extend_from_slice(&(i as u16).to_le_bytes());
        out.extend_from_slice(&(v.len() as u32).to_le_bytes());
        out.extend_from_slice(&v);
    }
    (out.len() + 8 < 16 + encode_row(old).len()).then_some(out)
}

/// 差分を読む：(列の数, [(列, 値)])
fn decode_delta(b: &[u8]) -> Result<(usize, Vec<(usize, Value)>)> {
    let bad = || DbError::Corrupt("履歴の差分を読めません".into());
    let b = b.get(17..).ok_or_else(bad)?;
    let u16_at = |p: usize| -> Result<usize> { Ok(u16::from_le_bytes(b.get(p..p + 2).ok_or_else(bad)?.try_into().unwrap()) as usize) };
    let ncols = u16_at(0)?;
    let n = u16_at(2)?;
    let mut p = 4;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let c = u16_at(p)?;
        let len = u32::from_le_bytes(b.get(p + 2..p + 6).ok_or_else(bad)?.try_into().unwrap()) as usize;
        let v = decode_row(b.get(p + 6..p + 6 + len).ok_or_else(bad)?, 1)?.pop().ok_or_else(bad)?;
        out.push((c, v));
        p += 6 + len;
    }
    Ok((ncols, out))
}

/// 履歴のインデックスのキー：主キー + 版の始まった時刻 + 行の位置
/// （主キーと時刻で、差分の元になる版を一発で探せる）
pub(crate) fn hist_key(vals: &[Value], cols: &[usize], since: i64, rid: RowId) -> Vec<u8> {
    let mut k = key_prefix(vals, cols);
    btree::encode_value(&Value::Int(since), &mut k);
    k.extend_from_slice(&rid.page.to_be_bytes());
    k.extend_from_slice(&rid.slot.to_be_bytes());
    k
}

/// 差分から戻した値の覚え（全件読みで同じ版を何度も戻さない）
pub(crate) type DeltaMemo = std::collections::HashMap<RowId, Vec<Value>>;

/// 主キーが key で、時刻 since に始まった版（差分の元）の（位置, 中身）
fn version_starting(pager: &mut Pager, t: &TableMeta, key: &[Value], since: i64) -> Result<(RowId, Vec<u8>)> {
    let pk = t.primary().ok_or_else(|| DbError::Corrupt("主キーの無い表に履歴の差分があります".into()))?;
    // 今の版（主キーのインデックス）
    for rid in index_rids(pager, t, &pk.columns, pk.root, key, &None, &None)? {
        if let Some(b) = heap::get(pager, rid)?
            && times_of(&b)?.0 == since
        {
            return Ok((rid, b));
        }
    }
    // 終わった版（履歴のインデックスを、主キーと時刻で探す）
    if t.hist_root != 0 {
        let mut prefix = Vec::new();
        for v in key {
            btree::encode_value(v, &mut prefix);
        }
        btree::encode_value(&Value::Int(since), &mut prefix);
        let mut found = Vec::new();
        btree::scan_from(pager, t.hist_root, &prefix, |k| {
            if !k.starts_with(&prefix) {
                return false;
            }
            found.push(btree::rid_of(k));
            true
        })?;
        for rid in found {
            if let Some(b) = heap::get(pager, rid)?
                && times_of(&b)?.0 == since
            {
                return Ok((rid, b));
            }
        }
    }
    Err(DbError::Corrupt(format!("表 {} の履歴の差分の元になる版が見つかりません", t.name)))
}

/// 期間を過ぎた版を消すときの、履歴のインデックスのキー（差分なら差分の中の主キーで作る）
pub(crate) fn hist_key_of(t: &TableMeta, rid: RowId, b: &[u8]) -> Result<Option<Vec<u8>>> {
    let Some(pk) = t.primary() else { return Ok(None) };
    let (since, _) = times_of(b)?;
    let vals = if is_delta(b) {
        let mut v = vec![Value::Null; t.columns.len()];
        for (i, x) in decode_delta(b)?.1 {
            if let Some(s) = v.get_mut(i) {
                *s = x;
            }
        }
        v
    } else {
        decode_row(&b[16..], t.columns.len())?
    };
    Ok(Some(hist_key(&vals, &pk.columns, since, rid)))
}

/// 差分の元になる版が見つからないエラーか（元の版が期間を過ぎて消えたとき）
fn is_missing_base(e: &DbError) -> bool {
    matches!(e, DbError::Corrupt(m) if m.contains("差分の元になる版が見つかりません"))
}

/// 差分の版を元の行に戻す。差分のつながりを新しい方へたどり、丸ごとの版（か覚えた版）から順に当てる
fn rebuild_delta(pager: &mut Pager, t: &TableMeta, rid: RowId, b: &[u8], memo: &mut DeltaMemo) -> Result<Vec<Value>> {
    if let Some(v) = memo.get(&rid) {
        return Ok(v.clone());
    }
    let pkc = t.primary().map(|p| p.columns.clone()).ok_or_else(|| DbError::Corrupt("主キーの無い表に履歴の差分があります".into()))?;
    let mut chain: Vec<(RowId, Vec<(usize, Value)>)> = Vec::new();
    let mut cur = (rid, b.to_vec());
    let base = loop {
        if let Some(v) = memo.get(&cur.0) {
            break v.clone();
        }
        if !is_delta(&cur.1) {
            break decode_row(&cur.1[16..], t.columns.len())?;
        }
        let (_, until) = times_of(&cur.1)?;
        let (ncols, parts) = decode_delta(&cur.1)?;
        if ncols != t.columns.len() {
            return Err(DbError::Corrupt("履歴の差分の列の数が表と合いません".into()));
        }
        let mut key = Vec::with_capacity(pkc.len());
        for c in &pkc {
            key.push(parts.iter().find(|(i, _)| i == c).map(|(_, v)| v.clone()).ok_or_else(|| DbError::Corrupt("履歴の差分に主キーがありません".into()))?);
        }
        chain.push((cur.0, parts));
        if chain.len() > 10_000_000 {
            return Err(DbError::Corrupt("履歴の差分のつながりが長すぎます".into()));
        }
        cur = version_starting(pager, t, &key, until)?;
    };
    let mut vals = base;
    for (r, parts) in chain.into_iter().rev() {
        for (i, v) in parts {
            if let Some(x) = vals.get_mut(i) {
                *x = v;
            }
        }
        memo.insert(r, vals.clone());
    }
    Ok(vals)
}

/// 確定のとき：時刻 ts に終わった版 rid を、同じ主キーで ts に始まった今の版との差分にし（小さくならない・
/// 次の版が無いときは丸ごと）、本体から履歴の置き場へ移す（履歴のインデックスも付け替える）
pub(crate) fn retire_version(pager: &mut Pager, t: &mut TableMeta, rid: RowId, ts: i64) -> Result<()> {
    if t.no_history || t.hist_root == 0 {
        return Ok(());
    }
    let Some(pk) = t.primary().map(|p| (p.columns.clone(), p.root)) else { return Ok(()) };
    let Some(b) = heap::get(pager, rid)? else { return Ok(()) };
    let (since, until) = times_of(&b)?;
    if until != ts || since < 0 || is_delta(&b) {
        return Ok(());
    }
    let old = decode_row(&b[16..], t.columns.len())?;
    let key: Vec<Value> = pk.0.iter().map(|&c| old[c].clone()).collect();
    let mut newer = None;
    for r2 in index_rids(pager, t, &pk.0, pk.1, &key, &None, &None)? {
        if r2 == rid {
            continue;
        }
        if let Some(b2) = heap::get(pager, r2)?
            && times_of(&b2)?.0 == ts
            && !is_delta(&b2)
        {
            newer = Some(decode_row(&b2[16..], t.columns.len())?);
            break;
        }
    }
    let bytes = newer.and_then(|n| encode_delta(since, until, &old, &n, &pk.0)).unwrap_or(b);
    move_to_history(pager, t, rid, &bytes, &old, &pk.0, since)
}

/// 終わった版を本体から履歴の置き場へ移す（vals は主キーの列が入っていればよい）
fn move_to_history(pager: &mut Pager, t: &mut TableMeta, rid: RowId, bytes: &[u8], vals: &[Value], pk: &[usize], since: i64) -> Result<()> {
    let h = heap::insert_hist(pager, t, bytes)?;
    let mut root = t.hist_root;
    btree::remove(pager, root, &hist_key(vals, pk, since, rid))?;
    btree::insert(pager, &mut root, hist_key(vals, pk, since, h))?;
    t.hist_root = root;
    heap::delete(pager, rid)?;
    heap::note_space(pager, t, rid.page)
}

/// 前の形式で本体に残っている終わった版を、履歴の置き場へ移す（期間を過ぎた版を消す見回りのついで）
pub(crate) fn migrate_to_history(pager: &mut Pager, t: &mut TableMeta, rid: RowId, b: &[u8]) -> Result<()> {
    if t.no_history || t.hist_root == 0 {
        return Ok(());
    }
    let Some(pk) = t.primary().map(|p| p.columns.clone()) else { return Ok(()) };
    let (since, _) = times_of(b)?;
    let vals = if is_delta(b) {
        let mut v = vec![Value::Null; t.columns.len()];
        for (i, x) in decode_delta(b)?.1 {
            if let Some(s) = v.get_mut(i) {
                *s = x;
            }
        }
        v
    } else {
        decode_row(&b[16..], t.columns.len())?
    };
    move_to_history(pager, t, rid, b, &vals, &pk, since)
}

/// 表の本体を全部読む。hist なら履歴の置き場（終わった版）も読む
fn scan_table(pager: &mut Pager, t: &TableMeta, hist: bool, f: &mut dyn FnMut(RowId, &[u8]) -> Result<()>) -> Result<()> {
    heap::scan_each(pager, t.first_page, f)?;
    if hist && t.hist_first != 0 {
        heap::scan_each(pager, t.hist_first, f)?;
    }
    Ok(())
}

/// REPEATABLE READ で見る時点を決めているか（終わった版も見えることがある）
fn snapshot_on() -> bool {
    SNAPSHOT.with(|v| v.get()) != 0
}

/// 表の差分の版をすべて元の行に戻す（履歴のインデックスを捨てる前：HISTORY = OFF・主キーの変更）
pub(crate) fn expand_deltas(pager: &mut Pager, t: &mut TableMeta) -> Result<()> {
    let mut deltas = Vec::new();
    scan_table(pager, t, true, &mut |rid, b| {
        if is_delta(b) {
            deltas.push((rid, b.to_vec()));
        }
        Ok(())
    })?;
    if deltas.is_empty() {
        return Ok(());
    }
    // 先に全部を戻してから書く（書き換えている途中で、ほかの差分の元を読むため）
    let mut full = Vec::with_capacity(deltas.len());
    let mut memo = DeltaMemo::new();
    for (rid, b) in &deltas {
        let r = decode_version_memo(pager, t, *rid, b, &mut memo)?;
        full.push((*rid, r.since, encode_version(r.since, r.until, &r.vals), r.vals));
    }
    let pk = t.primary().map(|p| p.columns.clone());
    for (rid, since, bytes, vals) in full {
        if heap::replace(pager, rid, &bytes)? {
            continue;
        }
        heap::delete(pager, rid)?;
        let nrid = heap::insert(pager, t, &bytes)?;
        if let Some(cols) = &pk
            && t.hist_root != 0
        {
            let mut root = t.hist_root;
            btree::remove(pager, root, &hist_key(&vals, cols, since, rid))?;
            btree::insert(pager, &mut root, hist_key(&vals, cols, since, nrid))?;
            t.hist_root = root;
        }
    }
    Ok(())
}

/// 版の値（差分なら元の行に戻す）。need が false の列は NULL でもよい
pub(crate) fn version_vals(pager: &mut Pager, t: &TableMeta, b: &[u8], need: Option<&[bool]>) -> Result<Vec<Value>> {
    if is_delta(b) {
        rebuild_delta(pager, t, RowId { page: 0, slot: 0 }, b, &mut DeltaMemo::new())
    } else {
        crate::value::decode_row_some(&b[16..], t.columns.len(), need)
    }
}

/// 版を読む（差分なら元の行に戻す）
pub(crate) fn decode_version_full(pager: &mut Pager, t: &TableMeta, rid: RowId, b: &[u8]) -> Result<VRow> {
    decode_version_memo(pager, t, rid, b, &mut DeltaMemo::new())
}

/// decode_version_full の、戻した値を覚えて使い回す形（たくさんの版をまとめて読むとき）
pub(crate) fn decode_version_memo(pager: &mut Pager, t: &TableMeta, rid: RowId, b: &[u8], memo: &mut DeltaMemo) -> Result<VRow> {
    let (since, until) = times_of(b)?;
    let vals = if is_delta(b) { rebuild_delta(pager, t, rid, b, memo)? } else { decode_row(&b[16..], t.columns.len())? };
    Ok(VRow { rid, since, until, vals })
}


pub(crate) enum Version {
    Current,
    AsOf(i64),
    All,
    /// 確定していない版も含めて全部（表の作り直し用）
    Raw,
}

impl Version {
    pub(crate) fn sees(&self, r: &VRow) -> bool {
        self.sees_times(r.since, r.until)
    }

    pub(crate) fn sees_times(&self, since: i64, until: i64) -> bool {
        match self {
            Version::Current => visible_now(since, until),
            // 履歴は確定した版だけ（確定していない終わりは、まだ今の行）
            Version::AsOf(t) => since >= 0 && since <= *t && (until < 0 || *t < until),
            Version::All => since >= 0,
            Version::Raw => true,
        }
    }
}

/// 版の時刻だけ先に読む（見えない版は中身を読まない）
fn times_of(b: &[u8]) -> Result<(i64, i64)> {
    if b.len() < 16 {
        return Err(DbError::Corrupt("行の版の情報が足りません".into()));
    }
    Ok((i64::from_le_bytes(b[0..8].try_into().unwrap()), i64::from_le_bytes(b[8..16].try_into().unwrap())))
}

/// 全件を読み、見える今の版の need の列を、行の位置と一緒に f に渡す（行を並べて残さない）
pub(crate) fn scan_visit(pager: &mut Pager, t: &TableMeta, need: Option<&[bool]>, f: &mut dyn FnMut(RowId, Vec<Value>) -> Result<()>) -> Result<()> {
    let ncols = t.columns.len();
    // 差分の版は、読み終わってから元の行に戻して渡す（読んでいる間はほかの版を引けないので）
    let mut deltas = Vec::new();
    scan_table(pager, t, snapshot_on(), &mut |rid, bytes| {
        check_interrupt()?;
        let (since, until) = times_of(bytes)?;
        if !visible_now(since, until) {
            return Ok(());
        }
        if is_delta(bytes) {
            deltas.push((rid, bytes.to_vec()));
            return Ok(());
        }
        f(rid, crate::value::decode_row_some(&bytes[16..], ncols, need)?)
    })?;
    let mut memo = DeltaMemo::new();
    for (rid, b) in deltas {
        f(rid, rebuild_delta(pager, t, rid, &b, &mut memo)?)?;
    }
    Ok(())
}

/// 見える今の版の数（行の中身は読まない。SELECT COUNT(*) FROM 表）
pub(crate) fn count_visible(pager: &mut Pager, t: &TableMeta) -> Result<i64> {
    let mut n = 0;
    scan_table(pager, t, snapshot_on(), &mut |_, bytes| {
        check_interrupt()?;
        let (since, until) = times_of(bytes)?;
        if visible_now(since, until) {
            n += 1;
        }
        Ok(())
    })?;
    Ok(n)
}

/// 索引の葉の数え上げで、行の数を数える（MySQL と同じく、いちばん小さい索引を使う）。
/// 確定していない版が無いときだけ呼ぶこと（そのとき索引のキーの数 = 見える今の版の数）。索引が無ければ None
pub(crate) fn count_by_index(pager: &mut Pager, t: &TableMeta) -> Result<Option<i64>> {
    let width = |ty: DataType| match ty {
        DataType::Bool => 2,
        DataType::Int | DataType::Real | DataType::Date | DataType::Time | DataType::DateTime => 9,
        DataType::Decimal => 12,
        _ => 32,
    };
    let Some(ix) = t.indexes.iter().min_by_key(|ix| ix.columns.iter().map(|&c| width(t.columns[c].ty)).sum::<usize>()) else {
        return Ok(None);
    };
    Ok(Some(btree::count_keys(pager, ix.root)?))
}

/// 全件を読む：見える版の、need の列だけを読み、keep が true の行を返す
/// 大きな UPDATE・DELETE を少しずつ処理する：当たる行がこれより多い文だけ
pub(crate) const CHUNK_MIN: usize = 5000;
/// 一度に読み直して書き換える行の数
pub(crate) const CHUNK_ROWS: usize = 2000;

/// 今の版のうち keep が true を返す行の場所だけを集める（行の中身はメモリに残さない）
pub(crate) fn scan_rids(pager: &mut Pager, t: &TableMeta, keep: &mut dyn FnMut(&[Value]) -> Result<bool>) -> Result<Vec<RowId>> {
    let mut out = Vec::new();
    let ncols = t.columns.len();
    let mut vals = Vec::with_capacity(ncols);
    scan_table(pager, t, false, &mut |rid, bytes| {
        check_interrupt()?;
        let (since, until) = times_of(bytes)?;
        // 差分の版は終わった版（今の版ではない）
        if !visible_now(since, until) || is_delta(bytes) {
            return Ok(());
        }
        crate::value::decode_row_into(&bytes[16..], ncols, None, &mut vals)?;
        if keep(&vals)? {
            out.push(rid);
        }
        Ok(())
    })?;
    Ok(out)
}

/// 場所から今の版を読み直す（前の塊の書き換えで新しい版に移っていれば、そちらを。消えていれば無し）
pub(crate) fn load_rows(pager: &mut Pager, t: &TableMeta, rids: &[RowId]) -> Result<Vec<VRow>> {
    let mut out = Vec::with_capacity(rids.len());
    for &rid in rids {
        let Some(bytes) = heap::get(pager, rid)? else { continue };
        let (since, until) = times_of(&bytes)?;
        if visible_now(since, until) && !is_delta(&bytes) {
            out.push(VRow { rid, since, until, vals: version_vals(pager, t, &bytes, None)? });
        } else if until < 0
            && let Some((y, b)) = redirect(pager, t, rid, until)?
        {
            let (since, until) = times_of(&b)?;
            out.push(VRow { rid: y, since, until, vals: version_vals(pager, t, &b, None)? });
        }
    }
    Ok(out)
}

pub(crate) fn scan_select(
    pager: &mut Pager,
    t: &TableMeta,
    ver: &Version,
    need: Option<&[bool]>,
    keep: &mut dyn FnMut(&[Value]) -> Result<bool>,
) -> Result<Vec<VRow>> {
    let mut out = Vec::new();
    scan_select_each(pager, t, ver, need, keep, &mut |r| {
        out.push(r);
        Ok(())
    })?;
    Ok(out)
}

/// scan_select の、行を溜めずに 1 行ずつ sink に渡す形（表の作り直しなど、全部の版を読むとき用）
pub(crate) fn scan_select_each(
    pager: &mut Pager,
    t: &TableMeta,
    ver: &Version,
    need: Option<&[bool]>,
    keep: &mut dyn FnMut(&[Value]) -> Result<bool>,
    sink: &mut dyn FnMut(VRow) -> Result<()>,
) -> Result<()> {
    let ncols = t.columns.len();
    // 置き場を使い回す（合わない行のためにメモリを取り直さない）
    let mut vals = Vec::with_capacity(ncols);
    let mut deltas = Vec::new();
    // 履歴を見るときは、残す期間を過ぎて終わった版を見せない（消す前でも、消したのと同じにする）
    let floor = if matches!(ver, Version::Current) { i64::MIN } else { crate::txn::history_floor(t) };
    let hist = !matches!(ver, Version::Current) || snapshot_on();
    scan_table(pager, t, hist, &mut |rid, bytes| {
        check_interrupt()?;
        let (since, until) = times_of(bytes)?;
        if !ver.sees_times(since, until) || (until >= 0 && until != CURRENT && until < floor) {
            return Ok(());
        }
        if is_delta(bytes) {
            deltas.push((rid, bytes.to_vec()));
            return Ok(());
        }
        crate::value::decode_row_into(&bytes[16..], ncols, need, &mut vals)?;
        if keep(&vals)? {
            sink(VRow { rid, since, until, vals: std::mem::replace(&mut vals, Vec::with_capacity(ncols)) })?;
        }
        Ok(())
    })?;
    // 差分の版は読み終わってから元の行に戻す（読んでいる間はほかの版を引けないので）
    let mut memo = DeltaMemo::new();
    for (rid, b) in deltas {
        let r = match decode_version_memo(pager, t, rid, &b, &mut memo) {
            Ok(r) => r,
            // 元の版が期間を過ぎて消えた差分（この版も期間を過ぎている）：消したのと同じに扱う
            Err(e) if !matches!(ver, Version::Current) && is_missing_base(&e) => continue,
            Err(e) => return Err(e),
        };
        if keep(&r.vals)? {
            sink(r)?;
        }
    }
    Ok(())
}

/// 索引を付け替えずに新しい版を作った行（索引の値が変わらない UPDATE）。
/// 索引は古い版の位置（X）を指したまま。確定のときに X と新しい版（Y）の中身を入れ替えるので、索引は直さなくてよい。
/// 確定までは、自分のトランザクションが索引から X に来たら Y へ案内する
#[derive(Debug, Clone, Default)]
pub(crate) struct Moved {
    /// (表の名前（小文字）, X) → Y
    pub fwd: std::collections::HashMap<(String, RowId), RowId>,
    /// (表の名前（小文字）, Y) → X
    pub rev: std::collections::HashMap<(String, RowId), RowId>,
}


thread_local! {
    /// 文を実行している間の、このトランザクションの Moved（文の始めと終わりに session と入れ替える）
    pub(crate) static MOVED: std::cell::RefCell<Moved> = std::cell::RefCell::new(Moved::default());
}

/// 自分が終わらせた版 X の、索引を付け替えていない新しい版
pub(crate) fn moved_target(table: &str, x: RowId) -> Option<RowId> {
    MOVED.with(|m| {
        let m = m.borrow();
        if m.fwd.is_empty() {
            return None;
        }
        m.fwd.get(&(table.to_lowercase(), x)).copied()
    })
}

/// 索引から来た版が自分の終わらせた版なら、案内先の新しい版（見えるなら）の (位置, 中身)
fn redirect(pager: &mut Pager, t: &TableMeta, rid: RowId, until: i64) -> Result<Option<(RowId, Vec<u8>)>> {
    let me = VIEWER.with(|v| v.get());
    if me == 0 || until != -me {
        return Ok(None);
    }
    let Some(y) = moved_target(&t.name, rid) else { return Ok(None) };
    let Some(b) = heap::get(pager, y)? else { return Ok(None) };
    let (s, u) = times_of(&b)?;
    Ok(visible_now(s, u).then_some((y, b)))
}

/// 実行中の文を止めるための印と期限（文を始めるときに execute_statement が置く）
pub(crate) struct Interrupt {
    pub flag: std::sync::Arc<std::sync::atomic::AtomicU8>,
    pub deadline: Option<std::time::Instant>,
}

thread_local! {
    pub(crate) static INTERRUPT: std::cell::RefCell<Option<Interrupt>> = const { std::cell::RefCell::new(None) };
    static TICK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// KILL で止められたか、max_execution_time を超えたかを確かめる。行を読む繰り返しの中で呼ぶ
/// （毎回は重いので 256 回に 1 回だけ見る）
pub(crate) fn check_interrupt() -> Result<()> {
    let n = TICK.with(|t| {
        let n = t.get().wrapping_add(1);
        t.set(n);
        n
    });
    if !n.is_multiple_of(256) {
        return Ok(());
    }
    check_interrupt_now()
}

/// 数えずにすぐ確かめる（待っている間など）
pub(crate) fn check_interrupt_now() -> Result<()> {
    // メモリが上限に近ければ、サーバーごと落ちる前にこの文を止める
    crate::memguard::check()?;
    INTERRUPT.with(|i| match &*i.borrow() {
        Some(x) if x.flag.load(std::sync::atomic::Ordering::Relaxed) != 0 => Err(DbError::Interrupted { timeout: false }),
        Some(Interrupt { deadline: Some(d), .. }) if std::time::Instant::now() >= *d => Err(DbError::Interrupted { timeout: true }),
        _ => Ok(()),
    })
}

pub(crate) fn scan_versions(pager: &mut Pager, t: &TableMeta, ver: &Version) -> Result<Vec<VRow>> {
    scan_select(pager, t, ver, None, &mut |_| Ok(true))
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
    v.push(if r.since < 0 { Value::Null } else { Value::DateTime(time::utc_to_local(r.since)) });
    v.push(if r.until == CURRENT || r.until < 0 {
        Value::Null
    } else {
        Value::DateTime(time::utc_to_local(r.until))
    });
    v
}

/// AS OF・PURGE HISTORY BEFORE の時刻を UTC にする
pub(crate) fn history_time(v: &Value) -> Result<i64> {
    let parsed = match v {
        Value::Text(x) => time::parse(x),
        Value::DateTime(n) => Some(time::local_to_utc(*n)),
        Value::Date(d) => Some(time::local_to_utc(d * time::DAY_US)),
        _ => None,
    };
    parsed.ok_or_else(|| DbError::Exec(format!("時刻 {} を読めません（例：'2026-12-01 10:00:00'）", v.to_sql())))
}

fn mentions_history(e: &Expr) -> bool {
    e.refers(Some(SINCE)) || e.refers(Some(UNTIL))
}

fn is_default_marker(e: &Expr) -> bool {
    matches!(e, Expr::Function { name, args, .. } if name == "DEFAULT" && args.is_empty())
}

/// 生成列の値を式から計算して入れる（ほかの列は型に合わせてから使う）
pub(crate) fn fill_generated(t: &TableMeta, row: &mut [Value]) -> Result<()> {
    if t.columns.iter().all(|c| c.generated.is_none()) {
        return Ok(());
    }
    for (i, c) in t.columns.iter().enumerate() {
        if c.generated.is_none()
            && let Ok(v) = row[i].clone().fit(c.ty, &c.info)
        {
            row[i] = v;
        }
    }
    let scope = table_scope(t, false);
    for (i, c) in t.columns.iter().enumerate() {
        let Some(g) = &c.generated else { continue };
        let e = crate::parser::parse_expr(g)?;
        let v = eval(&e, &Ctx::row(&scope, row, None)).map_err(|x| DbError::Exec(format!("生成列 {}：{x}", c.name)))?;
        row[i] = v.fit(c.ty, &c.info).map_err(|m| DbError::Exec(format!("生成列 {}：{m}", c.name)))?;
    }
    Ok(())
}

/// 生成列への代入を断る（DEFAULT だけはよい）
fn reject_generated_assign(t: &TableMeta, ci: usize, e: &Expr) -> Result<()> {
    if t.columns[ci].generated.is_some() && !is_default_marker(e) {
        return exec_err(format!("生成列 {} には値を指定できません（表 {}）", t.columns[ci].name, t.name));
    }
    Ok(())
}

/// 列の型に合わせ、NOT NULL を確かめる
pub(crate) fn check_row(t: &TableMeta, vals: Vec<Value>) -> Result<Vec<Value>> {
    t.columns
        .iter()
        .zip(vals)
        .map(|(c, v)| {
            let v = v.fit(c.ty, &c.info).map_err(|m| DbError::Exec(format!("列 {}：{m}", c.name)))?;
            if v.is_null() && c.not_null {
                return exec_err(format!("列 {} は NULL にできません", c.name));
            }
            Ok(v)
        })
        .collect()
}

/// 列の既定値（無ければ None）
pub(crate) fn default_value(c: &Column) -> Result<Option<Value>> {
    match &c.default {
        None => Ok(None),
        Some(text) => Ok(Some(eval(&parse_expr(text)?, &Ctx::none())?)),
    }
}

/// CHECK 制約を確かめる（NULL は通す）
pub(crate) fn check_constraints(t: &TableMeta, vals: &[Value]) -> Result<()> {
    if t.checks.is_empty() {
        return Ok(());
    }
    let scope = table_scope(t, false);
    for c in &t.checks {
        let v = eval(&parse_expr(&c.expr)?, &Ctx::row(&scope, vals, None))?;
        if !v.is_null() && !is_true(&v) {
            return exec_err(format!("CHECK 制約 {}（{}）に合いません", c.name, c.expr));
        }
    }
    Ok(())
}

// ---------- インデックスの更新 ----------

pub(crate) fn key_prefix(vals: &[Value], cols: &[usize]) -> Vec<u8> {
    let mut k = Vec::new();
    for &c in cols {
        btree::encode_value(&vals[c], &mut k);
    }
    k
}

pub(crate) fn index_key(vals: &[Value], cols: &[usize], rid: RowId) -> Vec<u8> {
    let mut k = key_prefix(vals, cols);
    k.extend_from_slice(&rid.page.to_be_bytes());
    k.extend_from_slice(&rid.slot.to_be_bytes());
    k
}

fn shown(vals: &[Value], cols: &[usize]) -> String {
    let v: Vec<String> = cols.iter().map(|&c| vals[c].to_sql()).collect();
    if v.len() == 1 { v[0].clone() } else { format!("({})", v.join(", ")) }
}

pub(crate) fn dup_error(t: &TableMeta, ix: &IndexMeta, vals: &[Value]) -> DbError {
    let cols = t.col_names(&ix.columns).join(", ");
    let v = shown(vals, &ix.columns);
    if ix.name == PRIMARY {
        DbError::Exec(format!("主キー（{cols}）に {v} は既にあります"))
    } else {
        DbError::Exec(format!("一意インデックス {}（{cols}）に {v} は既にあります", ix.name))
    }
}

/// インデックス 1 つに今の版を足す（一意なら重複を確かめる）
pub(crate) fn index_add(pager: &mut Pager, t: &mut TableMeta, i: usize, vals: &[Value], rid: RowId) -> Result<()> {
    let ix = &t.indexes[i];
    if ix.unique && ix.columns.iter().all(|&c| !vals[c].is_null()) {
        let prefix = key_prefix(vals, &ix.columns);
        let mut rids = Vec::new();
        btree::scan_from(pager, ix.root, &prefix, |k| {
            if !k.starts_with(&prefix) {
                return false;
            }
            rids.push(btree::rid_of(k));
            true
        })?;
        let me = VIEWER.with(|v| v.get());
        for rid in rids {
            let Some((since, until)) = version_times(pager, rid)? else { continue };
            // 自分が終わらせた版で、索引を付け替えずに作った新しい版があれば、そちらで確かめる
            if me != 0
                && until == -me
                && let Some(y) = moved_target(&t.name, rid)
                && let Some((s2, u2)) = version_times(pager, y)?
                && visible_now(s2, u2)
            {
                return Err(dup_error(t, ix, vals));
            }
            // ほかのトランザクションが入れかけ・終わらせかけの行：その終わりを待つ
            if since < 0 && -since != me {
                return Err(DbError::LockWait(-since));
            }
            if visible_now(since, until) {
                if until < 0 {
                    return Err(DbError::LockWait(-until));
                }
                return Err(dup_error(t, ix, vals));
            }
        }
    }
    let key = index_key(vals, &t.indexes[i].columns, rid);
    btree::insert(pager, &mut t.indexes[i].root, key)
}

/// 新しい版を入れ、インデックスにも足す
pub(crate) fn insert_version(pager: &mut Pager, t: &mut TableMeta, ts: i64, vals: &[Value]) -> Result<RowId> {
    let rid = heap::insert(pager, t, &encode_version(ts, CURRENT, vals))?;
    for i in 0..t.indexes.len() {
        index_add(pager, t, i, vals, rid)?;
    }
    for k in 0..t.fulltext.len() {
        crate::fulltext::add(pager, t, k, vals, rid)?;
    }
    Ok(rid)
}

/// 版のインデックスの分を消す（確定・取り消しのとき）
pub(crate) fn unindex_version(pager: &mut Pager, t: &TableMeta, vals: &[Value], rid: RowId) -> Result<()> {
    for ix in &t.indexes {
        btree::remove(pager, ix.root, &index_key(vals, &ix.columns, rid))?;
    }
    for f in &t.fulltext {
        crate::fulltext::remove(pager, f, vals, rid)?;
    }
    Ok(())
}

/// 版の時刻だけを読む（since, until）
pub(crate) fn version_times(pager: &mut Pager, rid: RowId) -> Result<Option<(i64, i64)>> {
    Ok(heap::get(pager, rid)?.filter(|b| b.len() >= 16).map(|b| {
        (i64::from_le_bytes(b[0..8].try_into().unwrap()), i64::from_le_bytes(b[8..16].try_into().unwrap()))
    }))
}

pub(crate) fn read_version(pager: &mut Pager, t: &TableMeta, rid: RowId) -> Result<Option<VRow>> {
    match heap::get(pager, rid)? {
        Some(b) => Ok(Some(decode_version_full(pager, t, rid, &b)?)),
        None => Ok(None),
    }
}

// ---------- 検索の計画 ----------

type Bound = Option<(Value, bool)>; // (値, その値を含むか)

pub(crate) enum Plan {
    Full,
    /// インデックスの最初の列が vals のどれかに一致する（列 IN (値, ...)）
    In { ix: usize, vals: Vec<Value> },
    /// インデックスの左から eq の値で一致させ、次の列を lo〜hi で絞る
    Index {
        ix: usize,
        eq: Vec<Value>,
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

/// 列の型と比べて、インデックスで正しく探せる値に直す（比べ方が変わるなら None）
pub(crate) fn compatible(v: Value, c: &Column) -> Option<Value> {
    let v = match v {
        Value::Text(t) if matches!(c.ty, DataType::Int | DataType::Decimal) => crate::value::parse_number(&t)?,
        v => v,
    };
    match (c.ty, v) {
        (DataType::Int, Value::Int(i)) => Some(Value::Int(i)),
        (DataType::Int, Value::Real(r)) if r.fract() == 0.0 && r.abs() < 9.0e18 => Some(Value::Int(r as i64)),
        (DataType::Int, Value::Decimal(d)) if d.is_integral() => d.round_i64().map(Value::Int),
        (DataType::Real, Value::Int(i)) => Some(Value::Real(i as f64)),
        (DataType::Real, Value::Real(r)) if !r.is_nan() => Some(Value::Real(r)),
        (DataType::Real, Value::Decimal(d)) => Some(Value::Real(d.to_f64())),
        (DataType::Decimal, Value::Int(i)) => {
            crate::decimal::Decimal::from_i64(i).rescale_exact(c.info.scale).map(Value::Decimal)
        }
        (DataType::Decimal, Value::Decimal(d)) => d.rescale_exact(c.info.scale).map(Value::Decimal),
        (DataType::Text, Value::Text(s)) => Some(Value::Text(s)),
        (DataType::Bool, Value::Bool(b)) => Some(Value::Bool(b)),
        (DataType::Date, Value::Date(d)) => Some(Value::Date(d)),
        (DataType::Date, Value::DateTime(n)) if n % time::DAY_US == 0 => Some(Value::Date(n / time::DAY_US)),
        (DataType::Date, Value::Text(t)) => {
            let n = time::parse_datetime(&t)?;
            (n.rem_euclid(time::DAY_US) == 0).then(|| Value::Date(n.div_euclid(time::DAY_US)))
        }
        (DataType::DateTime, Value::DateTime(n)) => Some(Value::DateTime(n)),
        (DataType::DateTime, Value::Date(d)) => Some(Value::DateTime(d * time::DAY_US)),
        (DataType::DateTime, Value::Text(t)) => time::parse_datetime(&t).map(Value::DateTime),
        (DataType::Time, Value::Time(n)) => Some(Value::Time(n)),
        (DataType::Time, Value::Text(t)) => time::parse_time(&t).map(Value::Time),
        (DataType::Blob, Value::Blob(b)) => Some(Value::Blob(b)),
        (DataType::Blob, Value::Text(t)) => Some(Value::Blob(t.into_bytes())),
        _ => None,
    }
}

/// 「列 比較 定数」の形なら (比較, 値) を返す
fn match_cond(e: &Expr, c: &Column) -> Option<(BinaryOp, Value)> {
    let col = c.name.as_str();
    let Expr::Binary { op, left, right } = e else {
        return None;
    };
    let is_col = |x: &Expr| matches!(x, Expr::Column { name, .. } if name.eq_ignore_ascii_case(col));
    let is_const = |x: &Expr| !x.refers(None) && !x.has_aggregate() && !x.has_subquery();
    let (op, x) = if is_col(left) && is_const(right) {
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
    // == はインデックスでは = と同じに候補を絞る（完全に一致かは、後で条件をもう一度確かめる）
    let op = if op == BinaryOp::ExactEq { BinaryOp::Eq } else { op };
    if !matches!(op, BinaryOp::Eq | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge) {
        return None;
    }
    let v = compatible(eval(x, &Ctx::none()).ok()?, c)?;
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
    plan_hinted(t, where_, &Default::default())
}

/// 索引の指定（USE・IGNORE・FORCE INDEX）に従って計画を立てる（指定に無い索引は使わない）
pub(crate) fn plan_hinted(t: &TableMeta, where_: Option<&Expr>, hint: &crate::ast::IndexHint) -> Plan {
    let Some(w) = where_ else { return Plan::Full };
    let mut conj = Vec::new();
    split_and(w, &mut conj);
    let mut best: Option<(u32, Plan)> = None;
    for (i, ix) in t.indexes.iter().enumerate().filter(|(_, ix)| hint.allows(&ix.name)) {
        let mut eq = Vec::new();
        let (mut lo, mut hi): (Bound, Bound) = (None, None);
        for &col in &ix.columns {
            let c = &t.columns[col];
            let (mut clo, mut chi, mut ceq): (Bound, Bound, Option<Value>) = (None, None, None);
            for x in &conj {
                if let Some((op, v)) = match_cond(x, c) {
                    match op {
                        BinaryOp::Eq => {
                            ceq.get_or_insert(v);
                        }
                        BinaryOp::Gt => clo = tighten(clo, (v, false), true),
                        BinaryOp::Ge => clo = tighten(clo, (v, true), true),
                        BinaryOp::Lt => chi = tighten(chi, (v, false), false),
                        _ => chi = tighten(chi, (v, true), false),
                    }
                }
            }
            if let Some(v) = ceq {
                eq.push(v);
                continue;
            }
            lo = clo;
            hi = chi;
            break;
        }
        if eq.is_empty() && lo.is_none() && hi.is_none() {
            continue;
        }
        let full = eq.len() == ix.columns.len();
        let score = if full && ix.unique {
            1000
        } else {
            eq.len() as u32 * 10 + if lo.is_some() && hi.is_some() { 5 } else if lo.is_some() || hi.is_some() { 3 } else { 0 } + ix.unique as u32
        };
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, Plan::Index { ix: i, eq, lo, hi }));
        }
    }
    // 列 IN (値, ...)：インデックスの最初の列なら、値ごとに引く（IN (SELECT ...) も先に値の並びになる）
    for (i, ix) in t.indexes.iter().enumerate().filter(|(_, ix)| hint.allows(&ix.name)) {
        let c = &t.columns[ix.columns[0]];
        for x in &conj {
            let Some(vals) = match_in(x, c) else { continue };
            let score = 9 + ix.unique as u32;
            if best.as_ref().is_none_or(|(s, _)| score > *s) {
                best = Some((score, Plan::In { ix: i, vals }));
            }
        }
    }
    best.map(|(_, p)| p).unwrap_or(Plan::Full)
}

/// 索引の範囲が表の大部分に当たるなら、全件を読む計画にする（索引からは行を 1 つずつ引くので、
/// 広い範囲では頭から読む方が速い。MySQL も同じように選ぶ）。索引の中身だけで答えるときは呼ばない
pub(crate) fn prefer_scan(pager: &mut Pager, t: &TableMeta, p: Plan) -> Plan {
    let Plan::Index { ix, eq, lo, hi } = &p else { return p };
    let ixm = &t.indexes[*ix];
    // 小さい表（木が 2 段まで）ではどちらでも差が無いので、索引を使う
    if ixm.unique && eq.len() == ixm.columns.len() || btree::depth(pager, ixm.root).unwrap_or(0) < 3 {
        return p;
    }
    match range_fraction(pager, t, &ixm.columns, ixm.root, eq, lo, hi) {
        // 索引から引くのは、頭から読むより 1 行あたり 4〜5 倍かかる
        Ok(f) if f > 0.2 => Plan::Full,
        _ => p,
    }
}

/// 索引の範囲に入るキーの割合の見積もり（index_rids と同じ範囲）
fn range_fraction(pager: &mut Pager, t: &TableMeta, cols: &[usize], root: crate::pager::PageId, eq: &[Value], lo: &Bound, hi: &Bound) -> Result<f64> {
    let mut prefix = Vec::new();
    for v in eq {
        btree::encode_value(v, &mut prefix);
    }
    let (start, end) = if lo.is_none() && hi.is_none() {
        let mut e = prefix.clone();
        e.push(0xFF);
        (prefix, e)
    } else {
        let tag = btree::type_tag(t.columns[cols[eq.len()]].ty);
        let with = |v: &Value| {
            let mut b = prefix.clone();
            btree::encode_value(v, &mut b);
            b
        };
        let start = match lo {
            Some((v, _)) => with(v),
            None => {
                let mut b = prefix.clone();
                b.push(tag);
                b
            }
        };
        let end = match hi {
            Some((v, inc)) => {
                let mut b = with(v);
                if *inc {
                    b.push(0xFF);
                }
                b
            }
            None => {
                let mut b = prefix.clone();
                b.push(tag.saturating_add(1));
                b
            }
        };
        (start, end)
    };
    Ok((btree::rank(pager, root, &end)? - btree::rank(pager, root, &start)?).max(0.0))
}

/// 列 IN (定数, ...)（NOT IN でない）なら、列の型に合わせた値（重なりを除く）。合わない値があれば None
fn match_in(e: &Expr, c: &Column) -> Option<Vec<Value>> {
    let Expr::InList { expr, list, negated: false } = e else { return None };
    if !matches!(&**expr, Expr::Column { name, .. } if name.eq_ignore_ascii_case(&c.name)) || list.is_empty() || list.len() > 10_000 {
        return None;
    }
    let mut keys = std::collections::HashSet::new();
    let mut out = Vec::new();
    for x in list {
        if x.refers(None) || x.has_subquery() || x.has_aggregate() {
            return None;
        }
        let v = eval(x, &Ctx::none()).ok()?;
        if v.is_null() {
            continue;
        }
        let v = compatible(v, c)?;
        let mut k = Vec::new();
        btree::encode_value(&v, &mut k);
        if keys.insert(k) {
            out.push(v);
        }
    }
    Some(out)
}

pub(crate) fn describe_plan(t: &TableMeta, p: &Plan) -> String {
    match p {
        Plan::Full => format!("テーブル {} を全件読む", t.name),
        Plan::In { ix, vals } => {
            let ix = &t.indexes[*ix];
            format!("インデックス {} で {} の {} 個の値を探す", ix.name, t.columns[ix.columns[0]].name, vals.len())
        }
        Plan::Index { ix, eq, lo, hi } => {
            let ix = &t.indexes[*ix];
            let mut parts: Vec<String> = eq
                .iter()
                .enumerate()
                .map(|(k, v)| format!("{} = {}", t.columns[ix.columns[k]].name, v.to_sql()))
                .collect();
            if let Some(&c) = ix.columns.get(eq.len()) {
                let col = &t.columns[c].name;
                if let Some((v, inc)) = lo {
                    parts.push(format!("{col} {} {}", if *inc { ">=" } else { ">" }, v.to_sql()));
                }
                if let Some((v, inc)) = hi {
                    parts.push(format!("{col} {} {}", if *inc { "<=" } else { "<" }, v.to_sql()));
                }
            }
            format!("インデックス {} で {} を探す", ix.name, parts.join(" AND "))
        }
    }
}

/// WHERE の条件が全部、計画の索引で探す条件そのものか（索引の中身だけで確かめられるか）。
/// 文字・JSON・BLOB の列の範囲、完全に一致の比較、OR などは false
pub(crate) fn plan_covers(t: &TableMeta, p: &Plan, cond: &Expr) -> bool {
    if crate::eval::EXACT.with(|e| e.get()) {
        return false;
    }
    if let Plan::In { ix, .. } = p {
        // 条件が IN だけのとき
        let c = &t.columns[t.indexes[*ix].columns[0]];
        return match_in(cond, c).is_some();
    }
    let Plan::Index { ix, eq, lo, hi } = p else { return false };
    let ixm = &t.indexes[*ix];
    let mut conj = Vec::new();
    split_and(cond, &mut conj);
    conj.iter().all(|x| {
        if matches!(x, Expr::Binary { op: BinaryOp::ExactEq, .. }) {
            return false;
        }
        ixm.columns.iter().enumerate().any(|(k, &col)| {
            let c = &t.columns[col];
            let Some((op, v)) = match_cond(x, c) else { return false };
            match k.cmp(&eq.len()) {
                Ordering::Less => op == BinaryOp::Eq && v.compare(&eq[k]) == Some(Ordering::Equal),
                Ordering::Equal => {
                    op != BinaryOp::Eq
                        && (lo.is_some() || hi.is_some())
                        && !matches!(c.ty, DataType::Text | DataType::Json | DataType::Blob)
                }
                Ordering::Greater => false,
            }
        })
    })
}

/// 索引の中身だけで行を作る（本体の行を読まない）。fill の列には値を入れ、ほかは NULL。
/// 確定していない版が無いときだけ使える（索引の中身 = 見える今の版）
/// fill の列は、索引で = の値が決まる列（その値を入れる）
pub(crate) fn index_only_rows(pager: &mut Pager, t: &TableMeta, p: &Plan, fill: &[usize]) -> Result<Vec<VRow>> {
    let mut out = Vec::new();
    let mut push = |rids: Vec<RowId>, eq: &[Value], cols: &[usize]| {
        let mut base = vec![Value::Null; t.columns.len()];
        for &c in fill {
            if let Some(k) = cols.iter().position(|&x| x == c) {
                base[c] = eq[k].clone();
            }
        }
        out.extend(rids.into_iter().map(|rid| VRow { rid, since: 0, until: CURRENT, vals: base.clone() }));
    };
    match p {
        Plan::Index { ix, eq, lo, hi } => {
            let ixm = &t.indexes[*ix];
            let rids = index_rids(pager, t, &ixm.columns, ixm.root, eq, lo, hi)?;
            push(rids, eq, &ixm.columns);
        }
        Plan::In { ix, vals } => {
            let ixm = &t.indexes[*ix];
            for v in vals {
                let eq = std::slice::from_ref(v);
                let rids = index_rids(pager, t, &ixm.columns, ixm.root, eq, &None, &None)?;
                push(rids, eq, &ixm.columns);
            }
        }
        Plan::Full => {}
    }
    Ok(out)
}

/// 計画で引く行の位置（全件なら None）
fn plan_rids(pager: &mut Pager, t: &TableMeta, p: &Plan, root_of: impl Fn(&crate::catalog::IndexMeta) -> crate::pager::PageId) -> Result<Option<Vec<RowId>>> {
    Ok(match p {
        Plan::Full => None,
        Plan::Index { ix, eq, lo, hi } => {
            let ixm = &t.indexes[*ix];
            Some(index_rids(pager, t, &ixm.columns, root_of(ixm), eq, lo, hi)?)
        }
        Plan::In { ix, vals } => {
            let ixm = &t.indexes[*ix];
            let mut rids = Vec::new();
            for v in vals {
                rids.extend(index_rids(pager, t, &ixm.columns, root_of(ixm), std::slice::from_ref(v), &None, &None)?);
            }
            Some(rids)
        }
    })
}

/// 計画に従って今の版を集める（WHERE の残りの条件は呼び出し側で確かめる）
pub(crate) fn fetch(pager: &mut Pager, t: &TableMeta, p: &Plan) -> Result<Vec<VRow>> {
    fetch_need(pager, t, p, None)
}

/// fetch の、使う列だけを読む形
pub(crate) fn fetch_need(pager: &mut Pager, t: &TableMeta, p: &Plan, need: Option<&[bool]>) -> Result<Vec<VRow>> {
    let Some(rids) = plan_rids(pager, t, p, |ixm| ixm.root)? else {
        return scan_select(pager, t, &Version::Current, need, &mut |_| Ok(true));
    };
    let mut out = Vec::with_capacity(rids.len());
    for rid in rids {
        let bytes = heap::get(pager, rid)?.ok_or_else(|| DbError::Corrupt("インデックスが消えた行を指しています".into()))?;
        let (since, until) = times_of(&bytes)?;
        if visible_now(since, until) {
            out.push(VRow { rid, since, until, vals: version_vals(pager, t, &bytes, need)? });
        } else if until < 0
            && let Some((y, b)) = redirect(pager, t, rid, until)?
        {
            let (since, until) = times_of(&b)?;
            out.push(VRow { rid: y, since, until, vals: version_vals(pager, t, &b, need)? });
        }
    }
    Ok(out)
}

/// インデックスの順（desc なら大きい順）に今の版を 1 行ずつ f に渡す（ORDER BY ... LIMIT・MIN・MAX 用）。
/// seek があれば、その値から読み始める（小さい順ならその値以上、大きい順ならその値以下）。
/// f が false を返したら止めて Ok(true)。visit_max 個のキーを読んでも終わらなければ Ok(false)（呼び出し側は別の読み方にする）
#[allow(clippy::too_many_arguments)]
pub(crate) fn walk_index_ordered(
    pager: &mut Pager,
    t: &TableMeta,
    ix: usize,
    desc: bool,
    seek: Option<&Value>,
    need: Option<&[bool]>,
    visit_max: usize,
    f: &mut dyn FnMut(VRow) -> Result<bool>,
) -> Result<bool> {
    let root = t.indexes[ix].root;
    let mut cursor: Option<Vec<u8>> = seek.map(|v| {
        let mut b = Vec::new();
        btree::encode_value(v, &mut b);
        b
    });
    // 続きから読むとき、前に読んだ最後のキーは飛ばす（seek の値そのものは飛ばさない）
    let mut skip_first = false;
    let mut visited = 0usize;
    loop {
        check_interrupt()?;
        let mut batch: Vec<Vec<u8>> = Vec::with_capacity(64);
        let take = |k: &[u8], batch: &mut Vec<Vec<u8>>, skip: &mut bool| {
            if *skip {
                *skip = false;
                return true;
            }
            batch.push(k.to_vec());
            batch.len() < 64
        };
        let mut skip = skip_first;
        if desc {
            btree::scan_back(pager, root, cursor.as_deref(), |k| take(k, &mut batch, &mut skip))?;
        } else {
            btree::scan_from(pager, root, cursor.as_deref().unwrap_or(&[]), |k| take(k, &mut batch, &mut skip))?;
        }
        let Some(last) = batch.last().cloned() else { return Ok(true) };
        for k in &batch {
            visited += 1;
            let rid = btree::rid_of(k);
            let Some(bytes) = heap::get(pager, rid)? else { continue };
            let (since, until) = times_of(&bytes)?;
            let row = if visible_now(since, until) {
                Some(VRow { rid, since, until, vals: version_vals(pager, t, &bytes, need)? })
            } else if until < 0
                && let Some((y, b)) = redirect(pager, t, rid, until)?
            {
                let (since, until) = times_of(&b)?;
                Some(VRow { rid: y, since, until, vals: version_vals(pager, t, &b, need)? })
            } else {
                None
            };
            if let Some(r) = row
                && !f(r)?
            {
                return Ok(true);
            }
        }
        if visited >= visit_max {
            return Ok(false);
        }
        if batch.len() < 64 {
            return Ok(true);
        }
        cursor = Some(last);
        skip_first = true;
    }
}

/// index_only_rows と同じ行を、溜めずに 1 行ずつ f に渡す（索引の中身だけで答える集計）
pub(crate) fn visit_index_only(pager: &mut Pager, t: &TableMeta, p: &Plan, fill: &[usize], f: &mut dyn FnMut(Vec<Value>) -> Result<()>) -> Result<()> {
    let mut each = |pager: &mut Pager, ix: usize, eq: &[Value], lo: &Bound, hi: &Bound| -> Result<()> {
        let ixm = &t.indexes[ix];
        let mut base = vec![Value::Null; t.columns.len()];
        for &c in fill {
            if let Some(k) = ixm.columns.iter().position(|&x| x == c) {
                base[c] = eq[k].clone();
            }
        }
        for _ in index_rids(pager, t, &ixm.columns, ixm.root, eq, lo, hi)? {
            f(base.clone())?;
        }
        Ok(())
    };
    match p {
        Plan::Index { ix, eq, lo, hi } => each(pager, *ix, eq, lo, hi)?,
        Plan::In { ix, vals } => {
            for v in vals {
                each(pager, *ix, std::slice::from_ref(v), &None, &None)?;
            }
        }
        Plan::Full => {}
    }
    Ok(())
}

/// fetch_need と同じ行を、溜めずに 1 行ずつ f に渡す（大きな結果を集計するとき）
pub(crate) fn visit_need(pager: &mut Pager, t: &TableMeta, p: &Plan, need: Option<&[bool]>, f: &mut dyn FnMut(Vec<Value>) -> Result<()>) -> Result<()> {
    let Some(rids) = plan_rids(pager, t, p, |ixm| ixm.root)? else {
        return scan_visit(pager, t, need, &mut |_, vals| f(vals));
    };
    for rid in rids {
        check_interrupt()?;
        let bytes = heap::get(pager, rid)?.ok_or_else(|| DbError::Corrupt("インデックスが消えた行を指しています".into()))?;
        let (since, until) = times_of(&bytes)?;
        if visible_now(since, until) {
            f(version_vals(pager, t, &bytes, need)?)?;
        } else if until < 0
            && let Some((_, b)) = redirect(pager, t, rid, until)?
        {
            f(version_vals(pager, t, &b, need)?)?;
        }
    }
    Ok(())
}

/// 主キーの条件で、今の版と終わった版の両方から探す（履歴・REPEATABLE READ の古い時点用）。
/// 主キーの計画でないか、履歴のインデックスが無ければ None
pub(crate) fn fetch_versions(pager: &mut Pager, t: &TableMeta, p: &Plan, ver: &Version) -> Result<Option<Vec<VRow>>> {
    let ix = match p {
        Plan::Index { ix, .. } | Plan::In { ix, .. } => *ix,
        Plan::Full => return Ok(None),
    };
    if t.indexes[ix].name != PRIMARY || t.hist_root == 0 {
        return Ok(None);
    }
    let hist = t.hist_root;
    let mut rids = plan_rids(pager, t, p, |ixm| ixm.root)?.unwrap_or_default();
    rids.extend(plan_rids(pager, t, p, |_| hist)?.unwrap_or_default());
    rids.sort_by_key(|r| (r.page, r.slot));
    rids.dedup();
    let mut out = Vec::with_capacity(rids.len());
    let floor = if matches!(ver, Version::Current) { i64::MIN } else { crate::txn::history_floor(t) };
    let mut memo = DeltaMemo::new();
    for rid in rids {
        if let Some(bytes) = heap::get(pager, rid)? {
            let (s0, u0) = times_of(&bytes)?;
            if !ver.sees_times(s0, u0) && !(matches!(ver, Version::Current) && u0 < 0) {
                continue;
            }
            if u0 >= 0 && u0 != CURRENT && u0 < floor {
                continue;
            }
            let r = match decode_version_memo(pager, t, rid, &bytes, &mut memo) {
                Ok(r) => r,
                Err(e) if !matches!(ver, Version::Current) && is_missing_base(&e) => continue,
                Err(e) => return Err(e),
            };
            if ver.sees(&r) {
                out.push(r);
            } else if matches!(ver, Version::Current)
                && r.until < 0
                && let Some((y, b)) = redirect(pager, t, rid, r.until)?
            {
                out.push(decode_version_full(pager, t, y, &b)?);
            }
        }
    }
    Ok(Some(out))
}

/// インデックス（根 root、列 cols）を eq で一致・次の列を lo〜hi で絞って、行の位置を集める
fn index_rids(pager: &mut Pager, t: &TableMeta, cols: &[usize], root: crate::pager::PageId, eq: &[Value], lo: &Bound, hi: &Bound) -> Result<Vec<RowId>> {
    let mut prefix = Vec::new();
    for v in eq {
        btree::encode_value(v, &mut prefix);
    }
    let mut rids = Vec::new();
    if lo.is_none() && hi.is_none() {
        btree::scan_from(pager, root, &prefix, |k| {
            if !k.starts_with(&prefix) {
                return false;
            }
            rids.push(btree::rid_of(k));
            true
        })?;
    } else {
        let tag = btree::type_tag(t.columns[cols[eq.len()]].ty);
        let with = |v: &Value| {
            let mut b = prefix.clone();
            btree::encode_value(v, &mut b);
            b
        };
        let lo_b = lo.as_ref().map(|(v, inc)| (with(v), *inc));
        let hi_b = hi.as_ref().map(|(v, inc)| (with(v), *inc));
        let start = lo_b.as_ref().map(|(b, _)| b.clone()).unwrap_or_else(|| {
            let mut b = prefix.clone();
            b.push(tag);
            b
        });
        let pl = prefix.len();
        btree::scan_from(pager, root, &start, |k| {
            if !k.starts_with(&prefix) || k.get(pl) != Some(&tag) {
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
    }
    Ok(rids)
}

fn keys_equal(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.compare(y) == Some(Ordering::Equal))
}

impl Database {
    /// 書き込む版の印（-トランザクション番号）。確定のときに時刻に書き換える
    pub(crate) fn write_ts(&mut self) -> i64 {
        let id = self.session.txn.id;
        debug_assert!(id > 0, "書き込む前にトランザクションの番号を決めること");
        -id
    }

    /// 新しい版を入れる（インデックスにも足し、取り消し用に覚える）
    pub(crate) fn put_version(&mut self, ti: usize, ts: i64, vals: &[Value]) -> Result<RowId> {
        let rid = insert_version(&mut self.pager, &mut self.catalog.tables[ti], ts, vals)?;
        let name = self.catalog.tables[ti].name.clone();
        self.note_row(ti, vals);
        self.session.txn.touch(name, rid, true);
        Ok(rid)
    }

    /// 書き込んだ行の主キーを覚える（REPEATABLE READ で、その行の古い版を見せないため）
    fn note_row(&mut self, ti: usize, vals: &[Value]) {
        if self.session.txn.in_txn
            && let Some(pk) = self.catalog.tables[ti].primary()
        {
            let key = key_prefix(vals, &pk.columns);
            self.session.txn.rows.push((self.catalog.tables[ti].name.to_lowercase(), key));
        }
    }

    /// ほかのトランザクションがこの行を使っていないか（使っていれば、その終わりを待つ）
    pub(crate) fn claim_row(&mut self, ti: usize, rid: RowId) -> Result<()> {
        let me = self.session.txn.id;
        if let Some((_, until)) = version_times(&mut self.pager, rid)?
            && until < 0
            && -until != me
        {
            return Err(DbError::LockWait(-until));
        }
        let key = (self.catalog.tables[ti].name.to_lowercase(), rid);
        if let Some(&o) = self.locks.get(&key)
            && o != me
        {
            return Err(DbError::LockWait(o));
        }
        if let Some(s) = self.share_locks.get(&key)
            && let Some(&o) = s.iter().find(|&&o| o != me)
        {
            return Err(DbError::LockWait(o));
        }
        Ok(())
    }

    /// 共有ロック（FOR SHARE・外部キーの親）：ほかの共有ロックとは並べるが、書き換え中・FOR UPDATE なら待つ
    pub(crate) fn share_row(&mut self, ti: usize, rid: RowId) -> Result<()> {
        let me = self.session.txn.id;
        if let Some((_, until)) = version_times(&mut self.pager, rid)?
            && until < 0
            && -until != me
        {
            return Err(DbError::LockWait(-until));
        }
        let key = (self.catalog.tables[ti].name.to_lowercase(), rid);
        if let Some(&o) = self.locks.get(&key)
            && o != me
        {
            return Err(DbError::LockWait(o));
        }
        if me != 0 {
            self.share_locks.entry(key).or_default().insert(me);
        }
        Ok(())
    }

    /// SELECT ... FOR UPDATE：行を押さえる（トランザクションが終わるまで、ほかは書き換えられない）
    pub(crate) fn lock_row(&mut self, ti: usize, rid: RowId) -> Result<()> {
        self.claim_row(ti, rid)?;
        let me = self.session.txn.id;
        if me != 0 {
            self.locks.insert((self.catalog.tables[ti].name.to_lowercase(), rid), me);
        }
        Ok(())
    }

    /// 今の版を終わらせる（ほかのトランザクションが使っていれば待つ）
    fn end_version(&mut self, ti: usize, r: &VRow, ts: i64) -> Result<()> {
        self.claim_row(ti, r.rid)?;
        if r.since < 0 {
            // 自分の新しい版を終わらせる：案内はもう要らない
            let key = (self.catalog.tables[ti].name.to_lowercase(), r.rid);
            MOVED.with(|m| {
                let mut m = m.borrow_mut();
                if let Some(x) = m.rev.remove(&key) {
                    m.fwd.remove(&(key.0, x));
                }
            });
        }
        heap::write_at(&mut self.pager, r.rid, 8, &ts.to_le_bytes())?;
        self.note_row(ti, &r.vals);
        let name = self.catalog.tables[ti].name.clone();
        self.session.txn.touch(name, r.rid, false);
        Ok(())
    }

    pub(crate) fn run(&mut self, mut stmt: Statement) -> Result<Output> {
        // ストアド関数の呼び出しを、本文の式か値に置き換えてから動かす
        if !self.catalog.routines.is_empty() && self.expand_functions(&mut stmt)? {
            // 列を引数に取る BEGIN ... END の関数：値を集めながら動かす
            return self.run_deferred(stmt);
        }
        self.run_dispatch(stmt)
    }

    /// 文を動かす（ストアド関数の置き換えの後）
    pub(crate) fn run_dispatch(&mut self, stmt: Statement) -> Result<Output> {
        // 書き込みの値を作る文か（0 で割ったときの扱いが変わる）
        let writing = matches!(stmt, Statement::Insert(_) | Statement::Update { .. } | Statement::UpdateMulti { .. } | Statement::LoadData(_));
        let prev = crate::eval::WRITING.with(|w| w.replace(writing));
        let r = self.run_writing(stmt);
        crate::eval::WRITING.with(|w| w.set(prev));
        r
    }

    fn run_writing(&mut self, stmt: Statement) -> Result<Output> {
        // ビューへの INSERT・UPDATE・DELETE は元の表への文に書き換える
        let stmt = match stmt {
            Statement::Insert(_) | Statement::Update { .. } | Statement::Delete { .. } => {
                let (s, checks) = self.rewrite_view_dml(stmt)?;
                if !checks.is_empty() {
                    let name = match &s {
                        Statement::Insert(i) => i.table.clone(),
                        Statement::Update { table, .. } | Statement::Delete { table, .. } => table.clone(),
                        _ => unreachable!(),
                    };
                    let ti = self.table_index(&name)?;
                    self.view_check = Some((ti, checks));
                    let r = self.run_inner(s);
                    self.view_check = None;
                    return r;
                }
                s
            }
            s => s,
        };
        self.run_inner(stmt)
    }

    /// WITH CHECK OPTION のビューから書いた行が、ビューの条件を満たすか
    fn check_view_option(&self, ti: usize, row: &[Value]) -> Result<()> {
        if let Some((vt, checks)) = &self.view_check
            && *vt == ti
        {
            let scope = table_scope(&self.catalog.tables[ti], false);
            for c in checks {
                if !is_true(&eval(c, &Ctx::row(&scope, row, None))?) {
                    return exec_err("ビューの条件（WITH CHECK OPTION）に合わない行は書けません");
                }
            }
        }
        Ok(())
    }

    /// SQL の PREPARE・EXECUTE・DEALLOCATE（接続ごと。? には EXECUTE ... USING の @変数の値を入れる）
    fn prepared_statement(&mut self, stmt: Statement) -> Result<Output> {
        match stmt {
            Statement::Prepare { name, source } => {
                let sql = match &source {
                    crate::ast::Expr::Literal(Value::Text(t)) => t.clone(),
                    crate::ast::Expr::UserVar(v) => match crate::eval::USER_VARS.with(|u| u.borrow().get(&v.to_lowercase()).cloned()) {
                        Some(Value::Null) | None => return crate::error::exec_err(format!("PREPARE {name}：@{v} が NULL です（文を入れてください）")),
                        Some(x) => x.to_string(),
                    },
                    crate::ast::Expr::Literal(v) if !v.is_null() => v.to_string(),
                    e => return crate::error::exec_err(format!("PREPARE {name} の FROM は '文' か @変数です（{e}）")),
                };
                // ここで構文を確かめる（? はそのまま）。複数の文は MySQL と同じく断る
                let n = crate::parser::parse(&sql)?.len();
                if n != 1 {
                    return crate::error::exec_err(format!("PREPARE {name}：文は 1 つだけです（{n} 個あります）"));
                }
                self.session.prepared.insert(name.to_lowercase(), sql);
                Ok(Output::Message("Statement prepared".into()))
            }
            Statement::ExecutePrepared { name, using } => {
                let Some(sql) = self.session.prepared.get(&name.to_lowercase()).cloned() else {
                    return crate::error::exec_err(format!("Unknown prepared statement handler ({name}) given to EXECUTE"));
                };
                let vals: Vec<Value> = using
                    .iter()
                    .map(|v| crate::eval::USER_VARS.with(|u| u.borrow().get(&v.to_lowercase()).cloned()).unwrap_or(Value::Null))
                    .collect();
                let params = crate::lexer::tokenize(&sql)?.iter().filter(|t| **t == crate::lexer::Token::Param).count();
                if params != vals.len() {
                    return crate::error::exec_err(format!("Incorrect arguments to EXECUTE（? が {params} 個、USING の値が {} 個）", vals.len()));
                }
                let st = crate::parser::parse_bound(&sql, &vals)?.into_iter().next().ok_or_else(|| DbError::Exec("Query was empty".into()))?;
                self.run(st)
            }
            Statement::Deallocate(name) => {
                if self.session.prepared.remove(&name.to_lowercase()).is_none() {
                    return crate::error::exec_err(format!("Unknown prepared statement handler ({name}) given to DEALLOCATE PREPARE"));
                }
                Ok(Output::Message("Statement deallocated".into()))
            }
            _ => unreachable!(),
        }
    }

    fn run_inner(&mut self, stmt: Statement) -> Result<Output> {
        match stmt {
            st @ (Statement::Prepare { .. } | Statement::ExecutePrepared { .. } | Statement::Deallocate(_)) => self.prepared_statement(st),
            Statement::CreateTable(ct) => self.create_table(*ct),
            Statement::DropTable { names, if_exists } => self.drop_tables(names, if_exists),
            Statement::CreateTrigger(ct) => self.create_trigger(*ct),
            Statement::CreateRoutine(cr) => self.create_routine(*cr),
            Statement::DropRoutine { function, name, if_exists } => self.drop_routine(function, &name, if_exists),
            Statement::Call { name, args } => self.call_procedure(&name, args),
            Statement::ShowCreateRoutine { function, name } => self.show_create_routine(function, &name),
            Statement::ShowRoutineStatus { function, like } => self.show_routine_status(function, like.as_deref()),
            Statement::DropTrigger { name, if_exists } => self.drop_trigger(&name, if_exists),
            Statement::ShowTriggers(like) => self.show_triggers(like.as_deref()),
            Statement::ShowCreateTrigger(name) => self.show_create_trigger(&name),
            Statement::Insert(ins) => self.insert(*ins),
            Statement::Set(items) => self.set_vars(items),
            Statement::Use(db) => self.use_database(&db),
            Statement::ShowDatabases => Ok(self.show_databases()),
            Statement::ShowProcesslist(full) => Ok(self.show_processlist(full)),
            Statement::ShowStatus => Ok(self.show_status()),
            Statement::Kill { connection, id } => self.kill(connection, id),
            Statement::LoadData(ld) => self.load_data(*ld),
            Statement::Maintain { op, tables } => self.maintain(&op, tables),
            // execute_statement で答える
            Statement::ShowWarnings => exec_err("SHOW WARNINGS はここでは使えません"),
            Statement::ShowVariables => Ok(self.show_variables()),
            Statement::ShowFiltered(inner, f) => {
                let out = self.run(*inner)?;
                self.filter_show(out, f)
            }
            Statement::Select(mut s) if !s.into.is_empty() => {
                // SELECT ... INTO @変数：結果の 1 行を変数に入れる（行は返さない。MySQL と同じ）
                let vars = std::mem::take(&mut s.into);
                let (columns, rows) = self.query(*s)?;
                if columns.len() != vars.len() {
                    return exec_err("The used SELECT statements have a different number of columns");
                }
                if rows.len() > 1 {
                    return exec_err("Result consisted of more than one row");
                }
                match rows.first() {
                    Some(r) => {
                        for (v, x) in vars.iter().zip(r) {
                            match v.strip_prefix('@') {
                                Some(u) => crate::eval::USER_VARS.with(|m| {
                                    m.borrow_mut().insert(u.to_lowercase(), x.clone());
                                }),
                                // 複合文の中の DECLARE した変数
                                None => crate::routine::set_local(v, x.clone())?,
                            }
                        }
                    }
                    // 0 行なら変数は変えずに警告（MySQL と同じ）
                    None => crate::eval::push_warning("No data - zero rows fetched, selected, or processed".into()),
                }
                self.session.found_rows = rows.len() as i64;
                Ok(Output::Affected(rows.len()))
            }
            Statement::Select(mut s) => {
                // FOUND_ROWS()：SQL_CALC_FOUND_ROWS なら LIMIT を外した件数、無ければ返した行数（MySQL と同じ）
                if s.calc_found_rows {
                    let (limit, offset) = (s.limit.take(), std::mem::take(&mut s.offset));
                    let (columns, rows) = self.query(*s)?;
                    self.session.found_rows = rows.len() as i64;
                    let rows = rows.into_iter().skip(offset as usize).take(limit.map(|l| l as usize).unwrap_or(usize::MAX)).collect();
                    return Ok(Output::Rows { columns, rows });
                }
                let (columns, rows) = self.query(*s)?;
                self.session.found_rows = rows.len() as i64;
                Ok(Output::Rows { columns, rows })
            }
            Statement::Update { table, assignments, where_, order_by, limit, ignore } => {
                self.update(&table, assignments, where_, order_by, limit, ignore)
            }
            Statement::Delete { table, where_, order_by, limit, ignore } => self.delete(&table, where_, order_by, limit, ignore),
            Statement::ShowTables(full) => {
                let mut names: Vec<(String, &str)> = self.catalog.tables.iter().map(|t| (t.name.clone(), "BASE TABLE")).collect();
                names.extend(self.catalog.views.iter().map(|v| (v.name.clone(), "VIEW")));
                // 権限の無い表は見せない
                names.retain(|(n, _)| self.can_see(n));
                names.sort_by(|a, b| crate::value::text_cmp(&a.0, &b.0));
                let mut columns = vec![format!("Tables_in_{}", self.db_name)];
                if full {
                    columns.push("Table_type".into());
                }
                Ok(Output::Rows {
                    columns,
                    rows: names
                        .into_iter()
                        .map(|(n, k)| if full { vec![Value::Text(n), Value::Text(k.into())] } else { vec![Value::Text(n)] })
                        .collect(),
                })
            }
            // DESCRIBE は SHOW COLUMNS と同じ（MySQL と同じ見出し Field・Type・Null・Key・Default・Extra）
            Statement::Describe(name) if self.catalog.views.iter().any(|v| v.name.eq_ignore_ascii_case(&name)) => self.show_view_columns(&name),
            Statement::Describe(name) => self.show_columns(&name),
            // ビューなら SHOW CREATE VIEW と同じ（MySQL と同じ。mysqldump が使う）
            Statement::ShowCreateTable(name) if self.catalog.views.iter().any(|v| v.name.eq_ignore_ascii_case(&name)) => {
                self.show_create_view(&name)
            }
            Statement::ShowCreateTable(name) => self.show_create_table(&name),
            Statement::ShowColumns(name, _) if self.catalog.views.iter().any(|v| v.name.eq_ignore_ascii_case(&name)) => {
                self.show_view_columns(&name)
            }
            Statement::ShowColumns(name, full) => self.show_columns_full(&name, full),
            Statement::ShowIndex(name) => self.show_index(&name),
            Statement::CreateIndex { name, table, columns, unique } => self.create_index(name, &table, columns, unique),
            Statement::DropIndex { name, table } => self.drop_index(&name, table.as_deref()),
            Statement::AlterTable { table, actions } => {
                let out = self.alter_table(&table, actions)?;
                // MySQL 8 の ALTER（その場で変える形）と同じ
                self.session.info = Some(format!("Records: 0  Duplicates: 0  Warnings: {}", crate::eval::warning_count()));
                Ok(out)
            }
            Statement::RenameTable(pairs) => self.rename_tables(pairs),
            Statement::CreateView { name, columns, query, sql, or_replace, check_option } => {
                self.create_view(&name, columns, *query, sql, or_replace, check_option)
            }
            Statement::DropView { names, if_exists } => self.drop_views(names, if_exists),
            Statement::ShowCreateView(name) => self.show_create_view(&name),
            Statement::CreateSequence { name, opts, or_replace, if_not_exists } => self.create_sequence(&name, opts, or_replace, if_not_exists),
            Statement::AlterSequence { name, opts, if_exists } => self.alter_sequence(&name, opts, if_exists),
            Statement::DropSequence { names, if_exists } => self.drop_sequences(names, if_exists),
            Statement::ShowCreateSequence(name) => self.show_create_sequence(&name),
            Statement::CreateUser { users, if_not_exists } => self.create_users(users, if_not_exists),
            Statement::DropUser { users, if_exists } => self.drop_users(users, if_exists),
            Statement::SetPassword { user, password } => self.set_password(user, password),
            Statement::Grant { privs, level, users, grant_option } => self.grant(privs, level, users, grant_option),
            Statement::Revoke { privs, level, users } => self.revoke(privs, level, users),
            Statement::ShowGrants(u) => self.show_grants(u),
            Statement::CreateRole { roles, if_not_exists } => self.create_roles(roles, if_not_exists),
            Statement::DropRole { roles, if_exists } => self.drop_roles(roles, if_exists),
            Statement::GrantRole { roles, users, admin } => self.grant_roles(roles, users, admin),
            Statement::RevokeRole { roles, users } => self.revoke_roles(roles, users),
            Statement::SetDefaultRole { roles, users } => self.set_default_roles(roles, users),
            Statement::SetRole(sel) => self.set_role(sel),
            Statement::UpdateMulti { from, assignments, where_ } => self.update_multi(from, assignments, where_),
            // WITH の表を作ってから UPDATE・DELETE を実行し、終わったら捨てる
            Statement::WithDml { with, recursive, stmt } => {
                let base = self.ctes.len();
                let mut res = Ok(());
                for c in &with {
                    res = self.materialize_cte(c, recursive);
                    if res.is_err() {
                        break;
                    }
                }
                let r = res.and_then(|_| self.run(*stmt));
                self.ctes.truncate(base);
                r
            }
            Statement::DeleteMulti { targets, from, where_ } => self.delete_multi(targets, from, where_),
            Statement::Truncate(name) => self.truncate(&name),
            Statement::Explain(inner) => self.explain(*inner),
            Statement::PurgeHistory { table, before } => self.purge_history(&table, before),
            Statement::Listen(_) | Statement::Unlisten(_) | Statement::ShowChanges(_) | Statement::WaitChanges { .. } | Statement::Backup(_) => {
                exec_err("LISTEN・SHOW CHANGES はここでは使えません")
            }
            Statement::Begin { .. }
            | Statement::Commit
            | Statement::Rollback
            | Statement::Savepoint(_)
            | Statement::RollbackTo(_)
            | Statement::ReleaseSavepoint(_) => {
                exec_err("BEGIN・COMMIT・ROLLBACK はここでは扱えません")
            }
        }
    }

    pub(crate) fn table_index(&self, name: &str) -> Result<usize> {
        let n = self.norm_table(name)?;
        if let Some(i) = self.catalog.find(&n) {
            return Ok(i);
        }
        if self.catalog.find_view(&n).is_some() {
            return exec_err(format!("{name} はビューです（ビューは SELECT にだけ使えます）"));
        }
        exec_err(format!("テーブル {name} がありません"))
    }

    /// 内部の行の位置から今の版を読む
    pub(crate) fn current_row(&mut self, ti: usize, rid: RowId) -> Result<Option<VRow>> {
        Ok(match heap::get(&mut self.pager, rid)? {
            Some(b) => {
                let r = decode_version_full(&mut self.pager, &self.catalog.tables[ti], rid, &b)?;
                if visible_now(r.since, r.until) {
                    Some(r)
                } else if r.until < 0
                    && let Some((y, b)) = redirect(&mut self.pager, &self.catalog.tables[ti], rid, r.until)?
                {
                    Some(decode_version_full(&mut self.pager, &self.catalog.tables[ti], y, &b)?)
                } else {
                    None
                }
            }
            None => None,
        })
    }

    /// 結合を実行して、対象の表ごとの「行の位置」と追加の式の値を集める（複数表の UPDATE・DELETE 用）
    fn join_rowids(
        &mut self,
        targets: &[String],
        from: &[crate::ast::FromItem],
        extra: Vec<Expr>,
        where_: Option<Expr>,
    ) -> Result<Vec<Vec<Value>>> {
        let mut items: Vec<crate::ast::SelectItem> = targets
            .iter()
            .map(|a| crate::ast::SelectItem::Expr { expr: Expr::Column { table: Some(a.clone()), name: ROWID.into() }, alias: None })
            .collect();
        items.extend(extra.into_iter().map(|e| crate::ast::SelectItem::Expr { expr: e, alias: None }));
        let sel = crate::ast::Select {
            with: Vec::new(),
            recursive: false,
            distinct: false,
            items,
            from: from.to_vec(),
            where_,
            group_by: Vec::new(),
            rollup: false,
            calc_found_rows: false,
            having: None,
            windows: Vec::new(),
            compound: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: 0,
            locking: false,
            share: false,
            max_time: None,
            into: Vec::new(),
        };
        self.rowid_mode = true;
        let r = self.query(sel);
        self.rowid_mode = false;
        Ok(r?.1)
    }

    /// FROM の中の別名（無ければ表名）から、表の番号を探す
    fn alias_table(&self, from: &[crate::ast::FromItem], alias: &str) -> Result<usize> {
        for f in from {
            if let crate::ast::Source::Table { name, .. } = &f.source {
                let a = f.alias.clone().unwrap_or_else(|| name.split('.').next_back().unwrap_or(name).to_string());
                if a.eq_ignore_ascii_case(alias) || f.alias.is_none() && name.eq_ignore_ascii_case(alias) {
                    return self.table_index(name);
                }
            }
        }
        exec_err(format!("表 {alias} は FROM にありません"))
    }

    fn from_aliases(from: &[crate::ast::FromItem]) -> Vec<(String, String)> {
        from.iter()
            .filter_map(|f| match &f.source {
                crate::ast::Source::Table { name, .. } => {
                    Some((f.alias.clone().unwrap_or_else(|| name.split('.').next_back().unwrap_or(name).to_string()), name.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn update_multi(&mut self, from: Vec<crate::ast::FromItem>, assignments: Vec<(Option<String>, String, Expr)>, where_: Option<Expr>) -> Result<Output> {
        let aliases = Self::from_aliases(&from);
        // 代入先の表（別名）を決める
        let mut targets: Vec<String> = Vec::new();
        let mut assigns: Vec<(usize, usize, Expr)> = Vec::new(); // (targets の番号, 列の番号, 式)
        for (t, c, e) in assignments {
            let alias = match t {
                Some(t) => t,
                None => {
                    let hits: Vec<&(String, String)> = aliases
                        .iter()
                        .filter(|(_, tn)| self.table_index(tn).is_ok_and(|ti| self.catalog.tables[ti].col_index(&c).is_some()))
                        .collect();
                    match hits.len() {
                        1 => hits[0].0.clone(),
                        0 => return exec_err(format!("列 {c} はどの表にもありません")),
                        _ => return exec_err(format!("列 {c} がどの表のものか分かりません（表名.{c} のように書いてください）")),
                    }
                }
            };
            let ti = self.alias_table(&from, &alias)?;
            let ci = self.catalog.tables[ti]
                .col_index(&c)
                .ok_or_else(|| DbError::Exec(format!("列 {c} は表 {alias} にありません")))?;
            reject_generated_assign(&self.catalog.tables[ti], ci, &e)?;
            let k = match targets.iter().position(|x| x.eq_ignore_ascii_case(&alias)) {
                Some(k) => k,
                None => {
                    targets.push(alias.clone());
                    targets.len() - 1
                }
            };
            assigns.push((k, ci, e));
        }
        let nt = targets.len();
        let rows = self.join_rowids(&targets, &from, assigns.iter().map(|(_, _, e)| e.clone()).collect(), where_)?;
        let ts = self.write_ts();
        let mut total = 0;
        let mut matched = 0;
        for (k, alias) in targets.iter().enumerate() {
            let ti = self.alias_table(&from, alias)?;
            let mine: Vec<(usize, usize)> = assigns.iter().enumerate().filter(|(_, a)| a.0 == k).map(|(j, a)| (j, a.1)).collect();
            let mut seen = std::collections::HashSet::new();
            let mut changes = Vec::new();
            for row in &rows {
                let Value::Int(rv) = row[k] else { continue };
                if !seen.insert(rv) {
                    continue;
                }
                let rid = RowId { page: (rv >> 16) as u32, slot: (rv & 0xFFFF) as u16 };
                let Some(r) = self.current_row(ti, rid)? else { continue };
                matched += 1;
                let mut nv = r.vals.clone();
                for (j, ci) in &mine {
                    nv[*ci] = row[nt + j].clone();
                }
                let nv = check_row(&self.catalog.tables[ti], nv)?;
                if nv != r.vals {
                    changes.push((r, nv));
                }
            }
            let assigned: Vec<usize> = mine.iter().map(|(_, c)| *c).collect();
            if self.has_triggers(ti, "UPDATE") {
                // トリガーのある表は 1 行ずつ：BEFORE → 書き換え → AFTER
                for (r, nv) in changes {
                    let mut nv = nv;
                    self.fire_triggers(ti, "BEFORE", "UPDATE", Some(&r.vals), Some(&mut nv))?;
                    let nv = check_row(&self.catalog.tables[ti], nv)?;
                    if nv == r.vals {
                        continue;
                    }
                    let old = r.vals.clone();
                    let mut ch = vec![(r, nv)];
                    self.apply_on_update(ti, &assigned, &mut ch)?;
                    let mut new = ch[0].1.clone();
                    self.apply_updates(ti, ch, ts, 0)?;
                    total += 1;
                    self.fire_triggers(ti, "AFTER", "UPDATE", Some(&old), Some(&mut new))?;
                }
                continue;
            }
            self.apply_on_update(ti, &assigned, &mut changes)?;
            total += changes.len();
            self.apply_updates(ti, changes, ts, 0)?;
        }
        self.catalog.save(&mut self.pager)?;
        self.session.info = Some(format!("Rows matched: {matched}  Changed: {total}  Warnings: {}", crate::eval::warning_count()));
        Ok(Output::Affected(total))
    }

    fn delete_multi(&mut self, targets: Vec<String>, from: Vec<crate::ast::FromItem>, where_: Option<Expr>) -> Result<Output> {
        let aliases = Self::from_aliases(&from);
        let mut tlist = Vec::new();
        for t in &targets {
            let t = t.split('.').next_back().unwrap_or(t).to_string();
            if !aliases.iter().any(|(a, _)| a.eq_ignore_ascii_case(&t)) {
                return exec_err(format!("削除する表 {t} が FROM（USING）にありません"));
            }
            tlist.push(t);
        }
        let rows = self.join_rowids(&tlist, &from, Vec::new(), where_)?;
        let ts = self.write_ts();
        let mut total = 0;
        for (k, alias) in tlist.iter().enumerate() {
            let ti = self.alias_table(&from, alias)?;
            let mut seen = std::collections::HashSet::new();
            let mut hits = Vec::new();
            for row in &rows {
                let Value::Int(rv) = row[k] else { continue };
                if !seen.insert(rv) {
                    continue;
                }
                let rid = RowId { page: (rv >> 16) as u32, slot: (rv & 0xFFFF) as u16 };
                if let Some(r) = self.current_row(ti, rid)? {
                    hits.push(r);
                }
            }
            total += hits.len();
            if self.has_triggers(ti, "DELETE") {
                for r in hits {
                    let old = r.vals.clone();
                    self.fire_triggers(ti, "BEFORE", "DELETE", Some(&old), None)?;
                    self.delete_rows(ti, vec![r], ts, 0)?;
                    self.fire_triggers(ti, "AFTER", "DELETE", Some(&old), None)?;
                }
            } else {
                self.delete_rows(ti, hits, ts, 0)?;
            }
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(total))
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
            Statement::Update { table, where_, .. } | Statement::Delete { table, where_, .. } => {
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

    // ---------- 追加 ----------

    pub(crate) fn insert(&mut self, ins: Insert) -> Result<Output> {
        let (out, records, dups, multi) = self.insert_counted(ins)?;
        // 複数行・INSERT ... SELECT は「Records・Duplicates・Warnings」を返す（MySQL と同じ）
        if multi {
            self.session.info = Some(format!("Records: {records}  Duplicates: {dups}  Warnings: {}", crate::eval::warning_count()));
        }
        Ok(out)
    }

    /// INSERT して、(結果, 入れようとした行数, 重複した行数, 情報を返す形か) を返す
    pub(crate) fn insert_counted(&mut self, ins: Insert) -> Result<(Output, usize, usize, bool)> {
        let multi = matches!(&ins.source, InsertSource::Select(_)) || matches!(&ins.source, InsertSource::Values(v) if v.len() > 1);
        let ti = self.table_index(&ins.table)?;
        // 値を先に計算する（None は DEFAULT）
        let rows: Vec<Vec<Option<Value>>> = match ins.source {
            InsertSource::Values(mut rows) => {
                let mut out = Vec::with_capacity(rows.len());
                for r in &mut rows {
                    let mut vals = Vec::with_capacity(r.len());
                    for e in r.iter_mut() {
                        if is_default_marker(e) {
                            vals.push(None);
                            continue;
                        }
                        self.resolve_subqueries(e, &Scope::default())?;
                        vals.push(Some(eval(e, &Ctx::none())?));
                    }
                    out.push(vals);
                }
                out
            }
            InsertSource::Select(s) => self.query(*s)?.1.into_iter().map(|r| r.into_iter().map(Some).collect()).collect(),
        };
        let targets = self.target_columns(ti, ins.columns.as_deref())?;
        let on_dup = match ins.on_dup {
            None => None,
            Some((alias, assigns)) => {
                let t = &self.catalog.tables[ti];
                let mut v = Vec::new();
                for (c, e) in assigns {
                    let i = t.col_index(&c).ok_or_else(|| DbError::Exec(format!("列 {c} はテーブル {} にありません", t.name)))?;
                    v.push((i, e));
                }
                Some((alias, v))
            }
        };
        let mode = InsertMode { replace: ins.replace, ignore: ins.ignore, on_dup };
        let records = rows.len();
        let (out, dups) = self.insert_rows_mode(ti, &targets, rows, &mode)?;
        Ok((out, records, dups, multi))
    }

    pub(crate) fn target_columns(&self, ti: usize, columns: Option<&[String]>) -> Result<Vec<usize>> {
        let t = &self.catalog.tables[ti];
        match columns {
            Some(cs) => {
                let mut v = Vec::new();
                for c in cs {
                    let i = t.col_index(c).ok_or_else(|| DbError::Exec(format!("列 {c} はテーブル {} にありません", t.name)))?;
                    if v.contains(&i) {
                        return exec_err(format!("列 {c} が 2 回書かれています"));
                    }
                    v.push(i);
                }
                Ok(v)
            }
            None => Ok((0..t.columns.len()).collect()),
        }
    }

    pub(crate) fn insert_rows(&mut self, ti: usize, targets: &[usize], rows: Vec<Vec<Option<Value>>>) -> Result<Output> {
        Ok(self.insert_rows_mode(ti, targets, rows, &InsertMode::default())?.0)
    }

    /// 一意のキー（主キー・UNIQUE）で、この値とぶつかる今の行
    fn find_conflicts(&mut self, ti: usize, vals: &[Value]) -> Result<Vec<VRow>> {
        let uniques: Vec<Vec<usize>> = self.catalog.tables[ti].indexes.iter().filter(|x| x.unique).map(|x| x.columns.clone()).collect();
        let mut out: Vec<VRow> = Vec::new();
        for cols in uniques {
            let key: Vec<Value> = cols.iter().map(|&c| vals[c].clone()).collect();
            if key.iter().any(|v| v.is_null()) {
                continue;
            }
            for r in self.find_current_eq(ti, &cols, &key)? {
                if !out.iter().any(|x| x.rid == r.rid) {
                    out.push(r);
                }
            }
        }
        Ok(out)
    }

    /// 行を入れる。(結果, 一意のキーがぶつかった行の数) を返す
    fn insert_rows_mode(&mut self, ti: usize, targets: &[usize], rows: Vec<Vec<Option<Value>>>, mode: &InsertMode) -> Result<(Output, usize)> {
        let ts = self.write_ts();
        let ncols = self.catalog.tables[ti].columns.len();
        let mut first_id = None;
        let mut affected = 0;
        let mut dups = 0;
        let plain = !mode.replace && !mode.ignore && mode.on_dup.is_none();
        // トリガー（無い表は今までどおり）
        let trig_ins = self.has_triggers(ti, "INSERT");
        let trig_upd = mode.on_dup.is_some() && self.has_triggers(ti, "UPDATE");
        let trig_del = mode.replace && self.has_triggers(ti, "DELETE");
        for (ri, row) in rows.into_iter().enumerate() {
            if row.len() != targets.len() {
                return exec_err(format!("{} 行目：値の数（{}）が列の数（{}）と合いません", ri + 1, row.len(), targets.len()));
            }
            let mut vals: Vec<Option<Value>> = vec![None; ncols];
            for (v, &ci) in row.into_iter().zip(targets) {
                vals[ci] = v;
            }
            let mut row_id = None;
            let mut full = self.complete_row(ti, vals, &mut row_id)?;
            if trig_ins {
                // BEFORE INSERT は NEW を書き換えられる。書き換えた値も型・NOT NULL などを確かめ直す。
                // 振った AUTO_INCREMENT の番号は、BEFORE の間は 0 に見せる（MySQL と同じ。トリガーが入れなければ戻す）
                let ai = if row_id.is_some() { self.catalog.tables[ti].columns.iter().position(|c| c.auto_increment) } else { None };
                let generated = ai.map(|i| std::mem::replace(&mut full[i], Value::Int(0)));
                self.fire_triggers(ti, "BEFORE", "INSERT", None, Some(&mut full))?;
                if let (Some(i), Some(g)) = (ai, generated)
                    && matches!(full[i], Value::Int(0) | Value::Null)
                {
                    full[i] = g;
                }
                full = check_row(&self.catalog.tables[ti], full)?;
            }
            let conflicts = if plain { Vec::new() } else { self.find_conflicts(ti, &full)? };
            if conflicts.is_empty() {
                if mode.ignore
                    && mode.on_dup.is_none()
                    && let Err(e) = self.check_fk_child(ti, &full)
                {
                    crate::eval::push_warning(e.to_string());
                    continue;
                }
                self.put_version(ti, ts, &full)?;
                self.check_fk_child(ti, &full)?;
                if first_id.is_none() {
                    first_id = row_id;
                }
                affected += 1;
                if trig_ins {
                    self.fire_triggers(ti, "AFTER", "INSERT", None, Some(&mut full.clone()))?;
                }
            } else if let Some((alias, assigns)) = &mode.on_dup {
                // ON DUPLICATE KEY UPDATE：ぶつかった行を書き換える
                dups += 1;
                let target = conflicts.into_iter().next().unwrap();
                let t = self.catalog.tables[ti].clone();
                let scope = table_scope(&t, false);
                let mut nr = target.vals.clone();
                for (ci, e) in assigns {
                    let mut e = e.clone();
                    bind_new_values(&mut e, &t, &full, alias.as_deref());
                    self.resolve_subqueries(&mut e, &scope)?;
                    nr[*ci] = eval(&e, &Ctx::row(&scope, &target.vals, None))?;
                }
                let mut nr = check_row(&t, nr)?;
                if trig_upd {
                    self.fire_triggers(ti, "BEFORE", "UPDATE", Some(&target.vals), Some(&mut nr))?;
                    nr = check_row(&t, nr)?;
                }
                if nr != target.vals {
                    let assigned: Vec<usize> = assigns.iter().map(|(i, _)| *i).collect();
                    let old = target.vals.clone();
                    let mut changes = vec![(target, nr)];
                    self.apply_on_update(ti, &assigned, &mut changes)?;
                    let mut new = changes[0].1.clone();
                    self.apply_updates(ti, changes, ts, 0)?;
                    affected += 2;
                    if trig_upd {
                        self.fire_triggers(ti, "AFTER", "UPDATE", Some(&old), Some(&mut new))?;
                    }
                }
            } else if mode.replace {
                // REPLACE：ぶつかった行を消してから入れる
                dups += 1;
                affected += conflicts.len();
                if trig_del {
                    for c in conflicts {
                        let old = c.vals.clone();
                        self.fire_triggers(ti, "BEFORE", "DELETE", Some(&old), None)?;
                        self.delete_rows(ti, vec![c], ts, 0)?;
                        self.fire_triggers(ti, "AFTER", "DELETE", Some(&old), None)?;
                    }
                } else {
                    self.delete_rows(ti, conflicts, ts, 0)?;
                }
                self.put_version(ti, ts, &full)?;
                self.check_fk_child(ti, &full)?;
                if first_id.is_none() {
                    first_id = row_id;
                }
                affected += 1;
                if trig_ins {
                    self.fire_triggers(ti, "AFTER", "INSERT", None, Some(&mut full.clone()))?;
                }
            }
            else {
                // INSERT IGNORE でぶつかった行は入れない
                dups += 1;
                crate::eval::push_warning(format!("{} 行目：主キーか一意インデックスに同じ値が既にあります（入れませんでした）", ri + 1));
            }
        }
        if let Some(id) = first_id {
            self.set_last_insert_id(id);
        }
        self.catalog.save(&mut self.pager)?;
        Ok((Output::Affected(affected), dups))
    }

    /// ON UPDATE CURRENT_TIMESTAMP などを、代入していない列に入れる
    fn apply_on_update(&mut self, ti: usize, assigned: &[usize], changes: &mut [(VRow, Vec<Value>)]) -> Result<()> {
        let on_update: Vec<(usize, Value)> = self.catalog.tables[ti]
            .columns
            .iter()
            .enumerate()
            .filter(|(i, c)| c.on_update.is_some() && !assigned.contains(i))
            .map(|(i, c)| Ok((i, eval(&parse_expr(c.on_update.as_ref().unwrap())?, &Ctx::none())?)))
            .collect::<Result<_>>()?;
        for (_, nr) in changes.iter_mut() {
            for (i, v) in &on_update {
                nr[*i] = v.clone();
            }
        }
        Ok(())
    }

    /// 足りない列を既定値・AUTO_INCREMENT で埋め、型と制約を確かめる
    pub(crate) fn complete_row(&mut self, ti: usize, vals: Vec<Option<Value>>, first_id: &mut Option<i64>) -> Result<Vec<Value>> {
        let mut out = Vec::with_capacity(vals.len());
        {
            let t = &self.catalog.tables[ti];
            for (c, v) in t.columns.iter().zip(vals) {
                out.push(match v {
                    Some(_) if c.generated.is_some() => {
                        return exec_err(format!("生成列 {} には値を指定できません（表 {}）", c.name, t.name));
                    }
                    None if c.generated.is_some() => Value::Null,
                    Some(v) => v,
                    None if c.auto_increment => Value::Null,
                    None => match default_value(c)? {
                        Some(d) => d,
                        None if c.not_null => {
                            return exec_err(format!("列 {} に値がありません（既定値がありません）", c.name))
                        }
                        None => Value::Null,
                    },
                });
            }
        }
        if let Some(ai) = self.catalog.tables[ti].auto_col() {
            // sql_mode の NO_AUTO_VALUE_ON_ZERO（mysqldump が使う）なら、0 は番号を振らずに 0 のまま入れる
            let zero_is_value = crate::infoschema::sys_var("sql_mode").is_some_and(|v| v.to_string().to_ascii_uppercase().contains("NO_AUTO_VALUE_ON_ZERO"));
            let given = match out[ai].clone().coerce(DataType::Int) {
                Some(Value::Int(n)) if n != 0 || zero_is_value => Some(n),
                _ if out[ai].is_null() || matches!(out[ai].clone().coerce(DataType::Int), Some(Value::Int(0))) => None,
                _ => Some(0),
            };
            let sysint = |k: &str| crate::infoschema::sys_var(k).and_then(|v| v.coerce(DataType::Int)).and_then(|v| if let Value::Int(i) = v { Some(i) } else { None });
            let inc = sysint("auto_increment_increment").unwrap_or(1).clamp(1, 65_535);
            let off = sysint("auto_increment_offset").unwrap_or(1).clamp(1, 65_535);
            let off = if off > inc { 1 } else { off };
            let t = &mut self.catalog.tables[ti];
            let (_, max) = t.columns[ai].info.int_range();
            let max = max.min(i64::MAX as i128) as i64;
            match given {
                None => {
                    // 今の値より大きく、offset + inc × k の形の一番小さい値（MySQL と同じ）
                    let cur = t.auto_inc;
                    let next = if inc == 1 {
                        cur.checked_add(1)
                    } else {
                        let k = if cur < off { 0 } else { (cur - off) / inc + 1 };
                        k.checked_mul(inc).and_then(|x| x.checked_add(off))
                    };
                    // 型の上限を超えたら上限の値を使う（あれば重複のエラーになる。MySQL と同じ）
                    let next = next.map(|n| n.min(max)).unwrap_or(max);
                    t.auto_inc = next;
                    out[ai] = Value::Int(next);
                    first_id.get_or_insert(next);
                }
                Some(n) => {
                    if n > t.auto_inc {
                        t.auto_inc = n;
                    }
                }
            }
        }
        let t = &self.catalog.tables[ti];
        fill_generated(t, &mut out)?;
        let out = check_row(t, out)?;
        check_constraints(t, &out)?;
        self.check_view_option(ti, &out)?;
        Ok(out)
    }

    // ---------- 外部キー ----------

    /// cols = vals の今の行
    pub(crate) fn find_current_eq(&mut self, ti: usize, cols: &[usize], vals: &[Value]) -> Result<Vec<VRow>> {
        let t = &self.catalog.tables[ti];
        let rows = match t.indexes.iter().position(|ix| ix.columns.len() >= cols.len() && ix.columns[..cols.len()] == *cols) {
            Some(ixp) => {
                let eqv: Option<Vec<Value>> = cols.iter().zip(vals).map(|(&c, v)| compatible(v.clone(), &t.columns[c])).collect();
                match eqv {
                    Some(eq) => fetch(&mut self.pager, t, &Plan::Index { ix: ixp, eq, lo: None, hi: None })?,
                    None => scan_versions(&mut self.pager, t, &Version::Current)?,
                }
            }
            None => scan_versions(&mut self.pager, t, &Version::Current)?,
        };
        Ok(rows
            .into_iter()
            .filter(|r| keys_equal(&cols.iter().map(|&c| r.vals[c].clone()).collect::<Vec<_>>(), vals))
            .collect())
    }

    fn fk_parent(&self, fk: &ForeignKey) -> Result<(usize, Vec<usize>)> {
        let pti = self.table_index(&fk.ref_table)?;
        let p = &self.catalog.tables[pti];
        let cols = fk
            .ref_columns
            .iter()
            .map(|c| p.col_index(c).ok_or_else(|| DbError::Exec(format!("外部キー {} の参照先の列 {c} がありません", fk.name))))
            .collect::<Result<Vec<_>>>()?;
        Ok((pti, cols))
    }

    /// 子の行の外部キーの値が、親の表にあるか
    pub(crate) fn check_fk_child(&mut self, ti: usize, vals: &[Value]) -> Result<()> {
        if !self.session.fk_checks {
            return Ok(());
        }
        let fks = self.catalog.tables[ti].fks.clone();
        for fk in &fks {
            let key: Vec<Value> = fk.columns.iter().map(|&c| vals[c].clone()).collect();
            if key.iter().any(|v| v.is_null()) {
                continue;
            }
            let (pti, pcols) = self.fk_parent(fk)?;
            let parents = self.find_current_eq(pti, &pcols, &key)?;
            // 親の行を共有ロックで押さえる（確定するまで、ほかのトランザクションに消させない）
            if let Some(p) = parents.first() {
                self.share_row(pti, p.rid)?;
            }
            if parents.is_empty() {
                let shown: Vec<String> = key.iter().map(|v| v.to_sql()).collect();
                return exec_err(format!(
                    "外部キー {}：{} に {} がありません",
                    fk.name,
                    fk.ref_table,
                    if shown.len() == 1 { shown[0].clone() } else { format!("({})", shown.join(", ")) }
                ));
            }
        }
        Ok(())
    }

    /// この表を参照している外部キー（子の表の番号と定義）
    pub(crate) fn referencing(&self, name: &str) -> Vec<(usize, ForeignKey)> {
        let mut v = Vec::new();
        for (cti, t) in self.catalog.tables.iter().enumerate() {
            for fk in &t.fks {
                if fk.ref_table.eq_ignore_ascii_case(name) {
                    v.push((cti, fk.clone()));
                }
            }
        }
        v
    }

    /// 親の行を消した・キーを変えたときに、子の行を CASCADE・SET NULL・RESTRICT で扱う
    fn on_parent_change(&mut self, ti: usize, old: &[VRow], new: Option<&[Vec<Value>]>, ts: i64, depth: usize) -> Result<()> {
        if !self.session.fk_checks {
            return Ok(());
        }
        if depth > MAX_CASCADE {
            return exec_err("外部キーの連鎖が深すぎます（15 段まで）");
        }
        let name = self.catalog.tables[ti].name.clone();
        for (cti, fk) in self.referencing(&name) {
            let (_, pcols) = self.fk_parent(&fk)?;
            for (k, o) in old.iter().enumerate() {
                let old_key: Vec<Value> = pcols.iter().map(|&c| o.vals[c].clone()).collect();
                if old_key.iter().any(|v| v.is_null()) {
                    continue;
                }
                let new_key: Option<Vec<Value>> = new.map(|n| pcols.iter().map(|&c| n[k][c].clone()).collect());
                if new_key.as_ref().is_some_and(|nk| keys_equal(nk, &old_key)) {
                    continue;
                }
                // ほかの行が同じキーを持っていれば子はそのまま
                if !self.find_current_eq(ti, &pcols, &old_key)?.is_empty() {
                    continue;
                }
                let children = self.find_current_eq(cti, &fk.columns, &old_key)?;
                if children.is_empty() {
                    continue;
                }
                let action = if new.is_some() { fk.on_update } else { fk.on_delete };
                let child_name = self.catalog.tables[cti].name.clone();
                match action {
                    FkAction::Restrict | FkAction::NoAction => {
                        return exec_err(format!(
                            "外部キー {}：{child_name} の行がこの行を参照しているので{}できません",
                            fk.name,
                            if new.is_some() { "キーを変更" } else { "削除" }
                        ));
                    }
                    FkAction::Cascade if new_key.is_none() => self.delete_rows(cti, children, ts, depth + 1)?,
                    _ => {
                        let changes = children
                            .into_iter()
                            .map(|r| {
                                let mut v = r.vals.clone();
                                for (i, &c) in fk.columns.iter().enumerate() {
                                    v[c] = match (&new_key, action) {
                                        (Some(nk), FkAction::Cascade) => nk[i].clone(),
                                        _ => Value::Null,
                                    };
                                }
                                (r, v)
                            })
                            .collect();
                        self.apply_updates(cti, changes, ts, depth + 1)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn delete_rows(&mut self, ti: usize, rows: Vec<VRow>, ts: i64, depth: usize) -> Result<()> {
        // 連鎖の途中で同じ行がもう消えていることがある
        let mut live = Vec::with_capacity(rows.len());
        for r in rows {
            if let Some((_, until)) = version_times(&mut self.pager, r.rid)?
                && until != ts
                && (until == CURRENT || until < 0)
            {
                live.push(r);
            }
        }
        let rows = live;
        for r in &rows {
            self.end_version(ti, r, ts)?;
        }
        self.on_parent_change(ti, &rows, None, ts, depth)
    }

    /// 行を新しい値に置き換える（型・CHECK・一意・外部キーも確かめる）
    fn apply_updates(&mut self, ti: usize, changes: Vec<(VRow, Vec<Value>)>, ts: i64, depth: usize) -> Result<()> {
        let mut olds = Vec::with_capacity(changes.len());
        let mut news = Vec::with_capacity(changes.len());
        for (r, mut nv) in changes {
            let t = &self.catalog.tables[ti];
            fill_generated(t, &mut nv)?;
            let nv = check_row(t, nv)?;
            check_constraints(t, &nv)?;
            if depth == 0 {
                self.check_view_option(ti, &nv)?;
            }
            olds.push(r);
            news.push(nv);
        }
        // 索引（FULLTEXT も）の値が 1 つも変わらない行は、新しい版の索引を足さない（確定のときに中身を入れ替える）
        let me = self.session.txn.id;
        let tname = self.catalog.tables[ti].name.to_lowercase();
        let origins: Vec<Option<RowId>> = {
            let t = &self.catalog.tables[ti];
            let can = me != 0 && self.session.txn.exclusive_at.is_none() && self.txns.exclusive != Some(me);
            olds.iter()
                .zip(&news)
                .map(|(r, nv)| {
                    let same = t.indexes.iter().all(|ix| key_prefix(&r.vals, &ix.columns) == key_prefix(nv, &ix.columns))
                        && t.fulltext.iter().all(|f| f.columns.iter().all(|&c| r.vals[c] == nv[c]));
                    if !can || !same {
                        None
                    } else if r.since >= 0 && r.until == CURRENT {
                        Some(r.rid)
                    } else if r.since == -me {
                        MOVED.with(|m| m.borrow().rev.get(&(tname.clone(), r.rid)).copied())
                    } else {
                        None
                    }
                })
                .collect()
        };
        // 先に古い版をすべて終わらせてから新しい版を入れる（主キーの入れ替えもできる）
        for r in &olds {
            self.end_version(ti, r, ts)?;
        }
        for (nv, origin) in news.iter().zip(&origins) {
            match origin {
                Some(x) => {
                    let y = heap::insert(&mut self.pager, &mut self.catalog.tables[ti], &encode_version(ts, CURRENT, nv))?;
                    self.note_row(ti, nv);
                    self.session.txn.touch(self.catalog.tables[ti].name.clone(), y, true);
                    MOVED.with(|m| {
                        let mut m = m.borrow_mut();
                        m.fwd.insert((tname.clone(), *x), y);
                        m.rev.insert((tname.clone(), y), *x);
                    });
                }
                None => {
                    self.put_version(ti, ts, nv)?;
                }
            }
        }
        let fk_cols: Vec<usize> = self.catalog.tables[ti].fks.iter().flat_map(|f| f.columns.clone()).collect();
        for (o, nv) in olds.iter().zip(&news) {
            if fk_cols.iter().any(|&c| o.vals[c].compare(&nv[c]) != Some(Ordering::Equal)) {
                self.check_fk_child(ti, nv)?;
            }
        }
        self.on_parent_change(ti, &olds, Some(&news), ts, depth)
    }

    // ---------- 更新・削除 ----------

    /// UPDATE・DELETE の対象の行と、UPDATE なら新しい値（未検査）を計算する
    /// 大きな UPDATE・DELETE を少しずつ処理できる形なら、WHERE に当たる行の場所を返す（CHUNK_MIN 行より多いときだけ）。
    /// ORDER BY・LIMIT・サブクエリ・履歴の列があれば None（今までどおり全部を先に集める）
    fn chunk_rids(&mut self, ti: usize, where_: &Option<Expr>, assigns: &[(usize, Expr)], order_by: &[(Expr, bool)], limit: Option<u64>) -> Result<Option<Vec<RowId>>> {
        if !order_by.is_empty()
            || limit.is_some()
            || where_.as_ref().is_some_and(|w| w.has_subquery() || mentions_history(w))
            || assigns.iter().any(|(_, e)| e.has_subquery() || mentions_history(e))
        {
            return Ok(None);
        }
        let t = self.catalog.tables[ti].clone();
        let scope = table_scope(&t, false);
        let p = plan(&t, where_.as_ref());
        let mut test = |vals: &[Value]| -> Result<bool> {
            match where_ {
                Some(w) => Ok(is_true(&eval(w, &Ctx::row(&scope, vals, None))?)),
                None => Ok(true),
            }
        };
        let rids = match plan_rids(&mut self.pager, &t, &p, |ixm| ixm.root)? {
            // 索引で絞れるなら、その行だけ読んで確かめる
            Some(cand) => {
                if cand.len() <= self.chunk_min {
                    return Ok(None);
                }
                let mut out = Vec::new();
                for c in cand.chunks(CHUNK_ROWS) {
                    for r in load_rows(&mut self.pager, &t, c)? {
                        if test(&r.vals)? {
                            out.push(r.rid);
                        }
                    }
                }
                out
            }
            None => scan_rids(&mut self.pager, &t, &mut test)?,
        };
        Ok((rids.len() > self.chunk_min).then_some(rids))
    }

    /// 少しずつ処理する UPDATE・DELETE の 1 つの塊：行を読み直し、まだ WHERE に当たるものだけ（UPDATE なら新しい値も）
    fn chunk_changes(&mut self, ti: usize, rids: &[RowId], where_: &Option<Expr>, assigns: &[(usize, Expr)], defaults: &[Option<Value>]) -> Result<Vec<(VRow, Vec<Value>)>> {
        let t = self.catalog.tables[ti].clone();
        let scope = table_scope(&t, false);
        let mut out = Vec::with_capacity(rids.len());
        for r in load_rows(&mut self.pager, &t, rids)? {
            let ctx = Ctx::row(&scope, &r.vals, None);
            if let Some(w) = where_
                && !is_true(&eval(w, &ctx)?)
            {
                continue;
            }
            let mut nr = r.vals.clone();
            for ((ci, e), d) in assigns.iter().zip(defaults) {
                nr[*ci] = match d {
                    Some(v) => v.clone(),
                    None => eval(e, &ctx)?,
                };
            }
            out.push((r, nr));
        }
        Ok(out)
    }

    fn plan_changes(
        &mut self,
        ti: usize,
        mut where_: Option<Expr>,
        mut assigns: Vec<(usize, Expr)>,
        order_by: &[(Expr, bool)],
        limit: Option<u64>,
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
        let defaults: Vec<Option<Value>> = assigns
            .iter()
            .map(|(ci, e)| if is_default_marker(e) { Ok(Some(default_value(&t.columns[*ci])?.unwrap_or(Value::Null))) } else { Ok(None) })
            .collect::<Result<_>>()?;
        let mut rows = fetch(&mut self.pager, &t, &plan(&t, where_.as_ref()))?;
        // ORDER BY・LIMIT：先に WHERE で絞ってから並べて切る
        if !order_by.is_empty() || limit.is_some() {
            let mut kept = Vec::new();
            for r in rows {
                let vals = if history { ext_values(&r) } else { r.vals.clone() };
                if let Some(w) = &where_
                    && !w.has_subquery()
                    && !is_true(&eval(w, &Ctx::row(&scope, &vals, None))?)
                {
                    continue;
                }
                let keys = order_by.iter().map(|(e, _)| eval(e, &Ctx::row(&scope, &vals, None))).collect::<Result<Vec<_>>>()?;
                kept.push((keys, r));
            }
            kept.sort_by(|a, b| {
                for (i, (_, desc)) in order_by.iter().enumerate() {
                    let o = crate::value::sort_cmp(&a.0[i], &b.0[i]);
                    let o = if *desc { o.reverse() } else { o };
                    if o != Ordering::Equal {
                        return o;
                    }
                }
                Ordering::Equal
            });
            rows = kept.into_iter().map(|(_, r)| r).collect();
            if let Some(n) = limit {
                rows.truncate(n as usize);
            }
        }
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
                for ((ci, e), d) in assigns.iter().zip(&defaults) {
                    nr[*ci] = match d {
                        Some(v) => v.clone(),
                        None => eval(e, &ctx)?,
                    };
                }
                out.push((r, nr));
            }
            Ok(out)
        })
    }

    fn update(
        &mut self,
        table: &str,
        assignments: Vec<(String, Expr)>,
        where_: Option<Expr>,
        order_by: Vec<(Expr, bool)>,
        limit: Option<u64>,
        ignore: bool,
    ) -> Result<Output> {
        let ti = self.table_index(table)?;
        let mut assigns = Vec::new();
        {
            let t = &self.catalog.tables[ti];
            for (c, e) in assignments {
                let i = t.col_index(&c).ok_or_else(|| DbError::Exec(format!("列 {c} はテーブル {} にありません", t.name)))?;
                reject_generated_assign(t, i, &e)?;
                if t.columns[i].generated.is_some() {
                    // SET 生成列 = DEFAULT は何もしない
                    continue;
                }
                assigns.push((i, e));
            }
        }
        let assigned: Vec<usize> = assigns.iter().map(|(i, _)| *i).collect();
        // 当たる行が多い文は、行の場所だけを集めて少しずつ読み直して書き換える（全部の行をメモリに並べない）
        if !self.has_triggers(ti, "UPDATE")
            && let Some(rids) = self.chunk_rids(ti, &where_, &assigns, &order_by, limit)?
        {
            let defaults: Vec<Option<Value>> = {
                let t = &self.catalog.tables[ti];
                assigns
                    .iter()
                    .map(|(ci, e)| if is_default_marker(e) { Ok(Some(default_value(&t.columns[*ci])?.unwrap_or(Value::Null))) } else { Ok(None) })
                    .collect::<Result<_>>()?
            };
            let ts = self.write_ts();
            let (mut matched, mut n) = (0, 0);
            for c in rids.chunks(CHUNK_ROWS) {
                let mut changes = Vec::new();
                for (r, nr) in self.chunk_changes(ti, c, &where_, &assigns, &defaults)? {
                    matched += 1;
                    let nr = match check_row(&self.catalog.tables[ti], nr) {
                        Ok(nr) => nr,
                        Err(DbError::Exec(m)) if ignore => {
                            crate::eval::push_warning(m);
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    if nr != r.vals {
                        changes.push((r, nr));
                    }
                }
                if changes.is_empty() {
                    continue;
                }
                self.apply_on_update(ti, &assigned, &mut changes)?;
                if ignore {
                    for ch in changes {
                        if self.try_row(|db| db.apply_updates(ti, vec![ch], ts, 0))?.is_some() {
                            n += 1;
                        }
                    }
                } else {
                    n += changes.len();
                    self.apply_updates(ti, changes, ts, 0)?;
                }
            }
            self.catalog.save(&mut self.pager)?;
            self.session.info = Some(format!("Rows matched: {matched}  Changed: {n}  Warnings: {}", crate::eval::warning_count()));
            return Ok(Output::Affected(n));
        }
        let mut changes = Vec::new();
        let planned = self.plan_changes(ti, where_, assigns, &order_by, limit)?;
        let matched = planned.len();
        let info = |db: &mut Self, changed: usize| {
            db.session.info = Some(format!("Rows matched: {matched}  Changed: {changed}  Warnings: {}", crate::eval::warning_count()));
        };
        if self.has_triggers(ti, "UPDATE") {
            // トリガーのある表は 1 行ずつ：BEFORE（NEW を書き換えられる）→ 書き換え → AFTER（MySQL と同じ順）
            let ts = self.write_ts();
            let mut n = 0;
            for (r, nr) in planned {
                let mut nr = match check_row(&self.catalog.tables[ti], nr) {
                    Ok(nr) => nr,
                    Err(DbError::Exec(m)) if ignore => {
                        crate::eval::push_warning(m);
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                self.fire_triggers(ti, "BEFORE", "UPDATE", Some(&r.vals), Some(&mut nr))?;
                let nr = check_row(&self.catalog.tables[ti], nr)?;
                if nr == r.vals {
                    // 変わらない行は書き換えないが、AFTER UPDATE は動く（MySQL と同じ）
                    let old = r.vals.clone();
                    self.fire_triggers(ti, "AFTER", "UPDATE", Some(&old), Some(&mut old.clone()))?;
                    continue;
                }
                let old = r.vals.clone();
                let mut ch = vec![(r, nr)];
                self.apply_on_update(ti, &assigned, &mut ch)?;
                let mut new = ch[0].1.clone();
                if ignore {
                    if self.try_row(|db| db.apply_updates(ti, ch, ts, 0))?.is_none() {
                        continue;
                    }
                } else {
                    self.apply_updates(ti, ch, ts, 0)?;
                }
                n += 1;
                self.fire_triggers(ti, "AFTER", "UPDATE", Some(&old), Some(&mut new))?;
            }
            self.catalog.save(&mut self.pager)?;
            info(self, n);
            return Ok(Output::Affected(n));
        }
        for (r, nr) in planned {
            // 型をそろえてから、変わったかどうかを見る
            let nr = match check_row(&self.catalog.tables[ti], nr) {
                Ok(nr) => nr,
                Err(DbError::Exec(m)) if ignore => {
                    crate::eval::push_warning(m);
                    continue;
                }
                Err(e) => return Err(e),
            };
            if nr == r.vals {
                continue;
            }
            changes.push((r, nr));
        }
        if changes.is_empty() {
            info(self, 0);
            return Ok(Output::Affected(0));
        }
        // ON UPDATE CURRENT_TIMESTAMP など
        self.apply_on_update(ti, &assigned, &mut changes)?;
        let ts = self.write_ts();
        let n = if ignore {
            // 1 行ずつ試して、失敗した行（重複・外部キー・CHECK など）は飛ばす
            let mut n = 0;
            for c in changes {
                if self.try_row(|db| db.apply_updates(ti, vec![c], ts, 0))?.is_some() {
                    n += 1;
                }
            }
            n
        } else {
            let n = changes.len();
            self.apply_updates(ti, changes, ts, 0)?;
            n
        };
        self.catalog.save(&mut self.pager)?;
        info(self, n);
        Ok(Output::Affected(n))
    }

    /// 1 行分の変更を試す。IGNORE で飛ばせる失敗なら、その行の変更だけを取り消して警告に残し None
    fn try_row<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<Option<T>> {
        let saved = self.catalog.clone();
        let outer = self.pager.begin_nested();
        match f(self) {
            Ok(v) => {
                self.pager.end_nested(outer, true);
                Ok(Some(v))
            }
            Err(DbError::Exec(m)) => {
                self.pager.end_nested(outer, false);
                self.catalog = saved;
                crate::eval::push_warning(m);
                Ok(None)
            }
            Err(e) => {
                self.pager.end_nested(outer, true);
                Err(e)
            }
        }
    }

    fn delete(&mut self, table: &str, where_: Option<Expr>, order_by: Vec<(Expr, bool)>, limit: Option<u64>, ignore: bool) -> Result<Output> {
        let ti = self.table_index(table)?;
        // 当たる行が多い文は、行の場所だけを集めて少しずつ消す（全部の行をメモリに並べない）
        if !self.has_triggers(ti, "DELETE")
            && let Some(rids) = self.chunk_rids(ti, &where_, &[], &order_by, limit)?
        {
            let ts = self.write_ts();
            let mut n = 0;
            for c in rids.chunks(CHUNK_ROWS) {
                let hits: Vec<VRow> = self.chunk_changes(ti, c, &where_, &[], &[])?.into_iter().map(|(r, _)| r).collect();
                if ignore {
                    for r in hits {
                        if self.try_row(|db| db.delete_rows(ti, vec![r], ts, 0))?.is_some() {
                            n += 1;
                        }
                    }
                } else {
                    n += hits.len();
                    if !hits.is_empty() {
                        self.delete_rows(ti, hits, ts, 0)?;
                    }
                }
            }
            self.catalog.save(&mut self.pager)?;
            return Ok(Output::Affected(n));
        }
        let hits: Vec<VRow> = self.plan_changes(ti, where_, Vec::new(), &order_by, limit)?.into_iter().map(|(r, _)| r).collect();
        if hits.is_empty() {
            return Ok(Output::Affected(0));
        }
        let ts = self.write_ts();
        let n = if self.has_triggers(ti, "DELETE") {
            // トリガーのある表は 1 行ずつ：BEFORE → 削除 → AFTER（MySQL と同じ順）
            let mut n = 0;
            for r in hits {
                let old = r.vals.clone();
                self.fire_triggers(ti, "BEFORE", "DELETE", Some(&old), None)?;
                if ignore {
                    if self.try_row(|db| db.delete_rows(ti, vec![r], ts, 0))?.is_none() {
                        continue;
                    }
                } else {
                    self.delete_rows(ti, vec![r], ts, 0)?;
                }
                n += 1;
                self.fire_triggers(ti, "AFTER", "DELETE", Some(&old), None)?;
            }
            n
        } else if ignore {
            // 外部キーで消せない行（RESTRICT）は飛ばす
            let mut n = 0;
            for r in hits {
                if self.try_row(|db| db.delete_rows(ti, vec![r], ts, 0))?.is_some() {
                    n += 1;
                }
            }
            n
        } else {
            let n = hits.len();
            self.delete_rows(ti, hits, ts, 0)?;
            n
        };
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Affected(n))
    }

    fn purge_history(&mut self, table: &str, before: Option<Expr>) -> Result<Output> {
        let ti = self.table_index(table)?;
        let limit = match before {
            None => CURRENT,
            Some(e) => history_time(&eval(&e, &Ctx::none())?)?,
        };
        let t = &self.catalog.tables[ti];
        let old: Vec<VRow> = scan_versions(&mut self.pager, t, &Version::All)?
            .into_iter()
            .filter(|r| r.until >= 0 && r.until != CURRENT && r.until <= limit)
            .collect();
        let hist = t.primary().filter(|_| t.hist_root != 0).map(|p| (t.hist_root, p.columns.clone()));
        for r in &old {
            if let Some((root, cols)) = &hist {
                btree::remove(&mut self.pager, *root, &hist_key(&r.vals, cols, r.since, r.rid))?;
            }
            heap::delete(&mut self.pager, r.rid)?;
            heap::note_space(&mut self.pager, &mut self.catalog.tables[ti], r.rid.page)?;
        }
        Ok(Output::Affected(old.len()))
    }
}
