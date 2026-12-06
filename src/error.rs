use std::fmt;

/// hakodb のエラー。メッセージは日本語で返す。
#[derive(Debug)]
pub enum DbError {
    /// ファイルの読み書きに失敗した
    Io(std::io::Error),
    /// SQL の書き方が間違っている
    Syntax(String),
    /// 実行時のエラー（テーブルが無い・型が合わない など）
    Exec(String),
    /// データファイルの中身が壊れている
    Corrupt(String),
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Io(e) => write!(f, "入出力エラー: {e}"),
            DbError::Syntax(m) => write!(f, "構文エラー: {m}"),
            DbError::Exec(m) => write!(f, "{m}"),
            DbError::Corrupt(m) => write!(f, "データファイルが壊れています: {m}"),
        }
    }
}

impl std::error::Error for DbError {}

impl From<std::io::Error> for DbError {
    fn from(e: std::io::Error) -> Self {
        DbError::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, DbError>;

pub fn exec_err<T>(msg: impl Into<String>) -> Result<T> {
    Err(DbError::Exec(msg.into()))
}

pub fn syntax_err<T>(msg: impl Into<String>) -> Result<T> {
    Err(DbError::Syntax(msg.into()))
}
