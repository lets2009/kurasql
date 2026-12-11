//! KuraSQL の対話画面
use kurasql::{format::render_table, parse, Database, Output};
use std::io::{self, BufRead, IsTerminal, Write};
use std::time::Instant;

const HELP: &str = "使い方:
  kurasql [データファイル] [-e \"SQL\"]       対話画面（-e なら SQL を実行して終わる）
  kurasql serve [データファイル] [オプション]  MySQL の通信方式で待ち受ける
    --port 番号        待ち受けるポート（既定 3306）
    --bind アドレス    待ち受けるアドレス（既定 127.0.0.1 = このマシンからだけ）
    --user 名前        ログインするユーザー名（既定 root）
    --password 文字列  パスワード（既定は環境変数 KURASQL_PASSWORD（前の名前の HAKODB_PASSWORD も可）、無ければ空）
    --database 名前    データベース名（既定はデータファイルの名前）
    --tls-cert ファイル --tls-key ファイル
                       TLS の証明書と秘密鍵（PEM）。省略すると自己署名の証明書を
                       「データファイル.cert.pem」「データファイル.key.pem」に作って使う
    --no-tls           暗号化を使わない
    --require-tls      暗号化していない接続を断る
    --quiet            接続・切断を表示しない
    --buffer-pool 大きさ   ページを置くメモリ（既定 128M。例 512M・2G。MySQL の innodb_buffer_pool_size）
    --redo-log-capacity 大きさ
                       WAL の大きさ（2 本の合計。既定 512M。大きいほど大きな表への読み込みが速く、
                       落ちたあとの立ち上がりは遅くなる。MySQL の innodb_redo_log_capacity）
    --memory-limit 大きさ|0|auto
                       メモリの上限（既定 auto = Linux のコンテナの上限）。90% を超えたら、
                       サーバーごと落ちる代わりに実行中の文をエラー（1041）で止め、新しい文は少し待たせる。0 で見張らない
    --dirty-limit 大きさ  本体にまだ書いていないページをためておく上限（既定 512M）。
                       大きいほど、メモリより大きい表への大量の読み込みが速い
    --flush-log-at-trx-commit 0|1|2
                       確定の同期（既定 1 = 毎回。2 = 1 秒ごとにまとめる。MySQL と同じ）
    --history-retention 期間
                       書き換え・削除で終わった版（履歴）を残す期間（既定 30d。例 7d・12h・0 = 無期限）。
                       表ごとの HISTORY_RETENTION があればそちら
    --slow-log ファイル  遅い問い合わせを書き出す（MySQL の slow query log と同じ形）
    --long-query-time 秒 遅いとみなす時間（既定 10。0 なら全部）
  データファイルを省略すると KuraSQL.hdb（無ければ作ります）";

/// 「512M」「2G」のような大きさ（バイト）
fn parse_size(v: &str) -> Option<usize> {
    let (num, mul) = match v.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&v[..v.len() - 1], 1usize << 10),
        Some('M') => (&v[..v.len() - 1], 1 << 20),
        Some('G') => (&v[..v.len() - 1], 1 << 30),
        _ => (v, 1),
    };
    num.parse::<usize>().ok()?.checked_mul(mul)
}

