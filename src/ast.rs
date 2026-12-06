//! 構文木：パーサが作り、実行部が読む。
use crate::value::{DataType, Value};
use std::fmt;

#[derive(Debug, Clone)]
pub enum Statement {
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
        if_not_exists: bool,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    Insert {
        table: String,
        columns: Option<Vec<String>>,
        source: InsertSource,
    },
    Select(Select),
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        where_: Option<Expr>,
    },
    Delete {
        table: String,
        where_: Option<Expr>,
    },
    ShowTables,
    Describe(String),
    CreateIndex {
        name: String,
        table: String,
        column: String,
        unique: bool,
    },
    DropIndex {
        name: String,
        table: Option<String>,
    },
    /// 検索の計画を見る
    Explain(Box<Statement>),
    Begin,
    Commit,
    Rollback,
    /// 古い履歴を消す
    PurgeHistory {
        table: String,
        before: Option<Expr>,
    },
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
}

#[derive(Debug, Clone)]
pub struct Select {
    pub items: Vec<SelectItem>,
    pub from: Option<String>,
    pub version: VersionSpec,
    pub where_: Option<Expr>,
    /// (式, 降順か)
    pub order_by: Vec<(Expr, bool)>,
    pub limit: Option<u64>,
    pub offset: u64,
}

#[derive(Debug, Clone)]
pub enum SelectItem {
    Wildcard,
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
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
    Concat,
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
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone)]
pub enum Expr {
    Literal(Value),
    Column(String),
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
    Function {
        name: String,
        args: Vec<Expr>,
        star: bool,
    },
}

pub const AGGREGATES: &[&str] = &["COUNT", "SUM", "AVG", "MIN", "MAX"];

impl Expr {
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

    /// 列を参照しているか（name が None なら、どれか 1 つでも）
    pub fn refers(&self, name: Option<&str>) -> bool {
        match self {
            Expr::Literal(_) => false,
            Expr::Column(c) => name.is_none_or(|n| c.eq_ignore_ascii_case(n)),
            Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } => expr.refers(name),
            Expr::Binary { left, right, .. } => left.refers(name) || right.refers(name),
            Expr::Like { expr, pattern, .. } => expr.refers(name) || pattern.refers(name),
            Expr::Function { args, .. } => args.iter().any(|a| a.refers(name)),
        }
    }

    /// 集計関数（COUNT など）を含むか
    pub fn has_aggregate(&self) -> bool {
        match self {
            Expr::Literal(_) | Expr::Column(_) => false,
            Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } => expr.has_aggregate(),
            Expr::Binary { left, right, .. } => left.has_aggregate() || right.has_aggregate(),
            Expr::Like { expr, pattern, .. } => expr.has_aggregate() || pattern.has_aggregate(),
            Expr::Function { name, args, .. } => {
                AGGREGATES.contains(&name.as_str()) || args.iter().any(|a| a.has_aggregate())
            }
        }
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
        match self {
            Expr::Literal(v) => f.write_str(&v.to_sql()),
            Expr::Column(c) => f.write_str(c),
            Expr::Unary { op: UnaryOp::Neg, expr } => write!(f, "-{}", sub(expr)),
            Expr::Unary { op: UnaryOp::Not, expr } => write!(f, "NOT {}", sub(expr)),
            Expr::Binary { op, left, right } => write!(f, "{} {op} {}", sub(left), sub(right)),
            Expr::IsNull { expr, negated } => {
                write!(f, "{} IS {}NULL", sub(expr), if *negated { "NOT " } else { "" })
            }
            Expr::Like {
                expr,
                pattern,
                negated,
            } => write!(
                f,
                "{} {}LIKE {}",
                sub(expr),
                if *negated { "NOT " } else { "" },
                sub(pattern)
            ),
            Expr::Function { name, args, star } => {
                if *star {
                    write!(f, "{name}(*)")
                } else {
                    let a: Vec<String> = args.iter().map(|a| a.to_string()).collect();
                    write!(f, "{name}({})", a.join(", "))
                }
            }
        }
    }
}
