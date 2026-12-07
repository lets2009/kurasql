//! 変更の通知：LISTEN 表 → SHOW CHANGES・WAIT FOR CHANGES。
//!
//! 確定のたびに「どの表で、何行を入れた・変えた・消したか（主キーも）」を覚えておき、
//! 登録した接続が前回見た後の分を返す。MySQL の通信方式にはサーバーから知らせる手段が無いので、
//! WAIT FOR CHANGES は変更が来るまで待ってから返す（ロングポーリング）。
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

impl Database {
    /// 確定した変更を覚える
    pub(crate) fn record_changes(&mut self, c: Collect, ts: i64, schema: Vec<(String, &'static str)>) {
        let conn = self.session.conn_id;
        let push = |log: &mut ChangeLog, mut e: ChangeEvent| {
            log.seq += 1;
            e.seq = log.seq;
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
