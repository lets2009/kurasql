//! KuraSQL：自作のリレーショナルデータベース
//!
//! 使い方：
//! ```no_run
//! let mut db = kurasql::Database::open("data.hdb").unwrap();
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
pub mod memguard;
pub mod pager;
pub mod parser;
mod regex;
pub mod server;
#[doc(hidden)]
pub mod sha;
pub mod time;
mod sys;
pub mod value;
mod viewdml;
mod http;
mod notify;
mod fxhash;
mod pool;
mod process;
pub mod txn;
mod jsontable;
mod fulltext;
mod loaddata;
mod window;
mod routine;
pub(crate) mod morefn;
pub mod resultmeta;
pub mod sequence;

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
    /// いくつもの結果（CALL：中の SELECT の結果の並びと、最後の OK）
    Results(Vec<Output>),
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
    /// FOUND_ROWS() の値（直前の SELECT の件数）
    pub found_rows: i64,
    /// 直前の文で変わった行数（ROW_COUNT()）
    pub row_count: i64,
    /// ログインしたユーザー（名前, ホストの型）。None は管理者（何でもできる）
    pub user: Option<(String, String)>,
    /// CURRENT_USER() に出す名前（認証に使ったアカウント：ユーザー@ホストの型）
    pub login: String,
    /// USER()・SESSION_USER() に出す名前（実際の接続元：ユーザー@IP）
    pub client: String,
    /// 直前の文の警告（SHOW WARNINGS）
    pub warnings: Vec<String>,
    /// 直前の文の情報（OK の返事に付ける。「Records: 2  Duplicates: 0  Warnings: 0」など。MySQL と同じ）
    pub info: Option<String>,
    /// トランザクション
    pub txn: txn::TxnState,
    /// 分離レベル（txn::READ_COMMITTED など）
    pub isolation: u8,
    /// SET TRANSACTION ISOLATION LEVEL（SESSION なし）：次のトランザクションだけの分離レベル
    pub next_isolation: Option<u8>,
    /// LISTEN した表（小文字。"*" は全部）と、見たところまでの通知の番号
    pub listen: Vec<String>,
    pub seen: u64,
    /// 接続の番号（サーバーが付ける。通知の「自分の変更か」に使う）
    pub conn_id: u32,
    /// SET kurasql_exact_compare = 1：文字の = なども完全に一致で比べる
    pub exact_compare: bool,
    /// 実行中の文を止める印（0 = なし、1 = KILL QUERY、2 = KILL CONNECTION）。ほかの接続から立てる
    pub interrupt: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// シーケンスごとに、この接続で最後に出した番号（LASTVAL。名前は小文字）
    pub seq_last: HashMap<String, i64>,
    /// SET ROLE で決めた有効なロール（None は既定のロール）
    pub roles: Option<Vec<(String, String)>>,
    /// PREPARE で作った文（名前は小文字 → SQL）
    pub prepared: HashMap<String, String>,
}

impl Default for Session {
    fn default() -> Session {
        Session {
            user_vars: HashMap::new(),
            sys_vars: HashMap::new(),
            autocommit: true,
            fk_checks: true,
            last_insert_id: 0,
            found_rows: 0,
            row_count: -1,
            user: None,
            login: "root@localhost".into(),
            client: "root@localhost".into(),
            warnings: Vec::new(),
            info: None,
            txn: txn::TxnState::default(),
            isolation: txn::REPEATABLE_READ,
            next_isolation: None,
            listen: Vec::new(),
            seen: 0,
            conn_id: 0,
            exact_compare: false,
            interrupt: Default::default(),
            seq_last: HashMap::new(),
            roles: None,
            prepared: HashMap::new(),
        }
    }
}

/// 読み取り専用の窓口を開くための情報
#[derive(Clone)]
pub struct ReaderHandle {
    file: std::sync::Arc<std::fs::File>,
    db_name: String,
    sync_mode: std::sync::Arc<std::sync::atomic::AtomicU8>,
    pool: std::sync::Arc<pool::Pool>,
    generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
    unflushed: pager::SharedPages,
    versions: pager::SharedVersions,
    /// 読み手が共有する表の定義
    catalog: SharedCatalog,
    seqs: sequence::Shared,
}

