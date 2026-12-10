//! 構文木：パーサが作り、実行部が読む。
use crate::value::{DataType, TypeInfo, Value};
use std::fmt;

#[derive(Debug, Clone)]
pub enum Statement {
    CreateTable(Box<CreateTable>),
    DropTable {
        names: Vec<String>,
        if_exists: bool,
    },
    Insert(Box<Insert>),
    Select(Box<Select>),
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        where_: Option<Expr>,
        order_by: Vec<(Expr, bool)>,
        limit: Option<u64>,
        /// UPDATE IGNORE：失敗した行は飛ばす
        ignore: bool,
    },
    Delete {
        table: String,
        where_: Option<Expr>,
        order_by: Vec<(Expr, bool)>,
        limit: Option<u64>,
        ignore: bool,
    },
    /// SET @x = 1, autocommit = 0, NAMES utf8mb4 ...
    Set(Vec<(SetTarget, Expr)>),
    Savepoint(String),
    RollbackTo(String),
    ReleaseSavepoint(String),
    Use(String),
    ShowDatabases,
    /// LOAD DATA [LOCAL] INFILE
    LoadData(Box<LoadData>),
    /// 直前の文の警告
    ShowWarnings,
    /// LISTEN 表, ...（"*" は全部）
    Listen(Vec<String>),
    /// UNLISTEN 表, ... ／ UNLISTEN *（None は全部）
    Unlisten(Option<Vec<String>>),
    /// SHOW CHANGES [SINCE 番号]
    ShowChanges(Option<u64>),
    /// WAIT FOR CHANGES [SINCE 番号] [TIMEOUT 秒]
    WaitChanges { since: Option<u64>, timeout: Option<f64> },
    /// BACKUP TO 'ファイル'（動かしたまま、確定済みの内容を写す）
    Backup(String),
    /// SHOW [FULL] PROCESSLIST
    ShowProcesslist(bool),
    /// SHOW [GLOBAL | SESSION] STATUS
    ShowStatus,
    /// KILL [CONNECTION | QUERY] 番号（connection = false なら実行中の文だけ止める）
    Kill { connection: bool, id: u64 },
    /// CREATE [OR REPLACE] SEQUENCE [IF NOT EXISTS] 名前 ...
    CreateSequence { name: String, opts: crate::sequence::SeqOptions, or_replace: bool, if_not_exists: bool },
    /// ALTER SEQUENCE [IF EXISTS] 名前 ...
    AlterSequence { name: String, opts: crate::sequence::SeqOptions, if_exists: bool },
    DropSequence { names: Vec<String>, if_exists: bool },
    /// WITH ... UPDATE / DELETE（stmt は UPDATE・DELETE。WITH の表は文の間だけある）
    WithDml { with: Vec<Cte>, recursive: bool, stmt: Box<Statement> },
    ShowCreateSequence(String),
    /// OPTIMIZE・ANALYZE・CHECK TABLE、VACUUM（表が空なら全部の表）
    Maintain { op: String, tables: Vec<String> },
    ShowVariables,
    /// SHOW ... LIKE 'x' / WHERE 式
    ShowFiltered(Box<Statement>, ShowFilter),
    /// SHOW [FULL] TABLES
    ShowTables(bool),
    Describe(String),
    ShowCreateTable(String),
    /// SHOW [FULL] COLUMNS（FULL なら照合順序・権限・コメントも）
    ShowColumns(String, bool),
    /// PREPARE 名前 FROM '文' | @変数
    Prepare { name: String, source: Expr },
    /// EXECUTE 名前 [USING @a, @b]
    ExecutePrepared { name: String, using: Vec<String> },
    /// DEALLOCATE PREPARE 名前・DROP PREPARE 名前
    Deallocate(String),
    ShowIndex(String),
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
    },
    DropIndex {
        name: String,
        table: Option<String>,
    },
    AlterTable {
        table: String,
        actions: Vec<AlterAction>,
    },
    RenameTable(Vec<(String, String)>),
    CreateView {
        name: String,
        columns: Option<Vec<String>>,
        query: Box<Select>,
        /// CREATE VIEW の後ろの SELECT の文字列（SHOW CREATE VIEW 用）
        sql: String,
        or_replace: bool,
        check_option: bool,
    },
    DropView {
        names: Vec<String>,
        if_exists: bool,
    },
    ShowCreateView(String),
    /// UPDATE a JOIN b ... SET a.x = ...
    UpdateMulti {
        from: Vec<FromItem>,
        assignments: Vec<(Option<String>, String, Expr)>,
        where_: Option<Expr>,
    },
    /// DELETE a, b FROM a JOIN b ...
    DeleteMulti {
        targets: Vec<String>,
        from: Vec<FromItem>,
        where_: Option<Expr>,
    },
    Truncate(String),
    /// CREATE TRIGGER
    CreateTrigger(Box<CreateTrigger>),
    DropTrigger {
        name: String,
        if_exists: bool,
    },
    /// SHOW TRIGGERS [LIKE '表名']
    ShowTriggers(Option<String>),
    /// CREATE PROCEDURE・CREATE FUNCTION
    CreateRoutine(Box<CreateRoutine>),
    DropRoutine {
        function: bool,
        name: String,
        if_exists: bool,
    },
    /// CALL 名前(引数, ...)
    Call {
        name: String,
        args: Vec<Expr>,
    },
    ShowCreateRoutine {
        function: bool,
        name: String,
    },
    /// SHOW PROCEDURE STATUS・SHOW FUNCTION STATUS
    ShowRoutineStatus {
        function: bool,
        like: Option<String>,
    },
    ShowCreateTrigger(String),
    CreateUser {
        users: Vec<(UserSpec, Option<String>)>,
        if_not_exists: bool,
    },
    DropUser {
        users: Vec<UserSpec>,
        if_exists: bool,
    },
    /// ALTER USER ... IDENTIFIED BY・SET PASSWORD（None は今の接続のユーザー）
    SetPassword {
        user: Option<UserSpec>,
        password: String,
    },
    Grant {
        privs: Vec<String>,
        /// （データベース, 表）。* はすべて
        level: (String, String),
        users: Vec<UserSpec>,
        grant_option: bool,
    },
    Revoke {
        privs: Vec<String>,
        level: (String, String),
        users: Vec<UserSpec>,
    },
    ShowGrants(Option<UserSpec>),
    /// CREATE ROLE [IF NOT EXISTS] r, ...
    CreateRole { roles: Vec<UserSpec>, if_not_exists: bool },
    DropRole { roles: Vec<UserSpec>, if_exists: bool },
    /// GRANT r, ... TO u, ... [WITH ADMIN OPTION]
    GrantRole { roles: Vec<UserSpec>, users: Vec<UserSpec>, admin: bool },
    RevokeRole { roles: Vec<UserSpec>, users: Vec<UserSpec> },
    /// SET DEFAULT ROLE ... TO u, ...
    SetDefaultRole { roles: RoleSel, users: Vec<UserSpec> },
    /// SET ROLE ...
    SetRole(RoleSel),
    /// 検索の計画を見る
    Explain(Box<Statement>),
    /// BEGIN・START TRANSACTION（snapshot：WITH CONSISTENT SNAPSHOT）
    Begin { snapshot: bool },
    Commit,
    Rollback,
    /// 古い履歴を消す
    PurgeHistory {
        table: String,
        before: Option<Expr>,
    },
}

