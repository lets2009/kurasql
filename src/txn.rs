//! トランザクション：書き込みどうしの同時実行（行ごとのロック）と、確定・取り消し。
//!
//! 書き込む版には「-番号」を書き（executor.rs の説明を参照）、確定のときに時刻へ書き換える。
//! 取り消しは、入れた版を消し、終わらせた版を元に戻す（ページはほかのトランザクションと共有なので、
//! ページを丸ごと戻すことはしない）。
//!
//! 表の形を変える文（CREATE・ALTER・DROP など）は「ひとり占め」で動く：ほかの書き込み中の
//! トランザクションが終わるのを待ち、終わるまでほかの書き込みを待たせる。ひとり占めの間に
//! 変えたページは控えておき、取り消すときはページごと戻す。
use crate::error::{DbError, Result};
use crate::executor::{read_version, unindex_version, CURRENT, VIEWER};
use crate::heap::{self, RowId};
use crate::time;
use crate::value::Value;
use crate::Database;
use std::collections::HashSet;

pub const READ_UNCOMMITTED: u8 = 0;
pub const READ_COMMITTED: u8 = 1;
pub const REPEATABLE_READ: u8 = 2;
pub const SERIALIZABLE: u8 = 3;

pub fn isolation_name(i: u8) -> &'static str {
    ["READ-UNCOMMITTED", "READ-COMMITTED", "REPEATABLE-READ", "SERIALIZABLE"][i.min(3) as usize]
}

pub fn isolation_of(s: &str) -> Option<u8> {
    Some(match s.to_ascii_uppercase().replace(' ', "-").as_str() {
        "READ-UNCOMMITTED" => READ_UNCOMMITTED,
        "READ-COMMITTED" => READ_COMMITTED,
        "REPEATABLE-READ" => REPEATABLE_READ,
        "SERIALIZABLE" => SERIALIZABLE,
        _ => return None,
    })
}

/// 書き込んだ版の控え
#[derive(Debug, Clone)]
pub(crate) struct Touch {
    table: String,
    rid: RowId,
    /// true = 入れた版、false = 終わらせた版
    insert: bool,
}