fn serve(args: Vec<String>) {
    // 止める合図（SIGTERM・SIGINT）は専用のスレッドで受ける。これより後に作るスレッドにも効くよう、最初に止めておく
    kurasql::server::block_stop_signals();
    let mut path = default_path();
    let mut port: u16 = 3306;
    let mut bind = String::from("127.0.0.1");
    let mut http_port: Option<u16> = None;
    let mut http_bind = "127.0.0.1".to_string();
    let mut cfg = kurasql::server::ServerConfig {
        // 前の名前の HAKODB_PASSWORD も読む（KuraSQL の前は hakodb という名前だった）
        password: std::env::var("KURASQL_PASSWORD").or_else(|_| std::env::var("HAKODB_PASSWORD")).unwrap_or_default(),
        ..Default::default()
    };
    let mut db_name = None;
    let mut tls_cert: Option<String> = None;
    let mut tls_key: Option<String> = None;
    let mut no_tls = false;
    let mut flush_mode = 1u8;
    let mut pool_bytes: Option<usize> = None;
    let mut redo_bytes: Option<usize> = None;
    let mut dirty_bytes: Option<usize> = None;
    // None = 自動（Linux のコンテナの上限）、Some(0) = 見張らない
    let mut mem_limit: Option<u64> = None;
    let mut it = args.into_iter();
    let need = |v: Option<String>, opt: &str| -> String {
        v.unwrap_or_else(|| {
            eprintln!("{opt} のあとに値を書いてください");
            std::process::exit(2);
        })
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--port" => {
                port = need(it.next(), "--port").parse().unwrap_or_else(|_| {
                    eprintln!("--port は数で書いてください");
                    std::process::exit(2);
                })
            }
            "--bind" => bind = need(it.next(), "--bind"),
            "--user" => cfg.user = need(it.next(), "--user"),
            "--password" => cfg.password = need(it.next(), "--password"),
            "--database" => db_name = Some(need(it.next(), "--database")),
            "--quiet" => cfg.quiet = true,
            "--tls-cert" => tls_cert = Some(need(it.next(), "--tls-cert")),
            "--tls-key" => tls_key = Some(need(it.next(), "--tls-key")),
            "--no-tls" => no_tls = true,
            "--require-tls" => cfg.require_tls = true,
            "--http" => {
                let p: u16 = need(it.next(), "--http").parse().unwrap_or_else(|_| {
                    eprintln!("--http はポートの数で書いてください");
                    std::process::exit(2);
                });
                http_port = Some(p);
            }
            "--http-bind" => http_bind = need(it.next(), "--http-bind"),
            "--flush-log-at-trx-commit" => {
                flush_mode = match need(it.next(), "--flush-log-at-trx-commit").as_str() {
                    "0" => 0,
                    "1" => 1,
                    "2" => 2,
                    _ => {
                        eprintln!("--flush-log-at-trx-commit は 0・1・2 で書いてください");
                        std::process::exit(2);
                    }
                }
            }
            "--buffer-pool" | "--innodb-buffer-pool-size" => match parse_size(&need(it.next(), "--buffer-pool")) {
                Some(n) if n >= 1 << 20 => pool_bytes = Some(n),
                _ => {
                    eprintln!("--buffer-pool は 1M 以上の大きさで書いてください（例：512M、2G）");
                    std::process::exit(2);
                }
            },
            "--memory-limit" => {
                let v = need(it.next(), "--memory-limit");
                mem_limit = match v.as_str() {
                    "0" | "off" => Some(0),
                    "auto" => None,
                    _ => match parse_size(&v) {
                        Some(n) if n >= 32 << 20 => Some(n as u64),
                        _ => {
                            eprintln!("--memory-limit は 32M 以上の大きさか、0（見張らない）・auto で書いてください（例：512M）");
                            std::process::exit(2);
                        }
                    },
                };
            }
            "--dirty-limit" => match parse_size(&need(it.next(), "--dirty-limit")) {
                Some(n) if n >= 8 << 20 => dirty_bytes = Some(n),
                _ => {
                    eprintln!("--dirty-limit は 8M 以上の大きさで書いてください（例：1G）");
                    std::process::exit(2);
                }
            },
            "--redo-log-capacity" | "--innodb-redo-log-capacity" => match parse_size(&need(it.next(), "--redo-log-capacity")) {
                Some(n) if n >= 8 << 20 => redo_bytes = Some(n),
                _ => {
                    eprintln!("--redo-log-capacity は 8M 以上の大きさで書いてください（例：512M、2G）");
                    std::process::exit(2);
                }
            },
            "--slow-log" => cfg.slow_log = Some(need(it.next(), "--slow-log").into()),
            "--history-retention" => match kurasql::txn::parse_retention(&need(it.next(), "--history-retention")) {
                Some(n) => kurasql::txn::HISTORY_RETENTION.store(n, std::sync::atomic::Ordering::Relaxed),
                None => {
                    eprintln!("--history-retention は期間で書いてください（例：30d・12h・3600・0 = 無期限）");
                    std::process::exit(2);
                }
            },
            "--long-query-time" => {
                let s: f64 = need(it.next(), "--long-query-time").parse().unwrap_or(-1.0);
                if !(0.0..=31_536_000.0).contains(&s) {
                    eprintln!("--long-query-time は 0 以上の秒数で書いてください");
                    std::process::exit(2);
                }
                cfg.long_query_time = std::time::Duration::from_secs_f64(s);
            }
            _ => path = a,
        }
    }
    let mut db = match Database::open(&path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("{path} を開けません: {e}");
            std::process::exit(1);
        }
    };
    if let Some(n) = db_name {
        db.set_database_name(&n);
    }
    if let Some(b) = pool_bytes {
        db.set_buffer_pool_size(b);
    }
    if let Some(b) = redo_bytes {
        db.set_checkpoint_bytes(b as u64 / 2);
    }
    if let Some(b) = dirty_bytes {
        db.set_unflushed_max(b / kurasql::pager::PAGE_SIZE);
    }
    // メモリの見張り：上限に近づいたら、落ちる代わりに文をエラーで止める
    match mem_limit.unwrap_or_else(|| kurasql::memguard::cgroup_limit().unwrap_or(0)) {
        0 => {}
        l => {
            kurasql::memguard::start(l);
            eprintln!("メモリの見張り：上限 {} MB（90% を超えたら文を止めます。--memory-limit で変えられます）", l >> 20);
        }
    }
    if let Err(e) = db.set_flush_log_at_trx_commit(flush_mode) {
        eprintln!("{e}");
        std::process::exit(2);
    }
    if no_tls && cfg.require_tls {
        eprintln!("--no-tls と --require-tls は同時に使えません");
        std::process::exit(2);
    }
    if !no_tls {
        let (cert, key) = match (tls_cert, tls_key) {
            (Some(c), Some(k)) => (std::path::PathBuf::from(c), std::path::PathBuf::from(k)),
            (None, None) => {
                let c = std::path::PathBuf::from(format!("{path}.cert.pem"));
                let k = std::path::PathBuf::from(format!("{path}.key.pem"));
                match kurasql::server::ensure_self_signed(&c, &k) {
                    Ok(true) => eprintln!("自己署名の証明書を作りました：{}（秘密鍵 {}）", c.display(), k.display()),
                    Ok(false) => {}
                    Err(e) => {
                        eprintln!("証明書を作れません: {e}");
                        std::process::exit(1);
                    }
                }
                (c, k)
            }
            _ => {
                eprintln!("--tls-cert と --tls-key は両方指定してください");
                std::process::exit(2);
            }
        };
        match kurasql::server::tls_config(&cert, &key) {
            Ok(t) => cfg.tls = Some(t),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
    }
    cfg.http = http_port.map(|p| (http_bind.clone(), p));
    let listener = match std::net::TcpListener::bind((bind.as_str(), port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{bind}:{port} で待ち受けられません: {e}");
            std::process::exit(1);
        }
    };
    eprintln!(
        "KuraSQL サーバ：{bind}:{port} で待ち受けます（データベース {}、ユーザー {}）",
        db.database_name(),
        cfg.user
    );
    if cfg.password.is_empty() {
        eprintln!("注意：パスワードが空です。--password か環境変数 KURASQL_PASSWORD で決めてください");
    }
    eprintln!(
        "暗号化：{}",
        if cfg.tls.is_none() { "使わない" } else if cfg.require_tls { "必須（TLS だけ受け付ける）" } else { "使える（クライアントが選ぶ）" }
    );
    if bind != "127.0.0.1" && bind != "localhost" && bind != "::1" && !cfg.require_tls {
        eprintln!("注意：{bind} で待ち受けるので、ほかのマシンからも接続できます。--require-tls で暗号化を必須にできます");
    }
    if let Err(e) = kurasql::server::serve(listener, db, cfg) {
        eprintln!("サーバが止まりました: {e}");
        std::process::exit(1);
    }
}

