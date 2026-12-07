//! hakodb：自作のリレーショナルデータベース
//!
//! 使い方：
//! ```no_run
//! let mut db = hakodb::Database::open("data.hdb").unwrap();
//! db.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)").unwrap();
//! ```
pub mod ast;
pub mod btree;
pub mod catalog;
mod datefn;
pub mod decimal;
pub mod error;
mod eval;
mod ddl;
mod executor;
mod infoschema;
mod privs;
mod query;
pub mod format;
pub mod heap;
pub mod json;
pub mod lexer;
pub mod pager;
pub mod parser;
mod regex;
pub mod server;
pub(crate) mod sha;
pub mod time;
pub mod value;
mod viewdml;
mod jsontable;
mod fulltext;
mod loaddata;
mod window;

use std::collections::HashMap;
use std::path::Path;

pub use ast::Statement;
pub use error::{DbError, Result};
pub use parser::{parse, parse_bound, parse_with_params};
pub use value::{DataType, Value};

/// 1 つの文を実行した結果
#[derive(Debug, Clone, PartialEq)]
pub enum Output {
    /// SELECT などの結果の表
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    /// INSERT・UPDATE・DELETE で変わった行数
    Affected(usize),
    /// CREATE TABLE などのメッセージ
    Message(String),
}

/// 接続ごとの状態（変数・autocommit など）
#[derive(Debug, Clone)]
pub struct Session {
    /// @変数（名前は小文字）
    pub user_vars: HashMap<String, Value>,
    /// SET で変えたシステム変数（名前は小文字）
    pub sys_vars: HashMap<String, Value>,
    pub autocommit: bool,
    pub fk_checks: bool,
    pub last_insert_id: i64,
    /// 直前の文で変わった行数（ROW_COUNT()）
    pub row_count: i64,
    /// ログインしたユーザー（名前, ホストの型）。None は管理者（何でもできる）
    pub user: Option<(String, String)>,
    /// CURRENT_USER() に出す名前
    pub login: String,
    /// 直前の文の警告（SHOW WARNINGS）
    pub warnings: Vec<String>,
}

impl Default for Session {
    fn default() -> Session {
        Session {
            user_vars: HashMap::new(),
            sys_vars: HashMap::new(),
            autocommit: true,
            fk_checks: true,
            last_insert_id: 0,
            row_count: -1,
            user: None,
            login: "root@localhost".into(),
            warnings: Vec::new(),
        }
    }
}

/// 読み取り専用の窓口を開くための情報
#[derive(Clone)]
pub struct ReaderHandle {
    file: std::sync::Arc<std::fs::File>,
    db_name: String,
}

pub struct Database {
    pager: pager::Pager,
    catalog: catalog::Catalog,
    /// トランザクションの途中か（BEGIN の後、または autocommit = 0）
    in_txn: bool,
    /// このトランザクションで書き込む時刻（履歴用）
    txn_ts: Option<i64>,
    /// SAVEPOINT
    savepoints: Vec<(String, pager::Savepoint)>,
    /// 実行中の WITH の表
    ctes: Vec<query::CteData>,
    /// EXPLAIN のときだけ、検索の計画のメモを集める
    notes: Option<Vec<String>>,
    /// ビューの中でビューを使っている深さ（循環を防ぐ）
    view_depth: usize,
    /// WITH CHECK OPTION のビューに書くとき：(元の表の番号, 書いた行が満たすべき条件)
    view_check: Option<(usize, Vec<ast::Expr>)>,
    /// 複数表の UPDATE・DELETE のとき、表の行に見えない列 _rowid を付ける
    rowid_mode: bool,
    /// 起動時に決めた管理者の名前（CREATE USER で同じ名前を作らせない）
    admin_name: Option<String>,
    /// データベース名（ファイル名から。USE や データベース名.表名 で使う）
    db_name: String,
    /// 今の接続の状態
    pub session: Session,
}