/// 接続ごとのトランザクションの状態
#[derive(Debug, Clone, Default)]
pub struct TxnState {
    /// トランザクションの途中か（BEGIN の後、または autocommit = 0）
    pub(crate) in_txn: bool,
    /// 番号（0 = まだ書き込みをしていない）
    pub(crate) id: i64,
    pub(crate) touches: Vec<Touch>,
    /// SAVEPOINT（名前, その時の touches の数, その時の表の形を変えた回数, その時の rows の数）
    pub(crate) savepoints: Vec<(String, usize, usize, usize)>,
    /// 表の形を変えた回数
    pub(crate) ddl_count: usize,
    /// ひとり占めを始めた時の touches の数
    pub(crate) exclusive_at: Option<usize>,
    /// ひとり占めの間の表の名前の変更（古い名前, 新しい名前）
    pub(crate) renames: Vec<(String, String)>,
    /// REPEATABLE READ：見る時点（この時刻までに確定した内容。0 = まだ決めていない）
    pub(crate) snapshot: i64,
    /// 見る時点を台帳に登録したときの番号（0 = 登録していない）
    pub(crate) snap_key: u64,
    /// このトランザクションの分離レベル（None = 接続の設定）
    pub(crate) isolation: Option<u8>,
    /// 書き込んだ行の主キー（表の名前（小文字）, キー）。REPEATABLE READ では、この行の古い版を見せない
    pub(crate) rows: Vec<(String, Vec<u8>)>,
    /// 表の形を変えた表と、変え方（変更の通知用）
    pub(crate) ddl: Vec<(String, &'static str)>,
    /// 索引を付け替えずに新しい版を作った行（文を実行している間は executor::MOVED にある）
    pub(crate) moved: crate::executor::Moved,
    /// SAVEPOINT ごとの、その時の転送表（そこまで戻すときに戻す）
    pub(crate) moved_saves: Vec<(String, crate::executor::Moved)>,
}


/// 終わった版を残す既定の期間（秒。0 は無期限）。表ごとの HISTORY_RETENTION が無い表に使う
pub static HISTORY_RETENTION: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(30 * 86_400);

/// 「30d」「12h」「90m」「3600」（秒）のような期間を秒にする。0 は無期限
pub fn parse_retention(s: &str) -> Option<i64> {
    let s = s.trim().to_ascii_lowercase();
    let (num, mul) = match s.chars().last()? {
        'y' => (&s[..s.len() - 1], 365 * 86_400),
        'w' => (&s[..s.len() - 1], 7 * 86_400),
        'd' => (&s[..s.len() - 1], 86_400),
        'h' => (&s[..s.len() - 1], 3600),
        'm' => (&s[..s.len() - 1], 60),
        's' => (&s[..s.len() - 1], 1),
        _ => (s.as_str(), 1),
    };
    num.trim().parse::<i64>().ok().filter(|n| *n >= 0).map(|n| n.saturating_mul(mul))
}

/// 表の履歴を残す期間（秒。0 は無期限）
pub(crate) fn retention_of(t: &crate::catalog::TableMeta) -> i64 {
    t.retention.unwrap_or_else(|| HISTORY_RETENTION.load(std::sync::atomic::Ordering::Relaxed))
}

/// これより前に終わった版は、期間を過ぎたので見せない（無期限なら i64::MIN）
pub(crate) fn history_floor(t: &crate::catalog::TableMeta) -> i64 {
    match retention_of(t) {
        0 => i64::MIN,
        r => time::now_micros() - r.saturating_mul(1_000_000),
    }
}

thread_local! {
    /// 確定の途中で集める、差分にする終わった版（表の番号, 位置）
    static DELTA_CANDS: std::cell::RefCell<Vec<(usize, RowId)>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl TxnState {
    /// 見る時点を決めたので、台帳に登録する番号を振る
    pub(crate) fn register_snapshot(&mut self, table: &mut TxnTable) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if self.snap_key == 0 {
            self.snap_key = NEXT.fetch_add(1, Ordering::Relaxed);
        }
        table.snapshots.insert(self.snap_key, self.snapshot);
    }

    pub(crate) fn touch(&mut self, table: String, rid: RowId, insert: bool) {
        self.touches.push(Touch { table, rid, insert });
    }
}

/// 全部の接続で共有する、トランザクションの台帳
#[derive(Debug, Default)]
pub(crate) struct TxnTable {
    /// 書き込み中のトランザクションの番号
    pub active: HashSet<i64>,
    pub next: i64,
    /// ひとり占めしているトランザクション
    pub exclusive: Option<i64>,
    /// REPEATABLE READ で見る時点を決めているトランザクション（登録の番号 → 時点）。この時点より後に終わった版は消さない
    pub snapshots: std::collections::HashMap<u64, i64>,
    /// 履歴を残さない表の、終わった版（表, 位置, 終わった時刻）。だれも読まなくなったら消す
    pub purge: Vec<(String, RowId, i64)>,
}

/// 表の形を変える文の、対象の表と変え方（変更の通知用）
pub(crate) fn ddl_targets(st: &crate::ast::Statement) -> Vec<(String, &'static str)> {
    use crate::ast::Statement as S;
    match st {
        S::CreateTable(ct) => vec![(ct.name.clone(), "create")],
        S::DropTable { names, .. } => names.iter().map(|n| (n.clone(), "drop")).collect(),
        S::AlterTable { table, .. } => vec![(table.clone(), "alter")],
        S::RenameTable(pairs) => pairs.iter().flat_map(|(a, b)| [(a.clone(), "rename"), (b.clone(), "rename")]).collect(),
        S::Truncate(t) => vec![(t.clone(), "truncate")],
        S::CreateIndex { table, .. } => vec![(table.clone(), "alter")],
        S::DropIndex { table: Some(t), .. } => vec![(t.clone(), "alter")],
        S::Maintain { tables, .. } => tables.iter().map(|t| (t.clone(), "optimize")).collect(),
        _ => vec![("*".into(), "schema")],
    }
}

/// 表の形を変える文か（ひとり占めが要る）
pub(crate) fn is_ddl(st: &crate::ast::Statement) -> bool {
    use crate::ast::Statement as S;
    if let S::Maintain { op, .. } = st {
        return op == "OPTIMIZE";
    }
    matches!(
        st,
        S::CreateTable(_)
            | S::DropTable { .. }
            | S::AlterTable { .. }
            | S::RenameTable(_)
            | S::Truncate(_)
            | S::CreateIndex { .. }
            | S::DropIndex { .. }
            | S::CreateView { .. }
            | S::DropView { .. }
            | S::CreateTrigger(_)
            | S::DropTrigger { .. }
            | S::CreateRoutine(_)
            | S::DropRoutine { .. }
            | S::CreateSequence { .. }
            | S::AlterSequence { .. }
            | S::DropSequence { .. }
            | S::PurgeHistory { .. }
            | S::CreateUser { .. }
            | S::DropUser { .. }
            | S::SetPassword { .. }
            | S::Grant { .. }
            | S::Revoke { .. }
            | S::CreateRole { .. }
            | S::DropRole { .. }
            | S::GrantRole { .. }
            | S::RevokeRole { .. }
            | S::SetDefaultRole { .. }
    )
}

impl Database {
    /// 書き込む文の前に：番号を決め、ひとり占めの決まりを守る
    pub(crate) fn prepare_write(&mut self, ddl: bool) -> Result<()> {
        let me = self.session.txn.id;
        if let Some(x) = self.txns.exclusive
            && x != me
        {
            return Err(DbError::LockWait(x));
        }
        if ddl
            && self.txns.exclusive != Some(me)
            && let Some(&other) = self.txns.active.iter().find(|&&t| t != me)
        {
            return Err(DbError::LockWait(other));
        }
        if me == 0 {
            self.txns.next += 1;
            let id = self.txns.next;
            self.session.txn.id = id;
            self.txns.active.insert(id);
        }
        if ddl {
            self.session.txn.ddl_count += 1;
            // 表の形を変えると行の位置が変わるので、索引を付け替えずに作った版の索引をここで足しておく
            self.materialize_moved()?;
            if self.txns.exclusive.is_none() {
                self.txns.exclusive = Some(self.session.txn.id);
                self.session.txn.exclusive_at = Some(self.session.txn.touches.len());
                self.pager.begin_capture();
            }
        }
        VIEWER.with(|v| v.set(self.session.txn.id));
        Ok(())
    }

