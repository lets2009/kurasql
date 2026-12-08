//! 接続の一覧（SHOW PROCESSLIST・information_schema.PROCESSLIST）と KILL。
//!
//! サーバーは接続ごとに ProcInfo を登録し、文の始まりと終わりで書き換える。
//! KILL は相手の「止める印」を立てる（実行中の文が行を読む繰り返しの中で気づいて止まる）。
//! KILL CONNECTION は、待っている接続も起こすためにソケットも閉じる。
use crate::error::{exec_err, Result};
use crate::server::Shared;
use crate::value::Value;
use crate::{Database, Output};
use std::cell::RefCell;
use std::net::TcpStream;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// 1 つの接続の今の様子
pub(crate) struct ProcInfo {
    pub user: String,
    /// 接続元（IP:ポート）
    pub host: String,
    pub db: String,
    /// Sleep・Query・Execute
    pub command: &'static str,
    /// 今の状態になった時刻（Time の列）
    pub since: Instant,
    pub state: &'static str,
    /// 実行中の SQL
    pub info: Option<String>,
    pub interrupt: Arc<AtomicU8>,
    /// KILL CONNECTION で閉じるための写し
    pub sock: Option<TcpStream>,
}

thread_local! {
    /// この接続のスレッドが属するサーバー（サーバーでなければ None）
    pub(crate) static SERVER: RefCell<Option<Arc<Shared>>> = const { RefCell::new(None) };
}

fn server() -> Option<Arc<Shared>> {
    SERVER.with(|s| s.borrow().clone())
}

/// サーバーの設定から決まるシステム変数（SHOW VARIABLES・@@ で読む）
pub(crate) fn server_vars() -> Vec<(&'static str, Value)> {
    let Some(sh) = server() else { return Vec::new() };
    let c = &sh.cfg;
    vec![
        ("slow_query_log", Value::Int(c.slow_log.is_some() as i64)),
        ("slow_query_log_file", Value::Text(c.slow_log.as_ref().map(|p| p.display().to_string()).unwrap_or_default())),
        ("long_query_time", Value::Real(c.long_query_time.as_secs_f64())),
    ]
}

/// 一覧の 1 行
struct Row {
    id: u32,
    user: String,
    host: String,
    db: String,
    command: String,
    time: i64,
    state: String,
    info: Option<String>,
}

impl Database {
    /// 見てよい接続の一覧（PROCESS 権限が無ければ自分のユーザーの接続だけ）
    fn process_rows(&self) -> Vec<Row> {
        let me = self.session.user.as_ref().map(|(n, _)| n.clone());
        let all = self.has_priv("PROCESS", None);
        let Some(sh) = server() else {
            // サーバーでないとき（ライブラリとして使う）は自分だけ
            return vec![Row {
                id: self.session.conn_id,
                user: me.unwrap_or_else(|| "root".into()),
                host: "localhost".into(),
                db: self.db_name.clone(),
                command: "Query".into(),
                time: 0,
                state: "executing".into(),
                info: None,
            }];
        };
        let procs = sh.procs.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<Row> = procs
            .iter()
            .filter(|(_, p)| all || me.as_deref().is_none_or(|m| p.user == m))
            .map(|(&id, p)| Row {
                id,
                user: p.user.clone(),
                host: p.host.clone(),
                db: p.db.clone(),
                command: p.command.into(),
                time: p.since.elapsed().as_secs() as i64,
                state: p.state.into(),
                info: p.info.clone(),
            })
            .collect();
        rows.sort_by_key(|r| r.id);
        rows
    }

    /// SHOW [FULL] PROCESSLIST（FULL でなければ SQL は先頭 100 文字）
    pub(crate) fn show_processlist(&self, full: bool) -> Output {
        let rows = self
            .process_rows()
            .into_iter()
            .map(|r| {
                let info = r.info.map(|s| if full { s } else { s.chars().take(100).collect() });
                vec![
                    Value::Int(r.id as i64),
                    Value::Text(r.user),
                    Value::Text(r.host),
                    Value::Text(r.db),
                    Value::Text(r.command),
                    Value::Int(r.time),
                    Value::Text(r.state),
                    info.map(Value::Text).unwrap_or(Value::Null),
                ]
            })
            .collect();
        Output::Rows {
            columns: ["Id", "User", "Host", "db", "Command", "Time", "State", "Info"].iter().map(|s| s.to_string()).collect(),
            rows,
        }
    }

    /// information_schema.PROCESSLIST の行
    pub(crate) fn processlist_table(&self) -> Vec<Vec<Value>> {
        match self.show_processlist(true) {
            Output::Rows { rows, .. } => rows,
            _ => Vec::new(),
        }
    }

    /// KILL [CONNECTION | QUERY] 番号
    pub(crate) fn kill(&self, connection: bool, id: u64) -> Result<Output> {
        let Some(sh) = server() else {
            return exec_err(format!("Unknown thread id: {id}（接続 {id} はありません）"));
        };
        let mut procs = sh.procs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(p) = u32::try_from(id).ok().and_then(|i| procs.get_mut(&i)) else {
            return exec_err(format!("Unknown thread id: {id}（接続 {id} はありません）"));
        };
        // ほかのユーザーの接続を止めるには CONNECTION_ADMIN（か SUPER）が要る
        let mine = self.session.user.as_ref().is_none_or(|(n, _)| *n == p.user);
        if !mine && !self.has_priv("CONNECTION_ADMIN", None) && !self.has_priv("SUPER", None) {
            return exec_err(format!("You are not owner of thread {id}（権限がありません：ほかのユーザーの接続です）"));
        }
        p.interrupt.store(if connection { 2 } else { 1 }, Ordering::SeqCst);
        if connection && let Some(s) = &p.sock {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        drop(procs);
        // ロック待ち・通知待ちをしている接続を起こす
        sh.released.notify_all();
        Ok(Output::Affected(0))
    }
}
