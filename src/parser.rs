//! 構文解析：トークン列から構文木を作る（再帰下降）。
use crate::ast::*;
use crate::error::{syntax_err, DbError, Result};
use crate::lexer::{tokenize, Token};
use crate::value::{DataType, Value};

/// 別名（AS 省略）として扱わない語
const RESERVED: &[&str] = &[
    "FROM", "WHERE", "ORDER", "BY", "LIMIT", "OFFSET", "AS", "AND", "OR", "NOT", "ASC", "DESC",
    "GROUP", "HAVING", "ON", "JOIN", "LIKE", "IS", "NULL", "IN", "BETWEEN", "SET", "VALUES",
    "ALL", "FOR", "BEFORE",
];

/// SQL（; 区切りで複数可）を解析する
pub fn parse(sql: &str) -> Result<Vec<Statement>> {
    let mut p = Parser {
        toks: tokenize(sql)?,
        pos: 0,
    };
    let mut out = Vec::new();
    loop {
        while p.eat(&Token::Semi) {}
        if p.peek() == &Token::Eof {
            break;
        }
        out.push(p.statement()?);
        if !p.eat(&Token::Semi) && p.peek() != &Token::Eof {
            return p.err("; か文の終わり");
        }
    }
    Ok(out)
}

struct Parser {
    toks: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.toks[self.pos]
    }

    fn peek_at(&self, n: usize) -> &Token {
        self.toks
            .get(self.pos + n)
            .unwrap_or_else(|| self.toks.last().unwrap())
    }

    fn advance(&mut self) -> Token {
        let t = self.toks[self.pos].clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, t: &Token) -> bool {
        if self.peek() == t {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, t: &Token) -> Result<()> {
        if self.eat(t) {
            Ok(())
        } else {
            self.err(&format!("'{t}'"))
        }
    }

    fn err<T>(&self, expected: &str) -> Result<T> {
        syntax_err(format!(
            "{expected} が必要ですが '{}' がありました",
            self.peek()
        ))
    }

    fn is_kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(self.peek_at(n), Token::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn is_kw(&self, kw: &str) -> bool {
        self.is_kw_at(0, kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            self.err(kw)
        }
    }

    fn ident(&mut self) -> Result<String> {
        match self.peek().clone() {
            Token::Ident(s) | Token::QIdent(s) => {
                self.advance();
                Ok(s)
            }
            _ => self.err("名前"),
        }
    }

    /// 予約語でない名前が次にあるか（AS を省いた別名用）
    fn at_plain_name(&self) -> bool {
        match self.peek() {
            Token::QIdent(_) => true,
            Token::Ident(s) => !RESERVED.iter().any(|r| r.eq_ignore_ascii_case(s)),
            _ => false,
        }
    }

    // ---------- 文 ----------

    fn statement(&mut self) -> Result<Statement> {
        if self.eat_kw("CREATE") {
            if self.eat_kw("UNIQUE") {
                self.expect_kw("INDEX")?;
                return self.create_index(true);
            }
            if self.eat_kw("INDEX") {
                return self.create_index(false);
            }
            self.expect_kw("TABLE")?;
            return self.create_table();
        }
        if self.eat_kw("DROP") {
            if self.eat_kw("INDEX") {
                let name = self.ident()?;
                let table = if self.eat_kw("ON") { Some(self.ident()?) } else { None };
                return Ok(Statement::DropIndex { name, table });
            }
            self.expect_kw("TABLE")?;
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let name = self.ident()?;
            return Ok(Statement::DropTable { name, if_exists });
        }
        if self.eat_kw("INSERT") {
            self.expect_kw("INTO")?;
            return self.insert();
        }
        if self.is_kw("SELECT") {
            return Ok(Statement::Select(self.select()?));
        }
        if self.eat_kw("UPDATE") {
            return self.update();
        }
        if self.eat_kw("DELETE") {
            self.expect_kw("FROM")?;
            let table = self.ident()?;
            let where_ = self.opt_where()?;
            return Ok(Statement::Delete { table, where_ });
        }
        if self.eat_kw("EXPLAIN") {
            return Ok(Statement::Explain(Box::new(self.statement()?)));
        }
        if self.eat_kw("BEGIN") || (self.is_kw("START") && self.is_kw_at(1, "TRANSACTION")) {
            if self.eat_kw("START") {
                self.advance();
            } else if !self.eat_kw("WORK") {
                self.eat_kw("TRANSACTION");
            }
            return Ok(Statement::Begin);
        }
        if self.eat_kw("COMMIT") {
            self.eat_kw("WORK");
            return Ok(Statement::Commit);
        }
        if self.eat_kw("ROLLBACK") {
            self.eat_kw("WORK");
            return Ok(Statement::Rollback);
        }
        if self.eat_kw("PURGE") {
            self.expect_kw("HISTORY")?;
            self.eat_kw("FROM");
            let table = self.ident()?;
            let before = if self.eat_kw("BEFORE") { Some(self.add_expr()?) } else { None };
            return Ok(Statement::PurgeHistory { table, before });
        }
        if self.eat_kw("SHOW") {
            self.expect_kw("TABLES")?;
            return Ok(Statement::ShowTables);
        }
        if self.eat_kw("DESCRIBE") || self.eat_kw("DESC") {
            return Ok(Statement::Describe(self.ident()?));
        }
        self.err("SQL 文（SELECT・INSERT・CREATE TABLE など）")
    }

    fn create_table(&mut self) -> Result<Statement> {
        let if_not_exists = if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            true
        } else {
            false
        };
        let name = self.ident()?;
        self.expect(&Token::LParen)?;
        let mut columns: Vec<ColumnDef> = Vec::new();
        let mut pk_names = Vec::new();
        loop {
            if self.is_kw("PRIMARY") && self.is_kw_at(1, "KEY") {
                // 表の制約として書く PRIMARY KEY (列)
                self.advance();
                self.advance();
                self.expect(&Token::LParen)?;
                loop {
                    pk_names.push(self.ident()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            } else {
                let cname = self.ident()?;
                let tname = match self.advance() {
                    Token::Ident(s) => s,
                    t => return syntax_err(format!("列 {cname} の型が必要ですが '{t}' がありました")),
                };
                let ty = DataType::from_name(&tname).ok_or_else(|| {
                    DbError::Syntax(format!(
                        "型 {tname} は使えません（INT・REAL・TEXT・BOOL が使えます）"
                    ))
                })?;
                // VARCHAR(255) などの長さは受け取って捨てる
                if self.eat(&Token::LParen) {
                    loop {
                        match self.advance() {
                            Token::Int(_) => {}
                            t => return syntax_err(format!("型の長さは数で書きます（'{t}'）")),
                        }
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                }
                self.eat_kw("UNSIGNED");
                let mut c = ColumnDef {
                    name: cname,
                    ty,
                    primary_key: false,
                    not_null: false,
                };
                loop {
                    if self.is_kw("PRIMARY") {
                        self.advance();
                        self.expect_kw("KEY")?;
                        c.primary_key = true;
                        c.not_null = true;
                    } else if self.is_kw("NOT") && self.is_kw_at(1, "NULL") {
                        self.advance();
                        self.advance();
                        c.not_null = true;
                    } else if self.eat_kw("NULL") {
                    } else {
                        break;
                    }
                }
                columns.push(c);
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        if columns.is_empty() {
            return syntax_err("列が 1 つもありません");
        }
        for pk in pk_names {
            match columns.iter_mut().find(|c| c.name.eq_ignore_ascii_case(&pk)) {
                Some(c) => {
                    c.primary_key = true;
                    c.not_null = true;
                }
                None => return syntax_err(format!("主キーの列 {pk} がありません")),
            }
        }
        Ok(Statement::CreateTable {
            name,
            columns,
            if_not_exists,
        })
    }

    fn create_index(&mut self, unique: bool) -> Result<Statement> {
        let name = self.ident()?;
        self.expect_kw("ON")?;
        let table = self.ident()?;
        self.expect(&Token::LParen)?;
        let column = self.ident()?;
        if self.eat(&Token::Comma) {
            return syntax_err("複数列のインデックスはまだ作れません");
        }
        self.expect(&Token::RParen)?;
        Ok(Statement::CreateIndex {
            name,
            table,
            column,
            unique,
        })
    }

    fn insert(&mut self) -> Result<Statement> {
        let table = self.ident()?;
        let columns = if self.eat(&Token::LParen) {
            let mut cs = Vec::new();
            loop {
                cs.push(self.ident()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            Some(cs)
        } else {
            None
        };
        if self.is_kw("SELECT") {
            return Ok(Statement::Insert {
                table,
                columns,
                source: InsertSource::Select(Box::new(self.select()?)),
            });
        }
        if !self.eat_kw("VALUES") && !self.eat_kw("VALUE") {
            return self.err("VALUES か SELECT");
        }
        let mut rows = Vec::new();
        loop {
            self.expect(&Token::LParen)?;
            let mut row = Vec::new();
            loop {
                row.push(self.expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            rows.push(row);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::Insert {
            table,
            columns,
            source: InsertSource::Values(rows),
        })
    }

    fn select(&mut self) -> Result<Select> {
        self.expect_kw("SELECT")?;
        let mut items = Vec::new();
        loop {
            if self.eat(&Token::Star) {
                items.push(SelectItem::Wildcard);
            } else {
                let expr = self.expr()?;
                let alias = if self.eat_kw("AS") {
                    match self.peek().clone() {
                        Token::Str(s) => {
                            self.advance();
                            Some(s)
                        }
                        _ => Some(self.ident()?),
                    }
                } else if self.at_plain_name() {
                    Some(self.ident()?)
                } else {
                    None
                };
                items.push(SelectItem::Expr { expr, alias });
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        let mut version = VersionSpec::Current;
        let from = if self.eat_kw("FROM") {
            let t = self.ident()?;
            // 履歴：AS OF 時刻 / ALL VERSIONS / FOR SYSTEM_TIME ...
            if self.is_kw("AS") && self.is_kw_at(1, "OF") {
                self.advance();
                self.advance();
                version = VersionSpec::AsOf(self.add_expr()?);
            } else if self.is_kw("ALL") && self.is_kw_at(1, "VERSIONS") {
                self.advance();
                self.advance();
                version = VersionSpec::All;
            } else if self.eat_kw("FOR") {
                self.expect_kw("SYSTEM_TIME")?;
                if self.eat_kw("ALL") {
                    version = VersionSpec::All;
                } else {
                    self.expect_kw("AS")?;
                    self.expect_kw("OF")?;
                    version = VersionSpec::AsOf(self.add_expr()?);
                }
            }
            // テーブルの別名は受け取って捨てる（テーブル 1 つだけなので）
            if self.eat_kw("AS") || self.at_plain_name() {
                self.ident()?;
            }
            Some(t)
        } else {
            None
        };
        let where_ = self.opt_where()?;
        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let e = self.expr()?;
                let desc = if self.eat_kw("DESC") {
                    true
                } else {
                    self.eat_kw("ASC");
                    false
                };
                order_by.push((e, desc));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let mut limit = None;
        let mut offset = 0;
        if self.eat_kw("LIMIT") {
            let a = self.uint()?;
            if self.eat(&Token::Comma) {
                // LIMIT 飛ばす数, 件数
                offset = a;
                limit = Some(self.uint()?);
            } else {
                limit = Some(a);
                if self.eat_kw("OFFSET") {
                    offset = self.uint()?;
                }
            }
        }
        Ok(Select {
            items,
            from,
            version,
            where_,
            order_by,
            limit,
            offset,
        })
    }

    fn uint(&mut self) -> Result<u64> {
        match self.peek().clone() {
            Token::Int(n) if n >= 0 => {
                self.advance();
                Ok(n as u64)
            }
            _ => self.err("0 以上の整数"),
        }
    }

    fn update(&mut self) -> Result<Statement> {
        let table = self.ident()?;
        self.expect_kw("SET")?;
        let mut assignments = Vec::new();
        loop {
            let c = self.ident()?;
            self.expect(&Token::Eq)?;
            assignments.push((c, self.expr()?));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        let where_ = self.opt_where()?;
        Ok(Statement::Update {
            table,
            assignments,
            where_,
        })
    }

    fn opt_where(&mut self) -> Result<Option<Expr>> {
        if self.eat_kw("WHERE") {
            Ok(Some(self.expr()?))
        } else {
            Ok(None)
        }
    }

    // ---------- 式（下に行くほど強く結びつく） ----------

    fn expr(&mut self) -> Result<Expr> {
        self.or_expr()
    }

    fn or_expr(&mut self) -> Result<Expr> {
        let mut l = self.and_expr()?;
        while self.eat_kw("OR") {
            let r = self.and_expr()?;
            l = Expr::binary(BinaryOp::Or, l, r);
        }
        Ok(l)
    }

    fn and_expr(&mut self) -> Result<Expr> {
        let mut l = self.not_expr()?;
        while self.eat_kw("AND") {
            let r = self.not_expr()?;
            l = Expr::binary(BinaryOp::And, l, r);
        }
        Ok(l)
    }

    fn not_expr(&mut self) -> Result<Expr> {
        if self.eat_kw("NOT") {
            Ok(Expr::negate(self.not_expr()?))
        } else {
            self.cmp_expr()
        }
    }

    fn cmp_expr(&mut self) -> Result<Expr> {
        let mut l = self.add_expr()?;
        loop {
            let op = match self.peek() {
                Token::Eq => Some(BinaryOp::Eq),
                Token::Ne => Some(BinaryOp::Ne),
                Token::Lt => Some(BinaryOp::Lt),
                Token::Le => Some(BinaryOp::Le),
                Token::Gt => Some(BinaryOp::Gt),
                Token::Ge => Some(BinaryOp::Ge),
                _ => None,
            };
            if let Some(op) = op {
                self.advance();
                let r = self.add_expr()?;
                l = Expr::binary(op, l, r);
                continue;
            }
            if self.eat_kw("IS") {
                let negated = self.eat_kw("NOT");
                self.expect_kw("NULL")?;
                l = Expr::IsNull {
                    expr: Box::new(l),
                    negated,
                };
                continue;
            }
            let negated = self.is_kw("NOT")
                && (self.is_kw_at(1, "LIKE") || self.is_kw_at(1, "IN") || self.is_kw_at(1, "BETWEEN"));
            if negated {
                self.advance();
            }
            if self.eat_kw("LIKE") {
                let p = self.add_expr()?;
                l = Expr::Like {
                    expr: Box::new(l),
                    pattern: Box::new(p),
                    negated,
                };
                continue;
            }
            if self.eat_kw("IN") {
                // x IN (a, b) → x = a OR x = b
                self.expect(&Token::LParen)?;
                let mut e: Option<Expr> = None;
                loop {
                    let v = self.expr()?;
                    let eq = Expr::binary(BinaryOp::Eq, l.clone(), v);
                    e = Some(match e {
                        None => eq,
                        Some(prev) => Expr::binary(BinaryOp::Or, prev, eq),
                    });
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                let e = e.unwrap();
                l = if negated { Expr::negate(e) } else { e };
                continue;
            }
            if self.eat_kw("BETWEEN") {
                // x BETWEEN a AND b → x >= a AND x <= b
                let lo = self.add_expr()?;
                self.expect_kw("AND")?;
                let hi = self.add_expr()?;
                let e = Expr::binary(
                    BinaryOp::And,
                    Expr::binary(BinaryOp::Ge, l.clone(), lo),
                    Expr::binary(BinaryOp::Le, l, hi),
                );
                l = if negated { Expr::negate(e) } else { e };
                continue;
            }
            if negated {
                return self.err("LIKE・IN・BETWEEN");
            }
            break;
        }
        Ok(l)
    }

    fn add_expr(&mut self) -> Result<Expr> {
        let mut l = self.mul_expr()?;
        loop {
            let op = match self.peek() {
                Token::Plus => BinaryOp::Add,
                Token::Minus => BinaryOp::Sub,
                Token::Concat => BinaryOp::Concat,
                _ => break,
            };
            self.advance();
            let r = self.mul_expr()?;
            l = Expr::binary(op, l, r);
        }
        Ok(l)
    }

    fn mul_expr(&mut self) -> Result<Expr> {
        let mut l = self.unary()?;
        loop {
            let op = match self.peek() {
                Token::Star => BinaryOp::Mul,
                Token::Slash => BinaryOp::Div,
                Token::Percent => BinaryOp::Mod,
                _ => break,
            };
            self.advance();
            let r = self.unary()?;
            l = Expr::binary(op, l, r);
        }
        Ok(l)
    }

    fn unary(&mut self) -> Result<Expr> {
        if self.eat(&Token::Minus) {
            return Ok(match self.unary()? {
                Expr::Literal(Value::Int(i)) => Expr::Literal(Value::Int(-i)),
                Expr::Literal(Value::Real(r)) => Expr::Literal(Value::Real(-r)),
                e => Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(e),
                },
            });
        }
        if self.eat(&Token::Plus) {
            return self.unary();
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr> {
        let t = self.peek().clone();
        match t {
            Token::Int(i) => {
                self.advance();
                Ok(Expr::Literal(Value::Int(i)))
            }
            Token::Real(r) => {
                self.advance();
                Ok(Expr::Literal(Value::Real(r)))
            }
            Token::Str(s) => {
                self.advance();
                Ok(Expr::Literal(Value::Text(s)))
            }
            Token::LParen => {
                self.advance();
                let e = self.expr()?;
                self.expect(&Token::RParen)?;
                Ok(e)
            }
            Token::Ident(s) => {
                self.advance();
                let up = s.to_ascii_uppercase();
                match up.as_str() {
                    "NULL" => return Ok(Expr::Literal(Value::Null)),
                    "TRUE" => return Ok(Expr::Literal(Value::Bool(true))),
                    "FALSE" => return Ok(Expr::Literal(Value::Bool(false))),
                    _ => {}
                }
                if self.eat(&Token::LParen) {
                    if self.eat(&Token::Star) {
                        self.expect(&Token::RParen)?;
                        return Ok(Expr::Function {
                            name: up,
                            args: vec![],
                            star: true,
                        });
                    }
                    let mut args = Vec::new();
                    if !self.eat(&Token::RParen) {
                        loop {
                            args.push(self.expr()?);
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                    }
                    return Ok(Expr::Function {
                        name: up,
                        args,
                        star: false,
                    });
                }
                self.column_rest(s)
            }
            Token::QIdent(s) => {
                self.advance();
                self.column_rest(s)
            }
            _ => self.err("式"),
        }
    }

    /// テーブル名.列名 の「.列名」部分（テーブル名は今は捨てる）
    fn column_rest(&mut self, first: String) -> Result<Expr> {
        if self.eat(&Token::Dot) {
            Ok(Expr::Column(self.ident()?))
        } else {
            Ok(Expr::Column(first))
        }
    }
}