    /// 番号を手放す（確定・取り消しの後）
    fn finish_txn(&mut self) {
        self.txns.snapshots.remove(&self.session.txn.snap_key);
        let me = self.session.txn.id;
        if me != 0 {
            self.txns.active.remove(&me);
            self.locks.retain(|_, o| *o != me);
            self.share_locks.retain(|_, s| {
                s.remove(&me);
                !s.is_empty()
            });
            if self.txns.exclusive == Some(me) {
                self.txns.exclusive = None;
                self.pager.end_capture();
            }
        }
        let in_txn = self.session.txn.in_txn;
        self.session.txn = TxnState { in_txn, ..Default::default() };
        crate::executor::MOVED.with(|m| *m.borrow_mut() = Default::default());
        VIEWER.with(|v| v.set(0));
    }

    /// 今の表の名前（ひとり占めの間の名前の変更をたどる）
    fn current_name(&self, name: &str) -> String {
        let mut n = name.to_string();
        for (a, b) in &self.session.txn.renames {
            if a.eq_ignore_ascii_case(&n) {
                n = b.clone();
            }
        }
        n
    }

    /// 1 つの版を確定する（-番号 を時刻に）
    fn finalize_version(&mut self, ti: usize, rid: RowId, me: i64, ts: i64, col: &mut crate::notify::Collect) -> Result<()> {
        let Some(r) = read_version(&mut self.pager, &self.catalog.tables[ti], rid)? else { return Ok(()) };
        let (mine_in, mine_out) = (r.since == -me, r.until == -me);
        if !mine_in && !mine_out {
            return Ok(());
        }
        // 変更の通知用に、主キーと「入れた・終わらせた」を集める（入れて終わらせた版は数えない）
        if !(mine_in && mine_out) {
            let t = &self.catalog.tables[ti];
            let pk = t.primary().map(|p| {
                let v = if p.columns.len() == 1 {
                    r.vals[p.columns[0]].clone()
                } else {
                    Value::Json(crate::json::Json::Arr(p.columns.iter().map(|&c| crate::eval::json_val(&r.vals[c])).collect()).text())
                };
                (crate::executor::key_prefix(&r.vals, &p.columns), v)
            });
            col.add(&t.name, pk, mine_in, mine_out);
        }
        if mine_out {
            // 終わらせた版のインデックスは、ここで消す。履歴のインデックスへ移す
            unindex_version(&mut self.pager, &self.catalog.tables[ti], &r.vals, rid)?;
            let t = &self.catalog.tables[ti];
            if !mine_in && t.no_history {
                // 履歴を残さない表：だれも読まなくなったら消す
                self.txns.purge.push((t.name.clone(), rid, ts));
            } else if !mine_in
                && t.hist_root != 0
                && let Some(pk) = t.primary()
            {
                let key = crate::executor::hist_key(&r.vals, &pk.columns, r.since, rid);
                let mut root = t.hist_root;
                crate::btree::insert(&mut self.pager, &mut root, key)?;
                self.catalog.tables[ti].hist_root = root;
                // 確定の最後に、次の版との差分にする
                DELTA_CANDS.with(|d| d.borrow_mut().push((ti, rid)));
            }
        }
        if mine_in && mine_out {
            // 同じトランザクションで入れて終わらせた版は、だれにも見えないので消す
            heap::delete(&mut self.pager, rid)?;
            return heap::note_space(&mut self.pager, &mut self.catalog.tables[ti], rid.page);
        }
        if mine_in {
            heap::write_at(&mut self.pager, rid, 0, &ts.to_le_bytes())?;
        }
        if mine_out {
            heap::write_at(&mut self.pager, rid, 8, &ts.to_le_bytes())?;
        }
        Ok(())
    }