/// メモリの割り当ては mimalloc（glibc はスレッドごとに領域を増やし、手放したメモリが OS に戻りにくい。
/// アプリの試験で 20 分に 1.7GB まで増えて OOM で落とされた。領域を絞ると速さが半分になった）
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// 既定のデータファイル：kurasql.hdb。無くて前の名前の hakodb.hdb があればそれを使う
fn default_path() -> String {
    if !std::path::Path::new("kurasql.hdb").exists() && std::path::Path::new("hakodb.hdb").exists() {
        return "hakodb.hdb".into();
    }
    "kurasql.hdb".into()
}

fn main() {
    let all: Vec<String> = std::env::args().skip(1).collect();
    if all.first().is_some_and(|a| a == "serve") {
        serve(all[1..].to_vec());
        return;
    }
    let mut path = default_path();
    let mut exec: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return;
            }
            "-e" => match args.next() {
                Some(s) => exec = Some(s),
                None => {
                    eprintln!("-e のあとに SQL を書いてください");
                    std::process::exit(2);
                }
            },
            _ => path = a,
        }
    }

    let mut db = match Database::open(&path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("{path} を開けません: {e}");
            std::process::exit(1);
        }
    };

    if let Some(sql) = exec {
        let ok = run_sql(&mut db, &sql, false);
        // きちんと閉じる（本体に書き、WAL を空にする）。process::exit は閉じる処理を飛ばすので先に閉じる
        drop(db);
        std::process::exit(if ok { 0 } else { 1 });
    }

    let interactive = io::stdin().is_terminal();
    if interactive {
        println!("kurasql {} へようこそ（ファイル: {path}）", env!("CARGO_PKG_VERSION"));
        println!("SQL は ; で終わります。終了は exit");
    }
    let stdin = io::stdin();
    let mut lines = stdin.lock();
    let mut buf = String::new();
    let mut ok_all = true;
    // 文の区切り（DELIMITER // で変える。BEGIN ... END の本文に ; を書くため。mysql コマンドと同じ）
    let mut delim = String::from(";");
    loop {
        if interactive {
            let prompt = match (buf.trim().is_empty(), db.in_transaction()) {
                (true, false) => "kurasql> ",
                (true, true) => "kurasql*> ",
                (false, false) => "     -> ",
                (false, true) => "      -> ",
            };
            print!("{prompt}");
            io::stdout().flush().ok();
        }
        let mut line = String::new();
        match lines.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => {
                eprintln!("入力を読めません: {e}");
                break;
            }
        }
        if buf.trim().is_empty() {
            let t = line.trim().trim_end_matches(';').to_ascii_lowercase();
            if matches!(t.as_str(), "exit" | "quit" | "\\q") {
                break;
            }
            if matches!(t.as_str(), "help" | "\\h" | "\\?") {
                print_help();
                continue;
            }
            let lt = line.trim();
            if lt.len() > 9 && lt[..9].eq_ignore_ascii_case("DELIMITER") && lt.as_bytes()[9].is_ascii_whitespace() {
                delim = lt[9..].trim().to_string();
                continue;
            }
        }
        buf.push_str(&line);
        if delim == ";" {
            if statement_complete(&buf) {
                ok_all &= run_sql(&mut db, &buf, interactive);
                buf.clear();
            }
        } else if let Some(body) = buf.trim_end().strip_suffix(delim.as_str()) {
            let body = body.to_string();
            ok_all &= run_sql(&mut db, &body, interactive);
            buf.clear();
        }
    }
    if !buf.trim().is_empty() {
        ok_all &= run_sql(&mut db, &buf, interactive);
    }
    if db.in_transaction() {
        println!("確定していない変更は取り消しました（COMMIT していません）");
    }
    if interactive {
        println!("さようなら");
    }
    if !ok_all && !interactive {
        drop(db);
        std::process::exit(1);
    }
}