/// 読み手が共有する表の定義：(確定の番号, 定義)
type SharedCatalog = std::sync::Arc<std::sync::Mutex<Option<(u64, std::sync::Arc<catalog::Catalog>)>>>;

/// 表の定義。読み手どうしは同じものを共有し、書き換えるときだけ写す（Arc::make_mut）
#[derive(Clone, Default)]
pub(crate) struct CatRef(std::sync::Arc<catalog::Catalog>);

impl std::ops::Deref for CatRef {
    type Target = catalog::Catalog;
    fn deref(&self) -> &catalog::Catalog {
        &self.0
    }
}

impl std::ops::DerefMut for CatRef {
    fn deref_mut(&mut self) -> &mut catalog::Catalog {
        std::sync::Arc::make_mut(&mut self.0)
    }
}

impl From<catalog::Catalog> for CatRef {
    fn from(c: catalog::Catalog) -> CatRef {
        CatRef(std::sync::Arc::new(c))
    }
}

/// 管理画面用の列の情報（名前, 型, NULL 可, 主キーか, 生成列か, AUTO_INCREMENT か）
pub type ColumnLayout = (String, String, bool, bool, bool, bool);

pub struct Database {
    pager: pager::Pager,
    /// UPDATE・DELETE を少しずつ処理する境目（当たる行がこれより多い文だけ。テストで変える）
    chunk_min: usize,
    catalog: CatRef,
    /// 書き込み中のトランザクションの台帳（全部の接続で共有）
    txns: txn::TxnTable,
    /// SELECT ... FOR UPDATE などで押さえた行（表の名前（小文字）, 行の位置）→ トランザクションの番号
    locks: std::collections::HashMap<(String, heap::RowId), i64>,
    /// FOR SHARE・外部キーの親の行の共有ロック（複数のトランザクションが同時に持てる）
    share_locks: std::collections::HashMap<(String, heap::RowId), std::collections::HashSet<i64>>,
    /// 表ごとの最後の確定の時刻（REPEATABLE READ で古い時点を読むとき、インデックスを使えるか）
    table_commits: std::collections::HashMap<String, i64>,
    /// 期間を過ぎた履歴を消す位置（表の番号, 次に見るページ）と、最後に消した時刻（マイクロ秒）
    purge_at: (usize, pager::PageId, i64),
    /// その位置の表の（名前, 最初のページ）。表が変わっていたら位置を初めに戻す
    purge_table: (String, pager::PageId),
    /// 見ているのが履歴の置き場か（false は本体）
    purge_in_hist: bool,
    /// 確定した変更の記録（変更の通知）
    changes: notify::ChangeLog,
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
    /// 今の接続の状態（トランザクションも含む。サーバーは接続ごとに入れ替える）
    pub session: Session,
    /// シーケンスの番号の置き場（読み手とも共有する）
    seqs: sequence::Shared,
    /// 読んだトリガーの本文（名前（小文字）→（本文の文字, 読んだ形））
    trigger_cache: HashMap<String, (String, std::sync::Arc<Vec<ast::PStmt>>)>,
    /// 読んだストアドプロシージャ・関数の定義（種類:名前 →（CREATE 文, 読んだ形））
    routine_cache: HashMap<String, (String, std::sync::Arc<ast::CreateRoutine>)>,
}