    pub(crate) fn commit_txn(&mut self) -> Result<()> {
        let wrote = self.session.txn.id != 0;
        self.finalize_commit()?;
        if wrote { self.flush() } else { Ok(()) }
    }

    /// 確定の書き換え（-番号 → 時刻）をして、番号を手放す。ファイルにはまだ書かない
    pub(crate) fn finalize_commit(&mut self) -> Result<()> {
        let me = self.session.txn.id;
        if me != 0 {
            let ts = time::now_micros().max(self.pager.last_ts() + 1);
            self.pager.set_last_ts(ts);
            let touches = std::mem::take(&mut self.session.txn.touches);
            let mut col = crate::notify::Collect::default();
            let schema = std::mem::take(&mut self.session.txn.ddl);
            // 索引を付け替えずに作った新しい版は、古い版と中身を入れ替える（索引は今の版の位置を指したまま）
            let moved = self.take_moved();
            for ((tname, x), y) in moved.fwd {
                let Some(ti) = self.catalog.find(&tname) else { continue };
                self.swap_moved(ti, x, y, me, ts, &mut col)?;
            }
            if self.session.txn.exclusive_at.is_some() {
                // 表の形を変えた（作り直した表は行の位置が変わる）：書いた表を読み直して確定する
                let mut names: Vec<String> = touches.iter().map(|t| self.current_name(&t.table)).collect();
                names.sort();
                names.dedup();
                for n in names {
                    let Some(ti) = self.catalog.find(&n) else { continue };
                    let first = self.catalog.tables[ti].first_page;
                    let rids: Vec<RowId> = heap::scan(&mut self.pager, first)?
                        .into_iter()
                        .filter(|(_, b)| {
                            b.len() >= 16 && {
                                let s = i64::from_le_bytes(b[0..8].try_into().unwrap());
                                let u = i64::from_le_bytes(b[8..16].try_into().unwrap());
                                s == -me || u == -me
                            }
                        })
                        .map(|(rid, _)| rid)
                        .collect();
                    for rid in rids {
                        self.finalize_version(ti, rid, me, ts, &mut col)?;
                    }
                }
            } else {
                let mut seen = HashSet::new();
                for t in &touches {
                    if !seen.insert((t.table.to_lowercase(), t.rid.page, t.rid.slot)) {
                        continue;
                    }
                    let Some(ti) = self.catalog.find(&t.table) else { continue };
                    self.finalize_version(ti, t.rid, me, ts, &mut col)?;
                }
            }
            // REPEATABLE READ の見る時点より後に変わった表は、インデックスに古い版が無いので全件を読む
            let mut names: Vec<String> = touches.iter().map(|t| self.current_name(&t.table).to_lowercase()).collect();
            names.sort();
            names.dedup();
            for n in names {
                self.table_commits.insert(n, ts);
            }
            // 終わった版を、次の版との差分にする（履歴を小さくする）
            let cands = DELTA_CANDS.with(|d| std::mem::take(&mut *d.borrow_mut()));
            for (ti, rid) in cands {
                if ti < self.catalog.tables.len() {
                    crate::executor::retire_version(&mut self.pager, &mut self.catalog.tables[ti], rid, ts)?;
                }
            }
            // 表の形を変えた確定の後は、消す位置を初めに戻す（ページが別の表に使い回されているかもしれない）
            if !schema.is_empty() || self.session.txn.exclusive_at.is_some() {
                self.purge_at = (0, 0, self.purge_at.2);
                self.purge_table = (String::new(), 0);
                self.purge_in_hist = false;
            }
            self.record_changes(col, ts, schema)?;
            self.purge_ended()?;
            self.purge_expired(ts)?;
            self.catalog.save(&mut self.pager)?;
        }
        self.finish_txn();
        self.session.txn.in_txn = false;
        Ok(())
    }

