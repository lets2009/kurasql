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
mod query;
pub mod format;
pub mod heap;
pub mod json;
pub mod lexer;
pub mod pager;
pub mod parser;
mod regex;
pub mod time;
pub mod value;

use std::path::Path;

pub use ast::Statement;
pub use error::{DbError, Result};
pub use parser::parse;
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

pub struct Database {
    pager: pager::Pager,
    catalog: catalog::Catalog,
    /// BEGIN の後か
    in_txn: bool,
    /// このトランザクションで書き込む時刻（履歴用）
    txn_ts: Option<i64>,
    /// 実行中の WITH の表
    ctes: Vec<query::CteData>,
    /// EXPLAIN のときだけ、検索の計画のメモを集める
    notes: Option<Vec<String>>,
    /// 最後の INSERT で AUTO_INCREMENT が作った最初の値
    last_insert_id: i64,
    /// 外部キーを確かめるか（SET FOREIGN_KEY_CHECKS）
    fk_checks: bool,
}

impl Database {
    /// データファイルを開く（無ければ作る）。前回落ちていたら直してから開く。
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        let mut pager = pager::Pager::open(path)?;
        let catalog = catalog::Catalog::load(&mut pager)?;
        Ok(Database {
            pager,
            catalog,
            in_txn: false,
            txn_ts: None,
            ctes: Vec::new(),
            notes: None,
            last_insert_id: 0,
            fk_checks: true,
        })
    }

    /// 最後の INSERT で AUTO_INCREMENT が作った最初の値（LAST_INSERT_ID()）
    pub fn last_insert_id(&self) -> i64 {
        self.last_insert_id
    }

    pub(crate) fn set_last_insert_id(&mut self, id: i64) {
        self.last_insert_id = id;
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

    /// 1 つの文を実行する。
    /// BEGIN の外では、文ごとに確定する（失敗したら何も変わらない）。
    /// BEGIN の中で文が失敗したら、その文の変更だけを取り消す。
    pub fn execute_statement(&mut self, stmt: Statement) -> Result<Output> {
        eval::LAST_INSERT_ID.with(|c| c.set(self.last_insert_id));
        match stmt {
            Statement::Begin => {
                if self.in_txn {
                    return error::exec_err("既にトランザクションの途中です（COMMIT か ROLLBACK で終えてください）");
                }
                self.in_txn = true;
                self.txn_ts = None;
                Ok(Output::Message("トランザクションを始めました".into()))
            }
            Statement::Commit => {
                if !self.in_txn {
                    return Ok(Output::Message("トランザクションの外です（何もしませんでした）".into()));
                }
                self.in_txn = false;
                self.txn_ts = None;
                if let Err(e) = self.pager.commit() {
                    self.pager.rollback()?;
                    self.reload_catalog()?;
                    return Err(e);
                }
                Ok(Output::Message("確定しました".into()))
            }
            Statement::Rollback => {
                if !self.in_txn {
                    return Ok(Output::Message("トランザクションの外です（何もしませんでした）".into()));
                }
                self.in_txn = false;
                self.txn_ts = None;
                self.pager.rollback()?;
                self.reload_catalog()?;
                Ok(Output::Message("取り消しました".into()))
            }
            stmt => {
                self.pager.begin_statement();
                let res = self.run(stmt);
                match res {
                    Ok(o) => {
                        self.pager.end_statement();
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
        parse(sql)?
            .into_iter()
            .map(|s| self.execute_statement(s))
            .collect()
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
