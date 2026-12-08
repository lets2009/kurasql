//! ユーザーと権限：CREATE USER・GRANT・REVOKE・SHOW GRANTS と、文ごとの権限の確認。
//!
//! 起動時に決めた管理者（session.user が None）は何でもできる。
//! ほかのユーザーは GRANT された権限の範囲だけ。権限は *.*（全体）・db.*・db.表 の 3 段階。
use crate::ast::{Expr, InsertSource, Select, Source, Statement, UserSpec};
use crate::catalog::{GrantMeta, UserMeta};
use crate::error::{exec_err, Result};
use crate::sha::{sha1, sha256};
use crate::value::Value;
use crate::{Database, Output};

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2).filter_map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()).collect()
}

fn xor(a: &[u8], b: &[u8]) -> Vec<u8> {
    a.iter().zip(b).map(|(x, y)| x ^ y).collect()
}

/// パスワードからユーザーの照合用の値を作る
fn hashes(pw: &str) -> (String, String) {
    (hex(&sha256(&sha256(pw.as_bytes()))), hex(&sha1(&sha1(pw.as_bytes()))))
}

/// ホストの型（%・localhost・192.168.%）に、接続元が当てはまるか
pub fn host_matches(pattern: &str, ip: &str) -> bool {
    match pattern {
        "%" | "" => true,
        "localhost" => ip == "127.0.0.1" || ip == "::1" || ip == "localhost",
        p if p.contains(['%', '_']) => {
            let e = Expr::Like {
                expr: Box::new(Expr::Literal(Value::Text(ip.to_string()))),
                pattern: Box::new(Expr::Literal(Value::Text(p.to_string()))),
                negated: false,
            };
            crate::eval::eval(&e, &crate::eval::Ctx::none()).is_ok_and(|v| crate::eval::is_true(&v))
        }
        p => p == ip,
    }
}

/// 権限の名前の並びを GRANT の文の形に
fn priv_text(privs: &[String]) -> String {
    if privs.iter().any(|p| p == "ALL") {
        "ALL PRIVILEGES".into()
    } else if privs.is_empty() {
        "USAGE".into()
    } else {
        privs.join(", ")
    }
}

/// SELECT が読む表（WITH の表・information_schema は除く）
fn select_tables(q: &Select, ctes: &mut Vec<String>, out: &mut Vec<String>) {
    let base = ctes.len();
    for c in &q.with {
        ctes.push(c.name.clone());
        select_tables(&c.query, ctes, out);
    }
    for f in &q.from {
        match &f.source {
            Source::Table { name, .. } => {
                let lower = name.to_ascii_lowercase();
                if !ctes.iter().any(|c| c.eq_ignore_ascii_case(name))
                    && !lower.starts_with("information_schema.")
                    && !lower.starts_with("performance_schema.")
                {
                    out.push(name.clone());
                }
            }
            Source::Subquery(sq) | Source::Lateral(sq) => select_tables(sq, ctes, out),
            Source::JsonTable(jt) => expr_tables(&jt.expr, ctes, out),
        }
    }
    for e in q.exprs() {
        expr_tables(e, ctes, out);
    }
    for (_, _, p) in &q.compound {
        select_tables(p, ctes, out);
    }
    ctes.truncate(base);
}

fn expr_tables(e: &Expr, ctes: &mut Vec<String>, out: &mut Vec<String>) {
    match e {
        Expr::Subquery(q) | Expr::Exists(q) => select_tables(q, ctes, out),
        Expr::InSubquery { expr, query, .. } => {
            expr_tables(expr, ctes, out);
            select_tables(query, ctes, out);
        }
        _ => {
            for c in e.children() {
                expr_tables(c, ctes, out);
            }
        }
    }
}

fn reads(q: &Select) -> Vec<(String, Option<String>)> {
    let mut t = Vec::new();
    select_tables(q, &mut Vec::new(), &mut t);
    t.into_iter().map(|n| ("SELECT".to_string(), Some(n))).collect()
}

fn reads_in(e: &Expr) -> Vec<(String, Option<String>)> {
    let mut t = Vec::new();
    expr_tables(e, &mut Vec::new(), &mut t);
    t.into_iter().map(|n| ("SELECT".to_string(), Some(n))).collect()
}