    /// 期間（HISTORY_RETENTION・kurasql_history_retention）を過ぎて終わった版を少しずつ消す。
    /// 確定のついでに 1 秒に 1 回、表の本体のページを順に PURGE_PAGES ページずつ見る。
    /// ほかの接続が見る時点（REPEATABLE READ）より後に終わった版は消さない
    fn purge_expired(&mut self, now: i64) -> Result<()> {
        const PURGE_PAGES: usize = 64;
        if now - self.purge_at.2 < 1_000_000 || self.catalog.tables.is_empty() {
            return Ok(());
        }
        self.purge_at.2 = now;
        let me = self.session.txn.snap_key;
        let oldest = self.txns.snapshots.iter().filter(|(k, _)| **k != me).map(|(_, s)| *s).min();
        let mut budget = PURGE_PAGES;
        let mut tried = 0;
        while budget > 0 && tried <= self.catalog.tables.len() {
            let (mut ti, mut pid, _) = self.purge_at;
            if ti >= self.catalog.tables.len() {
                ti = 0;
                pid = 0;
                self.purge_in_hist = false;
            }
            let t = &self.catalog.tables[ti];
            // 前に見ていた表と違う（消した・作り直した・並びが変わった）なら、その表の初めから
            if pid != 0 && (self.purge_table.0 != t.name || self.purge_table.1 != t.first_page) {
                pid = 0;
                self.purge_in_hist = false;
            }
            self.purge_table = (t.name.clone(), t.first_page);
            let r = retention_of(t);
            if t.no_history || t.first_page == 0 {
                self.purge_at = (ti + 1, 0, now);
                self.purge_in_hist = false;
                tried += 1;
                continue;
            }
            // 期間（無期限なら消さない）。見る時点（REPEATABLE READ）より後に終わった版は消さない
            let mut cutoff = if r == 0 { i64::MIN } else { now - r.saturating_mul(1_000_000) };
            if let Some(s) = oldest {
                cutoff = cutoff.min(s);
            }
            let in_hist = self.purge_in_hist;
            if pid == 0 {
                pid = if in_hist { t.hist_first } else { t.first_page };
            }
            // 前のページ（空になったページをつながりから外すため。途中から始めたときは分からないので外さない）
            let mut prev: Option<crate::pager::PageId> = None;
            while pid != 0 && budget > 0 {
                let (next, rows) = heap::page_rows(&mut self.pager, pid)?;
                for rid in rows {
                    let Some(b) = heap::get(&mut self.pager, rid)? else { continue };
                    if b.len() < 16 {
                        continue;
                    }
                    let since = i64::from_le_bytes(b[0..8].try_into().unwrap());
                    let until = i64::from_le_bytes(b[8..16].try_into().unwrap());
                    if since < 0 || until < 0 || until == CURRENT {
                        continue;
                    }
                    if until <= cutoff {
                        // 期間を過ぎた：消す
                        let t = &self.catalog.tables[ti];
                        if t.hist_root != 0
                            && let Some(k) = crate::executor::hist_key_of(t, rid, &b)?
                        {
                            crate::btree::remove(&mut self.pager, t.hist_root, &k)?;
                        }
                        heap::delete(&mut self.pager, rid)?;
                        let t = &mut self.catalog.tables[ti];
                        if in_hist {
                            heap::note_hist_space(&mut self.pager, t, pid)?;
                        } else {
                            heap::note_space(&mut self.pager, t, pid)?;
                        }
                    } else if !in_hist {
                        // 前の形式で本体に残っている終わった版：履歴の置き場へ移す
                        crate::executor::migrate_to_history(&mut self.pager, &mut self.catalog.tables[ti], rid, &b)?;
                    }
                }
                // 空になったページは、つながりの最初と最後でなければ外して空きページに戻す（全件読みで読まない）
                let t = &mut self.catalog.tables[ti];
                let (first, last) = if in_hist { (t.hist_first, t.hist_last) } else { (t.first_page, t.last_page) };
                let unlinked = match prev {
                    Some(p) if pid != first && pid != last => heap::unlink_if_empty(&mut self.pager, p, pid)?,
                    _ => false,
                };
                if unlinked {
                    t.space.retain(|&x| x != pid);
                    t.hist_space.retain(|&x| x != pid);
                } else {
                    prev = Some(pid);
                }
                pid = next;
                budget -= 1;
            }
            if pid != 0 {
                self.purge_at = (ti, pid, now);
            } else if !in_hist && self.catalog.tables[ti].hist_first != 0 {
                // 本体を見終わったら、同じ表の履歴の置き場
                self.purge_in_hist = true;
                self.purge_at = (ti, 0, now);
            } else {
                self.purge_in_hist = false;
                self.purge_at = (ti + 1, 0, now);
                tried += 1;
            }
        }
        Ok(())
    }

