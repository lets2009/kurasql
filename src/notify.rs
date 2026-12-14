//! 変更の通知：LISTEN 表 → SHOW CHANGES・WAIT FOR CHANGES。
//!
//! 確定のたびに「どの表で、何行を入れた・変えた・消したか（主キーも）」を覚えておき、
//! 登録した接続が前回見た後の分を返す。MySQL の通信方式にはサーバーから知らせる手段が無いので、
//! WAIT FOR CHANGES は変更が来るまで待ってから返す（ロングポーリング）。
//!
//! 通知は DB のファイルにも残す（確定と同じ WAL で書くので、確定した変更の通知だけが残る）。
//! 開いたときに読み戻し、番号は続きから数える。SHOW CHANGES SINCE 番号 で、接続し直し・
//! 再起動の後も続きから受け取れる。古い分は KEEP 件を超えたら詰め直して捨てる。
use crate::json::Json;
use crate::value::Value;
use crate::{Database, Output};
use std::collections::{BTreeMap, VecDeque};

/// 覚えておく変更の数（古いものから捨てる）
const KEEP: usize = 10_000;
/// 1 つの変更で見せる主キーの数（種類ごと）
const KEYS: usize = 100;

#[derive(Debug, Clone)]
pub(crate) struct ChangeEvent {
    pub seq: u64,
    pub ts: i64,
    /// 表の名前（"*" は表の形の変更）
    pub table: String,
    pub inserted: Vec<Value>,
    pub updated: Vec<Value>,
    pub deleted: Vec<Value>,
    /// 主キーの無い表の数（キーを集められない）
    pub counts: (i64, i64, i64),
    /// 表の形の変更なら、その変え方（create・alter・drop など）
    pub schema: Option<&'static str>,
    pub conn: u32,
}

#[derive(Debug, Default)]
pub(crate) struct ChangeLog {
    pub seq: u64,
    pub events: VecDeque<ChangeEvent>,
}

/// 主キーのキー → (主キーの値, 入れた, 終わらせた)
type KeyMarks = BTreeMap<Vec<u8>, (Value, bool, bool)>;

/// 確定の途中で、表ごとに集める（主キーの値 → 入れたか・終わらせたか）
#[derive(Default)]
pub(crate) struct Collect {
    /// 表の名前 → (主キーがあるか, 主キーごとの印, 主キーが無いときの (入れた数, 終わらせた数))
    pub tables: BTreeMap<String, (bool, KeyMarks, (i64, i64))>,
}

impl Collect {
    pub fn add(&mut self, table: &str, pk: Option<(Vec<u8>, Value)>, inserted: bool, ended: bool) {
        let e = self.tables.entry(table.to_string()).or_default();
        match pk {
            Some((k, v)) => {
                e.0 = true;
                let x = e.1.entry(k).or_insert((v, false, false));
                x.1 |= inserted;
                x.2 |= ended;
            }
            None => {
                e.2.0 += inserted as i64;
                e.2.1 += ended as i64;
            }
        }
    }
}

use crate::catalog::ChangeStore;

/// 通知のページを heap に書くための入れ物（行の置き場と同じ仕組みを使う）
fn holder_table(st: &ChangeStore) -> crate::catalog::TableMeta {
    crate::catalog::TableMeta {
        name: String::new(),
        columns: Vec::new(),
        first_page: st.first_page,
        last_page: st.last_page,
        indexes: Vec::new(),
        auto_inc: 0,
        checks: Vec::new(),
        fks: Vec::new(),
        comment: String::new(),
        fulltext: Vec::new(),
        hist_root: 0,
        no_history: false,
        space: Vec::new(),
        retention: None,
        hist_first: 0,
        hist_last: 0,
        hist_space: Vec::new(),
    }
}

/// 通知の保存の形：[番号, 時刻, 表, 種類, 入れた数, 変えた数, 消した数, 主キー（JSON）, 接続]
fn encode_event(e: &ChangeEvent) -> Vec<u8> {
    let keys = |v: &[Value]| Json::Arr(v.iter().take(KEYS).map(crate::eval::json_val).collect());
    let k = Json::obj(vec![("i".into(), keys(&e.inserted)), ("u".into(), keys(&e.updated)), ("d".into(), keys(&e.deleted))]);
    crate::value::encode_row(&[
        Value::Int(e.seq as i64),
        Value::Int(e.ts),
        Value::Text(e.table.clone()),
        Value::Text(e.schema.unwrap_or("").into()),
        Value::Int(e.counts.0),
        Value::Int(e.counts.1),
        Value::Int(e.counts.2),
        Value::Json(k.text()),
        Value::Int(e.conn as i64),
    ])
}

/// 保存した主キーの値を戻す（数・文字。それ以外は JSON のまま）
fn json_to_value(j: &Json) -> Value {
    match j {
        Json::Null => Value::Null,
        Json::Int(i) => Value::Int(*i),
        Json::Float(f) => Value::Real(*f),
        Json::Bool(b) => Value::Bool(*b),
        Json::Str(s) => Value::Text(s.clone()),
        other => Value::Json(other.text()),
    }
}

