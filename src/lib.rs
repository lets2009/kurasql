//! hakodb：自作のリレーショナルデータベース
//!
//! 使い方：
//! ```no_run
//! let mut db = hakodb::Database::open("data.hdb").unwrap();
//! db.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)").unwrap();
//! ```
pub mod ast;
pub mod catalog;
pub mod error;
mod eval;
mod executor;
pub mod format;
pub mod heap;
pub mod lexer;
pub mod pager;
pub mod parser;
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
}

impl Database {
    /// データファイルを開く（無ければ作る）
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        let mut pager = pager::Pager::open(path)?;
        let catalog = catalog::Catalog::load(&mut pager)?;
        Ok(Database { pager, catalog })
    }

    /// 1 つの文を実行する。失敗したらその文の変更はすべて取り消す。
    pub fn execute_statement(&mut self, stmt: Statement) -> Result<Output> {
        match self.run(stmt) {
            Ok(o) => {
                self.pager.flush()?;
                Ok(o)
            }
            Err(e) => {
                self.pager.rollback()?;
                self.catalog = catalog::Catalog::load(&mut self.pager)?;
                Err(e)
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
}