    /// 履歴を残さない表の、終わった版を消す（ほかの接続が見る時点より前に終わった版だけ。残りは次の確定で）
    fn purge_ended(&mut self) -> Result<()> {
        if self.txns.purge.is_empty() {
            return Ok(());
        }
        let me = self.session.txn.snap_key;
        let oldest = self.txns.snapshots.iter().filter(|(k, _)| **k != me).map(|(_, s)| *s).min();
        let pending = std::mem::take(&mut self.txns.purge);
        let mut keep = Vec::new();
        for (name, rid, until) in pending {
            // 見る時点 s からは since <= s < until の版が見える。until <= s ならもう見えない
            if oldest.is_some_and(|s| until > s) {
                keep.push((name, rid, until));
                continue;
            }
            // 取り消した ALTER などで、履歴を残す表に戻っていたら消さない
            if !self.catalog.find(&name).is_some_and(|ti| self.catalog.tables[ti].no_history) {
                continue;
            }
            // 同じ版のままか確かめてから消す（位置がほかの行に使い回されていたら消さない）
            if let Some((_, u)) = crate::executor::version_times(&mut self.pager, rid)?
                && u == until
            {
                heap::delete(&mut self.pager, rid)?;
                if let Some(ti) = self.catalog.find(&name) {
                    heap::note_space(&mut self.pager, &mut self.catalog.tables[ti], rid.page)?;
                }
            }
        }
        self.txns.purge = keep;
        Ok(())
    }

    /// 転送表を取り出す（文の中なら executor::MOVED、外なら session から）
    pub(crate) fn take_moved(&mut self) -> crate::executor::Moved {
        let mut m = std::mem::take(&mut self.session.txn.moved);
        crate::executor::MOVED.with(|t| {
            let t = std::mem::take(&mut *t.borrow_mut());
            m.fwd.extend(t.fwd);
            m.rev.extend(t.rev);
        });
        m
    }

    /// 転送表の新しい版に、索引の項目を足す（入れ替えをやめて、今までの方式にする）
    fn index_moved(&mut self, ti: usize, y: RowId) -> Result<()> {
        let Some(r) = read_version(&mut self.pager, &self.catalog.tables[ti], y)? else { return Ok(()) };
        let t = &mut self.catalog.tables[ti];
        for i in 0..t.indexes.len() {
            let key = crate::executor::index_key(&r.vals, &t.indexes[i].columns, y);
            crate::btree::insert(&mut self.pager, &mut t.indexes[i].root, key)?;
        }
        for k in 0..t.fulltext.len() {
            crate::fulltext::add(&mut self.pager, t, k, &r.vals, y)?;
        }
        Ok(())
    }