impl Database {
    /// データファイルを開く（無ければ作る）。前回落ちていたら直してから開く。
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        let path = path.as_ref();
        let db_name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "hakodb".into());
        let mut pager = pager::Pager::open(path)?;
        let catalog = catalog::Catalog::load(&mut pager)?;
        Ok(Database {
            pager,
            catalog,
            in_txn: false,
            txn_ts: None,
            savepoints: Vec::new(),
            ctes: Vec::new(),
            notes: None,
            view_depth: 0,
            view_check: None,
            rowid_mode: false,
            admin_name: None,
            db_name,
            session: Session::default(),
        })
    }

    /// ほかの接続の読み取り用の窓口を開く。確定済みの内容だけが見える。
    /// 使う間は、書き込み側の io_lock の読み取りの鍵を持っておくこと（確定の反映と重ならないように）
    pub fn open_reader(r: &ReaderHandle) -> Result<Database> {
        let mut pager = pager::Pager::open_reader(r.file.clone())?;
        let catalog = catalog::Catalog::load(&mut pager)?;
        Ok(Database {
            pager,
            catalog,
            in_txn: false,
            txn_ts: None,
            savepoints: Vec::new(),
            ctes: Vec::new(),
            notes: None,
            view_depth: 0,
            view_check: None,
            rowid_mode: false,
            admin_name: None,
            db_name: r.db_name.clone(),
            session: Session::default(),
        })
    }

    /// 読み取り用の窓口を開くための情報。確定の反映と読み取りが重ならないように、鍵も設定する
    pub fn reader_handle(&mut self, io_lock: std::sync::Arc<std::sync::RwLock<()>>) -> ReaderHandle {
        self.pager.set_io_lock(io_lock);
        ReaderHandle { file: self.pager.shared_file(), db_name: self.db_name.clone() }
    }

    /// 起動時に決めた管理者の名前（サーバ用）
    pub fn set_admin_name(&mut self, name: &str) {
        self.admin_name = Some(name.to_string());
    }

    pub fn database_name(&self) -> &str {
        &self.db_name
    }

    pub fn set_database_name(&mut self, name: &str) {
        self.db_name = name.to_string();
    }

    /// 最後の INSERT で AUTO_INCREMENT が作った最初の値（LAST_INSERT_ID()）
    pub fn last_insert_id(&self) -> i64 {
        self.session.last_insert_id
    }

    pub(crate) fn set_last_insert_id(&mut self, id: i64) {
        self.session.last_insert_id = id;
        eval::LAST_INSERT_ID.with(|c| c.set(id));
    }

    /// トランザクションの途中か
    pub fn in_transaction(&self) -> bool {
        self.in_txn
    }

    fn reload_catalog(&mut self) -> Result<()> {
        self.catalog = catalog::Catalog::load(&mut self.pager)?;
        Ok(())
    }

    fn commit_txn(&mut self) -> Result<()> {
        self.in_txn = false;
        self.txn_ts = None;
        self.savepoints.clear();
        if let Err(e) = self.pager.commit() {
            self.pager.rollback()?;
            self.reload_catalog()?;
            return Err(e);
        }
        Ok(())
    }

    fn rollback_txn(&mut self) -> Result<()> {
        self.in_txn = false;
        self.txn_ts = None;
        self.savepoints.clear();
        self.pager.rollback()?;
        self.reload_catalog()
    }

    /// 1 つの文を実行する。
    /// トランザクションの外では、文ごとに確定する（失敗したら何も変わらない）。
    /// トランザクションの中で文が失敗したら、その文の変更だけを取り消す。
    pub fn execute_statement(&mut self, stmt: Statement) -> Result<Output> {
        // 式の計算で使う変数を用意する
        eval::LAST_INSERT_ID.with(|c| c.set(self.session.last_insert_id));
        eval::ROW_COUNT.with(|c| c.set(self.session.row_count));
        let vars = std::mem::take(&mut self.session.user_vars);
        eval::USER_VARS.with(|v| *v.borrow_mut() = vars);
        eval::SYS_VARS.with(|v| *v.borrow_mut() = self.system_variables());
        if matches!(stmt, Statement::ShowWarnings) {
            self.session.user_vars = eval::USER_VARS.with(|v| std::mem::take(&mut *v.borrow_mut()));
            let rows = self
                .session
                .warnings
                .iter()
                .map(|m| {
                    let code = server::error_code(&DbError::Exec(m.clone())).0;
                    vec![Value::Text("Warning".into()), Value::Int(code as i64), Value::Text(m.clone())]
                })
                .collect();
            return Ok(Output::Rows { columns: vec!["Level".into(), "Code".into(), "Message".into()], rows });
        }
        eval::WARNINGS.with(|w| w.borrow_mut().clear());
        let res = self.execute_inner(stmt);
        self.session.warnings = eval::WARNINGS.with(|w| std::mem::take(&mut *w.borrow_mut()));
        self.session.user_vars = eval::USER_VARS.with(|v| std::mem::take(&mut *v.borrow_mut()));
        self.session.row_count = match &res {
            Ok(Output::Affected(n)) => *n as i64,
            Ok(Output::Rows { .. }) => -1,
            _ => 0,
        };
        res
    }

    fn execute_inner(&mut self, stmt: Statement) -> Result<Output> {
        match stmt {
            Statement::Begin => {
                // MySQL と同じく、途中のトランザクションは確定してから始める
                if self.in_txn {
                    self.commit_txn()?;
                }
                self.in_txn = true;
                self.txn_ts = None;
                Ok(Output::Message("トランザクションを始めました".into()))
            }
            Statement::Commit => {
                if !self.in_txn {
                    return Ok(Output::Message("トランザクションの外です（何もしませんでした）".into()));
                }
                self.commit_txn()?;
                Ok(Output::Message("確定しました".into()))
            }
            Statement::Rollback => {
                if !self.in_txn {
                    return Ok(Output::Message("トランザクションの外です（何もしませんでした）".into()));
                }
                self.rollback_txn()?;
                Ok(Output::Message("取り消しました".into()))
            }
            Statement::Savepoint(name) => {
                if self.in_txn {
                    self.savepoints.retain(|(n, _)| !n.eq_ignore_ascii_case(&name));
                    let sp = self.pager.savepoint();
                    self.savepoints.push((name.clone(), sp));
                }
                Ok(Output::Message(format!("SAVEPOINT {name} を作りました")))
            }
            Statement::RollbackTo(name) => {
                let Some(pos) = self.savepoints.iter().position(|(n, _)| n.eq_ignore_ascii_case(&name)) else {
                    return error::exec_err(format!("SAVEPOINT {name} がありません"));
                };
                self.savepoints.truncate(pos + 1);
                self.pager.restore_savepoint(&self.savepoints[pos].1);
                self.reload_catalog()?;
                Ok(Output::Message(format!("SAVEPOINT {name} まで戻しました")))
            }
            Statement::ReleaseSavepoint(name) => {
                let Some(pos) = self.savepoints.iter().position(|(n, _)| n.eq_ignore_ascii_case(&name)) else {
                    return error::exec_err(format!("SAVEPOINT {name} がありません"));
                };
                self.savepoints.truncate(pos);
                Ok(Output::Message(format!("SAVEPOINT {name} を消しました")))
            }
            stmt => {
                let was_autocommit = self.session.autocommit;
                // autocommit = 0 なら、最初の文でトランザクションを始める
                if !self.session.autocommit && !self.in_txn && !matches!(stmt, Statement::Set(_)) {
                    self.in_txn = true;
                    self.txn_ts = None;
                }
                self.pager.begin_statement();
                let res = self.check_privileges(&stmt).and_then(|_| self.run(stmt));
                match res {
                    Ok(o) => {
                        self.pager.end_statement();
                        // SET autocommit = 1 にしたら、途中のトランザクションを確定する
                        if self.session.autocommit && !was_autocommit && self.in_txn {
                            self.commit_txn()?;
                        }
                        if !self.in_txn {
                            self.txn_ts = None;
                            if let Err(e) = self.pager.commit() {
                                self.pager.rollback()?;
                                self.reload_catalog()?;
                                return Err(e);
                            }
                        }
                        Ok(o)
                    }
                    Err(e) => {
                        self.pager.undo_statement();
                        self.reload_catalog()?;
                        if !self.in_txn {
                            self.txn_ts = None;
                        }
                        Err(e)
                    }
                }
            }
        }
    }

    /// SQL（; 区切りで複数可）を実行する。最初のエラーで止まる。
    pub fn execute(&mut self, sql: &str) -> Result<Vec<Output>> {
        parse(sql)?.into_iter().map(|s| self.execute_statement(s)).collect()
    }

    /// 接続が切れたとき：確定していない変更を捨てる
    pub fn abandon_transaction(&mut self) -> Result<()> {
        if self.in_txn {
            self.rollback_txn()?;
        }
        Ok(())
    }

    /// プリペアド文の結果の列名（SELECT のときだけ。実行はしない）
    pub fn prepare_columns(&self, stmt: &Statement) -> Vec<String> {
        match stmt {
            Statement::Select(s) => self.select_headers(s),
            _ => Vec::new(),
        }
    }

    /// 表の列名（COM_FIELD_LIST 用）
    pub fn table_columns(&self, name: &str) -> Option<Vec<String>> {
        let ti = self.table_index(name).ok()?;
        Some(self.catalog.tables[ti].columns.iter().map(|c| c.name.clone()).collect())
    }

    /// ファイルのページ数（確認用）
    pub fn page_count(&self) -> u32 {
        self.pager.page_count()
    }

    /// テスト用：トランザクションの変更を WAL にだけ書いて「落ちた」ことにする
    #[doc(hidden)]
    pub fn crash_after_wal(mut self) -> Result<()> {
        self.pager.crash_after_wal()
    }
}