impl Database {
    /// データファイルを開く（無ければ作る）。前回落ちていたら直してから開く。
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        let path = path.as_ref();
        let db_name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "kurasql".into());
        let mut pager = pager::Pager::open(path)?;
        let catalog: CatRef = catalog::Catalog::load(&mut pager)?.into();
        let mut store = sequence::SeqStore::open(Some(sequence::file_for(path)))?;
        store.prune(&catalog.sequences)?;
        let seqs = std::sync::Arc::new(std::sync::Mutex::new(store));
        let mut db = Database {
            pager,
            chunk_min: executor::CHUNK_MIN,
            catalog,
            txns: txn::TxnTable::default(),
            locks: std::collections::HashMap::new(),
            share_locks: std::collections::HashMap::new(),
            table_commits: std::collections::HashMap::new(),
            purge_at: (0, 0, 0),
            purge_table: (String::new(), 0),
            purge_in_hist: false,
            changes: notify::ChangeLog::default(),
            ctes: Vec::new(),
            notes: None,
            view_depth: 0,
            view_check: None,
            rowid_mode: false,
            admin_name: None,
            db_name,
            session: Session::default(),
            seqs,
            trigger_cache: HashMap::new(),
            routine_cache: HashMap::new(),
        };
        // 前の形式のファイルなら、インデックスを今の形（キーの作り方・ページの形）で作り直す。
        // 落ちた後の掃除がインデックスを触るので、その前に作り直す
        if db.catalog.needs_reindex {
            db.reindex_all()?;
        } else if db.catalog.old_hist_keys {
            // 履歴のインデックスのキーの形が変わった：作り直す（前の形式のファイルには差分の版は無い）
            db.rebuild_history_indexes()?;
        }
        // 前回、確定していないトランザクションの版が残っていたら掃除する
        db.recover_pending()?;
        // 残っている変更の通知を読み戻す
        db.load_changes()?;
        Ok(db)
    }

    /// ほかの接続の読み取り用の窓口を開く。確定済みの内容だけが見える。
    /// 開いた時点の確定済みの内容を、文の間ずっと見る（後の確定はページの古い版で避ける）
    pub fn open_reader(r: &ReaderHandle) -> Result<Database> {
        let mut pager = pager::Pager::open_reader(r.file.clone(), r.sync_mode.clone(), r.pool.clone(), r.generation.clone(), r.unflushed.clone(), r.versions.clone())?;
        // 表の定義は、確定の番号が同じあいだ共有する（文ごとに読み直さない）
        // 番号は、この読み手が見る時点（登録したときの番号）
        let cur = pager.snapshot().unwrap_or_else(|| r.generation.load(std::sync::atomic::Ordering::SeqCst));
        let cached = r.catalog.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(g, _)| *g == cur).map(|(_, c)| c.clone());
        let catalog = match cached {
            Some(c) => CatRef(c),
            None => {
                let c = std::sync::Arc::new(catalog::Catalog::load(&mut pager)?);
                *r.catalog.lock().unwrap_or_else(|e| e.into_inner()) = Some((cur, c.clone()));
                CatRef(c)
            }
        };
        Ok(Database {
            pager,
            chunk_min: executor::CHUNK_MIN,
            catalog,
            txns: txn::TxnTable::default(),
            locks: std::collections::HashMap::new(),
            share_locks: std::collections::HashMap::new(),
            table_commits: std::collections::HashMap::new(),
            purge_at: (0, 0, 0),
            purge_table: (String::new(), 0),
            purge_in_hist: false,
            changes: notify::ChangeLog::default(),
            ctes: Vec::new(),
            notes: None,
            view_depth: 0,
            view_check: None,
            rowid_mode: false,
            admin_name: None,
            db_name: r.db_name.clone(),
            session: Session::default(),
            seqs: r.seqs.clone(),
            trigger_cache: HashMap::new(),
            routine_cache: HashMap::new(),
        })
    }

    /// 読み取り用の窓口を開くための情報。確定の反映と読み取りが重ならないように、鍵も設定する
    pub fn reader_handle(&mut self, io_lock: std::sync::Arc<std::sync::RwLock<()>>) -> ReaderHandle {
        self.pager.set_io_lock(io_lock);
        ReaderHandle {
            file: self.pager.shared_file(),
            db_name: self.db_name.clone(),
            sync_mode: self.pager.sync_mode_handle(),
            pool: self.pager.pool(),
            generation: self.pager.generation(),
            unflushed: self.pager.unflushed_pages(),
            versions: self.pager.versions(),
            catalog: Default::default(),
            seqs: self.seqs.clone(),
        }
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
        self.session.txn.in_txn
    }

    /// 書き込み中のトランザクションの番号（0 = なし）
    pub fn transaction_id(&self) -> i64 {
        self.session.txn.id
    }

    /// その番号のトランザクションがまだ終わっていないか
    pub fn transaction_active(&self, id: i64) -> bool {
        self.txns.active.contains(&id)
    }

    fn reload_catalog(&mut self) -> Result<()> {
        self.catalog = catalog::Catalog::load(&mut self.pager)?.into();
        Ok(())
    }


    /// 1 つの文を実行する。
    /// トランザクションの外では、文ごとに確定する（失敗したら何も変わらない）。
    /// トランザクションの中で文が失敗したら、その文の変更だけを取り消す。
    pub fn execute_statement(&mut self, stmt: Statement) -> Result<Output> {
        // 見える版を決める（読み取り専用の窓口は、確定済みだけ）
        let viewer = if self.pager.is_readonly() { 0 } else { self.session.txn.id };
        executor::VIEWER.with(|v| v.set(viewer));
        executor::SNAPSHOT.with(|v| v.set(0));
        eval::EXACT.with(|e| e.set(self.session.exact_compare));
        // 式の計算で使う変数を用意する
        eval::LAST_INSERT_ID.with(|c| c.set(self.session.last_insert_id));
        eval::ROW_COUNT.with(|c| c.set(self.session.row_count));
        eval::FOUND_ROWS.with(|c| c.set(self.session.found_rows));
        let vars = std::mem::take(&mut self.session.user_vars);
        eval::USER_VARS.with(|v| *v.borrow_mut() = vars);
        eval::SYS_VARS.with(|v| *v.borrow_mut() = self.dyn_vars());
        if matches!(stmt, Statement::ShowWarnings) {
            self.session.user_vars = eval::USER_VARS.with(|v| std::mem::take(&mut *v.borrow_mut()));
            let rows = self
                .session
                .warnings
                .iter()
                .map(|m| match m.strip_prefix('\u{1}').and_then(|r| r.split_once('\u{1}')) {
                    // 失敗した文のエラー（MySQL と同じく Error として出す）
                    Some((code, msg)) => vec![Value::Text("Error".into()), Value::Int(code.parse().unwrap_or(1105)), Value::Text(msg.to_string())],
                    None => {
                        let code = server::error_code(&DbError::Exec(m.clone())).0;
                        // IF EXISTS・IF NOT EXISTS で何もしなかったことは Note（MySQL と同じ）
                        let level = if matches!(code, 1050 | 1051 | 1304 | 1305 | 1359 | 1360) { "Note" } else { "Warning" };
                        vec![Value::Text(level.into()), Value::Int(code as i64), Value::Text(m.clone())]
                    }
                })
                .collect();
            return Ok(Output::Rows { columns: vec!["Level".into(), "Code".into(), "Message".into()], rows });
        }
        eval::WARNINGS.with(|w| w.borrow_mut().clear());
        self.session.info = None;
        // KILL・max_execution_time で止められるようにする。KILL QUERY は実行中の文だけに効く
        let _ = self.session.interrupt.compare_exchange(1, 0, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst);
        let deadline = match &stmt {
            Statement::Select(s) if !s.locking => {
                let ms = s.max_time.unwrap_or_else(|| {
                    self.session.sys_vars.get("max_execution_time").and_then(|v| v.to_string().parse::<u64>().ok()).unwrap_or(0)
                });
                (ms > 0).then(|| std::time::Instant::now() + std::time::Duration::from_millis(ms))
            }
            _ => None,
        };
        let prev = executor::INTERRUPT.with(|i| {
            i.replace(Some(executor::Interrupt { flag: self.session.interrupt.clone(), deadline }))
        });
        // 転送表（索引を付け替えずに作った版）は、文の間だけ executor::MOVED に置く。文が失敗したら文の前に戻す
        let moved = std::mem::take(&mut self.session.txn.moved);
        let backup = if self.session.txn.in_txn { Some(moved.clone()) } else { None };
        let prev_moved = executor::MOVED.with(|m| std::mem::replace(&mut *m.borrow_mut(), moved));
        // シーケンス（NEXTVAL など）を式から使えるように、文の間だけ置く
        let seq_on = !self.catalog.sequences.is_empty();
        if seq_on {
            sequence::CTX.with(|c| {
                *c.borrow_mut() = Some(sequence::Ctx {
                    store: self.seqs.clone(),
                    defs: self.catalog.sequences.clone(),
                    last: std::mem::take(&mut self.session.seq_last),
                    db: self.db_name.clone(),
                })
            });
        }
        let origins = if matches!(stmt, Statement::Select(_)) { self.statement_origins(&stmt) } else { Vec::new() };
        let res = self.execute_inner(stmt);
        resultmeta::set(if res.is_ok() { origins } else { Vec::new() });
        if seq_on && let Some(c) = sequence::CTX.with(|c| c.borrow_mut().take()) {
            self.session.seq_last = c.last;
        }
        let mut after = executor::MOVED.with(|m| std::mem::replace(&mut *m.borrow_mut(), prev_moved));
        if res.is_err()
            && let Some(b) = backup
        {
            after = b;
        }
        if self.session.txn.id != 0 {
            self.session.txn.moved = after;
        }
        executor::INTERRUPT.with(|i| *i.borrow_mut() = prev);
        self.session.warnings = eval::WARNINGS.with(|w| std::mem::take(&mut *w.borrow_mut()));
        if let Err(e) = &res {
            // 失敗した文は、SHOW WARNINGS でエラーとして見せる（MySQL と同じ）
            self.session.warnings.push(format!("\u{1}{}\u{1}{e}", server::error_code(e).0));
        }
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
            Statement::Begin { snapshot } => {
                // MySQL と同じく、途中のトランザクションは確定してから始める
                if self.session.txn.in_txn {
                    self.commit_txn()?;
                }
                self.session.txn.in_txn = true;
                self.session.txn.isolation = Some(self.session.next_isolation.take().unwrap_or(self.session.isolation));
                if snapshot {
                    self.session.txn.snapshot = self.pager.last_ts();
                    self.session.txn.register_snapshot(&mut self.txns);
                }
                Ok(Output::Message("トランザクションを始めました".into()))
            }
            Statement::Commit => {
                if !self.session.txn.in_txn {
                    return Ok(Output::Message("トランザクションの外です（何もしませんでした）".into()));
                }
                self.commit_txn()?;
                Ok(Output::Message("確定しました".into()))
            }
            Statement::Rollback => {
                if !self.session.txn.in_txn {
                    return Ok(Output::Message("トランザクションの外です（何もしませんでした）".into()));
                }
                self.rollback_txn()?;
                Ok(Output::Message("取り消しました".into()))
            }
            Statement::Listen(t) => self.listen(t),
            Statement::Unlisten(t) => self.unlisten(t),
            Statement::Backup(ref dest) => {
                self.check_privileges(&stmt)?;
                let t0 = std::time::Instant::now();
                let dest = std::path::PathBuf::from(dest);
                let bytes = self.pager.copy_to(&dest)?;
                self.seqs.lock().unwrap_or_else(|e| e.into_inner()).copy_to(&dest)?;
                Ok(Output::Rows {
                    columns: vec!["file".into(), "bytes".into(), "seconds".into()],
                    rows: vec![vec![
                        Value::Text(dest.display().to_string()),
                        Value::Int(bytes as i64),
                        Value::Real((t0.elapsed().as_secs_f64() * 1000.0).round() / 1000.0),
                    ]],
                })
            }
            Statement::ShowChanges(since) | Statement::WaitChanges { since, .. } => {
                if let Some(n) = since {
                    self.session.seen = n;
                }
                Ok(self.show_changes())
            }
            Statement::Savepoint(name) => {
                let t = &mut self.session.txn;
                if t.in_txn {
                    t.savepoints.retain(|(n, _, _, _)| !n.eq_ignore_ascii_case(&name));
                    let sp = (name.clone(), t.touches.len(), t.ddl_count, t.rows.len());
                    t.savepoints.push(sp);
                    t.moved_saves.retain(|(n, _)| !n.eq_ignore_ascii_case(&name));
                    let snap = executor::MOVED.with(|m| m.borrow().clone());
                    t.moved_saves.push((name.clone(), snap));
                }
                Ok(Output::Message(format!("SAVEPOINT {name} を作りました")))
            }
            Statement::RollbackTo(name) => {
                let Some(pos) = self.session.txn.savepoints.iter().position(|(n, _, _, _)| n.eq_ignore_ascii_case(&name)) else {
                    return error::exec_err(format!("SAVEPOINT {name} がありません"));
                };
                self.session.txn.savepoints.truncate(pos + 1);
                let (_, at, ddl, rows) = self.session.txn.savepoints[pos].clone();
                // 転送表も SAVEPOINT の時に戻す
                let t = &mut self.session.txn;
                if let Some(i) = t.moved_saves.iter().position(|(n, _)| n.eq_ignore_ascii_case(&name)) {
                    t.moved_saves.truncate(i + 1);
                    let snap = t.moved_saves[i].1.clone();
                    executor::MOVED.with(|m| *m.borrow_mut() = snap);
                }
                self.rollback_to(at, ddl, rows)?;
                Ok(Output::Message(format!("SAVEPOINT {name} まで戻しました")))
            }
            Statement::ReleaseSavepoint(name) => {
                let Some(pos) = self.session.txn.savepoints.iter().position(|(n, _, _, _)| n.eq_ignore_ascii_case(&name)) else {
                    return error::exec_err(format!("SAVEPOINT {name} がありません"));
                };
                self.session.txn.savepoints.truncate(pos);
                if let Some(i) = self.session.txn.moved_saves.iter().position(|(n, _)| n.eq_ignore_ascii_case(&name)) {
                    self.session.txn.moved_saves.truncate(i);
                }
                Ok(Output::Message(format!("SAVEPOINT {name} を消しました")))
            }
            stmt => {
                let was_autocommit = self.session.autocommit;
                // autocommit = 0 なら、最初の文でトランザクションを始める
                if !self.session.autocommit && !self.session.txn.in_txn && !matches!(stmt, Statement::Set(_)) {
                    self.session.txn.in_txn = true;
                    self.session.txn.isolation = Some(self.session.next_isolation.take().unwrap_or(self.session.isolation));
                }
                // 分離レベル：REPEATABLE READ の SELECT は最初の SELECT の時点の内容を読む。
                // SERIALIZABLE の SELECT は FOR SHARE と同じ（読んだ行を押さえる）
                let mut stmt = stmt;
                let mut snap = 0;
                if self.session.txn.in_txn
                    && let Statement::Select(s) = &mut stmt
                    && !s.locking
                {
                    match self.session.txn.isolation.unwrap_or(self.session.isolation) {
                        txn::SERIALIZABLE => {
                            s.locking = true;
                            s.share = true;
                        }
                        txn::REPEATABLE_READ => {
                            if self.session.txn.snapshot == 0 {
                                self.session.txn.snapshot = self.pager.last_ts().max(1);
                                self.session.txn.register_snapshot(&mut self.txns);
                            }
                            snap = self.session.txn.snapshot;
                        }
                        _ => {}
                    }
                }
                executor::SNAPSHOT.with(|v| v.set(snap));
                self.check_privileges(&stmt)?;
                // 書き込む文：番号を決め、ほかのトランザクションとの決まりを守る
                // ストアド関数を呼ぶ文も書き込む文として扱う（関数の中で書き込むかもしれない）
                let writes = (!stmt.is_read_only() && !matches!(stmt, Statement::Set(_) | Statement::Use(_))) || self.uses_stored_functions(&stmt);
                if writes || self.session.txn.id != 0 {
                    if let Err(e) = self.prepare_write(txn::is_ddl(&stmt)) {
                        self.after_failed_statement();
                        return Err(e);
                    }
                } else if let Some(x) = self.txns.exclusive {
                    // ひとり占めの間は、確定していない表の形を見せない
                    return Err(DbError::LockWait(x));
                }
                let mark = self.session.txn.touches.len();
                let rows_mark = self.session.txn.rows.len();
                // いちばん外の CALL：中の文は 1 文ずつ取り消せる（失敗しても、それより前の文の変更は残す）
                let is_call = matches!(stmt, Statement::Call { .. }) && !routine::in_routine();
                if is_call {
                    routine::begin_call();
                }
                self.pager.begin_statement();
                let ddl = if txn::is_ddl(&stmt) { txn::ddl_targets(&stmt) } else { Vec::new() };
                let res = self.run(stmt);
                if res.is_ok() {
                    for (t, k) in ddl {
                        let t = self.norm_table(&t).unwrap_or(t).to_lowercase();
                        self.session.txn.ddl.push((t, k));
                    }
                }
                match res {
                    Ok(o) => {
                        self.pager.end_statement();
                        // SET autocommit = 1 にしたら、途中のトランザクションを確定する
                        if self.session.autocommit && !was_autocommit && self.session.txn.in_txn {
                            self.commit_txn()?;
                        }
                        if !self.session.txn.in_txn {
                            self.commit_txn()?;
                        }
                        Ok(o)
                    }
                    // CALL の中の文のエラー：失敗した文はもう取り消してあるので、それより前の文の変更は残して確定する
                    // （MySQL の自動確定と同じ結果）。ロック待ち・デッドロックは CALL 全体を取り消してやり直す
                    // （途中で確定していたらやり直せないので、時間切れのエラーにする）
                    Err(e) if is_call && (routine::call_committed() || !matches!(e, DbError::LockWait(_) | DbError::Deadlock)) => {
                        self.pager.end_statement();
                        if !self.session.txn.in_txn {
                            self.commit_txn()?;
                        }
                        Err(match e {
                            DbError::LockWait(_) => DbError::Exec("Lock wait timeout exceeded; try restarting transaction".into()),
                            e => e,
                        })
                    }
                    Err(e) => {
                        // 行を書く段階で失敗した文（重複キー・外部キー）で使った AUTO_INCREMENT の番号は戻さない
                        // （MySQL と同じ。値の変換・CHECK の誤りは書く前なので番号を使わない）
                        let keep = matches!(server::error_code(&e).0, 1062 | 1452);
                        let ai: Vec<(String, i64)> =
                            if keep { self.catalog.tables.iter().map(|t| (t.name.clone(), t.auto_inc)).collect() } else { Vec::new() };
                        self.pager.undo_statement();
                        self.reload_catalog()?;
                        for (n, v) in ai {
                            if let Some(t) = self.catalog.tables.iter_mut().find(|t| t.name == n) {
                                t.auto_inc = t.auto_inc.max(v);
                            }
                        }
                        self.session.txn.touches.truncate(mark);
                        self.session.txn.rows.truncate(rows_mark);
                        if !self.session.txn.in_txn {
                            // 文ごとのトランザクション：取り消して番号を手放す
                            self.rollback_txn()?;
                        }
                        self.after_failed_statement();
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
        if self.session.txn.in_txn || self.session.txn.id != 0 {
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

    /// 管理画面用：表の列（名前, 型, NULL 可, 主キーか, 生成列か, AUTO_INCREMENT か）。見られない表は None
    pub fn table_layout(&self, name: &str) -> Option<(String, Vec<ColumnLayout>)> {
        let ti = self.table_index(name).ok()?;
        let t = &self.catalog.tables[ti];
        if !self.can_see(&t.name) {
            return None;
        }
        let cols = t
            .columns
            .iter()
            .map(|c| (c.name.clone(), c.info.display.clone(), !c.not_null, c.primary_key, c.generated.is_some(), c.auto_increment))
            .collect();
        Some((t.name.clone(), cols))
    }

    /// ファイルのページ数（確認用）
    pub fn page_count(&self) -> u32 {
        self.pager.page_count()
    }

    /// テスト用：トランザクションの変更を WAL にだけ書いて「落ちた」ことにする
    #[doc(hidden)]
    /// 本体をディスクまで届けて WAL を空にする（閉じるときにも自動でする）
    pub fn checkpoint(&mut self) -> Result<()> {
        self.pager.checkpoint()
    }

    /// バッファプールの大きさ（バイト。MySQL の innodb_buffer_pool_size と同じ。既定 128MB）
    pub fn set_buffer_pool_size(&mut self, bytes: usize) {
        self.pager.pool().set_bytes(bytes);
        self.pager.set_txn_mem_from_pool();
    }

    /// 確定の同期の仕方（MySQL の innodb_flush_log_at_trx_commit と同じ。1 = 毎回、0・2 = 1 秒ごと）
    pub fn set_flush_log_at_trx_commit(&mut self, mode: u8) -> Result<()> {
        self.pager.set_sync_mode(mode)
    }

    /// まとめて確定（グループコミット）を使う：確定では WAL に書くだけにし、
    /// 呼び出し側が durable_ticket の wait で同期を待つ（サーバーが使う）
    pub fn enable_group_commit(&mut self) {
        self.pager.enable_group_commit();
    }

    /// まだディスクに届いていない確定があれば、待つための札
    pub fn durable_ticket(&self) -> Option<(std::sync::Arc<pager::GroupSync>, u64)> {
        self.pager.durable_ticket()
    }

    /// WAL を切り替えてチェックポイントする大きさ（既定 256MB。WAL は 2 本を交互に使うので、
    /// MySQL の innodb_redo_log_capacity に当たるのはこの 2 倍）
    pub fn set_checkpoint_bytes(&mut self, n: u64) {
        self.pager.set_checkpoint_bytes(n);
    }

    pub fn checkpoint_bytes(&self) -> u64 {
        self.pager.checkpoint_bytes()
    }

    /// 本体にまだ書いていないページを、何ページたまったら書くか（既定 131072 = 512MB）。
    /// 大きいほど、索引がメモリより大きい表への読み込みが速い（同じページを何度も書かない）が、メモリを使う
    pub fn set_unflushed_max(&mut self, n: usize) {
        self.pager.set_unflushed_max(n);
    }

    pub fn unflushed_max(&self) -> usize {
        self.pager.unflushed_max()
    }

    /// テスト用：UPDATE・DELETE を少しずつ処理する境目（当たる行がこれより多い文だけ）
    #[doc(hidden)]
    pub fn set_chunk_min(&mut self, rows: usize) {
        self.chunk_min = rows;
    }

    /// テスト用：確定していない変更をメモリに置く上限（ページ数。超えたら <データファイル>-spill に逃がす）
    #[doc(hidden)]
    pub fn set_txn_mem_max(&mut self, pages: usize) {
        self.pager.set_txn_mem_max(pages);
    }

    /// テスト用：本体にまだ書いていないページを書く（同期・WAL を空にすることはしない）
    #[doc(hidden)]
    pub fn flush_pages(&mut self) -> Result<()> {
        self.pager.flush_unflushed()
    }

    /// テスト用：閉じるときのチェックポイントをせずに捨てる（落ちたことにする）
    #[doc(hidden)]
    pub fn simulate_crash(mut self) {
        self.seqs.lock().unwrap_or_else(|e| e.into_inner()).crashed();
        self.pager.simulate_crash();
    }

    pub fn crash_after_wal(mut self) -> Result<()> {
        self.finalize_commit()?;
        self.pager.set_pending(!self.txns.active.is_empty());
        self.seqs.lock().unwrap_or_else(|e| e.into_inner()).crashed();
        self.pager.crash_after_wal()
    }
}
