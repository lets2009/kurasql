//! hakodb の対話画面
use hakodb::{format::render_table, parse, Database, Output};
use std::io::{self, BufRead, IsTerminal, Write};
use std::time::Instant;

const HELP: &str = "使い方: hakodb [データファイル] [-e \"SQL\"]
  データファイル  省略時は hakodb.hdb（無ければ作ります）
  -e \"SQL\"       SQL を実行して終わる";

fn main() {
    let mut path = String::from("hakodb.hdb");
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
        std::process::exit(if ok { 0 } else { 1 });
    }

    let interactive = io::stdin().is_terminal();
    if interactive {
        println!("hakodb {} へようこそ（ファイル: {path}）", env!("CARGO_PKG_VERSION"));
        println!("SQL は ; で終わります。終了は exit");
    }
    let stdin = io::stdin();
    let mut lines = stdin.lock();
    let mut buf = String::new();
    let mut ok_all = true;
    loop {
        if interactive {
            let prompt = match (buf.trim().is_empty(), db.in_transaction()) {
                (true, false) => "hakodb> ",
                (true, true) => "hakodb*> ",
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
        }
        buf.push_str(&line);
        if statement_complete(&buf) {
            ok_all &= run_sql(&mut db, &buf, interactive);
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
        std::process::exit(1);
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
  BEGIN;  ...;  COMMIT;   （ROLLBACK で取り消し。プロンプトが hakodb*> になります）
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
            Ok(Output::Rows { columns, rows }) => {
                if rows.is_empty() {
                    println!("結果は 0 行です（{secs:.3} 秒）\n");
                } else {
                    println!("{}", render_table(&columns, &rows));
                    println!("{} 行（{secs:.3} 秒）\n", rows.len());
                }
            }
            Ok(Output::Affected(n)) => println!("OK：{n} 行に反映しました（{secs:.3} 秒）\n"),
            Ok(Output::Message(m)) => println!("OK：{m}（{secs:.3} 秒）\n"),
            Err(e) => {
                eprintln!("エラー: {e}\n");
                return false;
            }
        }
    }
    true
}
