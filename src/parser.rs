//! 構文解析：トークン列から構文木を作る（再帰下降）。
use crate::ast::*;
use crate::error::{syntax_err, DbError, Result};
use crate::lexer::{tokenize, Token};
use crate::decimal::Decimal;
use crate::value::{DataType, TypeInfo, Value};

/// 別名（AS 省略）として扱わない語
const RESERVED: &[&str] = &[
    "FROM", "WHERE", "ORDER", "BY", "LIMIT", "OFFSET", "AS", "AND", "OR", "NOT", "ASC", "DESC",
    "GROUP", "HAVING", "ON", "JOIN", "LIKE", "IS", "NULL", "IN", "BETWEEN", "SET", "VALUES",
    "ALL", "FOR", "BEFORE", "INNER", "LEFT", "RIGHT", "FULL", "OUTER", "CROSS", "NATURAL",
    "USING", "UNION", "INTERSECT", "EXCEPT", "MINUS", "DISTINCT", "CASE", "WHEN", "THEN", "ELSE",
    "END", "WITH", "SELECT", "XOR", "DIV", "MOD", "REGEXP", "RLIKE", "ESCAPE", "COLLATE",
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
        if self.at_query() || (self.peek() == &Token::LParen && matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("SELECT") || s.eq_ignore_ascii_case("WITH"))) {
            return Ok(Statement::Select(Box::new(self.select()?)));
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
                let (ty, info) = self.column_type()?;
                let mut c = ColumnDef {
                    name: cname,
                    ty,
                    primary_key: false,
                    not_null: false,
                    info,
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

    /// 型：INT、VARCHAR(50)、DECIMAL(10,2)、ENUM('a','b')、DATETIME(3)、INT UNSIGNED など
    fn column_type(&mut self) -> Result<(DataType, TypeInfo)> {
        let mut name = match self.advance() {
            Token::Ident(s) => s.to_ascii_uppercase(),
            t => return syntax_err(format!("型が必要ですが '{t}' がありました")),
        };
        if name == "DOUBLE" {
            self.eat_kw("PRECISION");
        }
        if (name == "CHARACTER" || name == "CHAR") && self.eat_kw("VARYING") {
            name = "VARCHAR".into();
        } else if name == "CHARACTER" {
            name = "CHAR".into();
        }
        let (mut nums, mut strs) = (Vec::new(), Vec::new());
        if self.eat(&Token::LParen) {
            loop {
                match self.advance() {
                    Token::Int(n) => nums.push(n),
                    Token::Str(s) => strs.push(s),
                    t => return syntax_err(format!("型の指定が正しくありません（'{t}'）")),
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        let mut unsigned = false;
        loop {
            if self.eat_kw("UNSIGNED") {
                unsigned = true;
            } else if self.eat_kw("SIGNED") || self.eat_kw("ZEROFILL") || self.eat_kw("BINARY") {
            } else if self.eat_kw("CHARSET") || self.eat_kw("COLLATE") {
                self.ident()?;
            } else if self.is_kw("CHARACTER") && self.is_kw_at(1, "SET") {
                self.advance();
                self.advance();
                self.ident()?;
            } else {
                break;
            }
        }
        TypeInfo::from_parts(&name, &nums, &strs, unsigned).map_err(DbError::Syntax)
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
        if self.at_query() || self.peek() == &Token::LParen && self.columns_then_select() {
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

    fn at_query(&self) -> bool {
        self.is_kw("SELECT") || self.is_kw("WITH")
    }

    /// SELECT 文全体（WITH・UNION・ORDER BY・LIMIT を含む）
    fn select(&mut self) -> Result<Select> {
        let mut with = Vec::new();
        let mut recursive = false;
        if self.eat_kw("WITH") {
            recursive = self.eat_kw("RECURSIVE");
            loop {
                let name = self.ident()?;
                let columns = if self.eat(&Token::LParen) {
                    let cs = self.ident_list()?;
                    self.expect(&Token::RParen)?;
                    Some(cs)
                } else {
                    None
                };
                self.expect_kw("AS")?;
                self.expect(&Token::LParen)?;
                let query = Box::new(self.select()?);
                self.expect(&Token::RParen)?;
                with.push(Cte {
                    name,
                    columns,
                    query,
                });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let mut first = self.select_core()?;
        loop {
            let op = if self.eat_kw("UNION") {
                SetOp::Union
            } else if self.eat_kw("INTERSECT") {
                SetOp::Intersect
            } else if self.eat_kw("EXCEPT") || self.eat_kw("MINUS") {
                SetOp::Except
            } else {
                break;
            };
            let all = self.eat_kw("ALL");
            if !all {
                self.eat_kw("DISTINCT");
            }
            let core = self.select_core()?;
            first.compound.push((op, all, Box::new(core)));
        }
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            first.order_by = self.order_list()?;
        }
        if self.eat_kw("LIMIT") {
            let a = self.uint()?;
            if self.eat(&Token::Comma) {
                // LIMIT 飛ばす数, 件数
                first.offset = a;
                first.limit = Some(self.uint()?);
            } else {
                first.limit = Some(a);
                if self.eat_kw("OFFSET") {
                    first.offset = self.uint()?;
                }
            }
        }
        first.with = with;
        first.recursive = recursive;
        Ok(first)
    }

    fn order_list(&mut self) -> Result<Vec<(Expr, bool)>> {
        let mut v = Vec::new();
        loop {
            let e = self.expr()?;
            let desc = if self.eat_kw("DESC") {
                true
            } else {
                self.eat_kw("ASC");
                false
            };
            v.push((e, desc));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(v)
    }

    fn ident_list(&mut self) -> Result<Vec<String>> {
        let mut v = Vec::new();
        loop {
            v.push(self.ident()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(v)
    }

    /// SELECT ... FROM ... WHERE ... GROUP BY ... HAVING ...（かっこで囲んだ SELECT も可）
    fn select_core(&mut self) -> Result<Select> {
        if self.peek() == &Token::LParen {
            self.advance();
            let s = self.select()?;
            self.expect(&Token::RParen)?;
            return Ok(s);
        }
        self.expect_kw("SELECT")?;
        let distinct = if self.eat_kw("DISTINCT") {
            true
        } else {
            self.eat_kw("ALL");
            false
        };
        let mut items = Vec::new();
        loop {
            let qualified_star = matches!(self.peek(), Token::Ident(_) | Token::QIdent(_))
                && self.peek_at(1) == &Token::Dot
                && self.peek_at(2) == &Token::Star;
            if self.eat(&Token::Star) {
                items.push(SelectItem::Wildcard);
            } else if qualified_star {
                let t = self.ident()?;
                self.advance();
                self.advance();
                items.push(SelectItem::TableWildcard(t));
            } else {
                let expr = self.expr()?;
                let alias = self.opt_alias()?;
                items.push(SelectItem::Expr { expr, alias });
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        let mut from = Vec::new();
        if self.eat_kw("FROM") {
            if self.eat_kw("DUAL") {
                // FROM DUAL は FROM なしと同じ
            } else {
                from = self.parse_from_list()?;
            }
        }
        let where_ = self.opt_where()?;
        let mut group_by = Vec::new();
        if self.eat_kw("GROUP") {
            self.expect_kw("BY")?;
            loop {
                group_by.push(self.expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let having = if self.eat_kw("HAVING") { Some(self.expr()?) } else { None };
        Ok(Select {
            with: Vec::new(),
            recursive: false,
            distinct,
            items,
            from,
            where_,
            group_by,
            having,
            compound: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: 0,
        })
    }

    fn opt_alias(&mut self) -> Result<Option<String>> {
        if self.eat_kw("AS") {
            return match self.peek().clone() {
                Token::Str(s) => {
                    self.advance();
                    Ok(Some(s))
                }
                _ => Ok(Some(self.ident()?)),
            };
        }
        if let Token::Str(s) = self.peek().clone() {
            self.advance();
            return Ok(Some(s));
        }
        if self.at_plain_name() {
            return Ok(Some(self.ident()?));
        }
        Ok(None)
    }

    fn parse_from_list(&mut self) -> Result<Vec<FromItem>> {
        let mut items = vec![self.parse_from_source(JoinKind::Cross)?];
        loop {
            if self.eat(&Token::Comma) {
                items.push(self.parse_from_source(JoinKind::Cross)?);
                continue;
            }
            let natural = self.eat_kw("NATURAL");
            let kind = if self.eat_kw("JOIN") {
                JoinKind::Inner
            } else if self.eat_kw("INNER") {
                self.expect_kw("JOIN")?;
                JoinKind::Inner
            } else if self.eat_kw("CROSS") {
                self.expect_kw("JOIN")?;
                JoinKind::Cross
            } else if self.eat_kw("LEFT") {
                self.eat_kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinKind::Left
            } else if self.eat_kw("RIGHT") {
                self.eat_kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinKind::Right
            } else if self.eat_kw("FULL") {
                self.eat_kw("OUTER");
                self.expect_kw("JOIN")?;
                JoinKind::Full
            } else if natural {
                return self.err("JOIN");
            } else {
                break;
            };
            let mut it = self.parse_from_source(kind)?;
            if natural {
                it.natural = true;
                if kind == JoinKind::Cross {
                    it.join = JoinKind::Inner;
                }
            } else if kind != JoinKind::Cross {
                if self.eat_kw("ON") {
                    it.on = Some(self.expr()?);
                } else if self.eat_kw("USING") {
                    self.expect(&Token::LParen)?;
                    it.using = self.ident_list()?;
                    self.expect(&Token::RParen)?;
                } else {
                    return self.err("ON か USING");
                }
            }
            items.push(it);
        }
        Ok(items)
    }

    fn parse_from_source(&mut self, join: JoinKind) -> Result<FromItem> {
        let mut item = FromItem {
            source: Source::Table {
                name: String::new(),
                version: VersionSpec::Current,
            },
            alias: None,
            join,
            on: None,
            using: Vec::new(),
            natural: false,
        };
        if self.peek() == &Token::LParen {
            self.advance();
            if !self.at_query() {
                return self.err("SELECT（かっこの中で JOIN を組むことはまだできません）");
            }
            let q = self.select()?;
            self.expect(&Token::RParen)?;
            item.source = Source::Subquery(Box::new(q));
            item.alias = self.opt_alias()?;
            if item.alias.is_none() {
                return syntax_err("FROM のサブクエリには別名が必要です（例：(SELECT ...) AS x）");
            }
            return Ok(item);
        }
        let name = self.ident()?;
        // 履歴：AS OF 時刻 / ALL VERSIONS / FOR SYSTEM_TIME ...
        let mut version = VersionSpec::Current;
        if self.is_kw("AS") && self.is_kw_at(1, "OF") {
            self.advance();
            self.advance();
            version = VersionSpec::AsOf(self.add_expr()?);
        } else if self.is_kw("ALL") && self.is_kw_at(1, "VERSIONS") {
            self.advance();
            self.advance();
            version = VersionSpec::All;
        } else if self.is_kw("FOR") && self.is_kw_at(1, "SYSTEM_TIME") {
            self.advance();
            self.advance();
            if self.eat_kw("ALL") {
                version = VersionSpec::All;
            } else {
                self.expect_kw("AS")?;
                self.expect_kw("OF")?;
                version = VersionSpec::AsOf(self.add_expr()?);
            }
        }
        item.source = Source::Table { name, version };
        item.alias = self.opt_alias()?;
        Ok(item)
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
        let mut l = self.xor_expr()?;
        while self.eat_kw("OR") {
            let r = self.xor_expr()?;
            l = Expr::binary(BinaryOp::Or, l, r);
        }
        Ok(l)
    }

    fn xor_expr(&mut self) -> Result<Expr> {
        let mut l = self.and_expr()?;
        while self.eat_kw("XOR") {
            let r = self.and_expr()?;
            l = Expr::binary(BinaryOp::Xor, l, r);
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
        let mut l = self.bitor_expr()?;
        loop {
            let op = match self.peek() {
                Token::Eq => Some(BinaryOp::Eq),
                Token::Ne => Some(BinaryOp::Ne),
                Token::Lt => Some(BinaryOp::Lt),
                Token::Le => Some(BinaryOp::Le),
                Token::Gt => Some(BinaryOp::Gt),
                Token::Ge => Some(BinaryOp::Ge),
                Token::NullSafeEq => Some(BinaryOp::NullSafeEq),
                _ => None,
            };
            if let Some(op) = op {
                self.advance();
                // x = ANY (SELECT ...) などはまだ
                if self.is_kw("ANY") || self.is_kw("SOME") || self.is_kw("ALL") {
                    return syntax_err("ANY・SOME・ALL の比較はまだ使えません（IN や EXISTS で書けます）");
                }
                let r = self.bitor_expr()?;
                l = Expr::binary(op, l, r);
                continue;
            }
            if self.eat_kw("IS") {
                let negated = self.eat_kw("NOT");
                if let Some(kw) = ["TRUE", "FALSE", "UNKNOWN"].into_iter().find(|k| self.is_kw(k)) {
                    self.advance();
                    l = Self::func(
                        "IS_TRUTH",
                        vec![l, Expr::Literal(Value::Text(kw.into())), Expr::Literal(Value::Bool(negated))],
                    );
                    continue;
                }
                self.expect_kw("NULL")?;
                l = Expr::IsNull {
                    expr: Box::new(l),
                    negated,
                };
                continue;
            }
            let negated = self.is_kw("NOT")
                && (self.is_kw_at(1, "LIKE") || self.is_kw_at(1, "IN") || self.is_kw_at(1, "BETWEEN") || self.is_kw_at(1, "REGEXP") || self.is_kw_at(1, "RLIKE"));
            if negated {
                self.advance();
            }
            if self.eat_kw("REGEXP") || self.eat_kw("RLIKE") {
                let p = self.bitor_expr()?;
                let e = Expr::Function {
                    name: "REGEXP_LIKE".into(),
                    args: vec![l, p],
                    star: false,
                    distinct: false,
                };
                l = if negated { Expr::negate(e) } else { e };
                continue;
            }
            if self.eat_kw("LIKE") {
                let mut p = self.bitor_expr()?;
                if self.eat_kw("ESCAPE") {
                    let esc = self.primary()?;
                    p = Expr::Function {
                        name: "LIKE_ESCAPE".into(),
                        args: vec![p, esc],
                        star: false,
                        distinct: false,
                    };
                }
                l = Expr::Like {
                    expr: Box::new(l),
                    pattern: Box::new(p),
                    negated,
                };
                continue;
            }
            if self.eat_kw("IN") {
                self.expect(&Token::LParen)?;
                if self.at_query() {
                    let q = self.select()?;
                    self.expect(&Token::RParen)?;
                    l = Expr::InSubquery {
                        expr: Box::new(l),
                        query: Box::new(q),
                        negated,
                    };
                    continue;
                }
                let mut list = Vec::new();
                loop {
                    list.push(self.expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                l = Expr::InList {
                    expr: Box::new(l),
                    list,
                    negated,
                };
                continue;
            }
            if self.eat_kw("BETWEEN") {
                // x BETWEEN a AND b → x >= a AND x <= b
                let lo = self.bitor_expr()?;
                self.expect_kw("AND")?;
                let hi = self.bitor_expr()?;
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

    fn bitor_expr(&mut self) -> Result<Expr> {
        let mut l = self.bitand_expr()?;
        while self.eat(&Token::Pipe) {
            let r = self.bitand_expr()?;
            l = Expr::binary(BinaryOp::BitOr, l, r);
        }
        Ok(l)
    }

    fn bitand_expr(&mut self) -> Result<Expr> {
        let mut l = self.shift_expr()?;
        while self.eat(&Token::Amp) {
            let r = self.shift_expr()?;
            l = Expr::binary(BinaryOp::BitAnd, l, r);
        }
        Ok(l)
    }

    fn shift_expr(&mut self) -> Result<Expr> {
        let mut l = self.add_expr()?;
        loop {
            let op = match self.peek() {
                Token::Shl => BinaryOp::Shl,
                Token::Shr => BinaryOp::Shr,
                _ => break,
            };
            self.advance();
            let r = self.add_expr()?;
            l = Expr::binary(op, l, r);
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
        let mut l = self.bitxor_expr()?;
        loop {
            let op = match self.peek() {
                Token::Star => BinaryOp::Mul,
                Token::Slash => BinaryOp::Div,
                Token::Percent => BinaryOp::Mod,
                Token::Ident(s) if s.eq_ignore_ascii_case("DIV") => BinaryOp::IntDiv,
                Token::Ident(s) if s.eq_ignore_ascii_case("MOD") => BinaryOp::Mod,
                _ => break,
            };
            self.advance();
            let r = self.bitxor_expr()?;
            l = Expr::binary(op, l, r);
        }
        Ok(l)
    }

    fn bitxor_expr(&mut self) -> Result<Expr> {
        let mut l = self.unary()?;
        while self.eat(&Token::Caret) {
            let r = self.unary()?;
            l = Expr::binary(BinaryOp::BitXor, l, r);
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
        if self.eat(&Token::Tilde) {
            return Ok(Expr::Unary {
                op: UnaryOp::BitNot,
                expr: Box::new(self.unary()?),
            });
        }
        if self.eat_kw("BINARY") {
            // BINARY x は CAST(x AS BINARY)
            let e = self.unary()?;
            return Ok(Self::func("CAST", vec![e, Expr::Literal(Value::Text("BINARY".into()))]));
        }
        let mut e = self.primary()?;
        // JSON：列->'$.a'、列->>'$.a'
        loop {
            let unquote = match self.peek() {
                Token::Arrow => false,
                Token::LongArrow => true,
                _ => break,
            };
            self.advance();
            let path = self.primary()?;
            e = Self::func("JSON_EXTRACT", vec![e, path]);
            if unquote {
                e = Self::func("JSON_UNQUOTE", vec![e]);
            }
        }
        // COLLATE は受け取って捨てる
        if self.eat_kw("COLLATE") {
            self.ident()?;
        }
        Ok(e)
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
            Token::Dec(d) => {
                self.advance();
                match Decimal::parse(&d) {
                    Some(x) => Ok(Expr::Literal(Value::Decimal(x))),
                    None => match d.parse::<f64>() {
                        Ok(f) => Ok(Expr::Literal(Value::Real(f))),
                        Err(_) => syntax_err(format!("数 {d} を読めません")),
                    },
                }
            }
            Token::Hex(b) => {
                self.advance();
                Ok(Expr::Literal(Value::Blob(b)))
            }
            Token::Str(s) => {
                self.advance();
                Ok(Expr::Literal(Value::Text(s)))
            }
            Token::LParen => {
                self.advance();
                if self.at_query() {
                    let q = self.select()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Subquery(Box::new(q)));
                }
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
                    "EXISTS" if self.peek() == &Token::LParen => {
                        self.advance();
                        let q = self.select()?;
                        self.expect(&Token::RParen)?;
                        return Ok(Expr::Exists(Box::new(q)));
                    }
                    "CASE" => return self.case_expr(),
                    // DATE '2026-12-01' などの書き方
                    "DATE" | "TIME" | "TIMESTAMP" | "DATETIME" if matches!(self.peek(), Token::Str(_)) => {
                        let Token::Str(v) = self.advance() else { unreachable!() };
                        let ty = if up == "TIMESTAMP" { "DATETIME".to_string() } else { up };
                        return Ok(Self::func("CAST", vec![Expr::Literal(Value::Text(v)), Expr::Literal(Value::Text(ty))]));
                    }
                    "INTERVAL" => {
                        let n = self.bitor_expr()?;
                        let unit = self.ident()?.to_ascii_uppercase();
                        return Ok(Self::func("INTERVAL", vec![n, Expr::Literal(Value::Text(unit))]));
                    }
                    // かっこ無しで使える関数
                    "CURRENT_DATE" | "CURRENT_TIME" | "CURRENT_TIMESTAMP" | "LOCALTIME" | "LOCALTIMESTAMP"
                    | "UTC_DATE" | "UTC_TIME" | "UTC_TIMESTAMP" | "CURRENT_USER"
                        if self.peek() != &Token::LParen =>
                    {
                        return Ok(Self::func(&up, vec![]));
                    }
                    _ => {}
                }
                if self.eat(&Token::LParen) {
                    return self.function(up);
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

    fn case_expr(&mut self) -> Result<Expr> {
        let operand = if self.is_kw("WHEN") { None } else { Some(Box::new(self.expr()?)) };
        let mut whens = Vec::new();
        while self.eat_kw("WHEN") {
            let c = self.expr()?;
            self.expect_kw("THEN")?;
            whens.push((c, self.expr()?));
        }
        if whens.is_empty() {
            return self.err("WHEN");
        }
        let else_ = if self.eat_kw("ELSE") { Some(Box::new(self.expr()?)) } else { None };
        self.expect_kw("END")?;
        Ok(Expr::Case {
            operand,
            whens,
            else_,
        })
    }

    /// 関数名( の後
    fn function(&mut self, name: String) -> Result<Expr> {
        let f = |args: Vec<Expr>, star: bool, distinct: bool| Expr::Function {
            name: name.clone(),
            args,
            star,
            distinct,
        };
        if self.eat(&Token::Star) {
            self.expect(&Token::RParen)?;
            return Ok(f(vec![], true, false));
        }
        if self.eat(&Token::RParen) {
            return Ok(f(vec![], false, false));
        }
        if name == "CAST" || name == "CONVERT" {
            // CAST(式 AS 型)・CONVERT(式, 型)・CONVERT(式 USING utf8mb4)
            let e = self.expr()?;
            if name == "CONVERT" && self.eat_kw("USING") {
                self.ident()?;
                self.expect(&Token::RParen)?;
                return Ok(e);
            }
            if name == "CAST" {
                self.expect_kw("AS")?;
            } else {
                self.expect(&Token::Comma)?;
            }
            let ty = self.cast_type()?;
            self.expect(&Token::RParen)?;
            return Ok(Self::func("CAST", vec![e, Expr::Literal(Value::Text(ty))]));
        }
        if name == "EXTRACT" {
            // EXTRACT(単位 FROM 式)
            let unit = self.ident()?.to_ascii_uppercase();
            self.expect_kw("FROM")?;
            let e = self.expr()?;
            self.expect(&Token::RParen)?;
            return Ok(f(vec![Expr::Literal(Value::Text(unit)), e], false, false));
        }
        if name == "POSITION" {
            // POSITION(a IN b)
            let a = self.bitor_expr()?;
            self.expect_kw("IN")?;
            let b = self.expr()?;
            self.expect(&Token::RParen)?;
            return Ok(Self::func("LOCATE", vec![a, b]));
        }
        if name == "TRIM" && (self.is_kw("LEADING") || self.is_kw("TRAILING") || self.is_kw("BOTH")) {
            // TRIM(LEADING 'x' FROM s)
            let mode = self.ident()?.to_ascii_uppercase();
            let what = if self.is_kw("FROM") { Expr::Literal(Value::Text(" ".into())) } else { self.expr()? };
            self.expect_kw("FROM")?;
            let e = self.expr()?;
            self.expect(&Token::RParen)?;
            return Ok(Self::func("TRIM_MODE", vec![e, what, Expr::Literal(Value::Text(mode))]));
        }
        if name == "TIMESTAMPDIFF" || name == "TIMESTAMPADD" {
            let unit = self.ident()?.to_ascii_uppercase();
            self.expect(&Token::Comma)?;
            let a = self.expr()?;
            self.expect(&Token::Comma)?;
            let b = self.expr()?;
            self.expect(&Token::RParen)?;
            return Ok(f(vec![Expr::Literal(Value::Text(unit)), a, b], false, false));
        }
        let distinct = self.eat_kw("DISTINCT");
        let mut args = Vec::new();
        loop {
            args.push(self.expr()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        if (name == "SUBSTRING" || name == "SUBSTR") && self.eat_kw("FROM") {
            // SUBSTRING(s FROM a [FOR b])
            args.push(self.expr()?);
            if self.eat_kw("FOR") {
                args.push(self.expr()?);
            }
        }
        if name == "GROUP_CONCAT" {
            if self.is_kw("ORDER") {
                return syntax_err("GROUP_CONCAT の中の ORDER BY はまだ使えません");
            }
            let sep = if self.eat_kw("SEPARATOR") {
                match self.advance() {
                    Token::Str(s) => s,
                    t => return syntax_err(format!("SEPARATOR の後は文字列です（'{t}'）")),
                }
            } else {
                ",".into()
            };
            args.push(Expr::Literal(Value::Text(sep)));
        }
        self.expect(&Token::RParen)?;
        Ok(f(args, false, distinct))
    }

    fn func(name: &str, args: Vec<Expr>) -> Expr {
        Expr::Function {
            name: name.into(),
            args,
            star: false,
            distinct: false,
        }
    }

    /// CAST の型：SIGNED、UNSIGNED INTEGER、CHAR(10)、DECIMAL(10,2)、DATE、JSON など
    fn cast_type(&mut self) -> Result<String> {
        let mut name = self.ident()?.to_ascii_uppercase();
        if (name == "SIGNED" || name == "UNSIGNED") && !self.eat_kw("INTEGER") {
            self.eat_kw("INT");
        }
        if name == "DOUBLE" {
            self.eat_kw("PRECISION");
        }
        if self.eat(&Token::LParen) {
            let mut nums = Vec::new();
            loop {
                match self.advance() {
                    Token::Int(n) => nums.push(n.to_string()),
                    t => return syntax_err(format!("型の指定が正しくありません（'{t}'）")),
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            name = format!("{name}({})", nums.join(","));
        }
        if self.is_kw("CHARACTER") && self.is_kw_at(1, "SET") {
            self.advance();
            self.advance();
            self.ident()?;
        }
        Ok(name)
    }

    /// 列名、または テーブル名.列名
    fn column_rest(&mut self, first: String) -> Result<Expr> {
        if self.eat(&Token::Dot) {
            Ok(Expr::Column {
                table: Some(first),
                name: self.ident()?,
            })
        } else {
            Ok(Expr::Column {
                table: None,
                name: first,
            })
        }
    }

    /// INSERT INTO t (SELECT ...) の形か
    fn columns_then_select(&self) -> bool {
        self.is_kw_at(1, "SELECT") || self.is_kw_at(1, "WITH")
    }
}