    /// 表の形を変える前：転送表の新しい版すべてに索引の項目を足して、転送表を空にする
    pub(crate) fn materialize_moved(&mut self) -> Result<()> {
        let moved = self.take_moved();
        let me = self.session.txn.id;
        for ((tname, _), y) in moved.fwd {
            let Some(ti) = self.catalog.find(&tname) else { continue };
            if let Some((s, u)) = crate::executor::version_times(&mut self.pager, y)?
                && s == -me
                && u == CURRENT
            {
                self.index_moved(ti, y)?;
            }
        }
        Ok(())
    }

    /// SAVEPOINT まで戻した後：もう案内の要らない組（古い版が終わっていない・新しい版が無い）を外す
    fn prune_moved(&mut self) -> Result<()> {
        let me = self.session.txn.id;
        let moved = self.take_moved();
        let mut keep = crate::executor::Moved::default();
        for ((tname, x), y) in moved.fwd {
            let xo = crate::executor::version_times(&mut self.pager, x)?;
            let yo = crate::executor::version_times(&mut self.pager, y)?;
            if matches!(xo, Some((_, u)) if u == -me) && matches!(yo, Some((s, u)) if s == -me && u == CURRENT) {
                keep.rev.insert((tname.clone(), y), x);
                keep.fwd.insert((tname, x), y);
            }
        }
        crate::executor::MOVED.with(|m| *m.borrow_mut() = keep);
        Ok(())
    }

    /// 確定：古い版 x と新しい版 y の中身を入れ替える。入れ替えられなければ y に索引を足す（今までの方式）
    fn swap_moved(&mut self, ti: usize, x: RowId, y: RowId, me: i64, ts: i64, col: &mut crate::notify::Collect) -> Result<()> {
        let xr = read_version(&mut self.pager, &self.catalog.tables[ti], x)?;
        let yr = read_version(&mut self.pager, &self.catalog.tables[ti], y)?;
        let Some(yr) = yr.filter(|r| r.since == -me && r.until == CURRENT) else { return Ok(()) };
        let Some(xr) = xr.filter(|r| r.since >= 0 && r.until == -me) else {
            return self.index_moved(ti, y);
        };
        let nx = crate::executor::encode_version(ts, CURRENT, &yr.vals);
        let ny = crate::executor::encode_version(xr.since, ts, &xr.vals);
        // 2 つとも書き換えられるかを先に確かめる（同じページで長くなるなら、空きを取り合うのでやめる）
        let (okx, growx) = heap::can_replace(&mut self.pager, x, nx.len())?;
        let (oky, growy) = heap::can_replace(&mut self.pager, y, ny.len())?;
        if !okx || !oky || (x.page == y.page && (growx || growy)) {
            return self.index_moved(ti, y);
        }
        if !heap::replace(&mut self.pager, x, &nx)? || !heap::replace(&mut self.pager, y, &ny)? {
            return Err(crate::error::DbError::Corrupt("行の入れ替えに失敗しました".into()));
        }
        // 古い版は y に移った：履歴のインデックスへ。変更の通知は「終わらせた・入れた」
        let t = &self.catalog.tables[ti];
        let pk_of = |vals: &[Value]| {
            t.primary().map(|p| {
                let v = if p.columns.len() == 1 {
                    vals[p.columns[0]].clone()
                } else {
                    Value::Json(crate::json::Json::Arr(p.columns.iter().map(|&c| crate::eval::json_val(&vals[c])).collect()).text())
                };
                (crate::executor::key_prefix(vals, &p.columns), v)
            })
        };
        col.add(&t.name, pk_of(&xr.vals), false, true);
        col.add(&t.name, pk_of(&yr.vals), true, false);
        if t.no_history {
            // 履歴を残さない表：古い版（y）は、だれも読まなくなったら消す
            let name = t.name.clone();
            self.txns.purge.push((name, y, ts));
            return Ok(());
        }
        if t.hist_root != 0
            && let Some(pk) = t.primary()
        {
            let key = crate::executor::hist_key(&xr.vals, &pk.columns, xr.since, y);
            let mut root = t.hist_root;
            crate::btree::insert(&mut self.pager, &mut root, key)?;
            self.catalog.tables[ti].hist_root = root;
            DELTA_CANDS.with(|d| d.borrow_mut().push((ti, y)));
        }
        Ok(())
    }