fn decode_event(b: &[u8]) -> Option<ChangeEvent> {
    let v = crate::value::decode_row(b, 9).ok()?;
    let int = |x: &Value| match x {
        Value::Int(i) => *i,
        _ => 0,
    };
    let text = |x: &Value| match x {
        Value::Text(s) => s.clone(),
        _ => String::new(),
    };
    const KINDS: [&str; 7] = ["create", "alter", "drop", "truncate", "rename", "optimize", "schema"];
    let kind = text(&v[3]);
    let keys = match &v[7] {
        Value::Json(t) => crate::json::parse(t).ok(),
        _ => None,
    };
    let list = |name: &str| -> Vec<Value> {
        match &keys {
            Some(Json::Obj(kv)) => match kv.iter().find(|(k, _)| k == name) {
                Some((_, Json::Arr(a))) => a.iter().map(json_to_value).collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    };
    Some(ChangeEvent {
        seq: int(&v[0]) as u64,
        ts: int(&v[1]),
        table: text(&v[2]),
        inserted: list("i"),
        updated: list("u"),
        deleted: list("d"),
        counts: (int(&v[4]), int(&v[5]), int(&v[6])),
        schema: KINDS.iter().find(|k| **k == kind).copied(),
        conn: int(&v[8]) as u32,
    })
}

impl Database {
    /// 確定した変更を覚え、ファイルにも書く（確定の途中で呼ぶ。同じ WAL で書かれる）
    pub(crate) fn record_changes(&mut self, c: Collect, ts: i64, schema: Vec<(String, &'static str)>) -> crate::Result<()> {
        let conn = self.session.conn_id;
        let mut fresh: Vec<ChangeEvent> = Vec::new();
        let mut push = |log: &mut ChangeLog, mut e: ChangeEvent| {
            log.seq += 1;
            e.seq = log.seq;
            fresh.push(e.clone());
            log.events.push_back(e);
            if log.events.len() > KEEP {
                log.events.pop_front();
            }
        };
        for (table, (has_pk, keys, (ins, out))) in c.tables {
            let mut e = ChangeEvent { seq: 0, ts, table, inserted: vec![], updated: vec![], deleted: vec![], counts: (0, 0, 0), schema: None, conn };
            if has_pk {
                for (_, (v, i, o)) in keys {
                    match (i, o) {
                        (true, true) => e.updated.push(v),
                        (true, false) => e.inserted.push(v),
                        (false, true) => e.deleted.push(v),
                        _ => {}
                    }
                }
                e.counts = (e.inserted.len() as i64, e.updated.len() as i64, e.deleted.len() as i64);
                // 見せるのは種類ごとに KEYS 個まで。覚えておく分も切る（大きな変更でメモリが増え続けないように）
                for v in [&mut e.inserted, &mut e.updated, &mut e.deleted] {
                    v.truncate(KEYS);
                }
            } else {
                // 主キーが無いと行を見分けられない：入れた数・消した数（更新は両方に数える）
                e.counts = (ins, 0, out);
            }
            if e.counts == (0, 0, 0) {
                continue;
            }
            push(&mut self.changes, e);
        }
        let mut seen: Vec<(String, &str)> = Vec::new();
        for (table, kind) in schema {
            if seen.iter().any(|(t, k)| *t == table && *k == kind) {
                continue;
            }
            seen.push((table.clone(), kind));
            let e = ChangeEvent { seq: 0, ts, table, inserted: vec![], updated: vec![], deleted: vec![], counts: (0, 0, 0), schema: Some(kind), conn };
            push(&mut self.changes, e);
        }
        for e in fresh {
            self.store_change(&e)?;
        }
        Ok(())
    }

    /// 通知を 1 件、ファイルのページに足す
    fn store_change(&mut self, e: &ChangeEvent) -> crate::Result<()> {
        let mut st = self.catalog.changes;
        let mut holder = holder_table(&st);
        crate::heap::insert(&mut self.pager, &mut holder, &encode_event(e))?;
        st.first_page = holder.first_page;
        st.last_page = holder.last_page;
        st.count += 1;
        st.seq = e.seq;
        self.catalog.changes = st;
        // 多くなったら、新しい KEEP 件だけを残して詰め直す
        if st.count as usize > KEEP + KEEP / 5 {
            let all = crate::heap::scan(&mut self.pager, st.first_page)?;
            crate::heap::free_chain(&mut self.pager, st.first_page)?;
            let mut holder = holder_table(&ChangeStore::default());
            let keep: Vec<_> = all.into_iter().rev().take(KEEP).collect::<Vec<_>>().into_iter().rev().collect();
            for (_, b) in &keep {
                crate::heap::insert(&mut self.pager, &mut holder, b)?;
            }
            self.catalog.changes = ChangeStore { first_page: holder.first_page, last_page: holder.last_page, count: keep.len() as u32, seq: st.seq };
        }
        Ok(())
    }

    /// 通知の置き場を、新しいページ（空きページの小さい番号から）に詰め直す（OPTIMIZE・VACUUM で、
    /// ファイルの終わりに取ったページがあると切り詰められないので、前の方へ移す）
    pub(crate) fn relocate_changes(&mut self) -> crate::Result<()> {
        let st = self.catalog.changes;
        if st.first_page == 0 {
            return Ok(());
        }
        let all = crate::heap::scan(&mut self.pager, st.first_page)?;
        crate::heap::free_chain(&mut self.pager, st.first_page)?;
        self.pager.tidy_free_pages()?;
        let mut holder = holder_table(&ChangeStore::default());
        let keep: Vec<_> = all.into_iter().rev().take(KEEP).collect::<Vec<_>>().into_iter().rev().collect();
        for (_, b) in &keep {
            crate::heap::insert(&mut self.pager, &mut holder, b)?;
        }
        self.catalog.changes = ChangeStore { first_page: holder.first_page, last_page: holder.last_page, count: keep.len() as u32, seq: st.seq };
        Ok(())
    }

    /// 開いたとき：ファイルに残っている通知を読み戻す
    pub(crate) fn load_changes(&mut self) -> crate::Result<()> {
        let st = self.catalog.changes;
        self.changes.seq = st.seq;
        if st.first_page == 0 {
            return Ok(());
        }
        let all = crate::heap::scan(&mut self.pager, st.first_page)?;
        for (_, b) in all.iter().skip(all.len().saturating_sub(KEEP)) {
            if let Some(e) = decode_event(b) {
                self.changes.events.push_back(e);
            }
        }
        Ok(())
    }

    /// LISTEN 表, ...（"*" は全部）。これから後の変更を知らせる
    pub(crate) fn listen(&mut self, tables: Vec<String>) -> crate::Result<Output> {
        if self.session.listen.is_empty() {
            self.session.seen = self.changes.seq;
        }
        for t in tables {
            let n = if t == "*" { t } else { self.norm_table(&t)?.to_lowercase() };
            if n != "*" && self.catalog.find(&n).is_none() {
                return crate::error::exec_err(format!("テーブル {n} がありません"));
            }
            if !self.session.listen.contains(&n) {
                self.session.listen.push(n);
            }
        }
        Ok(Output::Message("通知を登録しました（SHOW CHANGES・WAIT FOR CHANGES で受け取る）".into()))
    }

    pub(crate) fn unlisten(&mut self, tables: Option<Vec<String>>) -> crate::Result<Output> {
        match tables {
            None => self.session.listen.clear(),
            Some(ts) => {
                for t in ts {
                    let n = if t == "*" { t } else { self.norm_table(&t)?.to_lowercase() };
                    self.session.listen.retain(|x| *x != n);
                }
            }
        }
        Ok(Output::Message("通知の登録を外しました".into()))
    }

    /// 今の通知の番号（これより後の変更を知らせる）
    pub fn changes_seq(&self) -> u64 {
        self.changes.seq
    }

    /// まだ見ていない変更があるか（WAIT FOR CHANGES 用）
    pub fn has_changes(&self) -> bool {
        if self.changes.seq <= self.session.seen || self.session.listen.is_empty() {
            return false;
        }
        let all = self.session.listen.iter().any(|t| t == "*");
        self.changes
            .events
            .iter()
            .rev()
            .take_while(|e| e.seq > self.session.seen)
            .any(|e| all || self.session.listen.iter().any(|t| t.eq_ignore_ascii_case(&e.table)))
    }

    /// SHOW CHANGES：登録した表の、前回見た後の変更（見たところまで進める）
    pub(crate) fn show_changes(&mut self) -> Output {
        let all = self.session.listen.iter().any(|t| t == "*");
        let mut rows = Vec::new();
        for e in &self.changes.events {
            if e.seq <= self.session.seen {
                continue;
            }
            // 表の形の変更は、その表を登録していれば知らせる（作った表・ユーザーなどは * で）
            let wanted = all || self.session.listen.iter().any(|t| t.eq_ignore_ascii_case(&e.table));
            if !wanted || (e.table != "*" && e.schema != Some("drop") && !self.can_see(&e.table)) {
                continue;
            }
            let keys = |v: &[Value]| Json::Arr(v.iter().take(KEYS).map(crate::eval::json_val).collect());
            let detail = Json::obj(vec![
                ("inserted".into(), keys(&e.inserted)),
                ("updated".into(), keys(&e.updated)),
                ("deleted".into(), keys(&e.deleted)),
            ]);
            rows.push(vec![
                Value::Int(e.seq as i64),
                Value::DateTime(crate::time::utc_to_local(e.ts)),
                Value::Text(e.table.clone()),
                Value::Text(e.schema.unwrap_or("data").into()),
                Value::Int(e.counts.0),
                Value::Int(e.counts.1),
                Value::Int(e.counts.2),
                if e.schema.is_some() { Value::Null } else { Value::Json(detail.text()) },
                Value::Bool(e.conn == self.session.conn_id && e.conn != 0),
            ]);
        }
        self.session.seen = self.changes.seq;
        Output::Rows {
            columns: ["seq", "committed_at", "table_name", "kind", "inserted", "updated", "deleted", "keys", "own"].iter().map(|s| s.to_string()).collect(),
            rows,
        }
    }
}