#[derive(Debug, Clone)]
pub struct CreateTable {
    pub name: String,
    pub columns: Vec<ColumnDef>,
    pub constraints: Vec<TableConstraint>,
    pub if_not_exists: bool,
    pub auto_increment: Option<i64>,
    pub comment: Option<String>,
    /// CREATE TABLE t LIKE 元
    pub like: Option<String>,
    /// CREATE TABLE t AS SELECT ...
    pub as_select: Option<Box<Select>>,
    /// HISTORY = OFF（KuraSQL 独自：終わった版を残さない）
    pub no_history: bool,
    /// HISTORY_RETENTION = 秒（KuraSQL 独自：終わった版を残す期間。0 は無期限）
    pub history_retention: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefAction {
    Restrict,
    NoAction,
    Cascade,
    SetNull,
}

#[derive(Debug, Clone)]
pub struct FkRef {
    pub table: String,
    pub columns: Vec<String>,
    pub on_delete: RefAction,
    pub on_update: RefAction,
}

#[derive(Debug, Clone)]
pub enum ConstraintKind {
    PrimaryKey(Vec<String>),
    Unique { index: Option<String>, columns: Vec<String> },
    Index { index: Option<String>, columns: Vec<String> },
    Fulltext { index: Option<String>, columns: Vec<String> },
    ForeignKey { columns: Vec<String>, refs: FkRef },
    Check(Expr),
}

#[derive(Debug, Clone)]
pub struct TableConstraint {
    pub name: Option<String>,
    pub kind: ConstraintKind,
}

#[derive(Debug, Clone)]
pub enum ColumnPos {
    End,
    First,
    After(String),
}

#[derive(Debug, Clone)]
pub enum AlterAction {
    AddColumn(ColumnDef, ColumnPos),
    DropColumn(String),
    /// MODIFY（名前はそのまま）・CHANGE（古い名前, 新しい定義）
    ChangeColumn(String, ColumnDef, ColumnPos),
    RenameColumn(String, String),
    SetDefault(String, Option<Expr>),
    RenameTable(String),
    AddConstraint(TableConstraint),
    DropIndex(String),
    /// RENAME INDEX 古い TO 新しい
    RenameIndex(String, String),
    DropPrimaryKey,
    DropForeignKey(String),
    DropCheck(String),
    /// DROP CONSTRAINT 名前（種類を問わない）
    DropConstraint(String),
    AutoIncrement(i64),
    Comment(String),
    /// HISTORY = ON / OFF（KuraSQL 独自。true = 残す）
    History(bool),
    /// HISTORY_RETENTION = 秒 | DEFAULT（None は既定の期間に従う）
    HistoryRetention(Option<i64>),
}

#[derive(Debug, Clone)]
pub struct Insert {
    pub table: String,
    pub columns: Option<Vec<String>>,
    pub source: InsertSource,
    /// REPLACE INTO
    pub replace: bool,
    /// INSERT IGNORE
    pub ignore: bool,
    /// ON DUPLICATE KEY UPDATE（VALUES (...) AS 別名 の別名, 代入）
    pub on_dup: Option<OnDuplicate>,
}

/// LOAD DATA の欄の行き先
#[derive(Debug, Clone)]
pub enum LoadTarget {
    Column(String),
    Var(String),
}

#[derive(Debug, Clone)]
pub struct LoadData {
    pub file: String,
    /// LOCAL：クライアントの手元のファイル
    pub local: bool,
    pub table: String,
    pub replace: bool,
    pub ignore: bool,
    pub fields_term: String,
    pub enclosed: Option<char>,
    pub escaped: Option<char>,
    pub lines_start: String,
    pub lines_term: String,
    /// IGNORE n LINES
    pub skip: u64,
    pub targets: Option<Vec<LoadTarget>>,
    pub set: Vec<(String, Expr)>,
    /// サーバーがクライアントから受け取ったファイルの中身
    pub data: Option<Vec<u8>>,
}

/// ON DUPLICATE KEY UPDATE の（別名, 代入）
pub type OnDuplicate = (Option<String>, Vec<(String, Expr)>);
/// ORDER BY の（式, 降順か）の並びと LIMIT
pub type OrderLimit = (Vec<(Expr, bool)>, Option<u64>);

/// SET ROLE・SET DEFAULT ROLE の指定
#[derive(Debug, Clone, PartialEq)]
pub enum RoleSel {
    None,
    All,
    /// SET ROLE DEFAULT（既定のロールに戻す）
    Default,
    /// ALL EXCEPT r, ...
    AllExcept(Vec<UserSpec>),
    List(Vec<UserSpec>),
}

/// 'name'@'host'
#[derive(Debug, Clone, PartialEq)]
pub struct UserSpec {
    pub name: String,
    pub host: String,
}

impl std::fmt::Display for UserSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "'{}'@'{}'", self.name, self.host)
    }
}