    /// ファイルに書く（ほかに書き込み中のトランザクションがあれば、開き直したときの掃除の印を付ける）
    fn flush(&mut self) -> Result<()> {
        self.pager.set_pending(!self.txns.active.is_empty());
        self.pager.commit()
    }

    /// touches の from 番目以降を取り消す（新しい順に）
    fn undo_touches(&mut self, from: usize) -> Result<()> {
        let me = self.session.txn.id;
        let undo: Vec<Touch> = self.session.txn.touches.drain(from..).collect();
        for t in undo.into_iter().rev() {
            let Some(ti) = self.catalog.find(&t.table) else { continue };
            let Some(r) = read_version(&mut self.pager, &self.catalog.tables[ti], t.rid)? else { continue };
            if t.insert {
                if r.since == -me {
                    unindex_version(&mut self.pager, &self.catalog.tables[ti], &r.vals, t.rid)?;
                    heap::delete(&mut self.pager, t.rid)?;
                }
            } else if r.until == -me {
                heap::write_at(&mut self.pager, t.rid, 8, &CURRENT.to_le_bytes())?;
            }
        }
        Ok(())
    }

    pub(crate) fn rollback_txn(&mut self) -> Result<()> {
        if self.session.txn.id != 0 {
            if let Some(at) = self.session.txn.exclusive_at {
                // ひとり占めの後の変更は、ページごと戻す
                self.pager.restore_capture();
                self.reload_catalog()?;
                self.session.txn.touches.truncate(at);
            }
            self.undo_touches(0)?;
            self.catalog.save(&mut self.pager)?;
            self.finish_txn();
            self.session.txn.in_txn = false;
            return self.flush();
        }
        self.finish_txn();
        self.session.txn.in_txn = false;
        Ok(())
    }

    /// ROLLBACK TO SAVEPOINT
    pub(crate) fn rollback_to(&mut self, pos: usize, ddl_at: usize, rows_at: usize) -> Result<()> {
        self.session.txn.rows.truncate(rows_at);
        if self.session.txn.ddl_count != ddl_at {
            return Err(DbError::Exec("SAVEPOINT の後に表の形を変えたので、SAVEPOINT までは戻せません（ROLLBACK してください）".into()));
        }
        self.undo_touches(pos)?;
        self.prune_moved()?;
        self.catalog.save(&mut self.pager)
    }

    /// 文が失敗したとき：その文で番号を取っただけなら手放す
    pub(crate) fn after_failed_statement(&mut self) {
        let t = &self.session.txn;
        if !t.in_txn && t.id != 0 && t.touches.is_empty() {
            self.finish_txn();
        }
    }

    /// 開いたとき：前回、確定していないトランザクションの版がファイルに残っていたら掃除する
    pub(crate) fn recover_pending(&mut self) -> Result<()> {
        if !self.pager.pending() {
            return Ok(());
        }
        for ti in 0..self.catalog.tables.len() {
            let t = self.catalog.tables[ti].clone();
            for (rid, b) in heap::scan(&mut self.pager, t.first_page)? {
                if b.len() < 16 {
                    continue;
                }
                let s = i64::from_le_bytes(b[0..8].try_into().unwrap());
                let u = i64::from_le_bytes(b[8..16].try_into().unwrap());
                if s < 0 {
                    if let Some(r) = read_version(&mut self.pager, &t, rid)? {
                        unindex_version(&mut self.pager, &t, &r.vals, rid)?;
                    }
                    heap::delete(&mut self.pager, rid)?;
                } else if u < 0 {
                    heap::write_at(&mut self.pager, rid, 8, &CURRENT.to_le_bytes())?;
                }
            }
        }
        self.pager.set_pending(false);
        self.pager.commit()
    }
}
