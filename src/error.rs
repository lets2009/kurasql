use std::fmt;

/// KuraSQL のエラー。メッセージは日本語で返す。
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
    /// ほかのトランザクション（番号）が行を使っているので、その終わりを待つ必要がある
    LockWait(i64),
    /// お互いに待ち合っている（デッドロック）。このトランザクションは取り消した
    Deadlock,
    /// 実行中の文を止めた（KILL。timeout なら max_execution_time を超えた）
    Interrupted { timeout: bool },
    /// SIGNAL で起こしたエラー（番号・SQLSTATE・文は書いたとおり）
    Signal { code: u16, state: String, msg: String },
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Io(e) => write!(f, "入出力エラー: {e}"),
            DbError::Syntax(m) => write!(f, "構文エラー: {m}"),
            DbError::Exec(m) => write!(f, "{m}"),
            DbError::Corrupt(m) => write!(f, "データファイルが壊れています: {m}"),
            DbError::LockWait(t) => write!(f, "ほかのトランザクション（{t}）が行を使っています。終わるのを待ってやり直してください"),
            DbError::Deadlock => write!(f, "デッドロックになったので、このトランザクションを取り消しました（やり直してください）"),
            DbError::Interrupted { timeout: false } => write!(f, "Query execution was interrupted（KILL で止められました）"),
            DbError::Signal { msg, .. } => write!(f, "{msg}"),
            DbError::Interrupted { timeout: true } => {
                write!(f, "Query execution was interrupted, maximum statement execution time exceeded（max_execution_time を超えたので止めました）")
            }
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