/// 結果を表示する（top：文の結果そのもの。日時の列の桁数をそろえる）
fn print_output(out: Output, secs: f64, top: bool) {
    match out {
        Output::Rows { columns, mut rows } => {
            // 日時の列は、秒の小数を列（式）の桁数ちょうどで出す（MySQL と同じ）
            let origins = if top { kurasql::resultmeta::take_result_origins() } else { Vec::new() };
            if origins.len() == columns.len() {
                for r in &mut rows {
                    for (v, o) in r.iter_mut().zip(&origins) {
                        if let Some(o) = o
                            && let Some(s) = kurasql::value::temporal_text(v, o.info.fsp)
                        {
                            *v = kurasql::Value::Text(s);
                        }
                    }
                }
            }
            if rows.is_empty() {
                println!("結果は 0 行です（{secs:.3} 秒）\n");
            } else {
                println!("{}", render_table(&columns, &rows));
                println!("{} 行（{secs:.3} 秒）\n", rows.len());
            }
        }
        Output::Affected(n) => println!("OK：{n} 行に反映しました（{secs:.3} 秒）\n"),
        Output::Message(m) => println!("OK：{m}（{secs:.3} 秒）\n"),
        // CALL：中の SELECT の結果を順に
        Output::Results(v) => {
            for o in v {
                print_output(o, secs, false);
            }
        }
    }
}