impl Database {
    /// 文に必要な権限（権限, 表）。表が None なら全体の権限
    fn required(&self, st: &Statement) -> Vec<(String, Option<String>)> {
        let need = |p: &str, t: &str| (p.to_string(), Some(t.to_string()));
        let global = |p: &str| (p.to_string(), None);
        match st {
            Statement::Select(s) => reads(s),
            // 中の文に要る権限（WITH の名前は表ではないので除く）＋ WITH の中で読む表
            Statement::WithDml { with, stmt, .. } => {
                let mut v: Vec<_> = self
                    .required(stmt)
                    .into_iter()
                    .filter(|(p, t)| !(p == "SELECT" && t.as_deref().is_some_and(|t| with.iter().any(|c| c.name.eq_ignore_ascii_case(t)))))
                    .collect();
                for c in with {
                    v.extend(reads(&c.query).into_iter().filter(|(_, t)| !t.as_deref().is_some_and(|t| with.iter().any(|c| c.name.eq_ignore_ascii_case(t)))));
                }
                v
            }
            Statement::Insert(i) => {
                let mut v = vec![need("INSERT", &i.table)];
                if i.replace {
                    v.push(need("DELETE", &i.table));
                }
                if i.on_dup.is_some() {
                    v.push(need("UPDATE", &i.table));
                }
                match &i.source {
                    InsertSource::Select(q) => v.extend(reads(q)),
                    InsertSource::Values(rows) => v.extend(rows.iter().flatten().flat_map(reads_in)),
                }
                v
            }
            Statement::Update { table, assignments, where_, .. } => {
                let mut v = vec![need("UPDATE", table)];
                v.extend(assignments.iter().flat_map(|(_, e)| reads_in(e)));
                v.extend(where_.iter().flat_map(reads_in));
                v
            }
            Statement::Delete { table, where_, .. } => {
                let mut v = vec![need("DELETE", table)];
                v.extend(where_.iter().flat_map(reads_in));
                v
            }
            Statement::UpdateMulti { from, .. } => {
                let q = Select { from: from.clone(), ..crate::parser::empty_select() };
                reads(&q).into_iter().map(|(_, t)| ("UPDATE".to_string(), t)).collect()
            }
            Statement::DeleteMulti { targets, from, .. } => {
                let q = Select { from: from.clone(), ..crate::parser::empty_select() };
                let mut v = reads(&q);
                for t in targets {
                    // 別名なら表の名前に直す
                    let name = from
                        .iter()
                        .find_map(|f| match &f.source {
                            Source::Table { name, .. } if f.alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(t)) || name.eq_ignore_ascii_case(t) => Some(name.clone()),
                            _ => None,
                        })
                        .unwrap_or_else(|| t.clone());
                    v.push(need("DELETE", &name));
                }
                v
            }
            Statement::CreateTable(ct) => {
                let mut v = vec![need("CREATE", &ct.name)];
                if let Some(l) = &ct.like {
                    v.push(need("SELECT", l));
                }
                if let Some(q) = &ct.as_select {
                    v.extend(reads(q));
                }
                v
            }
            Statement::DropTable { names, .. } | Statement::DropView { names, .. } => names.iter().map(|n| need("DROP", n)).collect(),
            Statement::Truncate(t) => vec![need("DROP", t)],
            Statement::AlterTable { table, .. } => vec![need("ALTER", table)],
            Statement::RenameTable(pairs) => pairs.iter().flat_map(|(a, b)| [need("ALTER", a), need("DROP", a), need("CREATE", b)]).collect(),
            Statement::CreateIndex { table, .. } => vec![need("INDEX", table)],
            Statement::DropIndex { name, table } => {
                let t = table.clone().or_else(|| self.catalog.tables.iter().find(|t| t.index_pos(name).is_some()).map(|t| t.name.clone()));
                match t {
                    Some(t) => vec![need("INDEX", &t)],
                    None => vec![global("INDEX")],
                }
            }
            Statement::CreateView { name, query, .. } => {
                let mut v = vec![need("CREATE VIEW", name)];
                v.extend(reads(query));
                v
            }
            Statement::ShowCreateView(n) => vec![need("SHOW VIEW", n)],
            Statement::CreateSequence { name, .. } => vec![need("CREATE", name)],
            Statement::AlterSequence { name, .. } => vec![need("ALTER", name)],
            Statement::DropSequence { names, .. } => names.iter().map(|n| need("DROP", n)).collect(),
            Statement::ShowCreateSequence(n) => vec![need("ANY", n)],
            Statement::Describe(t) | Statement::ShowColumns(t) | Statement::ShowIndex(t) | Statement::ShowCreateTable(t) => vec![need("ANY", t)],
            Statement::PurgeHistory { table, .. } => vec![need("DELETE", table)],
            Statement::Maintain { op, tables } if tables.is_empty() => vec![global(if op == "OPTIMIZE" { "INSERT" } else { "SELECT" })],
            Statement::Maintain { op, tables } => tables.iter().map(|t| need(if op == "OPTIMIZE" { "INSERT" } else { "SELECT" }, t)).collect(),
            // 見せる範囲・止めてよい接続は、中で権限を見て決める
            Statement::ShowProcesslist(_) | Statement::Kill { .. } => Vec::new(),
            // サーバーの上にファイルを書くので FILE 権限も
            Statement::Backup(_) => vec![global("SELECT"), global("FILE")],
            Statement::LoadData(ld) => {
                let mut v = vec![need("INSERT", &ld.table)];
                if ld.replace {
                    v.push(need("DELETE", &ld.table));
                }
                // サーバーの上のファイルを読むときは FILE 権限
                if ld.data.is_none() {
                    v.push(global("FILE"));
                }
                v
            }
            Statement::Explain(inner) | Statement::ShowFiltered(inner, _) => self.required(inner),
            Statement::CreateUser { .. } | Statement::DropUser { .. } => vec![global("CREATE USER")],
            Statement::SetPassword { user: Some(u), .. } if !self.is_self(u) => vec![global("CREATE USER")],
            Statement::ShowGrants(Some(u)) if !self.is_self(u) => vec![global("CREATE USER")],
            Statement::Grant { privs, level, .. } | Statement::Revoke { privs, level, .. } => {
                // GRANT OPTION と、渡す権限そのものを、その範囲で持っていること
                let t = if level.1 == "*" { None } else { Some(level.1.clone()) };
                let mut v = vec![("GRANT OPTION".to_string(), t.clone())];
                v.extend(privs.iter().filter(|p| *p != "GRANT OPTION" && *p != "USAGE").map(|p| (p.clone(), t.clone())));
                v
            }
            _ => Vec::new(),
        }
    }

    fn is_self(&self, u: &UserSpec) -> bool {
        u.name.is_empty() || self.session.user.as_ref().is_some_and(|(n, h)| *n == u.name && *h == u.host)
    }

    /// 今のユーザーが、この表（None なら全体）にこの権限を持つか
    pub(crate) fn has_priv(&self, p: &str, table: Option<&str>) -> bool {
        let Some((name, host)) = &self.session.user else { return true };
        let table = table.map(|t| self.norm_table(t).unwrap_or_else(|_| t.to_string()));
        self.catalog.grants.iter().any(|g| {
            if g.name != *name || g.host != *host {
                return false;
            }
            // 全体の権限（CREATE USER など）は *.* への GRANT でだけ認める
            let covers = g.db == "*"
                || (table.is_some()
                    && g.db.eq_ignore_ascii_case(&self.db_name)
                    && (g.table == "*" || table.as_deref().is_some_and(|t| g.table.eq_ignore_ascii_case(t))));
            if !covers {
                return false;
            }
            match p {
                "GRANT OPTION" => g.grant_option,
                "ANY" => !g.privs.is_empty(),
                p => g.privs.iter().any(|x| x == p || x == "ALL"),
            }
        })
    }

    /// 表が見えるか（何か 1 つでも権限があれば見える）
    pub(crate) fn can_see(&self, table: &str) -> bool {
        self.has_priv("ANY", Some(table))
    }

    pub(crate) fn check_privileges(&self, st: &Statement) -> Result<()> {
        if self.session.user.is_none() {
            return Ok(());
        }
        for (p, t) in self.required(st) {
            if !self.has_priv(&p, t.as_deref()) {
                let who = &self.session.login;
                return match t {
                    Some(t) => exec_err(format!("権限がありません：{p} command denied to user {who} for table '{t}'")),
                    None => exec_err(format!("権限がありません：{p} の権限が必要です（ユーザー {who}）")),
                };
            }
        }
        Ok(())
    }

    // ---------- ログイン ----------

    /// 名前と接続元に合うユーザー（ホストの型が細かいものを先に）
    pub fn find_account(&self, name: &str, ip: &str) -> Option<UserMeta> {
        let mut c: Vec<&UserMeta> = self.catalog.users.iter().filter(|u| u.name == name && host_matches(&u.host, ip)).collect();
        c.sort_by_key(|u| (u.host == "%", u.host.contains('%')));
        c.first().map(|u| (*u).clone())
    }

    /// パスワードそのものでの照合（管理画面）
    pub fn check_password(u: &UserMeta, pw: &str) -> bool {
        if u.empty {
            return pw.is_empty();
        }
        let h = sha256(&sha256(pw.as_bytes()));
        h.iter().map(|b| format!("{b:02x}")).collect::<String>() == u.sha2.to_ascii_lowercase()
    }

    /// ログインの照合（caching_sha2_password・mysql_native_password）
    pub fn verify_login(u: &UserMeta, plugin: &str, scramble: &[u8], auth: &[u8]) -> bool {
        if u.empty {
            return auth.is_empty() || auth == [0];
        }
        if plugin == "caching_sha2_password" {
            let h2 = unhex(&u.sha2);
            if auth.len() != 32 || h2.len() != 32 {
                return false;
            }
            let mut m = h2.clone();
            m.extend_from_slice(scramble);
            let h1 = xor(auth, &sha256(&m));
            sha256(&h1).to_vec() == h2
        } else {
            let s2 = unhex(&u.native);
            if auth.len() != 20 || s2.len() != 20 {
                return false;
            }
            let mut m = scramble.to_vec();
            m.extend_from_slice(&s2);
            let s1 = xor(auth, &sha1(&m));
            sha1(&s1).to_vec() == s2
        }
    }

    // ---------- 文 ----------

    fn user_pos(&self, u: &UserSpec) -> Option<usize> {
        self.catalog.users.iter().position(|x| x.name == u.name && x.host.eq_ignore_ascii_case(&u.host))
    }

    fn me(&self, u: &UserSpec) -> UserSpec {
        if u.name.is_empty() {
            match &self.session.user {
                Some((n, h)) => UserSpec { name: n.clone(), host: h.clone() },
                None => UserSpec { name: self.admin_name.clone().unwrap_or_else(|| "root".into()), host: "%".into() },
            }
        } else {
            u.clone()
        }
    }

    pub(crate) fn create_users(&mut self, users: Vec<(UserSpec, Option<String>)>, if_not_exists: bool) -> Result<Output> {
        for (u, pw) in users {
            if u.name.is_empty() {
                return exec_err("ユーザー名が必要です");
            }
            if self.admin_name.as_deref().is_some_and(|a| a == u.name) {
                return exec_err(format!("{} は起動時に決めた管理者の名前なので使えません", u.name));
            }
            if self.user_pos(&u).is_some() {
                if if_not_exists {
                    continue;
                }
                return exec_err(format!("ユーザー {u} は既にあります"));
            }
            let pw = pw.unwrap_or_default();
            let (sha2, native) = hashes(&pw);
            self.catalog.users.push(UserMeta { name: u.name, host: u.host, sha2, native, empty: pw.is_empty() });
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message("ユーザーを作りました".into()))
    }

    pub(crate) fn drop_users(&mut self, users: Vec<UserSpec>, if_exists: bool) -> Result<Output> {
        for u in users {
            let u = self.me(&u);
            match self.user_pos(&u) {
                Some(i) => {
                    self.catalog.users.remove(i);
                    self.catalog.grants.retain(|g| !(g.name == u.name && g.host.eq_ignore_ascii_case(&u.host)));
                }
                None if if_exists => {}
                None => return exec_err(format!("ユーザー {u} がありません")),
            }
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message("ユーザーを削除しました".into()))
    }

    pub(crate) fn set_password(&mut self, user: Option<UserSpec>, pw: String) -> Result<Output> {
        let u = self.me(&user.unwrap_or(UserSpec { name: String::new(), host: String::new() }));
        let Some(i) = self.user_pos(&u) else {
            return exec_err(format!("ユーザー {u} がありません（起動時の管理者のパスワードは --password で変えます）"));
        };
        let (sha2, native) = hashes(&pw);
        let x = &mut self.catalog.users[i];
        x.sha2 = sha2;
        x.native = native;
        x.empty = pw.is_empty();
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message(format!("{u} のパスワードを変えました")))
    }

    fn level(&self, level: &(String, String)) -> Result<(String, String)> {
        let db = if level.0.is_empty() { self.db_name.clone() } else { level.0.clone() };
        if db != "*" && !db.eq_ignore_ascii_case(&self.db_name) {
            return exec_err(format!("データベース {db} はありません（このファイルのデータベースは {}）", self.db_name));
        }
        let db = if db == "*" { db } else { self.db_name.clone() };
        if level.1 != "*" && self.catalog.find(&level.1).is_none() && self.catalog.find_view(&level.1).is_none() {
            return exec_err(format!("テーブル {} がありません", level.1));
        }
        Ok((db, level.1.clone()))
    }

    pub(crate) fn grant(&mut self, privs: Vec<String>, level: (String, String), users: Vec<UserSpec>, grant_option: bool) -> Result<Output> {
        let (db, table) = self.level(&level)?;
        let grant_option = grant_option || privs.iter().any(|p| p == "GRANT OPTION");
        let privs: Vec<String> = privs.into_iter().filter(|p| p != "GRANT OPTION" && p != "USAGE").collect();
        for u in users {
            let u = self.me(&u);
            if self.user_pos(&u).is_none() {
                return exec_err(format!("ユーザー {u} がありません（先に CREATE USER してください）"));
            }
            match self.catalog.grants.iter_mut().find(|g| g.name == u.name && g.host.eq_ignore_ascii_case(&u.host) && g.db == db && g.table.eq_ignore_ascii_case(&table)) {
                Some(g) => {
                    for p in &privs {
                        if !g.privs.contains(p) {
                            g.privs.push(p.clone());
                        }
                    }
                    if g.privs.iter().any(|p| p == "ALL") {
                        g.privs = vec!["ALL".into()];
                    }
                    g.grant_option |= grant_option;
                }
                None => self.catalog.grants.push(GrantMeta {
                    name: u.name.clone(),
                    host: u.host.clone(),
                    db: db.clone(),
                    table: table.clone(),
                    privs: if privs.iter().any(|p| p == "ALL") { vec!["ALL".into()] } else { privs.clone() },
                    grant_option,
                }),
            }
        }
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message("権限を与えました".into()))
    }

    pub(crate) fn revoke(&mut self, privs: Vec<String>, level: (String, String), users: Vec<UserSpec>) -> Result<Output> {
        let (db, table) = self.level(&level)?;
        for u in users {
            let u = self.me(&u);
            if self.user_pos(&u).is_none() {
                return exec_err(format!("ユーザー {u} がありません"));
            }
            for g in self.catalog.grants.iter_mut().filter(|g| g.name == u.name && g.host.eq_ignore_ascii_case(&u.host) && g.db == db && g.table.eq_ignore_ascii_case(&table)) {
                if privs.iter().any(|p| p == "ALL") {
                    g.privs.clear();
                    g.grant_option = false;
                }
                if privs.iter().any(|p| p == "GRANT OPTION") {
                    g.grant_option = false;
                }
                g.privs.retain(|p| !privs.contains(p));
            }
        }
        self.catalog.grants.retain(|g| !g.privs.is_empty() || g.grant_option);
        self.catalog.save(&mut self.pager)?;
        Ok(Output::Message("権限を取り消しました".into()))
    }

    pub(crate) fn show_grants(&self, user: Option<UserSpec>) -> Result<Output> {
        let u = self.me(&user.unwrap_or(UserSpec { name: String::new(), host: String::new() }));
        let who = format!("`{}`@`{}`", u.name, u.host);
        let mut rows = Vec::new();
        let is_admin = self.user_pos(&u).is_none() && self.admin_name.as_deref().is_none_or(|a| a == u.name) && self.session.user.is_none();
        if is_admin {
            rows.push(vec![Value::Text(format!("GRANT ALL PRIVILEGES ON *.* TO {who} WITH GRANT OPTION"))]);
        } else {
            if self.user_pos(&u).is_none() {
                return exec_err(format!("ユーザー {u} がありません"));
            }
            let gs: Vec<&GrantMeta> = self.catalog.grants.iter().filter(|g| g.name == u.name && g.host.eq_ignore_ascii_case(&u.host)).collect();
            if !gs.iter().any(|g| g.db == "*") {
                rows.push(vec![Value::Text(format!("GRANT USAGE ON *.* TO {who}"))]);
            }
            for g in gs {
                let on = if g.db == "*" { "*.*".to_string() } else { format!("`{}`.{}", g.db, if g.table == "*" { "*".to_string() } else { format!("`{}`", g.table) }) };
                rows.push(vec![Value::Text(format!(
                    "GRANT {} ON {on} TO {who}{}",
                    priv_text(&g.privs),
                    if g.grant_option { " WITH GRANT OPTION" } else { "" }
                ))]);
            }
        }
        Ok(Output::Rows { columns: vec![format!("Grants for {}@{}", u.name, u.host)], rows })
    }
}
