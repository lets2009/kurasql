//! システム変数・SET・USE・SHOW DATABASES・information_schema。
//! MySQL につなぐツール（mysql コマンド・Laravel など）が最初に調べるものをそろえる。
use crate::ast::{SetTarget, ShowFilter};
use crate::catalog::{TableMeta, PRIMARY};
use crate::error::{exec_err, DbError, Result};
use crate::eval::{eval, is_true, sysvar_name, Ctx, Scope, USER_VARS};
use crate::value::{DataType, Value};
use crate::{Database, Output};
use std::collections::HashMap;

pub const SERVER_VERSION: &str = concat!("8.0.36-kurasql-", env!("CARGO_PKG_VERSION"));

fn t(s: &str) -> Value {
    Value::Text(s.to_string())
}

fn on_off(v: &Value) -> Option<bool> {
    match v {
        Value::Int(i) => Some(*i != 0),
        Value::Bool(b) => Some(*b),
        Value::Decimal(d) => Some(!d.is_zero()),
        Value::Text(s) => match s.to_ascii_uppercase().as_str() {
            "ON" | "1" | "TRUE" => Some(true),
            "OFF" | "0" | "FALSE" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// MySQL の型名（小文字、かっこの前まで）
fn data_type(info_display: &str) -> String {
    info_display.split(['(', ' ']).next().unwrap_or("").to_ascii_lowercase()
}

/// 接続によらない既定のシステム変数（1 回だけ作る）
fn static_variables() -> &'static HashMap<String, Value> {
    static VARS: std::sync::OnceLock<HashMap<String, Value>> = std::sync::OnceLock::new();
    VARS.get_or_init(|| {
        let mut m: HashMap<String, Value> = HashMap::new();
        let mut put = |k: &str, v: Value| {
            m.insert(k.to_string(), v);
        };
        put("version", t(SERVER_VERSION));
        put("version_comment", t("KuraSQL（自作のデータベース）"));
        put("version_compile_os", t(std::env::consts::OS));
        put("version_compile_machine", t(std::env::consts::ARCH));
        put("auto_increment_increment", Value::Int(1));
        put("auto_increment_offset", Value::Int(1));
        for k in ["character_set_client", "character_set_connection", "character_set_results", "character_set_server", "character_set_database"] {
            put(k, t("utf8mb4"));
        }
        put("character_set_system", t("utf8mb3"));
        for k in ["collation_connection", "collation_server", "collation_database"] {
            put(k, t("utf8mb4_0900_ai_ci"));
        }
        put("max_allowed_packet", Value::Int(67108864));
        put("net_buffer_length", Value::Int(16384));
        put(
            "sql_mode",
            t("ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION"),
        );
        put("time_zone", t("SYSTEM"));
        put("system_time_zone", t(""));

        put("transaction_read_only", Value::Int(0));
        put("tx_read_only", Value::Int(0));
        put("lower_case_table_names", Value::Int(1));
        put("wait_timeout", Value::Int(28800));
        put("interactive_timeout", Value::Int(28800));
        put("net_write_timeout", Value::Int(60));
        put("net_read_timeout", Value::Int(30));
        put("innodb_lock_wait_timeout", Value::Int(50));
        put("lock_wait_timeout", Value::Int(50));
        put("max_connections", Value::Int(151));
        put("have_ssl", t("DISABLED"));
        put("license", t("kurasql"));
        put("init_connect", t(""));
        put("performance_schema", Value::Int(0));
        put("query_cache_size", Value::Int(0));
        put("query_cache_type", t("OFF"));
        put("sql_select_limit", Value::Int(i64::MAX));
        put("sql_auto_is_null", Value::Int(0));
        put("unique_checks", Value::Int(1));
        // MySQL の道具が見る値（中身は KuraSQL の保存方式。InnoDB として見せる）
        put("default_storage_engine", t("InnoDB"));
        put("storage_engine", t("InnoDB"));
        put("explicit_defaults_for_timestamp", Value::Int(1));
        put("div_precision_increment", Value::Int(4));
        put("group_concat_max_len", Value::Int(1024));
        put("default_week_format", Value::Int(0));
        put("lc_messages", t("ja_JP"));
        put("lc_time_names", t("en_US"));
        put("port", Value::Int(3306));
        put("hostname", t("localhost"));
        put("warning_count", Value::Int(0));
        put("error_count", Value::Int(0));
        put("session_track_schema", Value::Int(1));
        put("default_authentication_plugin", t("caching_sha2_password"));
        put("protocol_version", Value::Int(10));
        put("socket", t(""));
        put("block_encryption_mode", t("aes-128-ecb"));
        // mysqldump の出力が読み書きするもの
        put("sql_notes", Value::Int(1));
        put("sql_log_bin", Value::Int(1));
        put("sql_quote_show_create", Value::Int(1));
        put("innodb_stats_auto_recalc", Value::Int(1));
        put("gtid_mode", t("OFF"));
        put("gtid_purged", t(""));
        put("gtid_executed", t(""));
        put("max_execution_time", Value::Int(0));
        put("cte_max_recursion_depth", Value::Int(1000));
        put("max_sp_recursion_depth", Value::Int(0));
        put("activate_all_roles_on_login", Value::Int(0));
        put("mandatory_roles", t(""));
        put("big_tables", Value::Int(0));
        put("sql_safe_updates", Value::Int(0));
        m
    })
}

/// システム変数を読む（文ごとに用意した接続ごとの値 → 既定の値の順）
pub(crate) fn sys_var(key: &str) -> Option<Value> {
    crate::eval::SYS_VARS
        .with(|d| d.borrow().get(key))
        .or_else(|| crate::process::server_vars().into_iter().find(|(k, _)| *k == key).map(|(_, v)| v))
        .or_else(|| static_variables().get(key).cloned())
}

/// 接続ごとに変わるシステム変数の名前（SHOW VARIABLES 用）
const DYN_KEYS: &[&str] = &[
    "autocommit", "foreign_key_checks", "kurasql_exact_compare", "last_insert_id", "identity", "database", "pseudo_thread_id",
    "innodb_flush_log_at_trx_commit", "innodb_buffer_pool_size", "innodb_redo_log_capacity", "kurasql_dirty_limit", "kurasql_history_retention", "current_user", "in_transaction", "transaction_isolation", "tx_isolation",
];

/// 文ごとに控える、接続ごとのシステム変数の元
#[derive(Default)]
pub(crate) struct DynVars {
    /// SET で変えた変数（無ければ None）
    user: Option<HashMap<String, Value>>,
    autocommit: bool,
    fk_checks: bool,
    exact: bool,
    last_insert_id: i64,
    database: String,
    conn_id: u32,
    sync_mode: u8,
    pool_bytes: usize,
    redo_bytes: u64,
    dirty_bytes: usize,
    login: String,
    client: String,
    in_txn: bool,
    isolation: &'static str,
    /// CURRENT_ROLE()（有効なロール。無ければ NONE）
    current_role: String,
}

impl DynVars {
    pub(crate) fn get(&self, key: &str) -> Option<Value> {
        if let Some(v) = self.user.as_ref().and_then(|m| m.get(key)) {
            return Some(v.clone());
        }
        Some(match key {
            "autocommit" => Value::Int(self.autocommit as i64),
            "foreign_key_checks" => Value::Int(self.fk_checks as i64),
            "kurasql_exact_compare" => Value::Int(self.exact as i64),
            "last_insert_id" | "identity" => Value::Int(self.last_insert_id),
            "database" => t(&self.database),
            "pseudo_thread_id" => Value::Int(self.conn_id as i64),
            "innodb_flush_log_at_trx_commit" => Value::Int(self.sync_mode as i64),
            "innodb_buffer_pool_size" => Value::Int(self.pool_bytes as i64),
            "innodb_redo_log_capacity" => Value::Int(self.redo_bytes as i64),
            "kurasql_dirty_limit" => Value::Int(self.dirty_bytes as i64),
            "kurasql_history_retention" => Value::Int(crate::txn::HISTORY_RETENTION.load(std::sync::atomic::Ordering::Relaxed)),
            "current_user" => t(&self.login),
            "session_user" => t(&self.client),
            "in_transaction" => Value::Int(self.in_txn as i64),
            "transaction_isolation" | "tx_isolation" => t(self.isolation),
            "current_role" => t(&self.current_role),
            _ => return None,
        })
    }
}

impl Database {
    /// @@ で読めるシステム変数
    /// 接続ごとに変わるシステム変数（文ごとに用意する。既定の値は static_variables）
    pub(crate) fn dynamic_variables(&self) -> HashMap<String, Value> {
        let d = self.dyn_vars();
        let mut m: HashMap<String, Value> = HashMap::new();
        for k in DYN_KEYS {
            if let Some(v) = d.get(k) {
                m.insert(k.to_string(), v);
            }
        }
        for (k, v) in crate::process::server_vars() {
            m.insert(k.into(), v);
        }
        for (k, v) in &self.session.sys_vars {
            m.insert(k.clone(), v.clone());
        }
        m
    }

    /// 文ごとに控える接続ごとの値（表は作らない。読むときに dyn_value で答える）
    pub(crate) fn dyn_vars(&self) -> DynVars {
        DynVars {
            user: if self.session.sys_vars.is_empty() { None } else { Some(self.session.sys_vars.clone()) },
            autocommit: self.session.autocommit,
            fk_checks: self.session.fk_checks,
            exact: self.session.exact_compare,
            last_insert_id: self.session.last_insert_id,
            database: self.db_name.clone(),
            conn_id: self.session.conn_id,
            sync_mode: self.pager.sync_mode(),
            pool_bytes: self.pager.pool().bytes(),
            redo_bytes: self.pager.checkpoint_bytes() * 2,
            dirty_bytes: self.pager.unflushed_max() * crate::pager::PAGE_SIZE,
            login: self.session.login.clone(),
            client: self.session.client.clone(),
            in_txn: self.session.txn.in_txn,
            isolation: crate::txn::isolation_name(self.session.isolation),
            current_role: self.current_role_text(),
        }
    }

    /// 状態（SHOW STATUS・performance_schema.global_status）
    pub(crate) fn status_rows(&self) -> Vec<(String, String)> {
        let (pages, cap, req, miss) = self.pager.pool().stats();
        let mut v: Vec<(String, String)> = [
            ("Connections", "1"),
            ("Questions", "0"),
            ("Threads_connected", "1"),
            ("Threads_running", "1"),
            ("Uptime", "1"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        v.push(("Innodb_buffer_pool_pages_data".into(), pages.to_string()));
        v.push(("Innodb_buffer_pool_pages_total".into(), cap.to_string()));
        v.push(("Innodb_buffer_pool_pages_free".into(), cap.saturating_sub(pages).to_string()));
        v.push(("Innodb_buffer_pool_bytes_data".into(), (pages * crate::pager::PAGE_SIZE).to_string()));
        v.push(("Innodb_buffer_pool_read_requests".into(), req.to_string()));
        v.push(("Innodb_buffer_pool_reads".into(), miss.to_string()));
        v.push(("Innodb_page_size".into(), crate::pager::PAGE_SIZE.to_string()));
        let (cache, unflushed, old) = self.pager.memory_pages();
        v.push(("Kurasql_cache_pages".into(), cache.to_string()));
        v.push(("Kurasql_unflushed_pages".into(), unflushed.to_string()));
        v.push(("Kurasql_old_version_pages".into(), old.to_string()));
        v.push(("Kurasql_spilled_pages".into(), crate::pager::SPILLED_PAGES.load(std::sync::atomic::Ordering::Relaxed).to_string()));
        v.push(("Kurasql_file_pages".into(), self.pager.page_count().to_string()));
        v.push(("Kurasql_memory_limit".into(), crate::memguard::limit().to_string()));
        v.push(("Kurasql_memory_rss".into(), crate::memguard::rss().to_string()));
        v.push(("Kurasql_memory_aborts".into(), crate::memguard::ABORTS.load(std::sync::atomic::Ordering::Relaxed).to_string()));
        v.push(("Kurasql_big_commits".into(), crate::pager::BIG_COMMITS.load(std::sync::atomic::Ordering::Relaxed).to_string()));
        v.push(("Innodb_buffer_pool_pages_flushed".into(), crate::pager::PAGES_FLUSHED.load(std::sync::atomic::Ordering::Relaxed).to_string()));
        v.push(("Innodb_os_log_written".into(), crate::pager::LOG_WRITTEN.load(std::sync::atomic::Ordering::Relaxed).to_string()));
        v.sort();
        v
    }

    pub(crate) fn show_status(&self) -> Output {
        Output::Rows {
            columns: vec!["Variable_name".into(), "Value".into()],
            rows: self.status_rows().into_iter().map(|(k, v)| vec![t(&k), t(&v)]).collect(),
        }
    }

    /// すべてのシステム変数（SHOW VARIABLES）
    pub(crate) fn system_variables(&self) -> HashMap<String, Value> {
        let mut m = static_variables().clone();
        m.extend(self.dynamic_variables());
        m
    }

    /// SET @x = 1, autocommit = 0, NAMES utf8mb4 ...
    pub(crate) fn set_vars(&mut self, items: Vec<(SetTarget, crate::ast::Expr)>) -> Result<Output> {
        for (target, mut e) in items {
            // システム変数には、名前のままの値も書ける（SET character_set_client = utf8mb4）
            if let (SetTarget::System(_), crate::ast::Expr::Column { table: None, name }) = (&target, &e) {
                e = crate::ast::Expr::Literal(Value::Text(name.clone()));
            }
            self.resolve_subqueries(&mut e, &Scope::default())?;
            let v = eval(&e, &Ctx::none())?;
            match target {
                SetTarget::User(n) => {
                    USER_VARS.with(|m| m.borrow_mut().insert(n.to_lowercase(), v));
                }
                SetTarget::System(n) => {
                    let key = sysvar_name(&n);
                    let is_default = matches!(&v, Value::Text(s) if s.eq_ignore_ascii_case("DEFAULT"));
                    match key.as_str() {
                        "kurasql_exact_compare" => {
                            self.session.exact_compare = !is_default
                                && on_off(&v).ok_or_else(|| DbError::Exec(format!("{key} には 0 か 1（ON・OFF）を指定してください")))?;
                            crate::eval::EXACT.with(|e| e.set(self.session.exact_compare));
                        }
                        "autocommit" | "foreign_key_checks" => {
                            let b = if is_default {
                                true
                            } else {
                                on_off(&v).ok_or_else(|| DbError::Exec(format!("{key} には 0 か 1（ON・OFF）を指定してください")))?
                            };
                            if key == "autocommit" {
                                self.session.autocommit = b;
                            } else {
                                self.session.fk_checks = b;
                            }
                        }
                        "transaction_isolation" | "tx_isolation" | "__next_isolation" => {
                            let level = if is_default {
                                crate::txn::REPEATABLE_READ
                            } else {
                                crate::txn::isolation_of(&v.to_string()).ok_or_else(|| {
                                    DbError::Exec(format!("分離レベル {} はありません（READ-COMMITTED・REPEATABLE-READ など）", v.to_sql()))
                                })?
                            };
                            if key == "__next_isolation" {
                                if self.session.txn.in_txn {
                                    return exec_err("トランザクションの途中では分離レベルを変えられません（MySQL と同じ）");
                                }
                                self.session.next_isolation = Some(level);
                            } else {
                                self.session.isolation = level;
                            }
                        }
                        "names" => {
                            let cs = v.to_string().to_ascii_lowercase();
                            if !matches!(cs.as_str(), "utf8mb4" | "utf8" | "utf8mb3" | "ascii" | "binary" | "default") {
                                return exec_err(format!("文字コード {cs} は使えません（KuraSQL は utf8mb4 だけです）"));
                            }
                            for k in ["character_set_client", "character_set_connection", "character_set_results"] {
                                self.session.sys_vars.insert(k.into(), t("utf8mb4"));
                            }
                        }
                        "innodb_buffer_pool_size" => {
                            let bytes = if is_default {
                                crate::pool::DEFAULT_BYTES as i64
                            } else {
                                match v.clone().coerce(DataType::Int) {
                                    Some(Value::Int(i)) if i >= 1024 * 1024 => i,
                                    _ => return exec_err("innodb_buffer_pool_size にはバイト数（1MB 以上）を指定してください"),
                                }
                            };
                            if self.session.user.is_some() && !self.has_priv("SUPER", None) && !self.has_priv("SYSTEM_VARIABLES_ADMIN", None) {
                                return exec_err("権限がありません：innodb_buffer_pool_size を変えるには SUPER か SYSTEM_VARIABLES_ADMIN の権限が必要です");
                            }
                            self.pager.pool().set_bytes(bytes as usize);
                            self.pager.set_txn_mem_from_pool();
                        }
                        "kurasql_history_retention" => {
                            // 終わった版を残す既定の期間（秒。0 は無期限）。プロセス全体（MySQL の SET GLOBAL と同じく再起動で戻る）
                            let secs = if is_default {
                                30 * 86_400
                            } else {
                                match v.clone().coerce(DataType::Int) {
                                    Some(Value::Int(i)) if i >= 0 => i,
                                    _ => match crate::txn::parse_retention(&v.to_string()) {
                                        Some(i) => i,
                                        None => return exec_err("kurasql_history_retention には秒数（0 は無期限。'30d' のようにも書ける）を指定してください"),
                                    },
                                }
                            };
                            if self.session.user.is_some() && !self.has_priv("SUPER", None) && !self.has_priv("SYSTEM_VARIABLES_ADMIN", None) {
                                return exec_err("権限がありません：kurasql_history_retention を変えるには SUPER か SYSTEM_VARIABLES_ADMIN の権限が必要です");
                            }
                            crate::txn::HISTORY_RETENTION.store(secs, std::sync::atomic::Ordering::Relaxed);
                        }
                        "kurasql_dirty_limit" => {
                            // 本体にまだ書いていないページを、ここまでためてから書く（バイト）
                            let bytes = if is_default {
                                (crate::pager::UNFLUSHED_MAX * crate::pager::PAGE_SIZE) as i64
                            } else {
                                match v.clone().coerce(DataType::Int) {
                                    Some(Value::Int(i)) if i >= 8 * 1024 * 1024 => i,
                                    _ => return exec_err("kurasql_dirty_limit にはバイト数（8MB 以上）を指定してください"),
                                }
                            };
                            if self.session.user.is_some() && !self.has_priv("SUPER", None) && !self.has_priv("SYSTEM_VARIABLES_ADMIN", None) {
                                return exec_err("権限がありません：kurasql_dirty_limit を変えるには SUPER か SYSTEM_VARIABLES_ADMIN の権限が必要です");
                            }
                            self.pager.set_unflushed_max(bytes as usize / crate::pager::PAGE_SIZE);
                        }
                        "innodb_redo_log_capacity" => {
                            // WAL 2 本の合計（1 本はその半分で切り替える）
                            let bytes = if is_default {
                                crate::pager::CHECKPOINT_BYTES as i64 * 2
                            } else {
                                match v.clone().coerce(DataType::Int) {
                                    Some(Value::Int(i)) if i >= 8 * 1024 * 1024 => i,
                                    _ => return exec_err("innodb_redo_log_capacity にはバイト数（8MB 以上）を指定してください"),
                                }
                            };
                            if self.session.user.is_some() && !self.has_priv("SUPER", None) && !self.has_priv("SYSTEM_VARIABLES_ADMIN", None) {
                                return exec_err("権限がありません：innodb_redo_log_capacity を変えるには SUPER か SYSTEM_VARIABLES_ADMIN の権限が必要です");
                            }
                            self.pager.set_checkpoint_bytes(bytes as u64 / 2);
                        }
                        "innodb_flush_log_at_trx_commit" => {
                            let mode = if is_default {
                                1
                            } else {
                                match v.clone().coerce(DataType::Int) {
                                    Some(Value::Int(i)) if (0..=2).contains(&i) => i as u8,
                                    _ => return exec_err("innodb_flush_log_at_trx_commit には 0・1・2 を指定してください"),
                                }
                            };
                            if self.session.user.is_some() && !self.has_priv("SUPER", None) && !self.has_priv("SYSTEM_VARIABLES_ADMIN", None) {
                                return exec_err("権限がありません：innodb_flush_log_at_trx_commit を変えるには SUPER か SYSTEM_VARIABLES_ADMIN の権限が必要です");
                            }
                            self.pager.set_sync_mode(mode)?;
                        }
                        "last_insert_id" | "insert_id" => {
                            if let Some(Value::Int(i)) = v.coerce(DataType::Int) {
                                self.set_last_insert_id(i);
                            }
                        }
                        _ => {
                            if is_default {
                                self.session.sys_vars.remove(&key);
                            } else {
                                self.session.sys_vars.insert(key, v);
                            }
                        }
                    }
                }
            }
        }
        Ok(Output::Message("変数を設定しました".into()))
    }

    /// データベース名.表名 の「データベース名」を外す（information_schema はそのまま）
    pub(crate) fn norm_table(&self, name: &str) -> Result<String> {
        match name.split_once('.') {
            None => Ok(name.to_string()),
            Some((db, tb)) if db.eq_ignore_ascii_case(&self.db_name) => Ok(tb.to_string()),
            Some((db, tb)) if db.eq_ignore_ascii_case("information_schema") => Ok(format!("information_schema.{tb}")),
            Some((db, tb)) if db.eq_ignore_ascii_case("performance_schema") => Ok(format!("information_schema.ps_{tb}")),
            Some((db, _)) => exec_err(format!("データベース {db} はありません（このファイルのデータベースは {}）", self.db_name)),
        }
    }

    pub(crate) fn use_database(&mut self, name: &str) -> Result<Output> {
        if name.eq_ignore_ascii_case(&self.db_name) || name.eq_ignore_ascii_case("information_schema") {
            Ok(Output::Message(format!("データベース {name} を使います")))
        } else {
            exec_err(format!("データベース {name} はありません（このファイルのデータベースは {}）", self.db_name))
        }
    }

    pub(crate) fn show_databases(&self) -> Output {
        Output::Rows {
            columns: vec!["Database".into()],
            rows: vec![vec![t("information_schema")], vec![t(&self.db_name)]],
        }
    }

    pub(crate) fn show_variables(&self) -> Output {
        let mut vars: Vec<(String, Value)> = self.system_variables().into_iter().collect();
        vars.sort_by(|a, b| a.0.cmp(&b.0));
        Output::Rows {
            columns: vec!["Variable_name".into(), "Value".into()],
            rows: vars.into_iter().map(|(k, v)| vec![t(&k), Value::Text(v.to_string())]).collect(),
        }
    }

    /// SHOW ... LIKE 'x' / WHERE 式
    pub(crate) fn filter_show(&self, out: Output, filter: ShowFilter) -> Result<Output> {
        let Output::Rows { columns, rows } = out else { return Ok(out) };
        let scope = Scope::named(None, columns.clone());
        let mut kept = Vec::new();
        for r in rows {
            let hit = match &filter {
                ShowFilter::Like(p) => {
                    let e = crate::ast::Expr::Like {
                        expr: Box::new(crate::ast::Expr::Literal(r[0].clone())),
                        pattern: Box::new(crate::ast::Expr::Literal(t(p))),
                        negated: false,
                    };
                    is_true(&eval(&e, &Ctx::none())?)
                }
                ShowFilter::Where(e) => is_true(&eval(e, &Ctx::row(&scope, &r, None))?),
            };
            if hit {
                kept.push(r);
            }
        }
        Ok(Output::Rows { columns, rows: kept })
    }

    /// information_schema の表
    /// 表ごとの (見えている行数, データのバイト数, インデックスのバイト数)（information_schema.TABLES 用）
    pub(crate) fn table_sizes(&mut self) -> Result<HashMap<String, (i64, i64, i64)>> {
        let mut out = HashMap::new();
        for ti in 0..self.catalog.tables.len() {
            let tb = self.catalog.tables[ti].clone();
            if !self.can_see(&tb.name) {
                continue;
            }
            let rows = crate::executor::count_visible(&mut self.pager, &tb)?;
            let data = crate::heap::page_count(&mut self.pager, tb.first_page)?;
            let mut index = 0;
            for r in tb.indexes.iter().map(|x| x.root).chain(tb.fulltext.iter().map(|f| f.root)).chain((tb.hist_root != 0).then_some(tb.hist_root)) {
                index += crate::btree::page_count(&mut self.pager, r)?;
            }
            let ps = crate::pager::PAGE_SIZE as i64;
            out.insert(tb.name.to_lowercase(), (rows, data * ps, index * ps));
        }
        Ok(out)
    }

    pub(crate) fn info_schema_table(&self, table: &str, sizes: Option<&HashMap<String, (i64, i64, i64)>>) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
        let db = t(&self.db_name);
        let def = t("def");
        // 権限の無い表は見せない
        let tables: Vec<&TableMeta> = self.catalog.tables.iter().filter(|t| self.can_see(&t.name)).collect();
        let cols = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let header = match table.to_ascii_lowercase().as_str() {
            "schemata" => {
                for s in ["information_schema", &self.db_name] {
                    rows.push(vec![def.clone(), t(s), t("utf8mb4"), t("utf8mb4_0900_ai_ci"), Value::Null, t("NO")]);
                }
                cols(&["CATALOG_NAME", "SCHEMA_NAME", "DEFAULT_CHARACTER_SET_NAME", "DEFAULT_COLLATION_NAME", "SQL_PATH", "DEFAULT_ENCRYPTION"])
            }
            "tables" => {
                for tb in &tables {
                    let (n, data, index) = sizes.and_then(|s| s.get(&tb.name.to_lowercase()).copied()).unwrap_or((0, 0, 0));
                    rows.push(vec![
                        def.clone(),
                        db.clone(),
                        t(&tb.name),
                        t("BASE TABLE"),
                        // MySQL の道具が見る値（SHOW CREATE TABLE と同じく InnoDB として見せる）
                        t("InnoDB"),
                        Value::Int(10),
                        t("Dynamic"),
                        Value::Int(n),
                        Value::Int(if n > 0 { data / n } else { 0 }),
                        Value::Int(data),
                        Value::Int(index),
                        if tb.auto_col().is_some() { Value::Int(tb.auto_inc + 1) } else { Value::Null },
                        Value::Null,
                        Value::Null,
                        t("utf8mb4_0900_ai_ci"),
                        t(&tb.comment),
                    ]);
                }
                for v in self.catalog.views.iter().filter(|v| self.can_see(&v.name)) {
                    let mut r = vec![def.clone(), db.clone(), t(&v.name), t("VIEW")];
                    r.extend(std::iter::repeat_n(Value::Null, 11));
                    r.push(t("VIEW"));
                    rows.push(r);
                }
                cols(&[
                    "TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME", "TABLE_TYPE", "ENGINE", "VERSION", "ROW_FORMAT", "TABLE_ROWS",
                    "AVG_ROW_LENGTH", "DATA_LENGTH", "INDEX_LENGTH", "AUTO_INCREMENT", "CREATE_TIME", "UPDATE_TIME", "TABLE_COLLATION",
                    "TABLE_COMMENT",
                ])
            }
            "columns" => {
                for tb in &tables {
                    for (i, c) in tb.columns.iter().enumerate() {
                        let dt = data_type(&c.info.display);
                        let text = c.ty == DataType::Text;
                        let key = if c.primary_key {
                            "PRI"
                        } else if tb.indexes.iter().any(|x| x.unique && x.columns.first() == Some(&i)) {
                            "UNI"
                        } else if tb.indexes.iter().any(|x| x.columns.first() == Some(&i)) {
                            "MUL"
                        } else {
                            ""
                        };
                        let default = match &c.default {
                            None => Value::Null,
                            Some(d) => match crate::parser::parse_expr(d) {
                                Ok(crate::ast::Expr::Literal(Value::Bool(b))) => Value::Text((b as i32).to_string()),
                Ok(crate::ast::Expr::Literal(v)) if !v.is_null() => Value::Text(v.to_string()),
                                Ok(crate::ast::Expr::Literal(_)) => Value::Null,
                                _ => t(d.trim_end_matches("()")),
                            },
                        };
                        let extra = [crate::Database::extra(c)];
                        let num_prec = match c.ty {
                            DataType::Int => Value::Int(match c.info.int_bits {
                                8 => 3,
                                16 => 5,
                                24 => 7,
                                32 => 10,
                                _ => 19,
                            }),
                            DataType::Decimal => Value::Int(c.info.prec as i64),
                            DataType::Real => Value::Int(22),
                            _ => Value::Null,
                        };
                        rows.push(vec![
                            def.clone(),
                            db.clone(),
                            t(&tb.name),
                            t(&c.name),
                            Value::Int(i as i64 + 1),
                            default,
                            t(if c.not_null { "NO" } else { "YES" }),
                            t(&dt),
                            match char_len(c) {
                                Some(n) => Value::Int(n),
                                None => Value::Null,
                            },
                            match char_len(c) {
                                Some(n) if text && (c.info.len.is_some() || !c.info.enums.is_empty()) => Value::Int(n * 4),
                                Some(n) => Value::Int(n),
                                None => Value::Null,
                            },
                            if dt == "year" { Value::Null } else { num_prec },
                            match c.ty {
                                DataType::Int if dt != "year" => Value::Int(0),
                                DataType::Decimal => Value::Int(c.info.scale as i64),
                                _ => Value::Null,
                            },
                            if matches!(c.ty, DataType::DateTime | DataType::Time) { Value::Int(c.info.fsp as i64) } else { Value::Null },
                            if text { t("utf8mb4") } else { Value::Null },
                            if text { t("utf8mb4_0900_ai_ci") } else { Value::Null },
                            t(&c.info.display.to_lowercase()),
                            t(key),
                            t(&extra.join(" ")),
                            t("select,insert,update,references"),
                            t(&c.comment),
                            t(c.generated.as_deref().unwrap_or("")),
                        ]);
                    }
                }
                cols(&[
                    "TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME", "COLUMN_NAME", "ORDINAL_POSITION", "COLUMN_DEFAULT", "IS_NULLABLE",
                    "DATA_TYPE", "CHARACTER_MAXIMUM_LENGTH", "CHARACTER_OCTET_LENGTH", "NUMERIC_PRECISION", "NUMERIC_SCALE",
                    "DATETIME_PRECISION", "CHARACTER_SET_NAME", "COLLATION_NAME", "COLUMN_TYPE", "COLUMN_KEY", "EXTRA", "PRIVILEGES",
                    "COLUMN_COMMENT", "GENERATION_EXPRESSION",
                ])
            }
            "statistics" => {
                for tb in &tables {
                    for ix in &tb.indexes {
                        for (k, &c) in ix.columns.iter().enumerate() {
                            rows.push(vec![
                                def.clone(),
                                db.clone(),
                                t(&tb.name),
                                Value::Int(!ix.unique as i64),
                                db.clone(),
                                t(&ix.name),
                                Value::Int(k as i64 + 1),
                                t(&tb.columns[c].name),
                                t(if ix.desc_of(k) { "D" } else { "A" }),
                                Value::Null,
                                if ix.prefix_of(k) > 0 { Value::Int(ix.prefix_of(k) as i64) } else { Value::Null },
                                Value::Null,
                                t(if tb.columns[c].not_null { "" } else { "YES" }),
                                t("BTREE"),
                                t(""),
                                t(""),
                                t("YES"),
                                Value::Null,
                            ]);
                        }
                    }
                    for f in &tb.fulltext {
                        for (k, &c) in f.columns.iter().enumerate() {
                            rows.push(vec![
                                def.clone(),
                                db.clone(),
                                t(&tb.name),
                                Value::Int(1),
                                db.clone(),
                                t(&f.name),
                                Value::Int(k as i64 + 1),
                                t(&tb.columns[c].name),
                                Value::Null,
                                Value::Null,
                                Value::Null,
                                Value::Null,
                                t(if tb.columns[c].not_null { "" } else { "YES" }),
                                t("FULLTEXT"),
                                t(""),
                                t(""),
                                t("YES"),
                                Value::Null,
                            ]);
                        }
                    }
                }
                cols(&[
                    "TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME", "NON_UNIQUE", "INDEX_SCHEMA", "INDEX_NAME", "SEQ_IN_INDEX",
                    "COLUMN_NAME", "COLLATION", "CARDINALITY", "SUB_PART", "PACKED", "NULLABLE", "INDEX_TYPE", "COMMENT",
                    "INDEX_COMMENT", "IS_VISIBLE", "EXPRESSION",
                ])
            }
            "table_constraints" => {
                for tb in &tables {
                    for ix in tb.indexes.iter().filter(|x| x.unique) {
                        let kind = if ix.name == PRIMARY { "PRIMARY KEY" } else { "UNIQUE" };
                        rows.push(vec![def.clone(), db.clone(), t(&ix.name), db.clone(), t(&tb.name), t(kind), t("YES")]);
                    }
                    for fk in &tb.fks {
                        rows.push(vec![def.clone(), db.clone(), t(&fk.name), db.clone(), t(&tb.name), t("FOREIGN KEY"), t("YES")]);
                    }
                    for ch in &tb.checks {
                        rows.push(vec![def.clone(), db.clone(), t(&ch.name), db.clone(), t(&tb.name), t("CHECK"), t("YES")]);
                    }
                }
                cols(&["CONSTRAINT_CATALOG", "CONSTRAINT_SCHEMA", "CONSTRAINT_NAME", "TABLE_SCHEMA", "TABLE_NAME", "CONSTRAINT_TYPE", "ENFORCED"])
            }
            "key_column_usage" => {
                for tb in &tables {
                    for ix in tb.indexes.iter().filter(|x| x.unique) {
                        for (k, &c) in ix.columns.iter().enumerate() {
                            rows.push(vec![
                                def.clone(), db.clone(), t(&ix.name), def.clone(), db.clone(), t(&tb.name), t(&tb.columns[c].name),
                                Value::Int(k as i64 + 1), Value::Null, Value::Null, Value::Null, Value::Null,
                            ]);
                        }
                    }
                    for fk in &tb.fks {
                        for (k, &c) in fk.columns.iter().enumerate() {
                            rows.push(vec![
                                def.clone(), db.clone(), t(&fk.name), def.clone(), db.clone(), t(&tb.name), t(&tb.columns[c].name),
                                Value::Int(k as i64 + 1), Value::Int(k as i64 + 1), db.clone(), t(&fk.ref_table), t(&fk.ref_columns[k]),
                            ]);
                        }
                    }
                }
                cols(&[
                    "CONSTRAINT_CATALOG", "CONSTRAINT_SCHEMA", "CONSTRAINT_NAME", "TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME",
                    "COLUMN_NAME", "ORDINAL_POSITION", "POSITION_IN_UNIQUE_CONSTRAINT", "REFERENCED_TABLE_SCHEMA",
                    "REFERENCED_TABLE_NAME", "REFERENCED_COLUMN_NAME",
                ])
            }
            "referential_constraints" => {
                for tb in &tables {
                    for fk in &tb.fks {
                        rows.push(vec![
                            def.clone(), db.clone(), t(&fk.name), def.clone(), db.clone(), Value::Null, t("NONE"),
                            t(fk.on_update.sql()), t(fk.on_delete.sql()), t(&tb.name), t(&fk.ref_table),
                        ]);
                    }
                }
                cols(&[
                    "CONSTRAINT_CATALOG", "CONSTRAINT_SCHEMA", "CONSTRAINT_NAME", "UNIQUE_CONSTRAINT_CATALOG",
                    "UNIQUE_CONSTRAINT_SCHEMA", "UNIQUE_CONSTRAINT_NAME", "MATCH_OPTION", "UPDATE_RULE", "DELETE_RULE", "TABLE_NAME",
                    "REFERENCED_TABLE_NAME",
                ])
            }
            "check_constraints" => {
                for tb in &tables {
                    for ch in &tb.checks {
                        rows.push(vec![def.clone(), db.clone(), t(&ch.name), t(&format!("({})", crate::ddl::quote_columns(&ch.expr)))]);
                    }
                }
                cols(&["CONSTRAINT_CATALOG", "CONSTRAINT_SCHEMA", "CONSTRAINT_NAME", "CHECK_CLAUSE"])
            }
            // KuraSQL には無いものは空で返す
            "views" => {
                for v in self.catalog.views.iter().filter(|v| self.can_see(&v.name)) {
                    rows.push(vec![def.clone(), db.clone(), t(&v.name), t(&v.sql), t("NONE"), t("NO"), t("root@localhost"), t("DEFINER")]);
                }
                cols(&["TABLE_CATALOG", "TABLE_SCHEMA", "TABLE_NAME", "VIEW_DEFINITION", "CHECK_OPTION", "IS_UPDATABLE", "DEFINER", "SECURITY_TYPE"])
            }
            "files" => cols(&["FILE_ID", "FILE_NAME", "FILE_TYPE", "TABLESPACE_NAME", "LOGFILE_GROUP_NAME", "TOTAL_EXTENTS", "INITIAL_SIZE", "ENGINE", "EXTRA"]),
            "column_statistics" => cols(&["SCHEMA_NAME", "TABLE_NAME", "COLUMN_NAME", "HISTOGRAM"]),
            "routines" => {
                let (h, r) = self.info_schema_routines();
                rows.extend(r);
                h
            }
            "triggers" => {
                let (h, r) = self.info_schema_triggers();
                // 権限の無い表のトリガーは見せない
                rows.extend(r.into_iter().filter(|r| self.can_see(&r[6].to_string())));
                h
            }
            "partitions" => cols(&["TABLE_SCHEMA", "TABLE_NAME", "PARTITION_NAME", "TABLE_ROWS"]),
            "events" => cols(&["EVENT_SCHEMA", "EVENT_NAME"]),
            "processlist" => {
                rows = self.processlist_table();
                cols(&["ID", "USER", "HOST", "DB", "COMMAND", "TIME", "STATE", "INFO"])
            }
            "character_sets" => {
                rows.push(vec![t("utf8mb4"), t("utf8mb4_0900_ai_ci"), t("UTF-8 Unicode"), Value::Int(4)]);
                cols(&["CHARACTER_SET_NAME", "DEFAULT_COLLATE_NAME", "DESCRIPTION", "MAXLEN"])
            }
            "collations" => {
                for (n, id) in [
                    ("utf8mb4_0900_ai_ci", 255),
                    ("utf8mb4_0900_as_cs", 278),
                    ("utf8mb4_0900_bin", 309),
                    ("utf8mb4_bin", 46),
                    ("utf8mb4_general_ci", 45),
                    ("utf8mb4_ja_0900_as_cs", 303),
                    ("utf8mb4_unicode_ci", 224),
                ] {
                    let pad = if n.contains("_0900_") { "NO PAD" } else { "PAD SPACE" };
                    let sortlen = if n.contains("_0900_") && !n.ends_with("_bin") { 0 } else { 1 };
                    rows.push(vec![t(n), t("utf8mb4"), Value::Int(id), t(if id == 255 { "Yes" } else { "" }), t("Yes"), Value::Int(sortlen), t(pad)]);
                }
                cols(&["COLLATION_NAME", "CHARACTER_SET_NAME", "ID", "IS_DEFAULT", "IS_COMPILED", "SORTLEN", "PAD_ATTRIBUTE"])
            }
            "engines" => {
                rows.push(vec![t("InnoDB"), t("DEFAULT"), t("KuraSQL の保存方式（MySQL の道具のため InnoDB として見せる）"), t("YES"), t("NO"), t("YES")]);
                cols(&["ENGINE", "SUPPORT", "COMMENT", "TRANSACTIONS", "XA", "SAVEPOINTS"])
            }
            // performance_schema（状態と変数だけ）
            "ps_session_status" | "ps_global_status" => {
                for (k, v) in self.status_rows() {
                    rows.push(vec![t(&k), t(&v)]);
                }
                cols(&["VARIABLE_NAME", "VARIABLE_VALUE"])
            }
            "ps_session_variables" | "ps_global_variables" => {
                let mut vars: Vec<(String, Value)> = self.system_variables().into_iter().collect();
                vars.sort_by(|a, b| a.0.cmp(&b.0));
                for (k, v) in vars {
                    rows.push(vec![t(&k), t(&v.to_string())]);
                }
                cols(&["VARIABLE_NAME", "VARIABLE_VALUE"])
            }
            other => return exec_err(format!("information_schema.{} はありません", other.trim_start_matches("ps_"))),
        };
        Ok((header, rows))
    }
}

/// information_schema.COLUMNS の CHARACTER_MAXIMUM_LENGTH（文字の列とバイトの列。ENUM は一番長い選択肢、SET は全部をつないだ長さ）
fn char_len(c: &crate::catalog::Column) -> Option<i64> {
    let up = c.info.display.to_ascii_uppercase();
    if !c.info.enums.is_empty() {
        let n = if up.starts_with("SET") {
            c.info.enums.iter().map(|e| e.chars().count()).sum::<usize>() + c.info.enums.len().saturating_sub(1)
        } else {
            c.info.enums.iter().map(|e| e.chars().count()).max().unwrap_or(0)
        };
        return Some(n as i64);
    }
    match c.ty {
        DataType::Text | DataType::Blob => Some(c.info.len.map(|l| l as i64).or(c.info.byte_limit().map(|b| b as i64)).unwrap_or(match up.as_str() {
            "LONGTEXT" | "LONGBLOB" => 4_294_967_295,
            _ => 65_535,
        })),
        _ => None,
    }
}
