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
    "END", "WITH", "SELECT", "OVER", "WINDOW", "XOR", "DIV", "MOD", "REGEXP", "RLIKE", "ESCAPE", "COLLATE", "INTO",
];

/// 型の名前らしいか（UNIQUE や KEY が列名として使われているかの見分け用）
#[allow(non_snake_case)]
fn DataType_like(s: &str) -> bool {
    TypeInfo::from_parts(s, &[], &[], false).is_ok()
}

/// 中身の無い SELECT（ほかの場所で形だけ使う）
pub(crate) fn empty_select() -> Select {
    Parser::empty_select()
}

/// 式 1 つを読む（既定値・CHECK の保存した文字列用）
pub fn parse_expr(sql: &str) -> Result<Expr> {
    let mut p = Parser { toks: tokenize(sql)?, ..Default::default() };
    let e = p.expr()?;
    if p.peek() != &Token::Eof {
        return p.err("式の終わり");
    }
    Ok(e)
}

fn is_row(e: &Expr) -> bool {
    matches!(e, Expr::Function { name, .. } if name == "ROW")
}

/// 行どうしの比較を、列ごとの比較に直す（MySQL と同じ意味。インデックスもそのまま使える）
///   (a, b) = (x, y) → a = x AND b = y、(a, b) < (x, y) → a < x OR (a = x AND b < y)
fn row_compare(op: BinaryOp, l: Expr, r: Expr) -> Result<Expr> {
    let items = |e: Expr| match e {
        Expr::Function { name, args, .. } if name == "ROW" => Some(args),
        _ => None,
    };
    let (a, b) = match (items(l.clone()), items(r.clone())) {
        (None, None) => return Ok(Expr::binary(op, l, r)),
        (Some(a), Some(b)) if a.len() == b.len() => (a, b),
        (Some(a), _) => return Err(DbError::Exec(format!("Operand should contain {} column(s)（行の列の数が合いません）", a.len()))),
        (None, Some(_)) => return Err(DbError::Exec("Operand should contain 1 column(s)（行と値は比べられません）".into())),
    };
    let pairs: Vec<(Expr, Expr)> = a.into_iter().zip(b).collect();
    let and_all = |op: BinaryOp, pairs: &[(Expr, Expr)]| -> Result<Expr> {
        let mut e: Option<Expr> = None;
        for (x, y) in pairs {
            let c = row_compare(op, x.clone(), y.clone())?;
            e = Some(match e {
                None => c,
                Some(p) => Expr::binary(BinaryOp::And, p, c),
            });
        }
        Ok(e.unwrap_or(Expr::Literal(Value::Bool(true))))
    };
    match op {
        BinaryOp::Eq | BinaryOp::NullSafeEq | BinaryOp::ExactEq => and_all(op, &pairs),
        BinaryOp::Ne | BinaryOp::ExactNe => Ok(Expr::negate(and_all(if op == BinaryOp::Ne { BinaryOp::Eq } else { BinaryOp::ExactEq }, &pairs)?)),
        _ => {
            // 前の列から順に：前の列が等しいときだけ次の列で決める
            let strict = match op {
                BinaryOp::Le => BinaryOp::Lt,
                BinaryOp::Ge => BinaryOp::Gt,
                o => o,
            };
            fn lex(op: BinaryOp, strict: BinaryOp, pairs: &[(Expr, Expr)]) -> Result<Expr> {
                let (x, y) = pairs[0].clone();
                if pairs.len() == 1 {
                    return row_compare(op, x, y);
                }
                let first = row_compare(strict, x.clone(), y.clone())?;
                let eq = row_compare(BinaryOp::Eq, x, y)?;
                Ok(Expr::binary(BinaryOp::Or, first, Expr::binary(BinaryOp::And, eq, lex(op, strict, &pairs[1..])?)))
            }
            lex(op, strict, &pairs)
        }
    }
}

/// SQL（; 区切りで複数可）を解析する
pub fn parse(sql: &str) -> Result<Vec<Statement>> {
    Ok(parse_with_params(sql)?.0)
}

/// SQL を解析し、? の数も返す（プリペアド文用）
pub fn parse_with_params(sql: &str) -> Result<(Vec<Statement>, usize)> {
    let (toks, spans) = crate::lexer::tokenize_spans(sql)?;
    parse_tokens(toks, sql.chars().collect(), spans, Vec::new())
}

/// ? に値を入れてから解析する（プリペアド文の実行用）
pub fn parse_bound(sql: &str, vals: &[Value]) -> Result<Vec<Statement>> {
    let mut i = 0;
    let mut toks = Vec::new();
    // トークンごとに、? に入れた値か（LIMIT ? に文字の '10' が来ても読めるように）
    let mut bound = Vec::new();
    let (raw, spans) = crate::lexer::tokenize_spans(sql)?;
    for t in raw {
        bound.push(t == Token::Param);
        if t != Token::Param {
            toks.push(t);
            continue;
        }
        let Some(v) = vals.get(i) else {
            return syntax_err(format!("? が {} 個ありますが、値が {} 個しかありません", i + 1, vals.len()));
        };
        i += 1;
        toks.push(match v {
            Value::Null => Token::Ident("NULL".into()),
            Value::Int(n) => Token::Int(*n),
            Value::Real(r) => Token::Real(*r),
            Value::Decimal(d) => Token::Dec(d.to_string()),
            Value::Bool(b) => Token::Ident(if *b { "TRUE" } else { "FALSE" }.into()),
            Value::Blob(b) => Token::Hex(b.clone()),
            v => Token::Str(v.to_string()),
        });
    }
    if i != vals.len() {
        return syntax_err(format!("? は {i} 個ですが、値が {} 個あります", vals.len()));
    }
    Ok(parse_tokens(toks, sql.chars().collect(), spans, bound)?.0)
}

fn parse_tokens(toks: Vec<Token>, text: Vec<char>, spans: Vec<(usize, usize)>, bound: Vec<bool>) -> Result<(Vec<Statement>, usize)> {
    let mut p = Parser { toks, pos: 0, params: 0, text, spans, bound, ..Default::default() };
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
    Ok((out, p.params))
}

#[derive(Default)]
struct Parser {
    toks: Vec<Token>,
    pos: usize,
    /// ? の数
    params: usize,
    /// 元の SQL（文字）と、トークンごとの範囲（列の見出しを書いたままにする。無ければ空）
    text: Vec<char>,
    spans: Vec<(usize, usize)>,
    /// SELECT の入れ子の深さ（INTO はいちばん外側だけ）
    depth: usize,
    /// いちばん外側の SELECT の INTO @変数
    into: Option<Vec<String>>,
    /// 複合文（BEGIN ... END）の中を読んでいる深さ（INTO 局所変数 を受け付ける）
    routine_depth: usize,
    /// トークンごとに、プリペアド文の ? に入れた値か（無ければ全部 false）
    bound: Vec<bool>,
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