#[derive(Debug, Clone)]
pub enum SetTarget {
    User(String),
    System(String),
}

#[derive(Debug, Clone)]
pub enum ShowFilter {
    Like(String),
    Where(Expr),
}

#[derive(Debug, Clone)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Select(Box<Select>),
}

/// どの時点の行を見るか
#[derive(Debug, Clone)]
pub enum VersionSpec {
    /// 今の行
    Current,
    /// ある時点の行（AS OF '2026-12-01 10:00'）
    AsOf(Expr),
    /// すべての版（ALL VERSIONS）
    All,
}

#[derive(Debug, Clone)]
pub struct ColumnDef {
    pub name: String,
    pub ty: DataType,
    pub primary_key: bool,
    pub not_null: bool,
    pub info: TypeInfo,
    pub unique: bool,
    pub default: Option<Expr>,
    pub auto_increment: bool,
    pub on_update: Option<Expr>,
    pub comment: Option<String>,
    pub check: Option<Expr>,
    pub references: Option<FkRef>,
    /// 生成列：(式, STORED か)
    pub generated: Option<(Expr, bool)>,
}

impl ColumnDef {
    pub fn new(name: String, ty: DataType, info: TypeInfo) -> ColumnDef {
        ColumnDef {
            name,
            ty,
            primary_key: false,
            not_null: false,
            info,
            unique: false,
            default: None,
            auto_increment: false,
            on_update: None,
            comment: None,
            check: None,
            references: None,
            generated: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    /// FROM a, b / CROSS JOIN（最初の表もこれ）
    Cross,
    Inner,
    Left,
    Right,
    Full,
}

#[derive(Debug, Clone)]
pub enum Source {
    Table { name: String, version: VersionSpec },
    Subquery(Box<Select>),
    /// LATERAL (SELECT ...)：左の表の列を使える
    Lateral(Box<Select>),
    /// JSON_TABLE(...)（左の表の列を使える）
    JsonTable(Box<JsonTable>),
}

#[derive(Debug, Clone)]
pub struct JsonTable {
    pub expr: Expr,
    pub path: String,
    pub columns: Vec<JtColumn>,
}

#[derive(Debug, Clone)]
pub enum JtColumn {
    /// 名前 FOR ORDINALITY
    Ordinality(String),
    /// 名前 型 [EXISTS] PATH 'パス' [... ON EMPTY] [... ON ERROR]
    Path { name: String, ty: DataType, info: TypeInfo, path: String, exists: bool, on_empty: JtOn, on_error: JtOn },
    /// NESTED [PATH] 'パス' COLUMNS (...)
    Nested { path: String, columns: Vec<JtColumn> },
}

#[derive(Debug, Clone)]
pub enum JtOn {
    Null,
    Error,
    Default(Value),
}

/// CREATE TRIGGER 名前 {BEFORE|AFTER} {INSERT|UPDATE|DELETE} ON 表 FOR EACH ROW 本文
#[derive(Debug, Clone)]
pub struct CreateTrigger {
    pub name: String,
    pub if_not_exists: bool,
    /// BEFORE・AFTER
    pub timing: String,
    /// INSERT・UPDATE・DELETE
    pub event: String,
    pub table: String,
    /// FOLLOWS・PRECEDES ほかのトリガー（true = FOLLOWS）
    pub order: Option<(bool, String)>,
    pub body: Vec<PStmt>,
    /// 本文の書いたままの文字（SHOW TRIGGERS・SHOW CREATE TRIGGER に出す。保存もこれ）
    pub body_text: String,
}

/// CREATE PROCEDURE・CREATE FUNCTION
#[derive(Debug, Clone)]
pub struct CreateRoutine {
    pub name: String,
    pub function: bool,
    pub if_not_exists: bool,
    pub params: Vec<RoutineParam>,
    /// 関数の戻り値の型
    pub returns: Option<(crate::value::DataType, crate::value::TypeInfo)>,
    /// 特性（DETERMINISTIC・COMMENT 'x' など。書いたまま 1 つずつ）
    pub characteristics: Vec<String>,
    pub comment: String,
    pub body: Vec<PStmt>,
    /// かっこの中の引数（書いたまま）
    pub params_text: String,
    /// 本文（書いたまま）
    pub body_text: String,
}

/// ストアドプロシージャ・関数の引数
#[derive(Debug, Clone)]
pub struct RoutineParam {
    pub name: String,
    /// IN・OUT・INOUT（関数はいつも IN）
    pub mode: String,
    pub ty: crate::value::DataType,
    pub info: crate::value::TypeInfo,
}

/// ハンドラーが受け持つ状態
#[derive(Debug, Clone, PartialEq)]
pub enum HandlerCond {
    SqlException,
    SqlWarning,
    NotFound,
    SqlState(String),
    Errno(u16),
    /// DECLARE 名前 CONDITION で付けた名前
    Named(String),
}

/// 複合文（BEGIN ... END）の中の文。トリガー・ストアドプロシージャ・関数の本文
#[derive(Debug, Clone)]
pub enum PStmt {
    /// ふつうの SQL 文
    Sql(Box<Statement>),
    /// [ラベル:] BEGIN ... END
    Block { label: Option<String>, body: Vec<PStmt> },
    /// DECLARE 名前, ... 型 [DEFAULT 式]
    Declare { names: Vec<String>, ty: Option<crate::value::DataType>, default: Option<Expr> },
    /// SET 代入先 = 式, ...
    Set(Vec<(RTarget, Expr)>),
    /// IF 条件 THEN ... [ELSEIF ...] [ELSE ...] END IF
    If { branches: Vec<(Expr, Vec<PStmt>)>, else_: Option<Vec<PStmt>> },
    /// CASE [式] WHEN ... THEN ... [ELSE ...] END CASE
    Case { operand: Option<Expr>, whens: Vec<(Expr, Vec<PStmt>)>, else_: Option<Vec<PStmt>> },
    While { label: Option<String>, cond: Expr, body: Vec<PStmt> },
    Repeat { label: Option<String>, body: Vec<PStmt>, until: Expr },
    Loop { label: Option<String>, body: Vec<PStmt> },
    Leave(String),
    Iterate(String),
    /// SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = ..., MYSQL_ERRNO = ...
    Signal { state: String, message: Option<Expr>, errno: Option<Expr> },
    /// RETURN 式（関数だけ）
    Return(Expr),
    /// DECLARE {CONTINUE|EXIT} HANDLER FOR 状態, ... 文
    Handler { exit: bool, conds: Vec<HandlerCond>, body: Box<PStmt> },
    /// DECLARE 名前 CONDITION FOR {SQLSTATE '...'|番号}
    Condition { name: String, cond: HandlerCond },
    /// DECLARE 名前 CURSOR FOR SELECT ...
    Cursor { name: String, query: Box<Select> },
    Open(String),
    /// FETCH [NEXT FROM] 名前 INTO 変数, ...
    Fetch { name: String, into: Vec<String> },
    Close(String),
}

/// 複合文の SET の代入先
#[derive(Debug, Clone)]
pub enum RTarget {
    /// DECLARE した変数（無ければシステム変数）
    Name(String),
    /// NEW.列（BEFORE のトリガーだけ）
    New(String),
    Old(String),
    User(String),
    System(String),
}

/// 索引の指定（USE INDEX・IGNORE INDEX・FORCE INDEX）
#[derive(Debug, Clone, Default)]
pub struct IndexHint {
    /// USE・FORCE：この索引だけを使う（空なら索引を使わない）
    pub only: Option<Vec<String>>,
    /// IGNORE：この索引を使わない
    pub ignore: Vec<String>,
    /// FORCE：索引を使えるなら、全件読みより索引を選ぶ
    pub force: bool,
}

impl IndexHint {
    /// この名前の索引を使ってよいか
    pub fn allows(&self, name: &str) -> bool {
        !self.ignore.iter().any(|n| n.eq_ignore_ascii_case(name)) && self.only.as_ref().is_none_or(|o| o.iter().any(|n| n.eq_ignore_ascii_case(name)))
    }

    /// 指定に書いた索引の名前
    pub fn names(&self) -> impl Iterator<Item = &String> {
        self.only.iter().flatten().chain(&self.ignore)
    }
}

#[derive(Debug, Clone)]
pub struct FromItem {
    pub source: Source,
    pub alias: Option<String>,
    /// 索引の指定
    pub hint: IndexHint,
    pub join: JoinKind,
    pub on: Option<Expr>,
    /// JOIN ... USING (列, ...)
    pub using: Vec<String>,
    /// NATURAL JOIN
    pub natural: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOp {
    Union,
    Intersect,
    Except,
}

/// WITH 名前 (列, ...) AS (SELECT ...)
#[derive(Debug, Clone)]
pub struct Cte {
    pub name: String,
    pub columns: Option<Vec<String>>,
    pub query: Box<Select>,
}

/// 式の中のサブクエリ（写しで共有する）
pub type SubSel = std::sync::Arc<Select>;

#[derive(Debug, Clone)]
pub struct Select {
    pub with: Vec<Cte>,
    pub recursive: bool,
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    /// 空なら FROM なし
    pub from: Vec<FromItem>,
    pub where_: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    /// WINDOW 名前 AS (...)
    pub windows: Vec<(String, WindowSpec)>,
    /// UNION などで続く SELECT（ORDER BY・LIMIT は全体にかかる）
    pub compound: Vec<(SetOp, bool, Box<Select>)>,
    /// (式, 降順か)
    pub order_by: Vec<(Expr, bool)>,
    /// GROUP BY ... WITH ROLLUP（小計・総計の行を足す）
    pub rollup: bool,
    /// SELECT SQL_CALC_FOUND_ROWS（LIMIT を外した件数を FOUND_ROWS() で返す）
    pub calc_found_rows: bool,
    pub limit: Option<u64>,
    pub offset: u64,
    /// FOR UPDATE・FOR SHARE・LOCK IN SHARE MODE（書き込みと同じ順番待ちで実行する）
    pub locking: bool,
    /// FOR SHARE・LOCK IN SHARE MODE（ほかの共有ロックとは並べる）
    pub share: bool,
    /// /*+ MAX_EXECUTION_TIME(ミリ秒) */
    pub max_time: Option<u64>,
    /// SELECT ... INTO @変数, ...（空なら無し。いちばん外側の SELECT だけ）
    pub into: Vec<String>,
}

impl Statement {
    /// 書き込みをしない文か（ほかの接続と同時に、確定済みの内容を読める）
    pub fn is_read_only(&self) -> bool {
        match self {
            Statement::Select(s) => !s.locking,
            Statement::ShowTables(_)
            | Statement::ShowDatabases
            | Statement::ShowWarnings
            | Statement::ShowVariables
            | Statement::ShowCreateTable(_)
            | Statement::ShowCreateView(_)
            | Statement::ShowCreateSequence(_)
            | Statement::ShowTriggers(_)
            | Statement::ShowCreateTrigger(_)
            | Statement::ShowCreateRoutine { .. }
            | Statement::ShowRoutineStatus { .. }
            | Statement::ShowColumns(..)
            | Statement::ShowIndex(_)
            | Statement::Describe(_)
            | Statement::Backup(_)
            | Statement::ShowProcesslist(_)
            | Statement::ShowStatus
            | Statement::Kill { .. } => true,
            Statement::ShowFiltered(inner, _) | Statement::Explain(inner) => inner.is_read_only(),
            Statement::Maintain { op, .. } => op != "OPTIMIZE",
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum SelectItem {
    Wildcard,
    /// t.*
    TableWildcard(String),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Xor,
    Concat,
    /// 整数の割り算（DIV）
    IntDiv,
    /// NULL どうしも等しいとみなす =（<=>）
    NullSafeEq,
    /// == ・ !==：文字は完全に一致で比べる（かな・大文字小文字・全角半角も区別）。ほかの型は = と同じ
    ExactEq,
    ExactNe,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
}

impl fmt::Display for BinaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            BinaryOp::Add => "+",
            BinaryOp::Sub => "-",
            BinaryOp::Mul => "*",
            BinaryOp::Div => "/",
            BinaryOp::Mod => "%",
            BinaryOp::Eq => "=",
            BinaryOp::Ne => "<>",
            BinaryOp::Lt => "<",
            BinaryOp::Le => "<=",
            BinaryOp::Gt => ">",
            BinaryOp::Ge => ">=",
            BinaryOp::And => "AND",
            BinaryOp::Or => "OR",
            BinaryOp::Concat => "||",
            BinaryOp::Xor => "XOR",
            BinaryOp::IntDiv => "DIV",
            BinaryOp::NullSafeEq => "<=>",
            BinaryOp::ExactEq => "==",
            BinaryOp::ExactNe => "!==",
            BinaryOp::BitAnd => "&",
            BinaryOp::BitOr => "|",
            BinaryOp::BitXor => "^",
            BinaryOp::Shl => "<<",
            BinaryOp::Shr => ">>",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone)]
pub enum Expr {
    Literal(Value),
    Column {
        table: Option<String>,
        name: String,
    },
    /// 行の中の位置が決まった列（行の繰り返しの直前に Column から作る。表示は Column と同じ）
    ColumnAt {
        idx: usize,
        table: Option<String>,
        name: String,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_: Option<Box<Expr>>,
    },
    Function {
        name: String,
        args: Vec<Expr>,
        star: bool,
        distinct: bool,
    },
    /// (SELECT ...) … 値 1 つ。
    /// 式の写しでサブクエリを共有する（Arc）。サブクエリの結果の使い回しはアドレスで見分けるので、
    /// 写しごとに別の場所に作ると、捨てた写しの跡に別のサブクエリが入って取り違える
    Subquery(SubSel),
    /// x IN (SELECT ...)、quant があれば x 比較 ANY/ALL (SELECT ...)（true なら ALL）
    InSubquery {
        expr: Box<Expr>,
        query: SubSel,
        negated: bool,
        quant: Option<(BinaryOp, bool)>,
    },
    Exists(SubSel),
    /// @変数
    UserVar(String),
    /// @@変数
    SysVar(String),
    /// @変数 := 式
    AssignVar(String, Box<Expr>),
    /// ?（n 番目、0 から）
    Param(usize),
    /// ウィンドウ関数：関数 OVER (...)
    Window {
        func: Box<Expr>,
        spec: WindowSpec,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameUnits {
    Rows,
    Range,
}

/// 枠の端。n PRECEDING の n は、ROWS なら行数、RANGE なら値の差（数か INTERVAL）
#[derive(Debug, Clone)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(Box<Expr>),
    CurrentRow,
    Following(Box<Expr>),
    UnboundedFollowing,
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub units: FrameUnits,
    pub start: FrameBound,
    pub end: FrameBound,
}

/// OVER (...) の中身
#[derive(Debug, Clone, Default)]
pub struct WindowSpec {
    /// WINDOW 句で付けた名前を使うとき
    pub base: Option<String>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<(Expr, bool)>,
    pub frame: Option<Frame>,
}

/// 窓関数として使える関数（集計関数のほか）
pub const WINDOW_ONLY: &[&str] = &[
    "ROW_NUMBER", "RANK", "DENSE_RANK", "PERCENT_RANK", "CUME_DIST", "NTILE", "LAG", "LEAD", "FIRST_VALUE",
    "LAST_VALUE", "NTH_VALUE",
];

pub const AGGREGATES: &[&str] = &[
    "COUNT", "SUM", "AVG", "MIN", "MAX", "GROUP_CONCAT", "JSON_ARRAYAGG", "JSON_OBJECTAGG", "BIT_AND",
    "BIT_OR", "BIT_XOR", "STD", "STDDEV", "STDDEV_POP", "STDDEV_SAMP", "VARIANCE", "VAR_POP", "VAR_SAMP",
];

impl Expr {
    pub fn col(name: &str) -> Expr {
        Expr::Column {
            table: None,
            name: name.into(),
        }
    }

    pub fn binary(op: BinaryOp, left: Expr, right: Expr) -> Expr {
        Expr::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
        }
    }

    pub fn negate(e: Expr) -> Expr {
        Expr::Unary {
            op: UnaryOp::Not,
            expr: Box::new(e),
        }
    }

    /// 直接の子の式（サブクエリの中には入らない）
    pub fn children(&self) -> Vec<&Expr> {
        match self {
            Expr::Literal(_)
            | Expr::Column { .. }
            | Expr::ColumnAt { .. }
            | Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::UserVar(_)
            | Expr::SysVar(_)
            | Expr::Param(_) => vec![],
            Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::InSubquery { expr, .. } | Expr::AssignVar(_, expr) => {
                vec![expr]
            }
            Expr::Binary { left, right, .. } => vec![left, right],
            Expr::Like { expr, pattern, .. } => vec![expr, pattern],
            Expr::InList { expr, list, .. } => {
                let mut v: Vec<&Expr> = vec![expr];
                v.extend(list.iter());
                v
            }
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                let mut v: Vec<&Expr> = Vec::new();
                if let Some(o) = operand {
                    v.push(o);
                }
                for (a, b) in whens {
                    v.push(a);
                    v.push(b);
                }
                if let Some(e) = else_ {
                    v.push(e);
                }
                v
            }
            Expr::Function { args, .. } => args.iter().collect(),
            // 窓関数：関数の引数と PARTITION BY・ORDER BY の式（関数そのものは集計に数えない）
            Expr::Window { func, spec } => {
                let mut v: Vec<&Expr> = func.children();
                v.extend(spec.partition_by.iter());
                v.extend(spec.order_by.iter().map(|(e, _)| e));
                v
            }
        }
    }

    /// 直接の子の式（書き換え用）
    pub fn children_mut(&mut self) -> Vec<&mut Expr> {
        match self {
            Expr::Literal(_)
            | Expr::Column { .. }
            | Expr::ColumnAt { .. }
            | Expr::Subquery(_)
            | Expr::Exists(_)
            | Expr::UserVar(_)
            | Expr::SysVar(_)
            | Expr::Param(_) => vec![],
            Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::InSubquery { expr, .. } | Expr::AssignVar(_, expr) => {
                vec![expr]
            }
            Expr::Binary { left, right, .. } => vec![left, right],
            Expr::Like { expr, pattern, .. } => vec![expr, pattern],
            Expr::InList { expr, list, .. } => {
                let mut v: Vec<&mut Expr> = vec![expr];
                v.extend(list.iter_mut());
                v
            }
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                let mut v: Vec<&mut Expr> = Vec::new();
                if let Some(o) = operand {
                    v.push(o);
                }
                for (a, b) in whens {
                    v.push(a);
                    v.push(b);
                }
                if let Some(e) = else_ {
                    v.push(e);
                }
                v
            }
            Expr::Function { args, .. } => args.iter_mut().collect(),
            Expr::Window { func, spec } => {
                let mut v: Vec<&mut Expr> = func.children_mut();
                v.extend(spec.partition_by.iter_mut());
                v.extend(spec.order_by.iter_mut().map(|(e, _)| e));
                v
            }
        }
    }

    /// 窓関数を含むか
    pub fn has_window(&self) -> bool {
        matches!(self, Expr::Window { .. }) || self.children().into_iter().any(|e| e.has_window())
    }

    /// 列を参照しているか（name が None なら、どれか 1 つでも）
    pub fn refers(&self, name: Option<&str>) -> bool {
        if let Expr::Column { name: c, .. } = self {
            return name.is_none_or(|n| c.eq_ignore_ascii_case(n));
        }
        self.children().into_iter().any(|e| e.refers(name))
    }

    /// サブクエリを含むか
    pub fn has_subquery(&self) -> bool {
        matches!(
            self,
            Expr::Subquery(_) | Expr::Exists(_) | Expr::InSubquery { .. }
        ) || self.children().into_iter().any(|e| e.has_subquery())
    }

    /// 集計関数（COUNT など）を含むか
    pub fn has_aggregate(&self) -> bool {
        if let Expr::Function { name, .. } = self
            && AGGREGATES.contains(&name.as_str())
        {
            return true;
        }
        self.children().into_iter().any(|e| e.has_aggregate())
    }
}

impl Select {
    /// この SELECT の中の式（FROM の副問い合わせや UNION の先は含まない）
    pub fn exprs_mut(&mut self) -> Vec<&mut Expr> {
        let mut v: Vec<&mut Expr> = Vec::new();
        for it in &mut self.items {
            if let SelectItem::Expr { expr, .. } = it {
                v.push(expr);
            }
        }
        for f in &mut self.from {
            if let Some(on) = &mut f.on {
                v.push(on);
            }
        }
        if let Some(w) = &mut self.where_ {
            v.push(w);
        }
        v.extend(self.group_by.iter_mut());
        if let Some(h) = &mut self.having {
            v.push(h);
        }
        v.extend(self.order_by.iter_mut().map(|(e, _)| e));
        v
    }

    pub fn exprs(&self) -> Vec<&Expr> {
        let mut v: Vec<&Expr> = Vec::new();
        for it in &self.items {
            if let SelectItem::Expr { expr, .. } = it {
                v.push(expr);
            }
        }
        for f in &self.from {
            if let Some(on) = &f.on {
                v.push(on);
            }
        }
        if let Some(w) = &self.where_ {
            v.push(w);
        }
        v.extend(self.group_by.iter());
        if let Some(h) = &self.having {
            v.push(h);
        }
        v.extend(self.order_by.iter().map(|(e, _)| e));
        v
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 入れ子の二項演算はかっこで囲む
        fn sub(e: &Expr) -> String {
            match e {
                Expr::Binary { .. } => format!("({e})"),
                _ => e.to_string(),
            }
        }
        let not = |n: &bool| if *n { "NOT " } else { "" };
        match self {
            Expr::Literal(v) => f.write_str(&v.to_sql()),
            Expr::Column { table: Some(t), name } | Expr::ColumnAt { table: Some(t), name, .. } => write!(f, "{t}.{name}"),
            Expr::Column { table: None, name } | Expr::ColumnAt { table: None, name, .. } => f.write_str(name),
            Expr::Unary { op: UnaryOp::Neg, expr } => write!(f, "-{}", sub(expr)),
            Expr::Unary { op: UnaryOp::Not, expr } => write!(f, "NOT {}", sub(expr)),
            Expr::Unary { op: UnaryOp::BitNot, expr } => write!(f, "~{}", sub(expr)),
            Expr::Binary { op, left, right } => write!(f, "{} {op} {}", sub(left), sub(right)),
            Expr::IsNull { expr, negated } => write!(f, "{} IS {}NULL", sub(expr), not(negated)),
            Expr::Like {
                expr,
                pattern,
                negated,
            } => write!(f, "{} {}LIKE {}", sub(expr), not(negated), sub(pattern)),
            Expr::InList {
                expr,
                list,
                negated,
            } => {
                let l: Vec<String> = list.iter().map(|e| e.to_string()).collect();
                write!(f, "{} {}IN ({})", sub(expr), not(negated), l.join(", "))
            }
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                f.write_str("CASE")?;
                if let Some(o) = operand {
                    write!(f, " {o}")?;
                }
                for (a, b) in whens {
                    write!(f, " WHEN {a} THEN {b}")?;
                }
                if let Some(e) = else_ {
                    write!(f, " ELSE {e}")?;
                }
                f.write_str(" END")
            }
            Expr::Function {
                name,
                args,
                star,
                distinct,
            } => {
                if *star {
                    write!(f, "{name}(*)")
                } else if name == "__QUANT" && args.len() >= 3 {
                    // 先に実行した x 比較 ANY/ALL (SELECT ...) は、元の書き方で見せる
                    let all = matches!(args[2], Expr::Literal(Value::Bool(true)));
                    write!(f, "{} {} {} (SELECT ...)", sub(&args[0]), args[1].to_string().trim_matches('\''), if all { "ALL" } else { "ANY" })
                } else if name == "__MATCH" && args.len() >= 5 {
                    let cols: Vec<String> = args[5..].iter().map(|a| a.to_string()).collect();
                    let mode = if args[0].to_string().contains("BOOLEAN") { " IN BOOLEAN MODE" } else { "" };
                    write!(f, "MATCH ({}) AGAINST ({}{mode})", cols.join(", "), args[4])
                } else if name == "MATCH" && args.len() >= 2 {
                    let cols: Vec<String> = args[2..].iter().map(|a| a.to_string()).collect();
                    let mode = if args[0].to_string().contains("BOOLEAN") { " IN BOOLEAN MODE" } else { "" };
                    write!(f, "MATCH ({}) AGAINST ({}{mode})", cols.join(", "), args[1])
                } else if name == "INTERVAL" && args.len() == 2 {
                    write!(f, "INTERVAL {} {}", args[0], args[1].to_string().trim_matches('\''))
                } else if name == "CAST" && args.len() == 2 {
                    write!(f, "CAST({} AS {})", args[0], args[1].to_string().trim_matches('\''))
                } else {
                    let a: Vec<String> = args.iter().map(|a| a.to_string()).collect();
                    let d = if *distinct { "DISTINCT " } else { "" };
                    write!(f, "{name}({d}{})", a.join(", "))
                }
            }
            Expr::Subquery(_) => f.write_str("(SELECT ...)"),
            Expr::InSubquery { expr, negated, quant: None, .. } => {
                write!(f, "{} {}IN (SELECT ...)", sub(expr), not(negated))
            }
            Expr::InSubquery { expr, quant: Some((op, all)), .. } => {
                write!(f, "{} {op} {} (SELECT ...)", sub(expr), if *all { "ALL" } else { "ANY" })
            }
            Expr::Exists(_) => f.write_str("EXISTS (SELECT ...)"),
            Expr::UserVar(v) => write!(f, "@{v}"),
            Expr::SysVar(v) => write!(f, "@@{v}"),
            Expr::AssignVar(v, e) => write!(f, "@{v} := {}", sub(e)),
            Expr::Param(_) => f.write_str("?"),
            Expr::Window { func, spec } => {
                write!(f, "{func} OVER (")?;
                let mut parts = Vec::new();
                if let Some(b) = &spec.base {
                    parts.push(b.clone());
                }
                if !spec.partition_by.is_empty() {
                    parts.push(format!("PARTITION BY {}", spec.partition_by.iter().map(|e| e.to_string()).collect::<Vec<_>>().join(", ")));
                }
                if !spec.order_by.is_empty() {
                    parts.push(format!(
                        "ORDER BY {}",
                        spec.order_by.iter().map(|(e, d)| format!("{e}{}", if *d { " DESC" } else { "" })).collect::<Vec<_>>().join(", ")
                    ));
                }
                write!(f, "{})", parts.join(" "))
            }
        }
    }
}