fn print_help() {
    println!(
        "使える SQL:
  CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL, price REAL, ok BOOL);
  DROP TABLE [IF EXISTS] t;
  INSERT INTO t (id, name) VALUES (1, 'a'), (2, 'b');
  SELECT 列, ... FROM t WHERE 条件 ORDER BY 列 [DESC] LIMIT n [OFFSET m];
  UPDATE t SET name = 'x' WHERE id = 1;
  DELETE FROM t WHERE id = 1;
  SHOW TABLES;  DESCRIBE t;
インデックス:
  CREATE [UNIQUE] INDEX 名前 ON t (列);  DROP INDEX 名前;  EXPLAIN SELECT ...;
履歴（書き換え・削除した行も残っています）:
  SELECT * FROM t AS OF '2026-12-01 10:00';   その時点の内容
  SELECT * FROM t ALL VERSIONS WHERE id = 1;  すべての版（_since・_until 付き）
  INSERT INTO t SELECT * FROM t AS OF '...' WHERE id = 1;  消した行を戻す
  PURGE HISTORY t [BEFORE '2026-11-01'];      古い履歴を消す
トランザクション:
  BEGIN;  ...;  COMMIT;   （ROLLBACK で取り消し。プロンプトが KuraSQL*> になります）
関数: COUNT SUM AVG MIN MAX / UPPER LOWER LENGTH ABS ROUND COALESCE CONCAT NOW
終了: exit"
    );
}

/// ; で文が終わったか（文字列やコメントの中の ; は数えない）
fn statement_complete(s: &str) -> bool {
    let cs: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut last = ' ';
    let mut quote: Option<char> = None;
    while i < cs.len() {
        let c = cs[i];
        let next = cs.get(i + 1).copied().unwrap_or('\0');
        if let Some(q) = quote {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
                last = c;
            }
            i += 1;
            continue;
        }
        if (c == '-' && next == '-') || c == '#' {
            while i < cs.len() && cs[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && next == '*' {
            i += 2;
            while i < cs.len() && !(cs[i] == '*' && cs.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
            continue;
        }
        if c == '\'' || c == '"' || c == '`' {
            quote = Some(c);
        }
        if !c.is_whitespace() {
            last = c;
        }
        i += 1;
    }
    quote.is_none() && last == ';'
}

/// SQL を実行して結果を表示する。エラーがあれば false。
fn run_sql(db: &mut Database, sql: &str, _interactive: bool) -> bool {
    let stmts = match parse(sql) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("エラー: {e}");
            return false;
        }
    };
    for stmt in stmts {
        let start = Instant::now();
        let res = db.execute_statement(stmt);
        let secs = start.elapsed().as_secs_f64();
        match res {
            Ok(out) => print_output(out, secs, true),
            Err(e) => {
                eprintln!("エラー: {e}\n");
                return false;
            }
        }
    }
    true
}