    /// 表の名前（データベース名.表名 も可）
    fn table_name(&mut self) -> Result<String> {
        let a = self.ident()?;
        if self.peek() == &Token::Dot && matches!(self.peek_at(1), Token::Ident(_) | Token::QIdent(_)) {
            self.advance();
            let b = self.ident()?;
            return Ok(format!("{a}.{b}"));
        }
        Ok(a)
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
            let or_replace = if self.is_kw("OR") && self.is_kw_at(1, "REPLACE") {
                self.advance();
                self.advance();
                true
            } else {
                false
            };
            // ALGORITHM = ...・DEFINER = ...・SQL SECURITY ... は受け取って捨てる
            loop {
                if self.eat_kw("ALGORITHM") || self.eat_kw("DEFINER") {
                    self.expect(&Token::Eq)?;
                    self.advance();
                    while matches!(self.peek(), Token::UserVar(_)) || self.peek() == &Token::Dot {
                        self.advance();
                    }
                } else if self.eat_kw("SQL") {
                    self.expect_kw("SECURITY")?;
                    self.advance();
                } else {
                    break;
                }
            }
            if self.eat_kw("VIEW") {
                return self.create_view(or_replace);
            }
            if self.eat_kw("TRIGGER") {
                return self.create_trigger();
            }
            if self.eat_kw("PROCEDURE") {
                return self.create_routine(false);
            }
            if self.eat_kw("FUNCTION") {
                return self.create_routine(true);
            }
            if self.eat_kw("SEQUENCE") {
                let if_not_exists = self.opt_if_not_exists()?;
                let name = self.table_name()?;
                let opts = self.seq_options(false)?;
                return Ok(Statement::CreateSequence { name, opts, or_replace, if_not_exists });
            }
            if self.eat_kw("ROLE") {
                let if_not_exists = self.opt_if_not_exists()?;
                let roles = self.user_list()?;
                return Ok(Statement::CreateRole { roles, if_not_exists });
            }
            if self.eat_kw("USER") {
                let if_not_exists = self.opt_if_not_exists()?;
                let mut users = Vec::new();
                loop {
                    let u = self.user_spec()?;
                    let pw = self.opt_identified()?;
                    users.push((u, pw));
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.skip_user_options();
                return Ok(Statement::CreateUser { users, if_not_exists });
            }
            if or_replace {
                return self.err("VIEW");
            }
            self.eat_kw("TEMPORARY");
            if self.eat_kw("UNIQUE") {
                self.expect_kw("INDEX")?;
                return self.create_index(true);
            }
            if self.eat_kw("INDEX") || self.eat_kw("KEY") {
                return self.create_index(false);
            }
            if self.eat_kw("FULLTEXT") {
                // CREATE FULLTEXT INDEX 名前 ON 表 (列) → ALTER TABLE 表 ADD FULLTEXT 名前 (列)
                self.expect_kw("INDEX")?;
                let name = self.ident()?;
                self.expect_kw("ON")?;
                let table = self.table_name()?;
                let columns = self.index_columns()?;
                if self.eat_kw("WITH") {
                    self.expect_kw("PARSER")?;
                    self.ident()?;
                }
                let c = TableConstraint { name: None, kind: ConstraintKind::Fulltext { index: Some(name), columns } };
                return Ok(Statement::AlterTable { table, actions: vec![AlterAction::AddConstraint(c)] });
            }
            self.expect_kw("TABLE")?;
            return self.create_table();
        }
        if self.is_kw("DROP") && self.is_kw_at(1, "PREPARE") {
            self.advance();
            self.advance();
            return Ok(Statement::Deallocate(self.ident()?));
        }
        if self.eat_kw("DROP") {
            if self.is_kw("PROCEDURE") || self.is_kw("FUNCTION") {
                let function = self.is_kw("FUNCTION");
                self.advance();
                let if_exists = if self.eat_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                return Ok(Statement::DropRoutine { function, name: self.table_name()?, if_exists });
            }
            if self.eat_kw("TRIGGER") {
                let if_exists = if self.eat_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                return Ok(Statement::DropTrigger { name: self.table_name()?, if_exists });
            }
            if self.eat_kw("ROLE") {
                let if_exists = if self.eat_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                return Ok(Statement::DropRole { roles: self.user_list()?, if_exists });
            }
            if self.eat_kw("SEQUENCE") {
                let if_exists = if self.eat_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                let mut names = vec![self.table_name()?];
                while self.eat(&Token::Comma) {
                    names.push(self.table_name()?);
                }
                return Ok(Statement::DropSequence { names, if_exists });
            }
            if self.eat_kw("USER") {
                let if_exists = if self.eat_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                let mut users = vec![self.user_spec()?];
                while self.eat(&Token::Comma) {
                    users.push(self.user_spec()?);
                }
                return Ok(Statement::DropUser { users, if_exists });
            }
            if self.eat_kw("VIEW") {
                let if_exists = if self.eat_kw("IF") {
                    self.expect_kw("EXISTS")?;
                    true
                } else {
                    false
                };
                let mut names = vec![self.table_name()?];
                while self.eat(&Token::Comma) {
                    names.push(self.table_name()?);
                }
                self.eat_kw("RESTRICT");
                self.eat_kw("CASCADE");
                return Ok(Statement::DropView { names, if_exists });
            }
            if self.eat_kw("INDEX") {
                let name = self.ident()?;
                let table = if self.eat_kw("ON") { Some(self.ident()?) } else { None };
                return Ok(Statement::DropIndex { name, table });
            }
            self.eat_kw("TEMPORARY");
            self.expect_kw("TABLE")?;
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            let mut names = vec![self.table_name()?];
            while self.eat(&Token::Comma) {
                names.push(self.table_name()?);
            }
            self.eat_kw("RESTRICT");
            self.eat_kw("CASCADE");
            return Ok(Statement::DropTable { names, if_exists });
        }
        if self.eat_kw("ALTER") {
            if self.eat_kw("SEQUENCE") {
                let if_exists = if self.is_kw("IF") && self.is_kw_at(1, "EXISTS") {
                    self.advance();
                    self.advance();
                    true
                } else {
                    false
                };
                let name = self.table_name()?;
                let opts = self.seq_options(true)?;
                return Ok(Statement::AlterSequence { name, opts, if_exists });
            }
            if self.eat_kw("USER") {
                self.opt_if_exists_kw();
                let user = if self.eat_kw("USER") {
                    self.expect(&Token::LParen)?;
                    self.expect(&Token::RParen)?;
                    None
                } else {
                    Some(self.user_spec()?)
                };
                let Some(password) = self.opt_identified()? else {
                    return syntax_err("ALTER USER は IDENTIFIED BY 'パスワード' だけ使えます");
                };
                self.skip_user_options();
                return Ok(Statement::SetPassword { user, password });
            }
            self.expect_kw("TABLE")?;
            return self.alter_table();
        }
        if self.eat_kw("GRANT") {
            // GRANT r, ... TO u, ...（ON が無ければロールを与える）
            if let Some(roles) = self.role_list_before("TO") {
                let users = self.user_list()?;
                let admin = if self.eat_kw("WITH") {
                    self.expect_kw("ADMIN")?;
                    self.expect_kw("OPTION")?;
                    true
                } else {
                    false
                };
                return Ok(Statement::GrantRole { roles, users, admin });
            }
            let privs = self.privilege_list()?;
            self.expect_kw("ON")?;
            let level = self.privilege_level()?;
            self.expect_kw("TO")?;
            let mut users = vec![self.user_spec()?];
            while self.eat(&Token::Comma) {
                users.push(self.user_spec()?);
            }
            if self.opt_identified()?.is_some() {
                return syntax_err("GRANT ... IDENTIFIED BY は使えません（先に CREATE USER してください）");
            }
            let grant_option = if self.eat_kw("WITH") {
                self.expect_kw("GRANT")?;
                self.expect_kw("OPTION")?;
                true
            } else {
                false
            };
            return Ok(Statement::Grant { privs, level, users, grant_option });
        }
        if self.eat_kw("REVOKE") {
            if let Some(roles) = self.role_list_before("FROM") {
                return Ok(Statement::RevokeRole { roles, users: self.user_list()? });
            }
            let privs = self.privilege_list()?;
            self.expect_kw("ON")?;
            let level = self.privilege_level()?;
            self.expect_kw("FROM")?;
            let mut users = vec![self.user_spec()?];
            while self.eat(&Token::Comma) {
                users.push(self.user_spec()?);
            }
            return Ok(Statement::Revoke { privs, level, users });
        }
        // LOCK TABLES・UNLOCK TABLES（mysqldump の出力にある）、LOCK INSTANCE FOR BACKUP は何もしない。
        // 書き込みどうしは行のロックで守られている
        if (self.is_kw("LOCK") && (self.is_kw_at(1, "TABLES") || self.is_kw_at(1, "TABLE") || self.is_kw_at(1, "INSTANCE")))
            || self.is_kw("UNLOCK")
        {
            while !matches!(self.peek(), Token::Semi | Token::Eof) {
                self.advance();
            }
            return Ok(Statement::Set(Vec::new()));
        }
        if self.eat_kw("FLUSH") {
            // FLUSH PRIVILEGES などは何もしない
            while !matches!(self.peek(), Token::Semi | Token::Eof) {
                self.advance();
            }
            return Ok(Statement::Set(Vec::new()));
        }
        if self.eat_kw("RENAME") {
            if !self.eat_kw("TABLE") {
                self.expect_kw("TABLES")?;
            }
            let mut pairs = Vec::new();
            loop {
                let a = self.table_name()?;
                self.expect_kw("TO")?;
                pairs.push((a, self.table_name()?));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            return Ok(Statement::RenameTable(pairs));
        }
        if self.eat_kw("LOAD") {
            return self.load_data();
        }
        if self.eat_kw("LISTEN") {
            return Ok(Statement::Listen(self.listen_names()?));
        }
        if self.eat_kw("UNLISTEN") {
            if self.eat(&Token::Star) || matches!(self.peek(), Token::Semi | Token::Eof) {
                return Ok(Statement::Unlisten(None));
            }
            return Ok(Statement::Unlisten(Some(self.listen_names()?)));
        }
        if self.is_kw("WAIT") && self.is_kw_at(1, "FOR") {
            self.advance();
            self.advance();
            self.expect_kw("CHANGES")?;
            let since = if self.eat_kw("SINCE") { Some(self.uint()?) } else { None };
            let t = if self.eat_kw("TIMEOUT") {
                Some(match self.advance() {
                    Token::Int(i) if i >= 0 => i as f64,
                    Token::Real(r) if r >= 0.0 => r,
                    Token::Dec(d) => d.parse().unwrap_or(0.0),
                    t => return syntax_err(format!("TIMEOUT の後は秒数にしてください（'{t}'）")),
                })
            } else {
                None
            };
            return Ok(Statement::WaitChanges { since, timeout: t });
        }
        if self.eat_kw("PREPARE") {
            let name = self.ident()?;
            self.expect_kw("FROM")?;
            let source = self.primary()?;
            return Ok(Statement::Prepare { name, source });
        }
        if self.is_kw("EXECUTE") && matches!(self.peek_at(1), Token::Ident(_) | Token::QIdent(_)) {
            self.advance();
            let name = self.ident()?;
            let mut using = Vec::new();
            if self.eat_kw("USING") {
                loop {
                    match self.advance() {
                        Token::UserVar(v) => using.push(v),
                        t => return syntax_err(format!("EXECUTE ... USING の後は @変数です（'{t}'）")),
                    }
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            return Ok(Statement::ExecutePrepared { name, using });
        }
        if (self.is_kw("DEALLOCATE") || self.is_kw("DROP")) && self.is_kw_at(1, "PREPARE") {
            self.advance();
            self.advance();
            return Ok(Statement::Deallocate(self.ident()?));
        }
        if self.eat_kw("KILL") {
            let connection = !self.eat_kw("QUERY");
            self.eat_kw("CONNECTION");
            let id = self.uint()?;
            return Ok(Statement::Kill { connection, id });
        }
        if self.is_kw("BACKUP") && self.is_kw_at(1, "TO") {
            self.advance();
            self.advance();
            return match self.advance() {
                Token::Str(s) => Ok(Statement::Backup(s)),
                t => syntax_err(format!("BACKUP TO の後はファイル名を '...' で書いてください（'{t}'）")),
            };
        }
        if self.eat_kw("VACUUM") {
            return Ok(Statement::Maintain { op: "OPTIMIZE".into(), tables: Vec::new() });
        }
        if (self.is_kw("OPTIMIZE") || self.is_kw("ANALYZE") || self.is_kw("CHECK") || self.is_kw("REPAIR"))
            && (self.is_kw_at(1, "TABLE") || self.is_kw_at(1, "LOCAL") || self.is_kw_at(1, "NO_WRITE_TO_BINLOG"))
        {
            let Token::Ident(op) = self.advance() else { unreachable!() };
            let _ = self.eat_kw("LOCAL") || self.eat_kw("NO_WRITE_TO_BINLOG");
            self.expect_kw("TABLE")?;
            let mut tables = Vec::new();
            loop {
                tables.push(self.table_name()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            // CHECK TABLE の FOR UPGRADE・QUICK などは受け取って捨てる
            while !matches!(self.peek(), Token::Semi | Token::Eof) {
                self.advance();
            }
            return Ok(Statement::Maintain { op: op.to_ascii_uppercase(), tables });
        }
        if self.eat_kw("TRUNCATE") {
            self.eat_kw("TABLE");
            return Ok(Statement::Truncate(self.table_name()?));
        }
        if self.eat_kw("INSERT") {
            let ignore = self.eat_kw("IGNORE");
            self.eat_kw("INTO");
            return self.insert(false, ignore);
        }
        if self.eat_kw("REPLACE") {
            self.eat_kw("INTO");
            return self.insert(true, false);
        }
        if self.eat_kw("SET") {
            return self.set_statement();
        }
        if self.eat_kw("SAVEPOINT") {
            return Ok(Statement::Savepoint(self.ident()?));
        }
        if self.eat_kw("RELEASE") {
            self.expect_kw("SAVEPOINT")?;
            return Ok(Statement::ReleaseSavepoint(self.ident()?));
        }
        if self.eat_kw("USE") {
            return Ok(Statement::Use(self.ident()?));
        }
        // WITH ... UPDATE・DELETE
        if self.is_kw("WITH") {
            let at = self.pos;
            self.advance();
            let (with, recursive) = self.cte_list()?;
            if self.eat_kw("UPDATE") {
                let stmt = Box::new(self.update()?);
                return Ok(Statement::WithDml { with, recursive, stmt });
            }
            if self.eat_kw("DELETE") {
                let stmt = Box::new(self.delete()?);
                return Ok(Statement::WithDml { with, recursive, stmt });
            }
            self.pos = at;
        }
        if self.at_query() || (self.peek() == &Token::LParen && matches!(self.peek_at(1), Token::Ident(s) if s.eq_ignore_ascii_case("SELECT") || s.eq_ignore_ascii_case("WITH"))) {
            return Ok(Statement::Select(Box::new(self.select()?)));
        }
        if self.eat_kw("UPDATE") {
            return self.update();
        }
        if self.eat_kw("DELETE") {
            return self.delete();
        }
        if self.eat_kw("EXPLAIN") {
            return Ok(Statement::Explain(Box::new(self.statement()?)));
        }
        if self.eat_kw("BEGIN") || (self.is_kw("START") && self.is_kw_at(1, "TRANSACTION")) {
            let mut snapshot = false;
            if self.eat_kw("START") {
                self.advance();
                // READ ONLY・READ WRITE は受け取って捨てる。WITH CONSISTENT SNAPSHOT はすぐに見る時点を決める
                while !matches!(self.peek(), Token::Semi | Token::Eof) {
                    if self.is_kw("CONSISTENT") {
                        snapshot = true;
                    }
                    self.advance();
                }
            } else if !self.eat_kw("WORK") {
                self.eat_kw("TRANSACTION");
            }
            return Ok(Statement::Begin { snapshot });
        }
        if self.eat_kw("COMMIT") {
            self.eat_kw("WORK");
            return Ok(Statement::Commit);
        }
        if self.eat_kw("ROLLBACK") {
            self.eat_kw("WORK");
            if self.eat_kw("TO") {
                self.eat_kw("SAVEPOINT");
                return Ok(Statement::RollbackTo(self.ident()?));
            }
            return Ok(Statement::Rollback);
        }
        if self.eat_kw("CALL") {
            let name = self.table_name()?;
            let mut args = Vec::new();
            if self.eat(&Token::LParen) && !self.eat(&Token::RParen) {
                loop {
                    args.push(self.expr()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            return Ok(Statement::Call { name, args });
        }
        if self.eat_kw("PURGE") {
            self.expect_kw("HISTORY")?;
            self.eat_kw("FROM");
            let table = self.ident()?;
            let before = if self.eat_kw("BEFORE") { Some(self.add_expr()?) } else { None };
            return Ok(Statement::PurgeHistory { table, before });
        }
        if self.eat_kw("SHOW") {
            let inner = self.show()?;
            if self.eat_kw("LIKE") {
                return Ok(Statement::ShowFiltered(Box::new(inner), ShowFilter::Like(self.string()?)));
            }
            if self.eat_kw("WHERE") {
                return Ok(Statement::ShowFiltered(Box::new(inner), ShowFilter::Where(self.expr()?)));
            }
            return Ok(inner);
        }
        if self.eat_kw("DESCRIBE") || self.eat_kw("DESC") {
            return Ok(Statement::Describe(self.table_name()?));
        }
        self.err("SQL 文（SELECT・INSERT・CREATE TABLE など）")
    }

    /// SHOW の後
    fn show(&mut self) -> Result<Statement> {
        let full = self.eat_kw("FULL");
        self.eat_kw("GLOBAL");
        self.eat_kw("SESSION");
        let from_db = |p: &mut Parser| -> Result<()> {
            if p.eat_kw("FROM") || p.eat_kw("IN") {
                p.ident()?;
            }
            Ok(())
        };
        if self.eat_kw("TABLES") {
            from_db(self)?;
            return Ok(Statement::ShowTables(full));
        }
        if self.eat_kw("DATABASES") || self.eat_kw("SCHEMAS") {
            return Ok(Statement::ShowDatabases);
        }
        if self.eat_kw("VARIABLES") {
            return Ok(Statement::ShowVariables);
        }
        if self.eat_kw("GRANTS") {
            if self.eat_kw("FOR") {
                return Ok(Statement::ShowGrants(Some(self.user_spec()?)));
            }
            return Ok(Statement::ShowGrants(None));
        }
        if self.is_kw("CREATE") && (self.is_kw_at(1, "DATABASE") || self.is_kw_at(1, "SCHEMA")) {
            self.advance();
            self.advance();
            if self.is_kw("IF") {
                self.advance();
                self.expect_kw("NOT")?;
                self.expect_kw("EXISTS")?;
            }
            let db = self.ident()?;
            let lit = db.replace('\\', "\\\\").replace('\'', "''");
            let q = db.replace('`', "``").replace('\\', "\\\\").replace('\'', "''");
            return Self::select_sql(&format!(
                "SELECT SCHEMA_NAME AS `Database`, CONCAT('CREATE DATABASE `{q}` /*!40100 DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci */ /*!80016 DEFAULT ENCRYPTION=''N'' */') AS `Create Database` FROM information_schema.SCHEMATA WHERE SCHEMA_NAME = '{lit}'"
            ));
        }
        if self.eat_kw("CREATE") {
            if self.eat_kw("VIEW") {
                return Ok(Statement::ShowCreateView(self.table_name()?));
            }
            if self.eat_kw("SEQUENCE") {
                return Ok(Statement::ShowCreateSequence(self.table_name()?));
            }
            if self.eat_kw("TRIGGER") {
                return Ok(Statement::ShowCreateTrigger(self.table_name()?));
            }
            if self.is_kw("PROCEDURE") || self.is_kw("FUNCTION") {
                let function = self.is_kw("FUNCTION");
                self.advance();
                return Ok(Statement::ShowCreateRoutine { function, name: self.table_name()? });
            }
            self.expect_kw("TABLE")?;
            return Ok(Statement::ShowCreateTable(self.table_name()?));
        }
        if self.eat_kw("COLUMNS") || self.eat_kw("FIELDS") {
            if !self.eat_kw("FROM") {
                self.expect_kw("IN")?;
            }
            let t = self.table_name()?;
            from_db(self)?;
            return Ok(Statement::ShowColumns(t, full));
        }
        if self.eat_kw("INDEX") || self.eat_kw("INDEXES") || self.eat_kw("KEYS") {
            if !self.eat_kw("FROM") {
                self.expect_kw("IN")?;
            }
            let t = self.table_name()?;
            from_db(self)?;
            return Ok(Statement::ShowIndex(t));
        }
        if self.eat_kw("WARNINGS") {
            return Ok(Statement::ShowWarnings);
        }
        if self.eat_kw("PROCESSLIST") {
            return Ok(Statement::ShowProcesslist(full));
        }
        // SHOW TABLE STATUS：information_schema.TABLES から MySQL と同じ列名で返す
        if self.is_kw("TABLE") && self.is_kw_at(1, "STATUS") {
            self.advance();
            self.advance();
            from_db(self)?;
            let sql = "SELECT TABLE_NAME AS Name, ENGINE AS Engine, VERSION AS Version, ROW_FORMAT AS Row_format, \
                TABLE_ROWS AS `Rows`, AVG_ROW_LENGTH AS Avg_row_length, DATA_LENGTH AS Data_length, 0 AS Max_data_length, \
                INDEX_LENGTH AS Index_length, 0 AS Data_free, AUTO_INCREMENT AS `Auto_increment`, CREATE_TIME AS Create_time, \
                UPDATE_TIME AS Update_time, NULL AS Check_time, TABLE_COLLATION AS `Collation`, NULL AS `Checksum`, \
                '' AS Create_options, TABLE_COMMENT AS `Comment` FROM information_schema.TABLES ORDER BY TABLE_NAME";
            let mut p = Parser { toks: tokenize(sql)?, ..Default::default() };
            return Ok(Statement::Select(Box::new(p.select()?)));
        }
        if self.eat_kw("CHANGES") {
            let since = if self.eat_kw("SINCE") { Some(self.uint()?) } else { None };
            return Ok(Statement::ShowChanges(since));
        }
        // SHOW FUNCTION STATUS・SHOW PROCEDURE STATUS（LIKE は名前で絞る）
        if (self.is_kw("FUNCTION") || self.is_kw("PROCEDURE")) && self.is_kw_at(1, "STATUS") {
            let function = self.is_kw("FUNCTION");
            self.advance();
            self.advance();
            let like = if self.eat_kw("LIKE") { Some(self.string()?) } else { None };
            return Ok(Statement::ShowRoutineStatus { function, like });
        }
        if self.eat_kw("STATUS") {
            return Ok(Statement::ShowStatus);
        }
        if self.eat_kw("TRIGGERS") {
            from_db(self)?;
            // LIKE は表の名前で絞る（MySQL と同じ。mysqldump が使う）
            let like = if self.eat_kw("LIKE") { Some(self.string()?) } else { None };
            return Ok(Statement::ShowTriggers(like));
        }
        // SHOW CHARACTER SET・SHOW COLLATION・SHOW ENGINES・SHOW CREATE DATABASE は information_schema から（MySQL と同じ見出し）
        if (self.is_kw("CHARACTER") && self.is_kw_at(1, "SET")) || self.is_kw("CHARSET") {
            // CHARACTER SET（2 語）か CHARSET（1 語）
            if self.eat_kw("CHARACTER") {
                self.advance();
            } else {
                self.eat_kw("CHARSET");
            }
            return Self::select_sql(
                "SELECT CHARACTER_SET_NAME AS `Charset`, DESCRIPTION AS `Description`, DEFAULT_COLLATE_NAME AS `Default collation`, MAXLEN AS `Maxlen` FROM information_schema.CHARACTER_SETS",
            );
        }
        if self.eat_kw("COLLATION") {
            return Self::select_sql(
                "SELECT COLLATION_NAME AS `Collation`, CHARACTER_SET_NAME AS `Charset`, ID AS `Id`, IS_DEFAULT AS `Default`, IS_COMPILED AS `Compiled`, SORTLEN AS `Sortlen`, PAD_ATTRIBUTE AS `Pad_attribute` FROM information_schema.COLLATIONS ORDER BY 1",
            );
        }
        if self.eat_kw("ENGINES") || (self.is_kw("STORAGE") && self.is_kw_at(1, "ENGINES")) {
            if self.eat_kw("STORAGE") {
                self.advance();
            }
            return Self::select_sql(
                "SELECT ENGINE AS `Engine`, SUPPORT AS `Support`, COMMENT AS `Comment`, TRANSACTIONS AS `Transactions`, XA AS `XA`, SAVEPOINTS AS `Savepoints` FROM information_schema.ENGINES",
            );
        }
        if self.eat_kw("ERRORS") || self.eat_kw("PLUGINS") || self.eat_kw("EVENTS")
        {
            // 中身の無い結果を返すだけ
            from_db(self)?;
            return Ok(Statement::Select(Box::new(Parser::empty_select())));
        }
        self.err("TABLES・DATABASES・CREATE TABLE・COLUMNS・INDEX・VARIABLES")
    }

    /// SHOW を SELECT に置き換える
    fn select_sql(sql: &str) -> Result<Statement> {
        let mut p = Parser { toks: tokenize(sql)?, ..Default::default() };
        Ok(Statement::Select(Box::new(p.select()?)))
    }

    /// 0 行を返す SELECT（SHOW WARNINGS など用）
    fn empty_select() -> Select {
        let mut p = Parser { toks: tokenize("SELECT 1 FROM DUAL WHERE FALSE").unwrap(), ..Default::default() };
        p.select().unwrap()
    }

    /// 'name'@'host'・name@host・CURRENT_USER()
    /// u, u, ...
    fn user_list(&mut self) -> Result<Vec<UserSpec>> {
        let mut v = vec![self.user_spec()?];
        while self.eat(&Token::Comma) {
            v.push(self.user_spec()?);
        }
        Ok(v)
    }

    /// GRANT・REVOKE の後が「r, r, ... TO（FROM）」ならロールの並びを読む。違えば読まずに None
    fn role_list_before(&mut self, kw: &str) -> Option<Vec<UserSpec>> {
        let at = self.pos;
        if let Ok(v) = self.user_list()
            && self.eat_kw(kw)
        {
            return Some(v);
        }
        self.pos = at;
        None
    }

    /// SET ROLE・SET DEFAULT ROLE の指定
    fn role_sel(&mut self) -> Result<RoleSel> {
        if self.eat_kw("NONE") {
            return Ok(RoleSel::None);
        }
        if self.eat_kw("DEFAULT") {
            return Ok(RoleSel::Default);
        }
        if self.eat_kw("ALL") {
            if self.eat_kw("EXCEPT") {
                return Ok(RoleSel::AllExcept(self.user_list()?));
            }
            return Ok(RoleSel::All);
        }
        Ok(RoleSel::List(self.user_list()?))
    }

    fn user_spec(&mut self) -> Result<UserSpec> {
        if self.eat_kw("CURRENT_USER") {
            if self.eat(&Token::LParen) {
                self.expect(&Token::RParen)?;
            }
            return Ok(UserSpec { name: String::new(), host: String::new() });
        }
        let name = match self.advance() {
            Token::Str(s) | Token::Ident(s) | Token::QIdent(s) => s,
            t => return syntax_err(format!("ユーザー名が必要ですが '{t}' がありました")),
        };
        // 'name'@'host' は字句では 'name' と @host（@'host'）に分かれる
        let host = match self.peek().clone() {
            Token::UserVar(h) => {
                self.advance();
                h
            }
            _ => "%".to_string(),
        };
        Ok(UserSpec { name, host })
    }

    /// IDENTIFIED [WITH 方式] BY 'パスワード'
    fn opt_identified(&mut self) -> Result<Option<String>> {
        if !self.eat_kw("IDENTIFIED") {
            return Ok(None);
        }
        if self.eat_kw("WITH") {
            self.ident()?;
        }
        self.expect_kw("BY")?;
        Ok(Some(self.string()?))
    }

    fn opt_if_exists_kw(&mut self) {
        if self.is_kw("IF") && self.is_kw_at(1, "EXISTS") {
            self.advance();
            self.advance();
        }
    }

    /// REQUIRE・PASSWORD EXPIRE・ACCOUNT LOCK などは受け取って捨てる
    fn skip_user_options(&mut self) {
        while !matches!(self.peek(), Token::Semi | Token::Eof) {
            self.advance();
        }
    }

    /// SELECT, INSERT, ALL [PRIVILEGES], CREATE VIEW ...
    fn privilege_list(&mut self) -> Result<Vec<String>> {
        let mut v = Vec::new();
        loop {
            let mut words = vec![self.ident()?.to_ascii_uppercase()];
            while let Token::Ident(w) = self.peek().clone() {
                if w.eq_ignore_ascii_case("ON") || w.eq_ignore_ascii_case("TO") || w.eq_ignore_ascii_case("FROM") {
                    break;
                }
                self.advance();
                words.push(w.to_ascii_uppercase());
            }
            let p = words.join(" ");
            // 列ごとの権限：SELECT (a, b) → SELECT(a)・SELECT(b)
            if self.eat(&Token::LParen) {
                if !matches!(p.as_str(), "SELECT" | "INSERT" | "UPDATE" | "REFERENCES") {
                    return syntax_err(format!("列ごとの権限は SELECT・INSERT・UPDATE・REFERENCES だけです（{p}）"));
                }
                for c in self.ident_list()? {
                    v.push(format!("{p}({c})"));
                }
                self.expect(&Token::RParen)?;
                if !self.eat(&Token::Comma) {
                    break;
                }
                continue;
            }
            let p = if p == "ALL PRIVILEGES" { "ALL".to_string() } else { p };
            const KNOWN: &[&str] = &[
                "ALL", "USAGE", "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "DROP", "ALTER", "INDEX", "REFERENCES",
                "CREATE VIEW", "SHOW VIEW", "GRANT OPTION", "CREATE USER", "TRIGGER", "EXECUTE", "PROCESS", "RELOAD",
                "SHOW DATABASES", "LOCK TABLES", "CREATE TEMPORARY TABLES", "EVENT", "CREATE ROUTINE", "ALTER ROUTINE", "FILE",
            ];
            if !KNOWN.contains(&p.as_str()) {
                return syntax_err(format!("権限 {p} はありません"));
            }
            v.push(p);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(v)
    }

    /// *.*・db.*・db.表・表・*
    fn privilege_level(&mut self) -> Result<(String, String)> {
        self.eat_kw("TABLE");
        let first = if self.eat(&Token::Star) { "*".to_string() } else { self.ident()? };
        if self.eat(&Token::Dot) {
            let second = if self.eat(&Token::Star) { "*".to_string() } else { self.ident()? };
            if first == "*" && second != "*" {
                return syntax_err("*.表 の書き方は使えません");
            }
            return Ok((first, second));
        }
        // 表だけ・* だけなら、今のデータベース
        Ok((String::new(), first))
    }

    /// SET @x = 1, autocommit = 0, NAMES utf8mb4 COLLATE x, ...
    fn set_statement(&mut self) -> Result<Statement> {
        // SET ROLE ...・SET DEFAULT ROLE ... TO u, ...
        if self.eat_kw("ROLE") {
            return Ok(Statement::SetRole(self.role_sel()?));
        }
        if self.is_kw("DEFAULT") && self.is_kw_at(1, "ROLE") {
            self.advance();
            self.advance();
            let roles = self.role_sel()?;
            self.expect_kw("TO")?;
            return Ok(Statement::SetDefaultRole { roles, users: self.user_list()? });
        }
        if self.eat_kw("PASSWORD") {
            let user = if self.eat_kw("FOR") { Some(self.user_spec()?) } else { None };
            self.expect(&Token::Eq)?;
            let password = self.string()?;
            return Ok(Statement::SetPassword { user, password });
        }
        let mut items = Vec::new();
        let scoped = (self.is_kw("SESSION") || self.is_kw("GLOBAL") || self.is_kw("LOCAL")) && self.is_kw_at(1, "TRANSACTION");
        if scoped || self.is_kw("TRANSACTION") {
            // SET [SESSION] TRANSACTION ISOLATION LEVEL ...（SESSION が無ければ次のトランザクションだけ）
            if scoped {
                self.advance();
            }
            self.advance();
            loop {
                if self.eat_kw("ISOLATION") {
                    self.expect_kw("LEVEL")?;
                    let level = if self.eat_kw("SERIALIZABLE") {
                        "SERIALIZABLE"
                    } else if self.eat_kw("REPEATABLE") {
                        self.expect_kw("READ")?;
                        "REPEATABLE-READ"
                    } else {
                        self.expect_kw("READ")?;
                        if self.eat_kw("UNCOMMITTED") {
                            "READ-UNCOMMITTED"
                        } else {
                            self.expect_kw("COMMITTED")?;
                            "READ-COMMITTED"
                        }
                    };
                    let var = if scoped { "transaction_isolation" } else { "__next_isolation" };
                    items.push((SetTarget::System(var.into()), Expr::Literal(Value::Text(level.into()))));
                } else if self.eat_kw("READ") {
                    // READ ONLY・READ WRITE は受け取って捨てる
                    if !self.eat_kw("ONLY") {
                        self.expect_kw("WRITE")?;
                    }
                } else {
                    return self.err("ISOLATION LEVEL か READ ONLY・READ WRITE");
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            return Ok(Statement::Set(items));
        }
        loop {
            if self.eat_kw("NAMES") {
                let cs = if matches!(self.peek(), Token::Str(_)) { self.string()? } else { self.ident()? };
                if self.eat_kw("COLLATE") {
                    let co = if matches!(self.peek(), Token::Str(_)) { self.string()? } else { self.ident()? };
                    items.push((SetTarget::System("collation_connection".into()), Expr::Literal(Value::Text(co))));
                }
                items.push((SetTarget::System("names".into()), Expr::Literal(Value::Text(cs))));
            } else if self.is_kw("CHARACTER") && self.is_kw_at(1, "SET") {
                self.advance();
                self.advance();
                let cs = if matches!(self.peek(), Token::Str(_)) { self.string()? } else { self.ident()? };
                items.push((SetTarget::System("names".into()), Expr::Literal(Value::Text(cs))));
            } else {
                let target = match self.advance() {
                    Token::UserVar(v) => SetTarget::User(v),
                    Token::SysVar(v) => SetTarget::System(v),
                    Token::Ident(v) => {
                        let lv = v.to_ascii_lowercase();
                        if matches!(lv.as_str(), "session" | "global" | "local" | "persist") {
                            SetTarget::System(self.ident()?)
                        } else {
                            SetTarget::System(v)
                        }
                    }
                    t => return syntax_err(format!("SET の後に変数が必要ですが '{t}' がありました")),
                };
                if !self.eat(&Token::Eq) {
                    self.expect(&Token::Assign)?;
                }
                // SET x = ON のような書き方
                let e = match self.peek().clone() {
                    Token::Ident(w) if ["ON", "OFF", "DEFAULT"].iter().any(|k| k.eq_ignore_ascii_case(&w)) && matches!(target, SetTarget::System(_)) => {
                        self.advance();
                        Expr::Literal(Value::Text(w.to_ascii_uppercase()))
                    }
                    _ => self.expr()?,
                };
                items.push((target, e));
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::Set(items))
    }

    /// [ORDER BY ...] [LIMIT n]（UPDATE・DELETE 用）
    fn order_limit(&mut self) -> Result<OrderLimit> {
        let order = if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            self.order_list()?
        } else {
            Vec::new()
        };
        let limit = if self.eat_kw("LIMIT") { Some(self.uint()?) } else { None };
        Ok((order, limit))
    }

    fn create_view(&mut self, or_replace: bool) -> Result<Statement> {
        let name = self.table_name()?;
        let columns = if self.eat(&Token::LParen) {
            let c = self.ident_list()?;
            self.expect(&Token::RParen)?;
            Some(c)
        } else {
            None
        };
        self.expect_kw("AS")?;
        let start = self.pos;
        let query = self.select()?;
        // SHOW CREATE VIEW 用に SELECT の部分を文字に戻しておく
        // 元の文字があればそのまま（列の見出しが書いたとおりになる）
        let sql = match self.slice(start, self.pos) {
            Some(t) => t,
            None => self.toks[start..self.pos].iter().map(|t| t.to_string()).collect::<Vec<_>>().join(" "),
        };
        let check_option = self.eat_kw("WITH");
        if check_option {
            self.eat_kw("CASCADED");
            self.eat_kw("LOCAL");
            self.expect_kw("CHECK")?;
            self.expect_kw("OPTION")?;
        }
        Ok(Statement::CreateView { name, columns, query: Box::new(query), sql, or_replace, check_option })
    }

    /// LISTEN の表の名前（* は全部）
    fn listen_names(&mut self) -> Result<Vec<String>> {
        if self.eat(&Token::Star) {
            return Ok(vec!["*".into()]);
        }
        let mut v = Vec::new();
        loop {
            v.push(self.table_name()?);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(v)
    }

    /// LOAD DATA [LOCAL] INFILE 'ファイル' [REPLACE | IGNORE] INTO TABLE 表 [FIELDS ...] [LINES ...] [IGNORE n LINES] [(列, @変数)] [SET ...]
    fn load_data(&mut self) -> Result<Statement> {
        if self.eat_kw("XML") {
            return syntax_err("LOAD XML はまだ使えません");
        }
        self.expect_kw("DATA")?;
        let _ = self.eat_kw("LOW_PRIORITY") || self.eat_kw("CONCURRENT");
        let local = self.eat_kw("LOCAL");
        self.expect_kw("INFILE")?;
        let file = self.string()?;
        let replace = self.eat_kw("REPLACE");
        let ignore = !replace && self.eat_kw("IGNORE");
        self.expect_kw("INTO")?;
        self.expect_kw("TABLE")?;
        let table = self.table_name()?;
        let mut ld = LoadData {
            file,
            local,
            table,
            replace,
            ignore,
            fields_term: "\t".into(),
            enclosed: None,
            escaped: Some('\\'),
            lines_start: String::new(),
            lines_term: "\n".into(),
            skip: 0,
            targets: None,
            set: Vec::new(),
            data: None,
        };
        if self.eat_kw("CHARACTER") {
            self.expect_kw("SET")?;
            let cs = self.ident()?.to_lowercase();
            if !cs.starts_with("utf8") && cs != "binary" {
                return syntax_err(format!("文字コード {cs} のファイルは読めません（UTF-8 にしてください）"));
            }
        } else if self.eat_kw("CHARSET") {
            self.ident()?;
        }
        let one = |s: String, what: &str| -> Result<Option<char>> {
            let mut it = s.chars();
            match (it.next(), it.next()) {
                (None, _) => Ok(None),
                (Some(c), None) => Ok(Some(c)),
                _ => syntax_err(format!("{what} は 1 文字にしてください")),
            }
        };
        if self.eat_kw("FIELDS") || self.eat_kw("COLUMNS") {
            loop {
                if self.eat_kw("TERMINATED") {
                    self.expect_kw("BY")?;
                    ld.fields_term = self.string()?;
                } else if self.is_kw("OPTIONALLY") || self.is_kw("ENCLOSED") {
                    self.eat_kw("OPTIONALLY");
                    self.expect_kw("ENCLOSED")?;
                    self.expect_kw("BY")?;
                    ld.enclosed = one(self.string()?, "ENCLOSED BY")?;
                } else if self.eat_kw("ESCAPED") {
                    self.expect_kw("BY")?;
                    ld.escaped = one(self.string()?, "ESCAPED BY")?;
                } else {
                    break;
                }
            }
        }
        if self.eat_kw("LINES") {
            loop {
                if self.eat_kw("STARTING") {
                    self.expect_kw("BY")?;
                    ld.lines_start = self.string()?;
                } else if self.eat_kw("TERMINATED") {
                    self.expect_kw("BY")?;
                    ld.lines_term = self.string()?;
                } else {
                    break;
                }
            }
        }
        if self.eat_kw("IGNORE") {
            ld.skip = self.uint()?;
            if !self.eat_kw("LINES") {
                self.expect_kw("ROWS")?;
            }
        }
        if self.eat(&Token::LParen) {
            let mut v = Vec::new();
            loop {
                match self.peek().clone() {
                    Token::UserVar(n) => {
                        self.advance();
                        v.push(LoadTarget::Var(n));
                    }
                    _ => v.push(LoadTarget::Column(self.ident()?)),
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            ld.targets = Some(v);
        }
        if self.eat_kw("SET") {
            loop {
                let c = self.ident()?;
                self.expect(&Token::Eq)?;
                ld.set.push((c, self.expr()?));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        crate::loaddata::check_load(&ld)?;
        Ok(Statement::LoadData(Box::new(ld)))
    }

    fn opt_if_not_exists(&mut self) -> Result<bool> {
        if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn create_table(&mut self) -> Result<Statement> {
        let if_not_exists = self.opt_if_not_exists()?;
        let name = self.table_name()?;
        let mut ct = CreateTable {
            name,
            columns: Vec::new(),
            constraints: Vec::new(),
            if_not_exists,
            auto_increment: None,
            comment: None,
            like: None,
            as_select: None,
            no_history: false,
            history_retention: None,
        };
        if self.eat_kw("LIKE") {
            ct.like = Some(self.table_name()?);
            return Ok(Statement::CreateTable(Box::new(ct)));
        }
        if self.peek() == &Token::LParen && !self.columns_then_select() {
            self.advance();
            if self.eat_kw("LIKE") {
                ct.like = Some(self.ident()?);
                self.expect(&Token::RParen)?;
                return Ok(Statement::CreateTable(Box::new(ct)));
            }
            loop {
                if let Some(c) = self.table_constraint()? {
                    ct.constraints.push(c);
                } else {
                    ct.columns.push(self.column_def()?);
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        // 表のオプション（ENGINE=InnoDB など）
        loop {
            self.eat(&Token::Comma);
            if self.eat_kw("AUTO_INCREMENT") {
                self.eat(&Token::Eq);
                ct.auto_increment = Some(self.uint()? as i64);
            } else if self.eat_kw("COMMENT") {
                self.eat(&Token::Eq);
                ct.comment = Some(self.string()?);
            } else if self.eat_kw("HISTORY_RETENTION") {
                ct.history_retention = self.retention()?;
            } else if self.eat_kw("HISTORY") {
                ct.no_history = !self.on_off()?;
            } else if self.eat_kw("DEFAULT") || self.is_kw("ENGINE") || self.is_kw("CHARSET") || self.is_kw("COLLATE")
                || self.is_kw("ROW_FORMAT") || self.is_kw("CHARACTER")
            {
                if self.eat_kw("CHARACTER") {
                    self.expect_kw("SET")?;
                } else {
                    self.advance();
                }
                self.eat(&Token::Eq);
                self.advance();
            } else {
                break;
            }
        }
        if self.eat_kw("AS") || self.at_query() || self.peek() == &Token::LParen {
            ct.as_select = Some(Box::new(self.select()?));
        }
        if ct.columns.is_empty() && ct.like.is_none() && ct.as_select.is_none() {
            return syntax_err("列が 1 つもありません");
        }
        Ok(Statement::CreateTable(Box::new(ct)))
    }

    /// [=] ON / OFF / 1 / 0
    /// HISTORY_RETENTION の値：= 数 [SECOND|MINUTE|HOUR|DAY|WEEK|MONTH|YEAR] | DEFAULT（秒。単位が無ければ秒）
    fn retention(&mut self) -> Result<Option<i64>> {
        self.eat(&Token::Eq);
        if self.eat_kw("DEFAULT") {
            return Ok(None);
        }
        let n = self.uint()? as i64;
        let unit = match self.peek() {
            Token::Ident(s) => match s.to_ascii_uppercase().trim_end_matches('S') {
                "SECOND" => Some(1),
                "MINUTE" => Some(60),
                "HOUR" => Some(3600),
                "DAY" => Some(86_400),
                "WEEK" => Some(7 * 86_400),
                "MONTH" => Some(30 * 86_400),
                "YEAR" => Some(365 * 86_400),
                _ => None,
            },
            _ => None,
        };
        if unit.is_some() {
            self.advance();
        }
        Ok(Some(n.saturating_mul(unit.unwrap_or(1))))
    }

    fn on_off(&mut self) -> Result<bool> {
        self.eat(&Token::Eq);
        match self.advance() {
            Token::Int(1) => Ok(true),
            Token::Int(0) => Ok(false),
            Token::Ident(s) if s.eq_ignore_ascii_case("ON") => Ok(true),
            Token::Ident(s) if s.eq_ignore_ascii_case("OFF") => Ok(false),
            t => syntax_err(format!("ON か OFF が必要ですが '{t}' がありました")),
        }
    }

    fn string(&mut self) -> Result<String> {
        match self.advance() {
            Token::Str(s) => Ok(s),
            t => syntax_err(format!("文字列が必要ですが '{t}' がありました")),
        }
    }

    /// (列, 列, ...)。長さの指定 col(10) や ASC・DESC は受け取って捨てる
    fn index_columns(&mut self) -> Result<Vec<String>> {
        self.expect(&Token::LParen)?;
        let mut v = Vec::new();
        loop {
            // 前の部分の長さ・DESC は名前に印として付ける（catalog::split_index_col で分ける）
            let mut name = self.ident()?;
            let mut len = 0;
            if self.eat(&Token::LParen) {
                len = self.uint()?;
                self.expect(&Token::RParen)?;
            }
            let desc = !self.eat_kw("ASC") && self.eat_kw("DESC");
            if len > 0 || desc {
                name = format!("{name}\u{1}{len}\u{1}{}", if desc { "D" } else { "" });
            }
            v.push(name);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(v)
    }

    fn ref_action(&mut self) -> Result<RefAction> {
        if self.eat_kw("CASCADE") {
            Ok(RefAction::Cascade)
        } else if self.eat_kw("RESTRICT") {
            Ok(RefAction::Restrict)
        } else if self.eat_kw("SET") {
            if self.eat_kw("DEFAULT") {
                return syntax_err("ON DELETE SET DEFAULT は使えません（MySQL と同じ）");
            }
            self.expect_kw("NULL")?;
            Ok(RefAction::SetNull)
        } else {
            self.expect_kw("NO")?;
            self.expect_kw("ACTION")?;
            Ok(RefAction::NoAction)
        }
    }

    /// REFERENCES 表 (列, ...) [ON DELETE ...] [ON UPDATE ...]
    fn references(&mut self) -> Result<FkRef> {
        let table = self.table_name()?;
        let columns: Vec<String> = self.index_columns()?.iter().map(|c| crate::catalog::split_index_col(c).0.to_string()).collect();
        let mut r = FkRef {
            table,
            columns,
            on_delete: RefAction::NoAction,
            on_update: RefAction::NoAction,
        };
        if self.eat_kw("MATCH") {
            self.ident()?;
        }
        while self.is_kw("ON") && (self.is_kw_at(1, "DELETE") || self.is_kw_at(1, "UPDATE")) {
            self.advance();
            if self.eat_kw("DELETE") {
                r.on_delete = self.ref_action()?;
            } else {
                self.advance();
                r.on_update = self.ref_action()?;
            }
        }
        Ok(r)
    }

    /// 表の制約なら読む（列の定義なら None で何も読まない）
    fn table_constraint(&mut self) -> Result<Option<TableConstraint>> {
        let mut name = None;
        if self.is_kw("CONSTRAINT") {
            self.advance();
            if !(self.is_kw("PRIMARY") || self.is_kw("UNIQUE") || self.is_kw("FOREIGN") || self.is_kw("CHECK")) {
                name = Some(self.ident()?);
            }
        } else if !((self.is_kw("PRIMARY") && self.is_kw_at(1, "KEY"))
            || (self.is_kw("UNIQUE") && !matches!(self.peek_at(1), Token::Ident(s) if DataType_like(s)))
            || ((self.is_kw("KEY") || self.is_kw("INDEX")) && !matches!(self.peek_at(1), Token::Ident(s) if DataType_like(s)))
            || (self.is_kw("FOREIGN") && self.is_kw_at(1, "KEY"))
            || (self.is_kw("CHECK") && self.peek_at(1) == &Token::LParen)
            || ((self.is_kw("FULLTEXT") || self.is_kw("SPATIAL")) && !matches!(self.peek_at(1), Token::Ident(s) if DataType_like(s))))
        {
            return Ok(None);
        }
        let kind = if self.eat_kw("PRIMARY") {
            self.expect_kw("KEY")?;
            ConstraintKind::PrimaryKey(self.index_columns()?)
        } else if self.eat_kw("UNIQUE") {
            if !self.eat_kw("KEY") {
                self.eat_kw("INDEX");
            }
            let index = if self.peek() != &Token::LParen { Some(self.ident()?) } else { None };
            ConstraintKind::Unique {
                index,
                columns: self.index_columns()?,
            }
        } else if self.eat_kw("KEY") || self.eat_kw("INDEX") {
            let index = if self.peek() != &Token::LParen { Some(self.ident()?) } else { None };
            ConstraintKind::Index {
                index,
                columns: self.index_columns()?,
            }
        } else if self.eat_kw("FULLTEXT") {
            if !self.eat_kw("KEY") {
                self.eat_kw("INDEX");
            }
            let index = if self.peek() != &Token::LParen { Some(self.ident()?) } else { None };
            let columns = self.index_columns()?;
            // WITH PARSER ngram は受け付ける（KuraSQL はいつも かな・漢字を 2 文字ずつに切る）
            if self.eat_kw("WITH") {
                self.expect_kw("PARSER")?;
                self.ident()?;
            }
            ConstraintKind::Fulltext { index, columns }
        } else if self.eat_kw("SPATIAL") {
            return syntax_err("SPATIAL インデックスはまだ使えません");
        } else if self.eat_kw("FOREIGN") {
            self.expect_kw("KEY")?;
            if self.peek() != &Token::LParen {
                let n = self.ident()?;
                name.get_or_insert(n);
            }
            let columns = self.index_columns()?;
            self.expect_kw("REFERENCES")?;
            ConstraintKind::ForeignKey {
                columns,
                refs: self.references()?,
            }
        } else {
            self.expect_kw("CHECK")?;
            self.expect(&Token::LParen)?;
            let e = self.expr()?;
            self.expect(&Token::RParen)?;
            self.eat_kw("ENFORCED");
            ConstraintKind::Check(e)
        };
        // USING BTREE などは捨てる
        if self.eat_kw("USING") {
            self.ident()?;
        }
        if self.eat_kw("COMMENT") {
            self.string()?;
        }
        Ok(Some(TableConstraint { name, kind }))
    }

    /// 列の定義：名前 型 [NOT NULL] [DEFAULT x] [AUTO_INCREMENT] [PRIMARY KEY] ...
    fn column_def(&mut self) -> Result<ColumnDef> {
        let name = self.ident()?;
        let (ty, info) = self.column_type()?;
        let mut c = ColumnDef::new(name, ty, info);
        loop {
            if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                c.primary_key = true;
                c.not_null = true;
            } else if self.is_kw("NOT") && self.is_kw_at(1, "NULL") {
                self.advance();
                self.advance();
                c.not_null = true;
            } else if self.eat_kw("NULL") {
            } else if self.eat_kw("DEFAULT") {
                c.default = Some(self.unary()?);
            } else if self.eat_kw("AUTO_INCREMENT") {
                c.auto_increment = true;
            } else if self.eat_kw("UNIQUE") {
                self.eat_kw("KEY");
                c.unique = true;
            } else if self.eat_kw("KEY") {
                c.primary_key = true;
                c.not_null = true;
            } else if self.eat_kw("ON") {
                self.expect_kw("UPDATE")?;
                c.on_update = Some(self.unary()?);
            } else if self.eat_kw("COMMENT") {
                c.comment = Some(self.string()?);
            } else if self.eat_kw("COLLATE") {
                self.ident()?;
            } else if self.eat_kw("CHECK") {
                self.expect(&Token::LParen)?;
                c.check = Some(self.expr()?);
                self.expect(&Token::RParen)?;
            } else if self.eat_kw("REFERENCES") {
                c.references = Some(self.references()?);
            } else if self.eat_kw("CONSTRAINT") {
                self.ident()?;
            } else if self.eat_kw("VISIBLE") || self.eat_kw("INVISIBLE") || self.eat_kw("SIGNED") {
            } else if self.is_kw("GENERATED") || (self.is_kw("AS") && self.peek_at(1) == &Token::LParen) {
                // [GENERATED ALWAYS] AS (式) [VIRTUAL | STORED]
                if self.eat_kw("GENERATED") {
                    self.expect_kw("ALWAYS")?;
                }
                self.expect_kw("AS")?;
                self.expect(&Token::LParen)?;
                let e = self.expr()?;
                self.expect(&Token::RParen)?;
                let stored = if self.eat_kw("STORED") || self.eat_kw("PERSISTENT") {
                    true
                } else {
                    self.eat_kw("VIRTUAL");
                    false
                };
                c.generated = Some((e, stored));
            } else {
                break;
            }
        }
        Ok(c)
    }

    fn column_pos(&mut self) -> Result<ColumnPos> {
        if self.eat_kw("FIRST") {
            Ok(ColumnPos::First)
        } else if self.eat_kw("AFTER") {
            Ok(ColumnPos::After(self.ident()?))
        } else {
            Ok(ColumnPos::End)
        }
    }

    fn alter_table(&mut self) -> Result<Statement> {
        let table = self.table_name()?;
        // DISABLE KEYS・ENABLE KEYS（mysqldump の出力にある）は何もしない
        if (self.is_kw("DISABLE") || self.is_kw("ENABLE")) && self.is_kw_at(1, "KEYS") {
            self.advance();
            self.advance();
            return Ok(Statement::Set(Vec::new()));
        }
        let mut actions = Vec::new();
        loop {
            let a = if self.eat_kw("ADD") {
                if let Some(c) = self.table_constraint()? {
                    AlterAction::AddConstraint(c)
                } else {
                    self.eat_kw("COLUMN");
                    if self.eat(&Token::LParen) {
                        // ADD (列, 列, ...)：最後に順に足す
                        loop {
                            let def = self.column_def()?;
                            actions.push(AlterAction::AddColumn(def, ColumnPos::End));
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                        continue;
                    }
                    let def = self.column_def()?;
                    AlterAction::AddColumn(def, self.column_pos()?)
                }
            } else if self.eat_kw("DROP") {
                if self.eat_kw("PRIMARY") {
                    self.expect_kw("KEY")?;
                    AlterAction::DropPrimaryKey
                } else if self.eat_kw("INDEX") || self.eat_kw("KEY") {
                    AlterAction::DropIndex(self.ident()?)
                } else if self.eat_kw("FOREIGN") {
                    self.expect_kw("KEY")?;
                    AlterAction::DropForeignKey(self.ident()?)
                } else if self.eat_kw("CHECK") {
                    AlterAction::DropCheck(self.ident()?)
                } else if self.eat_kw("CONSTRAINT") {
                    AlterAction::DropConstraint(self.ident()?)
                } else {
                    self.eat_kw("COLUMN");
                    AlterAction::DropColumn(self.ident()?)
                }
            } else if self.eat_kw("MODIFY") {
                self.eat_kw("COLUMN");
                let def = self.column_def()?;
                let old = def.name.clone();
                AlterAction::ChangeColumn(old, def, self.column_pos()?)
            } else if self.eat_kw("CHANGE") {
                self.eat_kw("COLUMN");
                let old = self.ident()?;
                let def = self.column_def()?;
                AlterAction::ChangeColumn(old, def, self.column_pos()?)
            } else if self.eat_kw("RENAME") {
                if self.eat_kw("COLUMN") {
                    let a = self.ident()?;
                    self.expect_kw("TO")?;
                    AlterAction::RenameColumn(a, self.ident()?)
                } else if self.eat_kw("INDEX") || self.eat_kw("KEY") {
                    let a = self.ident()?;
                    self.expect_kw("TO")?;
                    AlterAction::RenameIndex(a, self.ident()?)
                } else {
                    if !self.eat_kw("TO") {
                        self.eat_kw("AS");
                    }
                    AlterAction::RenameTable(self.ident()?)
                }
            } else if self.eat_kw("ALTER") {
                self.eat_kw("COLUMN");
                let col = self.ident()?;
                if self.eat_kw("SET") {
                    self.expect_kw("DEFAULT")?;
                    AlterAction::SetDefault(col, Some(self.unary()?))
                } else {
                    self.expect_kw("DROP")?;
                    self.expect_kw("DEFAULT")?;
                    AlterAction::SetDefault(col, None)
                }
            } else if self.eat_kw("AUTO_INCREMENT") {
                self.eat(&Token::Eq);
                AlterAction::AutoIncrement(self.uint()? as i64)
            } else if self.eat_kw("COMMENT") {
                self.eat(&Token::Eq);
                AlterAction::Comment(self.string()?)
            } else if self.eat_kw("HISTORY_RETENTION") {
                AlterAction::HistoryRetention(self.retention()?)
            } else if self.eat_kw("HISTORY") {
                AlterAction::History(self.on_off()?)
            } else if self.is_kw("ENGINE") || self.is_kw("CHARSET") || self.is_kw("COLLATE") || self.is_kw("ROW_FORMAT") || self.is_kw("DEFAULT") || self.is_kw("CONVERT") {
                // 受け取って捨てる
                while !matches!(self.peek(), Token::Comma | Token::Semi | Token::Eof) {
                    self.advance();
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
                continue;
            } else {
                return self.err("ADD・DROP・MODIFY・CHANGE・RENAME・ALTER");
            };
            actions.push(a);
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(Statement::AlterTable { table, actions })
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
        if self.eat_kw("USING") {
            self.ident()?;
        }
        self.expect_kw("ON")?;
        let table = self.table_name()?;
        let columns = self.index_columns()?;
        if self.eat_kw("USING") {
            self.ident()?;
        }
        Ok(Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
        })
    }

    fn insert(&mut self, replace: bool, ignore: bool) -> Result<Statement> {
        let table = self.table_name()?;
        let mut ins = Insert { table, columns: None, source: InsertSource::Values(Vec::new()), replace, ignore, on_dup: None };
        let mut alias = None;
        if self.eat_kw("SET") {
            // INSERT INTO t SET a = 1, b = 2
            let mut cols = Vec::new();
            let mut row = Vec::new();
            loop {
                cols.push(self.ident()?);
                self.expect(&Token::Eq)?;
                row.push(self.expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            ins.columns = Some(cols);
            ins.source = InsertSource::Values(vec![row]);
        } else {
            if self.peek() == &Token::LParen && !self.columns_then_select() {
                self.advance();
                let mut cs = Vec::new();
                if !self.eat(&Token::RParen) {
                    loop {
                        cs.push(self.ident()?);
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                    }
                    self.expect(&Token::RParen)?;
                }
                ins.columns = Some(cs);
            }
            if self.at_query() || self.peek() == &Token::LParen {
                ins.source = InsertSource::Select(Box::new(self.select()?));
            } else {
                if !self.eat_kw("VALUES") && !self.eat_kw("VALUE") {
                    if self.eat_kw("DEFAULT") {
                        self.expect_kw("VALUES")?;
                        ins.columns = Some(Vec::new());
                        ins.source = InsertSource::Values(vec![vec![]]);
                        return self.on_duplicate(ins, None);
                    }
                    return self.err("VALUES か SELECT");
                }
                let mut rows = Vec::new();
                loop {
                    self.eat_kw("ROW");
                    self.expect(&Token::LParen)?;
                    let mut row = Vec::new();
                    if !self.eat(&Token::RParen) {
                        loop {
                            row.push(self.expr()?);
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                    }
                    rows.push(row);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                ins.source = InsertSource::Values(rows);
                // VALUES (...) AS new
                if self.is_kw("AS") {
                    self.advance();
                    alias = Some(self.ident()?);
                    if self.peek() == &Token::LParen {
                        return syntax_err("AS 別名 (列, ...) の書き方はまだ使えません");
                    }
                }
            }
        }
        self.on_duplicate(ins, alias)
    }

    fn on_duplicate(&mut self, mut ins: Insert, alias: Option<String>) -> Result<Statement> {
        if self.eat_kw("ON") {
            self.expect_kw("DUPLICATE")?;
            self.expect_kw("KEY")?;
            self.expect_kw("UPDATE")?;
            let mut assigns = Vec::new();
            loop {
                let mut c = self.ident()?;
                if self.eat(&Token::Dot) {
                    c = self.ident()?;
                }
                self.expect(&Token::Eq)?;
                assigns.push((c, self.expr()?));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            ins.on_dup = Some((alias, assigns));
        }
        Ok(Statement::Insert(Box::new(ins)))
    }

    fn at_query(&self) -> bool {
        self.is_kw("SELECT") || self.is_kw("WITH")
    }

    /// WITH の後の [RECURSIVE] 名前 [(列)] AS (SELECT ...), ...（同じ名前は MySQL と同じくエラー）
    fn cte_list(&mut self) -> Result<(Vec<Cte>, bool)> {
        let recursive = self.eat_kw("RECURSIVE");
        let mut with: Vec<Cte> = Vec::new();
        loop {
            let name = self.ident()?;
            if with.iter().any(|c| c.name.eq_ignore_ascii_case(&name)) {
                return Err(crate::error::DbError::Exec(format!("Not unique table/alias: '{name}'（WITH の名前 {name} が重なっています）")));
            }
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
            with.push(Cte { name, columns, query });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok((with, recursive))
    }

    /// SELECT 文全体（WITH・UNION・ORDER BY・LIMIT を含む）
    fn select(&mut self) -> Result<Select> {
        self.depth += 1;
        let r = self.select_inner();
        self.depth -= 1;
        let mut s = r?;
        if self.depth == 0 {
            s.into = self.into.take().unwrap_or_default();
        }
        Ok(s)
    }

    /// CREATE TRIGGER の後
    fn create_trigger(&mut self) -> Result<Statement> {
        let if_not_exists = self.opt_if_not_exists()?;
        let name = self.table_name()?;
        let timing = if self.eat_kw("BEFORE") {
            "BEFORE"
        } else {
            self.expect_kw("AFTER")?;
            "AFTER"
        };
        let event = if self.eat_kw("INSERT") {
            "INSERT"
        } else if self.eat_kw("UPDATE") {
            "UPDATE"
        } else {
            self.expect_kw("DELETE")?;
            "DELETE"
        };
        self.expect_kw("ON")?;
        let table = self.table_name()?;
        self.expect_kw("FOR")?;
        self.expect_kw("EACH")?;
        self.expect_kw("ROW")?;
        let order = if self.eat_kw("FOLLOWS") {
            Some((true, self.ident()?))
        } else if self.eat_kw("PRECEDES") {
            Some((false, self.ident()?))
        } else {
            None
        };
        let from = self.pos;
        self.routine_depth += 1;
        let body = self.routine_stmt();
        self.routine_depth -= 1;
        let body = vec![body?];
        let body_text = self.slice(from, self.pos).unwrap_or_default();
        Ok(Statement::CreateTrigger(Box::new(CreateTrigger {
            name,
            if_not_exists,
            timing: timing.into(),
            event: event.into(),
            table,
            order,
            body,
            body_text,
        })))
    }

    /// 複合文の中の文を 1 つ（後ろの ; は読まない）
    fn routine_stmt(&mut self) -> Result<PStmt> {
        let label = if matches!(self.peek(), Token::Ident(_) | Token::QIdent(_)) && self.peek_at(1) == &Token::Colon {
            let l = self.ident()?;
            self.advance();
            Some(l)
        } else {
            None
        };
        if self.eat_kw("BEGIN") {
            let body = self.routine_list(&["END"])?;
            self.expect_kw("END")?;
            self.end_label(&label);
            return Ok(PStmt::Block { label, body });
        }
        if self.eat_kw("WHILE") {
            let cond = self.expr()?;
            self.expect_kw("DO")?;
            let body = self.routine_list(&["END"])?;
            self.expect_kw("END")?;
            self.expect_kw("WHILE")?;
            self.end_label(&label);
            return Ok(PStmt::While { label, cond, body });
        }
        if self.eat_kw("REPEAT") {
            let body = self.routine_list(&["UNTIL"])?;
            self.expect_kw("UNTIL")?;
            let until = self.expr()?;
            self.expect_kw("END")?;
            self.expect_kw("REPEAT")?;
            self.end_label(&label);
            return Ok(PStmt::Repeat { label, body, until });
        }
        if self.eat_kw("LOOP") {
            let body = self.routine_list(&["END"])?;
            self.expect_kw("END")?;
            self.expect_kw("LOOP")?;
            self.end_label(&label);
            return Ok(PStmt::Loop { label, body });
        }
        if label.is_some() {
            return self.err("BEGIN・WHILE・REPEAT・LOOP");
        }
        if self.eat_kw("DECLARE") {
            if self.is_kw("CONTINUE") || self.is_kw("EXIT") || self.is_kw("UNDO") {
                if self.eat_kw("UNDO") {
                    return Err(DbError::Exec("UNDO のハンドラーには対応していません（MySQL も同じ）".into()));
                }
                let exit = self.eat_kw("EXIT");
                if !exit {
                    self.expect_kw("CONTINUE")?;
                }
                self.expect_kw("HANDLER")?;
                self.expect_kw("FOR")?;
                let mut conds = vec![self.handler_cond()?];
                while self.eat(&Token::Comma) {
                    conds.push(self.handler_cond()?);
                }
                let body = Box::new(self.routine_stmt()?);
                return Ok(PStmt::Handler { exit, conds, body });
            }
            if self.is_kw_at(1, "CONDITION") {
                let name = self.ident()?;
                self.advance();
                self.expect_kw("FOR")?;
                let cond = self.handler_cond()?;
                return Ok(PStmt::Condition { name, cond });
            }
            if self.is_kw_at(1, "CURSOR") {
                let name = self.ident()?;
                self.advance();
                self.expect_kw("FOR")?;
                let query = Box::new(self.select()?);
                return Ok(PStmt::Cursor { name, query });
            }
            let mut names = vec![self.ident()?];
            while self.eat(&Token::Comma) {
                names.push(self.ident()?);
            }
            let ty = Some(self.column_type()?.0);
            let default = if self.eat_kw("DEFAULT") { Some(self.expr()?) } else { None };
            return Ok(PStmt::Declare { names, ty, default });
        }
        if self.eat_kw("SET") {
            let mut v = Vec::new();
            loop {
                let target = match self.peek().clone() {
                    Token::UserVar(u) => {
                        self.advance();
                        RTarget::User(u)
                    }
                    Token::SysVar(s) => {
                        self.advance();
                        RTarget::System(s)
                    }
                    _ if (self.is_kw("NEW") || self.is_kw("OLD")) && self.peek_at(1) == &Token::Dot => {
                        let new = self.is_kw("NEW");
                        self.advance();
                        self.advance();
                        let c = self.ident()?;
                        if new {
                            RTarget::New(c)
                        } else {
                            RTarget::Old(c)
                        }
                    }
                    _ if self.eat_kw("GLOBAL") || self.eat_kw("SESSION") || self.eat_kw("LOCAL") => RTarget::System(self.ident()?),
                    _ => RTarget::Name(self.ident()?),
                };
                if !self.eat(&Token::Eq) {
                    self.expect(&Token::Assign)?;
                }
                v.push((target, self.expr()?));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            return Ok(PStmt::Set(v));
        }
        if self.eat_kw("IF") {
            let mut branches = Vec::new();
            let cond = self.expr()?;
            self.expect_kw("THEN")?;
            branches.push((cond, self.routine_list(&["ELSEIF", "ELSE", "END"])?));
            while self.eat_kw("ELSEIF") {
                let cond = self.expr()?;
                self.expect_kw("THEN")?;
                branches.push((cond, self.routine_list(&["ELSEIF", "ELSE", "END"])?));
            }
            let else_ = if self.eat_kw("ELSE") { Some(self.routine_list(&["END"])?) } else { None };
            self.expect_kw("END")?;
            self.expect_kw("IF")?;
            return Ok(PStmt::If { branches, else_ });
        }
        if self.eat_kw("CASE") {
            let operand = if self.is_kw("WHEN") { None } else { Some(self.expr()?) };
            let mut whens = Vec::new();
            while self.eat_kw("WHEN") {
                let w = self.expr()?;
                self.expect_kw("THEN")?;
                whens.push((w, self.routine_list(&["WHEN", "ELSE", "END"])?));
            }
            let else_ = if self.eat_kw("ELSE") { Some(self.routine_list(&["END"])?) } else { None };
            self.expect_kw("END")?;
            self.expect_kw("CASE")?;
            return Ok(PStmt::Case { operand, whens, else_ });
        }
        if self.eat_kw("LEAVE") {
            return Ok(PStmt::Leave(self.ident()?));
        }
        if self.eat_kw("RETURN") {
            return Ok(PStmt::Return(self.expr()?));
        }
        if self.eat_kw("OPEN") {
            return Ok(PStmt::Open(self.ident()?));
        }
        if self.eat_kw("CLOSE") {
            return Ok(PStmt::Close(self.ident()?));
        }
        if self.eat_kw("FETCH") {
            if self.eat_kw("NEXT") {
                self.expect_kw("FROM")?;
            } else {
                self.eat_kw("FROM");
            }
            let name = self.ident()?;
            self.expect_kw("INTO")?;
            let mut into = vec![self.ident()?];
            while self.eat(&Token::Comma) {
                into.push(self.ident()?);
            }
            return Ok(PStmt::Fetch { name, into });
        }
        if self.eat_kw("ITERATE") {
            return Ok(PStmt::Iterate(self.ident()?));
        }
        if self.eat_kw("SIGNAL") {
            self.expect_kw("SQLSTATE")?;
            self.eat_kw("VALUE");
            let state = self.string()?;
            let (mut message, mut errno) = (None, None);
            if self.eat_kw("SET") {
                loop {
                    if self.eat_kw("MESSAGE_TEXT") {
                        self.expect(&Token::Eq)?;
                        message = Some(self.expr()?);
                    } else if self.eat_kw("MYSQL_ERRNO") {
                        self.expect(&Token::Eq)?;
                        errno = Some(self.expr()?);
                    } else {
                        // CLASS_ORIGIN などは受け取って捨てる
                        self.ident()?;
                        self.expect(&Token::Eq)?;
                        self.expr()?;
                    }
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            return Ok(PStmt::Signal { state, message, errno });
        }
        Ok(PStmt::Sql(Box::new(self.statement()?)))
    }

    /// ハンドラー・CONDITION の状態
    fn handler_cond(&mut self) -> Result<HandlerCond> {
        if self.eat_kw("SQLEXCEPTION") {
            return Ok(HandlerCond::SqlException);
        }
        if self.eat_kw("SQLWARNING") {
            return Ok(HandlerCond::SqlWarning);
        }
        if self.is_kw("NOT") && self.is_kw_at(1, "FOUND") {
            self.advance();
            self.advance();
            return Ok(HandlerCond::NotFound);
        }
        if self.eat_kw("SQLSTATE") {
            self.eat_kw("VALUE");
            return Ok(HandlerCond::SqlState(self.string()?));
        }
        if let Token::Int(n) = self.peek().clone() {
            self.advance();
            return Ok(HandlerCond::Errno(n.clamp(0, 65535) as u16));
        }
        Ok(HandlerCond::Named(self.ident()?))
    }

    /// CREATE PROCEDURE・CREATE FUNCTION の後
    fn create_routine(&mut self, function: bool) -> Result<Statement> {
        let if_not_exists = self.opt_if_not_exists()?;
        let name = self.table_name()?;
        self.expect(&Token::LParen)?;
        let pstart = self.pos;
        let mut params = Vec::new();
        if self.peek() != &Token::RParen {
            loop {
                let mut mode = "IN";
                if !function && matches!(self.peek_at(1), Token::Ident(_) | Token::QIdent(_)) {
                    for m in ["INOUT", "OUT", "IN"] {
                        if self.eat_kw(m) {
                            mode = m;
                            break;
                        }
                    }
                }
                let pname = self.ident()?;
                let (ty, info) = self.column_type()?;
                params.push(RoutineParam { name: pname, mode: mode.into(), ty, info });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let params_text = self.slice(pstart, self.pos).unwrap_or_default();
        self.expect(&Token::RParen)?;
        let returns = if function {
            self.expect_kw("RETURNS")?;
            Some(self.column_type()?)
        } else {
            None
        };
        let mut characteristics = Vec::new();
        let mut comment = String::new();
        loop {
            let from = self.pos;
            if self.eat_kw("COMMENT") {
                comment = self.string()?;
            } else if self.eat_kw("LANGUAGE") {
                self.expect_kw("SQL")?;
            } else if self.is_kw("NOT") && self.is_kw_at(1, "DETERMINISTIC") {
                self.advance();
                self.advance();
            } else if self.eat_kw("DETERMINISTIC") {
            } else if self.eat_kw("CONTAINS") {
                self.expect_kw("SQL")?;
            } else if self.is_kw("NO") && self.is_kw_at(1, "SQL") {
                self.advance();
                self.advance();
            } else if self.eat_kw("READS") || self.eat_kw("MODIFIES") {
                self.expect_kw("SQL")?;
                self.expect_kw("DATA")?;
            } else if self.is_kw("SQL") && self.is_kw_at(1, "SECURITY") {
                self.advance();
                self.advance();
                self.ident()?;
            } else {
                break;
            }
            characteristics.push(self.slice(from, self.pos).unwrap_or_default());
        }
        let from = self.pos;
        self.routine_depth += 1;
        let body = self.routine_stmt();
        self.routine_depth -= 1;
        let body = vec![body?];
        let body_text = self.slice(from, self.pos).unwrap_or_default();
        Ok(Statement::CreateRoutine(Box::new(CreateRoutine {
            name,
            function,
            if_not_exists,
            params,
            returns,
            characteristics,
            comment,
            body,
            params_text,
            body_text,
        })))
    }

    /// 複合文の中の文を、stops のどれかの語まで（それぞれ ; で終わる）
    fn routine_list(&mut self, stops: &[&str]) -> Result<Vec<PStmt>> {
        let mut v = Vec::new();
        while !stops.iter().any(|k| self.is_kw(k)) {
            if self.peek() == &Token::Eof {
                return self.err(stops[0]);
            }
            v.push(self.routine_stmt()?);
            self.expect(&Token::Semi)?;
        }
        Ok(v)
    }

    /// END の後のラベル（書いてあれば読む）
    fn end_label(&mut self, label: &Option<String>) {
        if let (Some(l), Token::Ident(s) | Token::QIdent(s)) = (label, self.peek().clone())
            && s.eq_ignore_ascii_case(l)
        {
            self.advance();
        }
    }

    /// INTO @変数, ...（選ぶ列の後か、文の終わり）。INTO OUTFILE・DUMPFILE には対応していない
    fn select_into_vars(&mut self) -> Result<()> {
        if self.depth != 1 {
            return Err(DbError::Exec("Misplaced INTO clause, INTO is not allowed inside subqueries, and must be placed at end of UNION clauses.（INTO はいちばん外側の SELECT にだけ書けます）".into()));
        }
        if self.into.is_some() {
            return self.err("INTO は 1 つだけ");
        }
        self.expect_kw("INTO")?;
        if self.is_kw("OUTFILE") || self.is_kw("DUMPFILE") {
            return Err(DbError::Exec("SELECT ... INTO OUTFILE・DUMPFILE には対応していません（結果はクライアントで保存してください）".into()));
        }
        // @変数 は「@名前」、複合文の中の DECLARE した変数は「名前」で持つ
        let mut vars = Vec::new();
        loop {
            match self.peek().clone() {
                Token::UserVar(v) => {
                    self.advance();
                    vars.push(format!("@{v}"));
                }
                Token::Ident(_) | Token::QIdent(_) if self.routine_depth > 0 => vars.push(self.ident()?),
                _ => return self.err("@変数"),
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.into = Some(vars);
        Ok(())
    }

    fn select_inner(&mut self) -> Result<Select> {
        let (with, recursive) = if self.eat_kw("WITH") { self.cte_list()? } else { (Vec::new(), false) };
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
        // INTO は FOR UPDATE の前にも後にも書ける
        if self.is_kw("INTO") && self.depth == 1 {
            self.select_into_vars()?;
        }
        // FOR UPDATE・FOR SHARE・LOCK IN SHARE MODE
        if self.is_kw("FOR") && (self.is_kw_at(1, "UPDATE") || self.is_kw_at(1, "SHARE")) {
            first.share = self.is_kw_at(1, "SHARE");
            self.advance();
            self.advance();
            if self.eat_kw("OF") {
                self.ident_list()?;
            }
            if !self.eat_kw("NOWAIT") && self.eat_kw("SKIP") {
                self.expect_kw("LOCKED")?;
            }
            first.locking = true;
        } else if self.is_kw("LOCK") && self.is_kw_at(1, "IN") {
            self.advance();
            self.advance();
            self.expect_kw("SHARE")?;
            self.expect_kw("MODE")?;
            first.locking = true;
            first.share = true;
        }
        if self.is_kw("INTO") && self.depth == 1 && self.into.is_none() {
            self.select_into_vars()?;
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
        // ヒント：MAX_EXECUTION_TIME(ミリ秒) だけ使う（ほかは受け付けて無視）
        let mut max_time = None;
        if let Token::Hint(h) = self.peek().clone() {
            self.advance();
            let up = h.to_ascii_uppercase();
            if let Some(p) = up.find("MAX_EXECUTION_TIME") {
                let rest = up[p + "MAX_EXECUTION_TIME".len()..].trim_start();
                if let Some(r) = rest.strip_prefix('(') {
                    let digits: String = r.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
                    max_time = digits.parse::<u64>().ok();
                }
            }
        }
        // DISTINCT・ALL と、結果に関係しない修飾語（SQL_NO_CACHE など。mysqldump が使う）
        let mut distinct = false;
        let mut calc_found_rows = false;
        loop {
            if self.eat_kw("DISTINCT") || self.eat_kw("DISTINCTROW") {
                distinct = true;
            } else if !(self.eat_kw("ALL")
                || ["SQL_NO_CACHE", "SQL_CACHE", "HIGH_PRIORITY", "STRAIGHT_JOIN", "SQL_SMALL_RESULT", "SQL_BIG_RESULT", "SQL_BUFFER_RESULT"]
                    .iter()
                    .any(|k| self.eat_kw(k)))
                && !{
                    // SQL_CALC_FOUND_ROWS：LIMIT を外した件数を FOUND_ROWS() で返す
                    let c = self.eat_kw("SQL_CALC_FOUND_ROWS");
                    calc_found_rows |= c;
                    c
                }
            {
                break;
            }
        }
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
                let from = self.pos;
                let expr = self.expr()?;
                let mut alias = self.opt_alias()?;
                if alias.is_none() {
                    alias = self.written_header(&expr, from);
                }
                items.push(SelectItem::Expr { expr, alias });
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        // SELECT 列 INTO @変数 FROM ...
        if self.is_kw("INTO") {
            self.select_into_vars()?;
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
        // GROUP BY ... WITH ROLLUP
        let rollup = !group_by.is_empty() && self.is_kw("WITH") && self.is_kw_at(1, "ROLLUP");
        if rollup {
            self.advance();
            self.advance();
        }
        let having = if self.eat_kw("HAVING") { Some(self.expr()?) } else { None };
        let mut windows = Vec::new();
        if self.eat_kw("WINDOW") {
            loop {
                let name = self.ident()?;
                self.expect_kw("AS")?;
                self.expect(&Token::LParen)?;
                let spec = self.window_spec_body()?;
                windows.push((name, spec));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        Ok(Select {
            with: Vec::new(),
            recursive: false,
            distinct,
            items,
            from,
            where_,
            group_by,
            rollup,
            calc_found_rows,
            having,
            windows,
            compound: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: 0,
            locking: false,
            share: false,
            max_time,
            into: Vec::new(),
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
            hint: Default::default(),
            join,
            on: None,
            using: Vec::new(),
            natural: false,
        };
        if self.is_kw("JSON_TABLE") && self.peek_at(1) == &Token::LParen {
            self.advance();
            self.advance();
            let expr = self.expr()?;
            self.expect(&Token::Comma)?;
            let path = self.string()?;
            let columns = self.jt_columns()?;
            self.expect(&Token::RParen)?;
            item.source = Source::JsonTable(Box::new(JsonTable { expr, path, columns }));
            item.alias = self.opt_alias()?;
            if item.alias.is_none() {
                return syntax_err("JSON_TABLE には別名が必要です（例：JSON_TABLE(...) AS j）");
            }
            return Ok(item);
        }
        if self.is_kw("LATERAL") && self.peek_at(1) == &Token::LParen {
            self.advance();
            self.advance();
            let q = self.select()?;
            self.expect(&Token::RParen)?;
            item.source = Source::Lateral(Box::new(q));
            item.alias = self.opt_alias()?;
            if item.alias.is_none() {
                return syntax_err("LATERAL のサブクエリには別名が必要です");
            }
            return Ok(item);
        }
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
        let name = self.table_name()?;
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
        item.alias = if self.at_index_hint() { None } else { self.opt_alias()? };
        item.hint = self.index_hints()?;
        Ok(item)
    }

    /// USE・IGNORE・FORCE INDEX（KEY）が続くか
    fn at_index_hint(&self) -> bool {
        (self.is_kw("USE") || self.is_kw("IGNORE") || self.is_kw("FORCE")) && (self.is_kw_at(1, "INDEX") || self.is_kw_at(1, "KEY"))
    }

    /// 表の後の索引の指定（いくつでも）。FOR ORDER BY・FOR GROUP BY の指定は、行の探し方には使わない
    fn index_hints(&mut self) -> Result<IndexHint> {
        let mut h = IndexHint::default();
        while self.at_index_hint() {
            let kind = self.ident()?.to_ascii_uppercase();
            self.advance();
            let mut for_rows = true;
            if self.eat_kw("FOR") && !self.eat_kw("JOIN") {
                if !self.eat_kw("ORDER") {
                    self.expect_kw("GROUP")?;
                }
                self.expect_kw("BY")?;
                for_rows = false;
            }
            self.expect(&Token::LParen)?;
            let mut names = Vec::new();
            while self.peek() != &Token::RParen {
                if self.eat_kw("PRIMARY") {
                    names.push("PRIMARY".to_string());
                } else {
                    names.push(self.ident()?);
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            if !for_rows {
                continue;
            }
            match kind.as_str() {
                "IGNORE" => h.ignore.extend(names),
                k => {
                    // USE INDEX () は索引を使わない（FORCE は空にできない）
                    if k == "FORCE" && names.is_empty() {
                        return self.err("索引の名前");
                    }
                    h.force |= k == "FORCE";
                    h.only.get_or_insert_with(Vec::new).extend(names);
                }
            }
        }
        Ok(h)
    }

    /// JSON_TABLE の COLUMNS (...)
    fn jt_columns(&mut self) -> Result<Vec<JtColumn>> {
        self.expect_kw("COLUMNS")?;
        self.expect(&Token::LParen)?;
        let mut cols = Vec::new();
        loop {
            if self.eat_kw("NESTED") {
                self.eat_kw("PATH");
                let path = self.string()?;
                let columns = self.jt_columns()?;
                cols.push(JtColumn::Nested { path, columns });
            } else {
                let name = self.ident()?;
                if self.eat_kw("FOR") {
                    self.expect_kw("ORDINALITY")?;
                    cols.push(JtColumn::Ordinality(name));
                } else {
                    let (ty, info) = self.column_type()?;
                    let exists = self.eat_kw("EXISTS");
                    self.expect_kw("PATH")?;
                    let path = self.string()?;
                    let (mut on_empty, mut on_error) = (JtOn::Null, JtOn::Null);
                    loop {
                        let what = if self.eat_kw("NULL") {
                            JtOn::Null
                        } else if self.eat_kw("ERROR") {
                            JtOn::Error
                        } else if self.eat_kw("DEFAULT") {
                            match self.primary()? {
                                Expr::Literal(v) => JtOn::Default(v),
                                _ => return syntax_err("JSON_TABLE の DEFAULT には値を書いてください"),
                            }
                        } else {
                            break;
                        };
                        self.expect_kw("ON")?;
                        if self.eat_kw("EMPTY") {
                            on_empty = what;
                        } else {
                            self.expect_kw("ERROR")?;
                            on_error = what;
                        }
                    }
                    cols.push(JtColumn::Path { name, ty, info, path, exists, on_empty, on_error });
                }
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(cols)
    }

    /// 符号つきの整数（-9223372036854775808 も読める）
    fn signed_int(&mut self) -> Result<i64> {
        let neg = if self.eat(&Token::Minus) {
            true
        } else {
            self.eat(&Token::Plus);
            false
        };
        let v: i128 = match self.peek().clone() {
            Token::Int(n) => n as i128,
            Token::Dec(d) if !d.contains('.') => d.parse().map_err(|_| crate::error::DbError::Syntax(format!("整数が大きすぎます：{d}")))?,
            Token::Real(r) if r.fract() == 0.0 => r as i128,
            _ => return self.err("整数"),
        };
        self.advance();
        let v = if neg { -v } else { v };
        i64::try_from(v).map_err(|_| crate::error::DbError::Syntax(format!("整数が大きすぎます：{v}")))
    }

    /// CREATE・ALTER SEQUENCE の指定（MariaDB と同じ書き方）
    fn seq_options(&mut self, alter: bool) -> Result<crate::sequence::SeqOptions> {
        let mut o = crate::sequence::SeqOptions::default();
        loop {
            self.eat(&Token::Comma);
            if self.eat_kw("START") {
                if !self.eat_kw("WITH") {
                    self.eat(&Token::Eq);
                }
                o.start = Some(self.signed_int()?);
            } else if self.eat_kw("INCREMENT") {
                if !self.eat_kw("BY") {
                    self.eat(&Token::Eq);
                }
                o.increment = Some(self.signed_int()?);
            } else if self.eat_kw("MINVALUE") {
                self.eat(&Token::Eq);
                o.min = Some(Some(self.signed_int()?));
            } else if self.eat_kw("MAXVALUE") {
                self.eat(&Token::Eq);
                o.max = Some(Some(self.signed_int()?));
            } else if self.eat_kw("NOMINVALUE") {
                o.min = Some(None);
            } else if self.eat_kw("NOMAXVALUE") {
                o.max = Some(None);
            } else if self.eat_kw("NOCACHE") {
                o.cache = Some(1);
            } else if self.eat_kw("CACHE") {
                self.eat(&Token::Eq);
                o.cache = Some(self.signed_int()?);
            } else if self.eat_kw("CYCLE") {
                o.cycle = Some(true);
            } else if self.eat_kw("NOCYCLE") {
                o.cycle = Some(false);
            } else if self.eat_kw("NO") {
                if self.eat_kw("MINVALUE") {
                    o.min = Some(None);
                } else if self.eat_kw("MAXVALUE") {
                    o.max = Some(None);
                } else if self.eat_kw("CACHE") {
                    o.cache = Some(1);
                } else {
                    self.expect_kw("CYCLE")?;
                    o.cycle = Some(false);
                }
            } else if alter && self.eat_kw("RESTART") {
                o.restart = Some(if self.eat_kw("WITH") || self.eat(&Token::Eq) || matches!(self.peek(), Token::Int(_) | Token::Minus) {
                    Some(self.signed_int()?)
                } else {
                    None
                });
            } else if self.eat_kw("ENGINE") || self.eat_kw("COMMENT") {
                self.eat(&Token::Eq);
                self.advance();
            } else {
                break;
            }
        }
        Ok(o)
    }

    /// 別名の無い列の見出し：MySQL と同じく、書いたままの文字（文字列の定数はその中身）。列そのものは列名のまま
    fn written_header(&self, e: &Expr, from: usize) -> Option<String> {
        if let Expr::Literal(Value::Text(t)) = e {
            return Some(t.clone());
        }
        let t = self.slice(from, self.pos)?;
        // 列そのものは列名のまま（(a) のようにかっこがあれば書いたまま）
        if matches!(e, Expr::Column { .. }) && !t.starts_with('(') {
            return None;
        }
        Some(t.chars().take(256).collect())
    }

    /// トークン from..to の元の文字（無ければ None）
    fn slice(&self, from: usize, to: usize) -> Option<String> {
        if self.spans.len() != self.toks.len() || to <= from {
            return None;
        }
        let (a, b) = (self.spans.get(from)?.0, self.spans.get(to - 1)?.1);
        if a >= b || b > self.text.len() {
            return None;
        }
        Some(self.text[a..b].iter().collect::<String>().trim().to_string())
    }

    /// LIMIT・OFFSET などの 0 以上の整数。プリペアド文では ? も書ける（MySQL と同じ）
    fn uint(&mut self) -> Result<u64> {
        let bound = self.bound.get(self.pos).copied().unwrap_or(false);
        let n = match self.peek().clone() {
            Token::Int(n) if n >= 0 => Some(n as u64),
            // 準備の時点：値は実行のときに入る
            Token::Param => {
                self.params += 1;
                Some(0)
            }
            // ? に入れた値は、文字の '10'・小数の 10.0 でも整数として読めればよい（PDO は文字で送る）
            Token::Str(s) if bound => s.trim().parse::<u64>().ok(),
            Token::Dec(d) if bound => d.parse::<f64>().ok().filter(|f| *f >= 0.0 && f.fract() == 0.0).map(|f| f as u64),
            Token::Real(r) if bound && r >= 0.0 && r.fract() == 0.0 => Some(r as u64),
            _ => None,
        };
        match n {
            Some(n) => {
                self.advance();
                Ok(n)
            }
            None => self.err("0 以上の整数"),
        }
    }

    /// DELETE の後（単一の表・複数の表）
    fn delete(&mut self) -> Result<Statement> {
        self.eat_kw("LOW_PRIORITY");
        self.eat_kw("QUICK");
        let ignore = self.eat_kw("IGNORE");
        if !self.is_kw("FROM") {
            // DELETE a, b FROM a JOIN b ...
            let mut targets = Vec::new();
            loop {
                targets.push(self.table_name()?);
                if self.peek() == &Token::Dot && self.peek_at(1) == &Token::Star {
                    self.advance();
                    self.advance();
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect_kw("FROM")?;
            let from = self.parse_from_list()?;
            let where_ = self.opt_where()?;
            if ignore {
                return syntax_err("複数の表をまたぐ DELETE IGNORE はまだ使えません");
            }
            return Ok(Statement::DeleteMulti { targets, from, where_ });
        }
        self.expect_kw("FROM")?;
        let start = self.pos;
        let table = self.table_name()?;
        let multi = self.is_kw("USING") || self.peek() == &Token::Comma || self.peek() == &Token::Dot;
        if multi {
            // DELETE FROM a, b USING a JOIN b ...
            self.pos = start;
            let mut targets = Vec::new();
            loop {
                targets.push(self.table_name()?);
                if self.peek() == &Token::Dot && self.peek_at(1) == &Token::Star {
                    self.advance();
                    self.advance();
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect_kw("USING")?;
            let from = self.parse_from_list()?;
            let where_ = self.opt_where()?;
            if ignore {
                return syntax_err("複数の表をまたぐ DELETE IGNORE はまだ使えません");
            }
            return Ok(Statement::DeleteMulti { targets, from, where_ });
        }
        if self.is_kw("AS") || self.at_plain_name() {
            // DELETE FROM t AS x WHERE ...（別名付き）
            self.pos = start;
            let from = vec![self.parse_from_source(JoinKind::Cross)?];
            let target = from[0].alias.clone().unwrap_or_else(|| table.clone());
            let where_ = self.opt_where()?;
            if ignore {
                return syntax_err("別名を付けた DELETE IGNORE はまだ使えません");
            }
            return Ok(Statement::DeleteMulti { targets: vec![target], from, where_ });
        }
        let where_ = self.opt_where()?;
        let (order_by, limit) = self.order_limit()?;
        Ok(Statement::Delete { table, where_, order_by, limit, ignore })
    }

    fn update(&mut self) -> Result<Statement> {
        self.eat_kw("LOW_PRIORITY");
        let ignore = self.eat_kw("IGNORE");
        let from = self.parse_from_list()?;
        self.expect_kw("SET")?;
        let mut assignments = Vec::new();
        loop {
            let a = self.ident()?;
            let (t, c) = if self.eat(&Token::Dot) { (Some(a), self.ident()?) } else { (None, a) };
            self.expect(&Token::Eq)?;
            assignments.push((t, c, self.expr()?));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        let where_ = self.opt_where()?;
        let single = from.len() == 1
            && from[0].alias.is_none()
            && matches!(&from[0].source, Source::Table { version: VersionSpec::Current, .. });
        if single {
            let Source::Table { name: table, .. } = &from[0].source else { unreachable!() };
            let table = table.clone();
            let (order_by, limit) = self.order_limit()?;
            let assignments = assignments.into_iter().map(|(_, c, e)| (c, e)).collect();
            return Ok(Statement::Update { table, assignments, where_, order_by, limit, ignore });
        }
        if ignore {
            return syntax_err("複数の表をまたぐ UPDATE IGNORE はまだ使えません");
        }
        if self.is_kw("ORDER") || self.is_kw("LIMIT") {
            return syntax_err("複数の表をまたぐ UPDATE には ORDER BY・LIMIT は使えません（MySQL と同じ）");
        }
        Ok(Statement::UpdateMulti { from, assignments, where_ })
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
                Token::ExactEq => Some(BinaryOp::ExactEq),
                Token::ExactNe => Some(BinaryOp::ExactNe),
                _ => None,
            };
            if let Some(op) = op {
                self.advance();
                // x = ANY (SELECT ...)・x > ALL (SELECT ...)
                if (self.is_kw("ANY") || self.is_kw("SOME") || self.is_kw("ALL")) && self.peek_at(1) == &Token::LParen {
                    let all = self.is_kw("ALL");
                    self.advance();
                    self.expect(&Token::LParen)?;
                    if !self.at_query() {
                        return syntax_err("ANY・SOME・ALL の後ろはサブクエリ（SELECT ...）にしてください");
                    }
                    if op == BinaryOp::NullSafeEq {
                        return syntax_err("<=> は ANY・ALL と組み合わせられません");
                    }
                    let q = self.select()?;
                    self.expect(&Token::RParen)?;
                    l = Expr::InSubquery {
                        expr: Box::new(l),
                        query: std::sync::Arc::new(q),
                        negated: false,
                        quant: Some((op, all)),
                    };
                    continue;
                }
                let r = self.bitor_expr()?;
                l = row_compare(op, l, r)?;
                continue;
            }
            // a SOUNDS LIKE b は SOUNDEX(a) = SOUNDEX(b)
            if self.is_kw("SOUNDS") && self.is_kw_at(1, "LIKE") {
                self.advance();
                self.advance();
                let r = self.bitor_expr()?;
                l = Expr::Binary {
                    op: BinaryOp::Eq,
                    left: Box::new(Self::func("SOUNDEX", vec![l])),
                    right: Box::new(Self::func("SOUNDEX", vec![r])),
                };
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
                        query: std::sync::Arc::new(q),
                        negated,
                        quant: None,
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
                if is_row(&l) {
                    // (a, b) IN ((1, 2), (3, 4))：行ごとの = を OR でつなぐ
                    let mut e: Option<Expr> = None;
                    for item in list {
                        let c = row_compare(BinaryOp::Eq, l.clone(), item)?;
                        e = Some(match e {
                            None => c,
                            Some(prev) => Expr::binary(BinaryOp::Or, prev, c),
                        });
                    }
                    let e = e.unwrap_or(Expr::Literal(Value::Bool(false)));
                    l = if negated { Expr::negate(e) } else { e };
                    continue;
                }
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

    /// INTERVAL の後の ( が関数の形か（かっこの中の一番外側に , があるか）
    fn interval_is_function(&self) -> bool {
        let mut depth = 0i32;
        let mut k = 0;
        loop {
            match self.peek_at(k) {
                Token::LParen => depth += 1,
                Token::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return false;
                    }
                }
                Token::Comma if depth == 1 => return true,
                Token::Eof => return false,
                _ => {}
            }
            k += 1;
        }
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
        if self.eat(&Token::Bang) {
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(self.unary()?),
            });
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
        // COLLATE：区別する照合順序なら、そのまま比べる形にする。ほかは受け取って捨てる
        if self.eat_kw("COLLATE") {
            let c = self.ident()?;
            // _bin・_as_cs（utf8mb4_ja_0900_as_cs など）は、かな・大文字小文字も区別する
            let l = c.to_ascii_lowercase();
            if l.ends_with("_bin") || l.ends_with("_as_cs") || l.ends_with("_as_cs_ks") {
                e = Self::func("CAST", vec![e, Expr::Literal(Value::Text("BINARY".into()))]);
            }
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
            Token::UserVar(v) => {
                self.advance();
                if self.eat(&Token::Assign) {
                    return Ok(Expr::AssignVar(v, Box::new(self.expr()?)));
                }
                Ok(Expr::UserVar(v))
            }
            Token::SysVar(v) => {
                self.advance();
                Ok(Expr::SysVar(v))
            }
            Token::Param => {
                self.advance();
                self.params += 1;
                Ok(Expr::Param(self.params - 1))
            }
            Token::Str(s) => {
                self.advance();
                // 並べた文字列はつなぐ（'a' 'b' は 'ab'。MySQL と同じ）
                let mut s = s;
                while let Token::Str(t) = self.peek() {
                    s.push_str(t);
                    self.advance();
                }
                Ok(Expr::Literal(Value::Text(s)))
            }
            Token::LParen => {
                self.advance();
                if self.at_query() {
                    let q = self.select()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Subquery(std::sync::Arc::new(q)));
                }
                let e = self.expr()?;
                // (a, b, ...)：行（比較・IN でだけ使える）
                if self.peek() == &Token::Comma {
                    let mut items = vec![e];
                    while self.eat(&Token::Comma) {
                        items.push(self.expr()?);
                    }
                    self.expect(&Token::RParen)?;
                    return Ok(Self::func("ROW", items));
                }
                self.expect(&Token::RParen)?;
                Ok(e)
            }
            Token::Ident(s) => {
                self.advance();
                let up = s.to_ascii_uppercase();
                // 文字コードの指定 _binary '...'・_utf8mb4 '...'（mysqldump の出力にある）
                if (up.starts_with('_') || up == "N") && matches!(self.peek(), Token::Str(_) | Token::Hex(_)) {
                    return Ok(Expr::Literal(match (self.advance(), up == "_BINARY") {
                        (Token::Str(v), true) => Value::Blob(crate::lexer::raw_bytes(&v)),
                        (Token::Str(v), false) => Value::Text(v),
                        (Token::Hex(b), true) => Value::Blob(b),
                        (Token::Hex(b), false) => Value::Text(String::from_utf8_lossy(&b).into_owned()),
                        _ => unreachable!(),
                    }));
                }
                match up.as_str() {
                    "NULL" => return Ok(Expr::Literal(Value::Null)),
                    "TRUE" => return Ok(Expr::Literal(Value::Bool(true))),
                    "FALSE" => return Ok(Expr::Literal(Value::Bool(false))),
                    "EXISTS" if self.peek() == &Token::LParen => {
                        self.advance();
                        let q = self.select()?;
                        self.expect(&Token::RParen)?;
                        return Ok(Expr::Exists(std::sync::Arc::new(q)));
                    }
                    "CASE" => return self.case_expr(),
                    // NEXT VALUE FOR s・PREVIOUS VALUE FOR s（シーケンス）
                    "NEXT" | "PREVIOUS" if self.is_kw("VALUE") && self.is_kw_at(1, "FOR") => {
                        self.advance();
                        self.advance();
                        let name = self.table_name()?;
                        let f = if up == "NEXT" { "NEXTVAL" } else { "LASTVAL" };
                        return Ok(Self::func(f, vec![Expr::Column { table: None, name }]));
                    }
                    // ON DUPLICATE KEY UPDATE の VALUES(列)
                    "VALUES" if self.peek() == &Token::LParen => {
                        self.advance();
                        let c = self.ident()?;
                        self.expect(&Token::RParen)?;
                        return Ok(Self::func("VALUES", vec![Expr::col(&c)]));
                    }
                    // INSERT の VALUES (DEFAULT)・UPDATE SET x = DEFAULT
                    "DEFAULT" if self.peek() != &Token::LParen => return Ok(Self::func("DEFAULT", vec![])),
                    // DATE '2026-12-01' などの書き方
                    "DATE" | "TIME" | "TIMESTAMP" | "DATETIME" if matches!(self.peek(), Token::Str(_)) => {
                        let Token::Str(v) = self.advance() else { unreachable!() };
                        let ty = if up == "TIMESTAMP" { "DATETIME".to_string() } else { up };
                        // 読めない値はここで断る（MySQL と同じ 1525）
                        let dt = match ty.as_str() {
                            "DATE" => crate::value::DataType::Date,
                            "TIME" => crate::value::DataType::Time,
                            _ => crate::value::DataType::DateTime,
                        };
                        if Value::Text(v.clone()).coerce(dt).is_none() {
                            return crate::error::exec_err(format!("Incorrect {ty} value: '{v}'（{ty} '...' の書き方の値が正しくありません）"));
                        }
                        return Ok(Self::func("CAST", vec![Expr::Literal(Value::Text(v)), Expr::Literal(Value::Text(ty))]));
                    }
                    // MATCH (列, ...) AGAINST ('語' [IN NATURAL LANGUAGE MODE | IN BOOLEAN MODE | WITH QUERY EXPANSION])
                    "MATCH" if self.peek() == &Token::LParen => {
                        self.advance();
                        let mut args = vec![Expr::Literal(Value::Text(String::new())), Expr::Literal(Value::Null)];
                        loop {
                            args.push(self.primary()?);
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                        self.expect_kw("AGAINST")?;
                        self.expect(&Token::LParen)?;
                        args[1] = self.bitor_expr()?;
                        let mode = if self.eat_kw("IN") {
                            if self.eat_kw("BOOLEAN") {
                                self.expect_kw("MODE")?;
                                "BOOLEAN"
                            } else {
                                self.expect_kw("NATURAL")?;
                                self.expect_kw("LANGUAGE")?;
                                self.expect_kw("MODE")?;
                                if self.eat_kw("WITH") {
                                    self.expect_kw("QUERY")?;
                                    self.expect_kw("EXPANSION")?;
                                }
                                "NATURAL"
                            }
                        } else {
                            if self.eat_kw("WITH") {
                                self.expect_kw("QUERY")?;
                                self.expect_kw("EXPANSION")?;
                            }
                            "NATURAL"
                        };
                        self.expect(&Token::RParen)?;
                        args[0] = Expr::Literal(Value::Text(mode.into()));
                        return Ok(Self::func("MATCH", args));
                    }
                    // INTERVAL(n, a, b, ...)：n より小さくない区切りの数（関数の形）
                    "INTERVAL" if self.peek() == &Token::LParen && self.interval_is_function() => {
                        self.advance();
                        let mut args = vec![self.expr()?];
                        while self.eat(&Token::Comma) {
                            args.push(self.expr()?);
                        }
                        self.expect(&Token::RParen)?;
                        return Ok(Self::func("INTERVAL_FN", args));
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
                    let f = self.function(up)?;
                    return self.maybe_over(f);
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

    /// 関数の後ろの OVER (...)
    fn maybe_over(&mut self, f: Expr) -> Result<Expr> {
        if self.eat_kw("RESPECT") {
            self.expect_kw("NULLS")?;
        }
        if self.is_kw("IGNORE") && self.is_kw_at(1, "NULLS") {
            return syntax_err("IGNORE NULLS はまだ使えません（MySQL と同じ）");
        }
        if self.is_kw("FROM") && (self.is_kw_at(1, "FIRST") || self.is_kw_at(1, "LAST")) {
            self.advance();
            if self.eat_kw("LAST") {
                return syntax_err("FROM LAST はまだ使えません（MySQL と同じ）");
            }
            self.advance();
        }
        if !self.eat_kw("OVER") {
            return Ok(f);
        }
        let spec = if self.eat(&Token::LParen) {
            self.window_spec_body()?
        } else {
            WindowSpec { base: Some(self.ident()?), ..Default::default() }
        };
        Ok(Expr::Window { func: Box::new(f), spec })
    }

    /// ( の後：[名前] [PARTITION BY ...] [ORDER BY ...] [ROWS|RANGE ...] )
    fn window_spec_body(&mut self) -> Result<WindowSpec> {
        let mut spec = WindowSpec::default();
        if matches!(self.peek(), Token::Ident(s) if !["PARTITION", "ORDER", "ROWS", "RANGE"].iter().any(|k| k.eq_ignore_ascii_case(s)))
            || matches!(self.peek(), Token::QIdent(_))
        {
            spec.base = Some(self.ident()?);
        }
        if self.eat_kw("PARTITION") {
            self.expect_kw("BY")?;
            loop {
                spec.partition_by.push(self.expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            spec.order_by = self.order_list()?;
        }
        let units = if self.eat_kw("ROWS") {
            Some(FrameUnits::Rows)
        } else if self.eat_kw("RANGE") {
            Some(FrameUnits::Range)
        } else {
            None
        };
        if let Some(units) = units {
            let (start, end) = if self.eat_kw("BETWEEN") {
                let a = self.frame_bound(units)?;
                self.expect_kw("AND")?;
                (a, self.frame_bound(units)?)
            } else {
                (self.frame_bound(units)?, FrameBound::CurrentRow)
            };
            spec.frame = Some(Frame { units, start, end });
        }
        self.expect(&Token::RParen)?;
        Ok(spec)
    }

    fn frame_bound(&mut self, units: FrameUnits) -> Result<FrameBound> {
        if self.eat_kw("UNBOUNDED") {
            if self.eat_kw("PRECEDING") {
                return Ok(FrameBound::UnboundedPreceding);
            }
            self.expect_kw("FOLLOWING")?;
            return Ok(FrameBound::UnboundedFollowing);
        }
        if self.eat_kw("CURRENT") {
            self.expect_kw("ROW")?;
            return Ok(FrameBound::CurrentRow);
        }
        // ROWS は行数、RANGE は値の差（10・INTERVAL 7 DAY など）
        let n = if units == FrameUnits::Rows { Expr::Literal(Value::Int(self.uint()? as i64)) } else { self.unary()? };
        if self.eat_kw("PRECEDING") {
            return Ok(FrameBound::Preceding(Box::new(n)));
        }
        self.expect_kw("FOLLOWING")?;
        Ok(FrameBound::Following(Box::new(n)))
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
        if name == "CHAR" {
            // CHAR(n, ... [USING 文字コード])：文字コードは受け取って捨てる
            let mut args = vec![self.expr()?];
            while self.eat(&Token::Comma) {
                args.push(self.expr()?);
            }
            if self.eat_kw("USING") {
                self.ident()?;
            }
            self.expect(&Token::RParen)?;
            return Ok(f(args, false, false));
        }
        if name == "GET_FORMAT" {
            // GET_FORMAT(DATE|TIME|DATETIME|TIMESTAMP, 'ISO')
            let kind = self.ident()?.to_ascii_uppercase();
            self.expect(&Token::Comma)?;
            let e = self.expr()?;
            self.expect(&Token::RParen)?;
            return Ok(f(vec![Expr::Literal(Value::Text(kind)), e], false, false));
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
            // GROUP_CONCAT(式, ... ORDER BY 式 [DESC], ... SEPARATOR 'x')
            // 引数は [式をつないだもの, 区切り, 並べ替えの式, 降順か, ...] の形で持つ
            if args.len() > 1 {
                let parts = std::mem::take(&mut args);
                args.push(Self::func("CONCAT", parts));
            }
            let order = if self.eat_kw("ORDER") {
                self.expect_kw("BY")?;
                self.order_list()?
            } else {
                Vec::new()
            };
            let sep = if self.eat_kw("SEPARATOR") {
                match self.advance() {
                    Token::Str(s) => s,
                    t => return syntax_err(format!("SEPARATOR の後は文字列です（'{t}'）")),
                }
            } else {
                ",".into()
            };
            args.push(Expr::Literal(Value::Text(sep)));
            for (e, desc) in order {
                args.push(e);
                args.push(Expr::Literal(Value::Bool(desc)));
            }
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
