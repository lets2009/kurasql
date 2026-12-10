//! インデックス・履歴・トランザクションのテスト
use kurasql::{Database, Output, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!(
            "kurasql-ftest-{}-{}.hdb",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let t = TempFile(p);
        t.clean();
        t
    }
    fn wal(&self) -> PathBuf {
        PathBuf::from(format!("{}-wal", self.0.display()))
    }
    fn clean(&self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.wal());
        let _ = std::fs::remove_file(format!("{}2", self.wal().display()));
        let _ = std::fs::remove_file(format!("{}-dblwr", self.0.display()));
        let _ = std::fs::remove_file(format!("{}-seq", self.0.display()));
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        self.clean();
    }
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        o => panic!("表が返りませんでした: {o:?}"),
    }
}
fn one(db: &mut Database, sql: &str) -> Value {
    rows(db, sql).remove(0).remove(0)
}
fn int(i: i64) -> Value {
    Value::Int(i)
}
fn text(s: &str) -> Value {
    Value::Text(s.into())
}
fn plan(db: &mut Database, sql: &str) -> String {
    one(db, &format!("EXPLAIN {sql}")).to_string()
}
fn pause() {
    std::thread::sleep(std::time::Duration::from_millis(3));
}

// ---------- インデックス ----------

#[test]
fn primary_key_uses_index() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)").unwrap();
    assert!(plan(&mut db, "SELECT * FROM t WHERE id = 3").contains("インデックス PRIMARY で id = 3"));
    assert!(plan(&mut db, "SELECT * FROM t WHERE 3 < id AND id <= 9").contains("id > 3 AND id <= 9"));
    assert!(plan(&mut db, "SELECT * FROM t WHERE name = 'a'").contains("全件"));
    // 型が合わない値（2.5）は全件読みにする
    assert!(plan(&mut db, "SELECT * FROM t WHERE id = 2.5").contains("全件"));
}

#[test]
fn index_results_match_full_scan() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    // n と m は同じ値。n にだけインデックスを付けて、結果を比べる
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, n INT, m INT, s TEXT, s2 TEXT); BEGIN")
        .unwrap();
    let mut x: u64 = 12345;
    for chunk in 0..20 {
        let vals: Vec<String> = (0..100)
            .map(|i| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let v = (x >> 33) % 500;
                let v = if v == 7 { "NULL".to_string() } else { v.to_string() };
                let s = format!("'k{:03}'", (x >> 20) % 300);
                format!("({}, {v}, {v}, {s}, {s})", chunk * 100 + i)
            })
            .collect();
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    }
    db.execute("COMMIT; CREATE INDEX ix_n ON t (n); CREATE INDEX ix_s ON t (s)").unwrap();
    db.execute("UPDATE t SET n = n + 1000, m = m + 1000 WHERE id % 7 = 0").unwrap();
    db.execute("DELETE FROM t WHERE id % 11 = 0").unwrap();

    for cond in [
        "= 42", "> 450", ">= 450", "< 30", "<= 30", "> 1200", "= 7", "BETWEEN 100 AND 200",
    ] {
        let q = |c: &str| format!("SELECT COUNT(*), SUM(id) FROM t WHERE {c} {cond}");
        assert!(plan(&mut db, &q("n")).contains("ix_n"), "{cond}");
        assert_eq!(rows(&mut db, &q("n")), rows(&mut db, &q("m")), "条件 {cond}");
    }
    for cond in ["= 'k100'", "> 'k250'", "< 'k010'"] {
        let q = |c: &str| format!("SELECT COUNT(*), SUM(id) FROM t WHERE {c} {cond}");
        assert!(plan(&mut db, &q("s")).contains("ix_s"));
        assert_eq!(rows(&mut db, &q("s")), rows(&mut db, &q("s2")), "条件 {cond}");
    }
    // 開き直しても同じ
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM t WHERE n > 300"),
        rows(&mut db, "SELECT COUNT(*) FROM t WHERE m > 300")
    );
}

#[test]
fn unique_index() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE u (id INT PRIMARY KEY, mail TEXT);
         INSERT INTO u VALUES (1, 'a@x'), (2, 'b@x'), (3, NULL), (4, NULL);
         CREATE UNIQUE INDEX ux_mail ON u (mail);",
    )
    .unwrap();
    let e = db.execute("INSERT INTO u VALUES (5, 'a@x')").unwrap_err().to_string();
    assert!(e.contains("ux_mail"), "{e}");
    // 重複がある列には作れない
    db.execute("CREATE TABLE v (x INT); INSERT INTO v VALUES (1), (1)").unwrap();
    assert!(db.execute("CREATE UNIQUE INDEX ux_x ON v (x)").is_err());
    assert_eq!(one(&mut db, "DESCRIBE v").to_string(), "x");
    // 値を入れ替えるのは OK
    db.execute("UPDATE u SET id = 3 - id WHERE id IN (1, 2)").unwrap();
    assert_eq!(one(&mut db, "SELECT mail FROM u WHERE id = 2"), text("a@x"));
    // 主キーを外して付け直す（MySQL と同じく DROP INDEX PRIMARY も使える）
    db.execute("DROP INDEX `PRIMARY` ON u").unwrap();
    db.execute("ALTER TABLE u ADD PRIMARY KEY (id)").unwrap();
    assert!(db.execute("INSERT INTO u VALUES (1, 'q@x')").is_err());
    db.execute("DROP INDEX ux_mail").unwrap();
    db.execute("INSERT INTO u VALUES (8, 'a@x')").unwrap();
}

// ---------- 履歴 ----------

#[test]
fn history_as_of_and_all_versions() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE p (id INT PRIMARY KEY, price INT); INSERT INTO p VALUES (1, 100), (2, 200)")
        .unwrap();
    pause();
    let t1 = one(&mut db, "SELECT NOW(6)").to_string();
    pause();
    db.execute("UPDATE p SET price = 150 WHERE id = 1").unwrap();
    pause();
    let t2 = one(&mut db, "SELECT NOW(6)").to_string();
    pause();
    db.execute("DELETE FROM p WHERE id = 2").unwrap();

    assert_eq!(
        rows(&mut db, "SELECT id, price FROM p ORDER BY id"),
        vec![vec![int(1), int(150)]]
    );
    assert_eq!(
        rows(&mut db, &format!("SELECT id, price FROM p AS OF '{t1}' ORDER BY id")),
        vec![vec![int(1), int(100)], vec![int(2), int(200)]]
    );
    assert_eq!(
        rows(&mut db, &format!("SELECT id, price FROM p FOR SYSTEM_TIME AS OF '{t2}' ORDER BY id")),
        vec![vec![int(1), int(150)], vec![int(2), int(200)]]
    );
    // 作る前の時点では何も無い
    assert_eq!(rows(&mut db, "SELECT * FROM p AS OF '2000-01-01'").len(), 0);
    // すべての版
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM p ALL VERSIONS"), int(3));
    let v = rows(&mut db, "SELECT price, _until FROM p ALL VERSIONS WHERE id = 1 ORDER BY _since");
    assert_eq!(v[0][0], int(100));
    assert!(matches!(&v[0][1], Value::DateTime(_)));
    assert_eq!(v[1], vec![int(150), Value::Null]);
    // 消した行を戻す
    db.execute(&format!("INSERT INTO p SELECT * FROM p AS OF '{t1}' WHERE id = 2")).unwrap();
    assert_eq!(one(&mut db, "SELECT price FROM p WHERE id = 2"), int(200));
    // 古い履歴を消す
    assert_eq!(db.execute("PURGE HISTORY p").unwrap(), vec![Output::Affected(2)]);
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM p ALL VERSIONS"), int(2));
    // 時刻の書き間違い
    let e = db.execute("SELECT * FROM p AS OF 'きのう'").unwrap_err().to_string();
    assert!(e.contains("時刻"), "{e}");
}

#[test]
fn same_transaction_changes_leave_one_version() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE c (id INT PRIMARY KEY, n INT)").unwrap();
    db.execute(
        "BEGIN; INSERT INTO c VALUES (1, 0);
         UPDATE c SET n = 1; UPDATE c SET n = 2; UPDATE c SET n = 3; COMMIT",
    )
    .unwrap();
    // 途中の値は履歴に残さない
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM c ALL VERSIONS"), int(1));
    assert_eq!(one(&mut db, "SELECT n FROM c"), int(3));
}

#[test]
fn unchanged_update_makes_no_version() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE c (id INT PRIMARY KEY, n INT); INSERT INTO c VALUES (1, 5)").unwrap();
    assert_eq!(db.execute("UPDATE c SET n = 5").unwrap(), vec![Output::Affected(0)]);
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM c ALL VERSIONS"), int(1));
}

// ---------- トランザクション ----------

#[test]
fn commit_and_rollback() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE a (id INT PRIMARY KEY, bal INT); INSERT INTO a VALUES (1, 100), (2, 0)")
        .unwrap();
    db.execute("BEGIN; UPDATE a SET bal = bal - 30 WHERE id = 1; UPDATE a SET bal = bal + 30 WHERE id = 2")
        .unwrap();
    assert!(db.in_transaction());
    assert_eq!(one(&mut db, "SELECT bal FROM a WHERE id = 2"), int(30));
    db.execute("ROLLBACK").unwrap();
    assert_eq!(rows(&mut db, "SELECT bal FROM a ORDER BY id"), vec![vec![int(100)], vec![int(0)]]);

    db.execute("BEGIN; UPDATE a SET bal = 70 WHERE id = 1; CREATE TABLE tmp (x INT); COMMIT").unwrap();
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT bal FROM a WHERE id = 1"), int(70));
    assert_eq!(rows(&mut db, "SHOW TABLES").len(), 2);
}

#[test]
fn failed_statement_inside_transaction_keeps_earlier_changes() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY); BEGIN; INSERT INTO t VALUES (1)").unwrap();
    // 2 行目が重複して失敗 → この文（2 と 1）だけ取り消し
    assert!(db.execute("INSERT INTO t VALUES (2), (1)").is_err());
    assert!(db.in_transaction());
    db.execute("INSERT INTO t VALUES (3); COMMIT").unwrap();
    assert_eq!(rows(&mut db, "SELECT id FROM t ORDER BY id"), vec![vec![int(1)], vec![int(3)]]);
    // 途中の BEGIN は、MySQL と同じく前のトランザクションを確定してから始める
    db.execute("BEGIN; INSERT INTO t VALUES (7); BEGIN; INSERT INTO t VALUES (8); ROLLBACK").unwrap();
    assert_eq!(rows(&mut db, "SELECT id FROM t ORDER BY id"), vec![vec![int(1)], vec![int(3)], vec![int(7)]]);
}

#[test]
fn uncommitted_changes_are_lost_on_close() {
    let f = TempFile::new();
    {
        let mut db = Database::open(&f.0).unwrap();
        db.execute("CREATE TABLE t (id INT); BEGIN; INSERT INTO t VALUES (1)").unwrap();
    }
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(0));
}

#[test]
fn recovers_from_crash_after_wal() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY); BEGIN").unwrap();
    db.execute("INSERT INTO t VALUES (1), (2), (3)").unwrap();
    db.crash_after_wal().unwrap();
    assert!(std::fs::metadata(f.wal()).unwrap().len() > 0);
    // 開くと WAL から直る
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE id >= 2"), int(2));
    assert_eq!(std::fs::metadata(f.wal()).unwrap().len(), 0);
}

#[test]
fn torn_wal_is_ignored() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY); BEGIN; INSERT INTO t VALUES (1)").unwrap();
    db.crash_after_wal().unwrap();
    // WAL の書き込み途中で落ちた（最後が欠けた）ことにする
    // （WAL の後ろは 0 で確保してあることがあるので、記録の終わり＝0 でない最後のバイトから削る）
    let wal = std::fs::read(f.wal()).unwrap();
    let end = wal.iter().rposition(|&b| b != 0).unwrap() + 1;
    std::fs::write(f.wal(), &wal[..end - 100]).unwrap();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(0));
}

#[test]
fn file_is_locked_while_open() {
    let f = TempFile::new();
    let _db = Database::open(&f.0).unwrap();
    let e = Database::open(&f.0).err().unwrap().to_string();
    assert!(e.contains("ほかのプログラム"), "{e}");
}

#[test]
fn load_data_from_file() {
    let f = TempFile::new();
    let csv = format!("{}.csv", f.0.display());
    // SQL の文字列の中では \ を 2 つ重ねる（Windows のパス。MySQL と同じ）
    let csv_sql = csv.replace('\\', "\\\\");
    std::fs::write(&csv, "id,name,price,day\n1,\"りんご, 青森\",120,2026-12-01\n2,\"say \"\"hi\"\"\",,2026-12-02\n3,\\N,300,\n2,dup,1,2026-01-01\n").unwrap();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE p (id INT PRIMARY KEY, name VARCHAR(30), price INT, day DATE, note VARCHAR(10) DEFAULT 'なし')").unwrap();
    let sql = format!(
        "LOAD DATA INFILE '{csv_sql}' IGNORE INTO TABLE p FIELDS TERMINATED BY ',' OPTIONALLY ENCLOSED BY '\"' LINES TERMINATED BY '\\n' IGNORE 1 LINES (id, name, @p, day) SET price = NULLIF(@p, '') * 2"
    );
    match db.execute(&sql).unwrap().pop().unwrap() {
        Output::Affected(n) => assert_eq!(n, 3),
        o => panic!("{o:?}"),
    }
    let rows = match db.execute("SELECT name, price, day, note FROM p ORDER BY id").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        o => panic!("{o:?}"),
    };
    assert_eq!(rows[0][0], Value::Text("りんご, 青森".into()));
    assert_eq!(rows[0][1], Value::Int(240));
    assert_eq!(rows[1][0], Value::Text("say \"hi\"".into()));
    assert_eq!(rows[1][1], Value::Null);
    assert_eq!(rows[2][0], Value::Null);
    assert_eq!(rows[2][2], Value::Null);
    assert_eq!(rows[2][3], Value::Text("なし".into()));
    // IGNORE が無ければ重複でエラー（全部取り消し）
    db.execute("DELETE FROM p").unwrap();
    let sql2 = sql.replace(" IGNORE INTO", " INTO");
    assert!(db.execute(&sql2).is_err());
    let _ = std::fs::remove_file(&csv);
}

#[test]
fn optimize_table_shrinks_the_file() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(100), INDEX (name)); CREATE TABLE u (id INT PRIMARY KEY)").unwrap();
    db.execute("BEGIN").unwrap();
    for k in 0..40 {
        let vals: Vec<String> = (0..500).map(|i| format!("({}, '{}')", k * 500 + i, "x".repeat(60))).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    }
    db.execute("COMMIT; INSERT INTO u VALUES (1)").unwrap();
    db.execute("UPDATE t SET name = 'keep' WHERE id % 100 = 0").unwrap();
    db.checkpoint().unwrap();
    let before = std::fs::metadata(&f.0).unwrap().len();
    db.execute("DELETE FROM t WHERE id % 100 <> 0").unwrap();
    // 履歴を残したままなら、詰めても版は全部残る
    match db.execute("OPTIMIZE TABLE t").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => assert_eq!(rows[0][3], text("OK")),
        o => panic!("{o:?}"),
    }
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t ALL VERSIONS"), int(20200));
    // 履歴を消してから詰めると、ファイルが小さくなる
    db.execute("PURGE HISTORY FROM t; VACUUM").unwrap();
    db.checkpoint().unwrap();
    let after = std::fs::metadata(&f.0).unwrap().len();
    eprintln!("ファイル：{before} → {after} バイト");
    assert!(after * 5 < before, "{before} → {after}");
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE name = 'keep'"), int(200));
    assert_eq!(one(&mut db, "SELECT name FROM t WHERE id = 1500"), text("keep"));
    // 開き直しても同じ。その後も書ける
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    db.execute("INSERT INTO t VALUES (99999, 'new'); INSERT INTO u VALUES (2)").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(201));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM u"), int(2));
    assert!(matches!(db.execute("ANALYZE TABLE t, u; CHECK TABLE t").unwrap().pop().unwrap(), Output::Rows { .. }));
}

#[test]
fn history_lookups_use_the_primary_key() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE p (id INT PRIMARY KEY, price INT)").unwrap();
    let vals: Vec<String> = (0..2000).map(|i| format!("({i}, 100)")).collect();
    db.execute(&format!("INSERT INTO p VALUES {}", vals.join(","))).unwrap();
    let mut marks = Vec::new();
    for k in 1..=5 {
        std::thread::sleep(std::time::Duration::from_millis(5));
        marks.push(match one(&mut db, "SELECT NOW(6)") {
            Value::DateTime(_) => one(&mut db, "SELECT CAST(NOW(6) AS CHAR)").to_string(),
            v => v.to_string(),
        });
        std::thread::sleep(std::time::Duration::from_millis(5));
        db.execute(&format!("UPDATE p SET price = {} WHERE id % 7 = {}", 100 + k, k % 7)).unwrap();
    }
    db.execute("DELETE FROM p WHERE id = 5; UPDATE p SET id = 99999 WHERE id = 12").unwrap();
    let col = |db: &mut Database, sql: &str| -> Vec<String> {
        match db.execute(sql).unwrap().pop().unwrap() {
            Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect(),
            o => panic!("{o:?}"),
        }
    };
    // 主キーで引いた結果は、全件を読んだ結果（id + 0 で主キーを使わせない）と同じ
    for (q, tail) in [
        ("SELECT id, price FROM p ALL VERSIONS WHERE {C} ORDER BY id, _since", ""),
        ("SELECT id, price FROM p AS OF '{M}' WHERE {C} ORDER BY id", ""),
    ] {
        let _ = tail;
        for m in &marks {
            for c in ["id = 1", "id = 5", "id = 12", "id BETWEEN 3 AND 40", "id >= 1990"] {
                let fast = col(&mut db, &q.replace("{M}", m).replace("{C}", c));
                let slow = col(&mut db, &q.replace("{M}", m).replace("{C}", &c.replace("id", "id + 0")));
                assert_eq!(fast, slow, "{q} {c} {m}");
            }
        }
    }
    // 中身も確かめる（1 回目の更新で id = 1 は 101 になった）
    assert_eq!(col(&mut db, &format!("SELECT id, price FROM p AS OF '{}' WHERE id = 1", marks[0])), ["1|100"]);
    assert_eq!(col(&mut db, &format!("SELECT id, price FROM p AS OF '{}' WHERE id = 1", marks[1])), ["1|101"]);
    assert_eq!(col(&mut db, &format!("SELECT id FROM p AS OF '{}' WHERE id = 12", marks[4])), ["12"]);
    assert!(col(&mut db, "SELECT id FROM p WHERE id = 12").is_empty());
    let plan = col(&mut db, &format!("EXPLAIN SELECT * FROM p AS OF '{}' WHERE id = 1", marks[0])).join(" / ");
    assert!(plan.contains("履歴のインデックス"), "{plan}");
    // 履歴を消すと、履歴のインデックスからも消える。詰め直しても使える
    db.execute("PURGE HISTORY FROM p; OPTIMIZE TABLE p").unwrap();
    assert_eq!(col(&mut db, "SELECT price FROM p ALL VERSIONS WHERE id = 1"), ["101"]);
    assert_eq!(col(&mut db, "SELECT price FROM p ALL VERSIONS WHERE id = 3"), ["103"]);
}

#[test]
fn change_notifications_survive_reopen() {
    let f = TempFile::new();
    let changes = |db: &mut Database, sql: &str| -> Vec<Vec<Value>> {
        match db.execute(sql).unwrap().pop().unwrap() {
            Output::Rows { rows, .. } => rows,
            o => panic!("{o:?}"),
        }
    };
    {
        let mut db = Database::open(&f.0).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 10), (2, 20)").unwrap();
        db.execute("BEGIN; UPDATE t SET v = 99; ROLLBACK").unwrap();
        db.execute("UPDATE t SET v = 11 WHERE id = 1").unwrap();
    }
    let mut db = Database::open(&f.0).unwrap();
    db.execute("LISTEN *").unwrap();
    // 開き直しても残っている。取り消した変更は無い
    let rows = changes(&mut db, "SHOW CHANGES SINCE 0");
    let got: Vec<(i64, String, String)> = rows.iter().map(|r| (match r[0] { Value::Int(i) => i, _ => 0 }, r[2].to_string(), r[3].to_string())).collect();
    assert_eq!(got, [(1, "t".into(), "create".into()), (2, "t".into(), "data".into()), (3, "t".into(), "data".into())], "{rows:?}");
    assert_eq!(rows[1][4], Value::Int(2));
    assert!(rows[2][7].to_string().contains("\"updated\": [1]"), "{}", rows[2][7]);
    // 番号は続きから
    db.execute("DELETE FROM t WHERE id = 2").unwrap();
    let rows = changes(&mut db, "SHOW CHANGES");
    assert_eq!((rows.len(), rows[0][0].clone()), (1, Value::Int(4)));
    // 途中から
    assert_eq!(changes(&mut db, "SHOW CHANGES SINCE 2").len(), 2);
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    db.execute("LISTEN t").unwrap();
    assert_eq!(changes(&mut db, "SHOW CHANGES SINCE 3")[0][6], Value::Int(1));
}

#[test]
fn old_change_notifications_are_trimmed() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    // 100 表 × 125 回の確定 = 12,500 件の通知
    for i in 0..100 {
        db.execute(&format!("CREATE TABLE t{i} (id INT PRIMARY KEY)")).unwrap();
    }
    for k in 0..125 {
        let mut sql = String::from("BEGIN;");
        for i in 0..100 {
            sql.push_str(&format!("INSERT INTO t{i} VALUES ({k});"));
        }
        sql.push_str("COMMIT");
        db.execute(&sql).unwrap();
    }
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    db.execute("LISTEN *").unwrap();
    let rows = match db.execute("SHOW CHANGES SINCE 0").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        o => panic!("{o:?}"),
    };
    // 新しい 1 万件まで（詰め直すのは 1 万 2 千件を超えたとき）。最後の番号は 100 + 12,500
    assert!(rows.len() <= 12_000 && rows.len() >= 10_000, "{}", rows.len());
    assert_eq!(rows.last().unwrap()[0], Value::Int(12_600));
}

#[test]
fn large_values_use_overflow_pages() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE doc (id INT PRIMARY KEY, title VARCHAR(50), body LONGTEXT, img LONGBLOB)").unwrap();
    // 小さい行と大きい行（1MB）をまぜる
    db.execute("INSERT INTO doc VALUES (1, 'small', 'a', NULL)").unwrap();
    db.execute("INSERT INTO doc VALUES (2, 'big', REPEAT('あいう', 350000), REPEAT('x', 200000))").unwrap();
    db.execute("INSERT INTO doc VALUES (3, 'mid', REPEAT('b', 3000), NULL)").unwrap();
    assert_eq!(one(&mut db, "SELECT OCTET_LENGTH(body) FROM doc WHERE id = 2"), int(3_150_000));
    assert_eq!(one(&mut db, "SELECT OCTET_LENGTH(img) FROM doc WHERE id = 2"), int(200_000));
    assert_eq!(one(&mut db, "SELECT SUBSTRING(body, 349999 * 3 + 1, 3) FROM doc WHERE id = 2"), text("あいう"));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM doc WHERE body LIKE 'b%'"), int(1));
    // 変更すると古い版は履歴に残り、新しい版も読める
    db.execute("UPDATE doc SET body = CONCAT(body, 'おわり') WHERE id = 2").unwrap();
    assert_eq!(one(&mut db, "SELECT RIGHT(body, 3) FROM doc WHERE id = 2"), text("おわり"));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM doc ALL VERSIONS WHERE id = 2"), int(2));
    // 取り消しでは元に戻る
    db.execute("BEGIN; UPDATE doc SET body = 'x' WHERE id = 2; DELETE FROM doc WHERE id = 3; ROLLBACK").unwrap();
    assert_eq!(one(&mut db, "SELECT OCTET_LENGTH(body) FROM doc WHERE id = 2"), int(3_150_009));
    assert_eq!(one(&mut db, "SELECT OCTET_LENGTH(body) FROM doc WHERE id = 3"), int(3000));
    db.execute("BEGIN; INSERT INTO doc VALUES (9, 'tmp', REPEAT('t', 100000), NULL); ROLLBACK").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM doc WHERE id = 9"), int(0));
    // 開き直しても同じ
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT OCTET_LENGTH(body) FROM doc WHERE id = 2"), int(3_150_009));
    assert_eq!(one(&mut db, "SELECT OCTET_LENGTH(img) FROM doc WHERE id = 2"), int(200_000));
    // 消して、履歴も消して詰めると、ファイルが小さくなる（あふれページも空きに戻る）
    db.checkpoint().unwrap();
    let before = std::fs::metadata(&f.0).unwrap().len();
    db.execute("DELETE FROM doc WHERE id = 2; PURGE HISTORY FROM doc; VACUUM").unwrap();
    db.checkpoint().unwrap();
    let after = std::fs::metadata(&f.0).unwrap().len();
    assert!(after * 10 < before, "{before} → {after}");
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM doc"), int(2));
    // 空いたページを使って、また大きな値を書ける
    db.execute("INSERT INTO doc VALUES (4, 'again', REPEAT('z', 500000), NULL)").unwrap();
    db.execute("ALTER TABLE doc ADD COLUMN memo TEXT").unwrap();
    assert_eq!(one(&mut db, "SELECT OCTET_LENGTH(body) FROM doc WHERE id = 4"), int(500_000));
    db.execute("OPTIMIZE TABLE doc").unwrap();
    assert_eq!(one(&mut db, "SELECT OCTET_LENGTH(body) FROM doc WHERE id = 4"), int(500_000));
    // 上限を超える行はエラー
    assert_eq!(one(&mut db, "SELECT REPEAT('q', 70000000) IS NULL"), Value::Bool(true));
    let e = db.execute("INSERT INTO doc VALUES (5, 'huge', REPEAT('q', 40000000), REPEAT('r', 40000000), NULL)").unwrap_err();
    assert!(e.to_string().contains("大きすぎ"), "{e}");
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM doc"), int(3));
}

#[test]
fn backup_to_file() {
    let f = TempFile::new();
    let b = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(20), body LONGTEXT, INDEX (name))").unwrap();
    db.execute("INSERT INTO t VALUES (1, 'a', REPEAT('x', 100000)), (2, 'b', 'y')").unwrap();
    db.execute("UPDATE t SET name = 'c' WHERE id = 2").unwrap();
    // 確定していないトランザクションの行は、写しには入らない
    db.execute("BEGIN; INSERT INTO t VALUES (3, 'pending', 'z'); UPDATE t SET name = 'zz' WHERE id = 1").unwrap();
    let out = db.execute(&format!("BACKUP TO '{}'", b.0.display().to_string().replace('\\', "\\\\"))).unwrap().pop().unwrap();
    match out {
        Output::Rows { columns, rows } => {
            assert_eq!(columns, vec!["file", "bytes", "seconds"]);
            assert_eq!(rows[0][1], int(std::fs::metadata(&b.0).unwrap().len() as i64));
        }
        o => panic!("{o:?}"),
    }
    // 同じ名前には上書きしない
    assert!(db.execute(&format!("BACKUP TO '{}'", b.0.display().to_string().replace('\\', "\\\\"))).is_err());
    db.execute("COMMIT").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(3));
    // 写しを開くと、写した時点の確定済みの内容（履歴も）
    let mut copy = Database::open(&b.0).unwrap();
    assert_eq!(one(&mut copy, "SELECT COUNT(*) FROM t"), int(2));
    assert_eq!(one(&mut copy, "SELECT name FROM t WHERE id = 1"), text("a"));
    assert_eq!(one(&mut copy, "SELECT id FROM t WHERE name = 'c'"), int(2));
    assert_eq!(one(&mut copy, "SELECT OCTET_LENGTH(body) FROM t WHERE id = 1"), int(100_000));
    assert_eq!(one(&mut copy, "SELECT COUNT(*) FROM t ALL VERSIONS WHERE id = 2"), int(2));
    // 写しはそのまま使える
    copy.execute("INSERT INTO t VALUES (10, 'new', '')").unwrap();
    assert_eq!(one(&mut copy, "SELECT COUNT(*) FROM t"), int(3));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE id = 10"), int(0));
    // 文の誤り
    assert!(db.execute("BACKUP TO t").is_err());
}

#[test]
fn processlist_and_time_limit_without_server() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (x INT)").unwrap();
    let vals: Vec<String> = (0..3000).map(|i| format!("({i})")).collect();
    db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    // サーバーでなければ、一覧は自分だけ。KILL できる相手はいない
    match db.execute("SHOW PROCESSLIST").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => assert_eq!(rows.len(), 1),
        o => panic!("{o:?}"),
    }
    assert!(db.execute("KILL 5").is_err());
    // max_execution_time は SELECT にだけ効く
    let t0 = std::time::Instant::now();
    let e = db.execute("SELECT /*+ MAX_EXECUTION_TIME(100) */ COUNT(*) FROM t a, t b WHERE a.x + b.x = -1").unwrap_err();
    assert!(e.to_string().contains("max_execution_time"), "{e}");
    assert!(t0.elapsed() < std::time::Duration::from_secs(2));
    db.execute("SET max_execution_time = 100").unwrap();
    assert!(db.execute("SELECT COUNT(*) FROM t a, t b WHERE a.x + b.x = -1").is_err());
    // 書き込みには効かない。ほかの /*+ */ はコメント
    db.execute("UPDATE t SET x = x + 0").unwrap();
    assert_eq!(one(&mut db, "SELECT /*+ BKA(t) */ COUNT(*) FROM t"), int(3000));
    assert_eq!(one(&mut db, "SELECT COUNT(*) /*+ x */ FROM t"), int(3000));
}

#[test]
fn lost_data_writes_come_back_from_the_wal() {
    // 確定では WAL だけを同期する。本体への書き込みが OS ごと失われても、WAL から戻る
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT, INDEX (v))").unwrap();
    db.execute("INSERT INTO t VALUES (1, 'a')").unwrap();
    db.checkpoint().unwrap();
    let snapshot = std::fs::read(&f.0).unwrap();
    for i in 2..=50 {
        db.execute(&format!("INSERT INTO t VALUES ({i}, '{}')", "x".repeat(i * 15))).unwrap();
    }
    db.execute("UPDATE t SET v = 'b' WHERE id = 1; DELETE FROM t WHERE id = 3").unwrap();
    db.simulate_crash();
    // 本体を、最後に同期した時点に戻す（それより後の書き込みは届いていなかったことにする）
    std::fs::write(&f.0, &snapshot).unwrap();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(49));
    assert_eq!(one(&mut db, "SELECT v FROM t WHERE id = 1"), text("b"));
    assert_eq!(one(&mut db, "SELECT id FROM t WHERE v = 'b'"), int(1));
    assert_eq!(one(&mut db, "SELECT LENGTH(v) FROM t WHERE id = 50"), int(750));
    assert_eq!(std::fs::metadata(f.wal()).unwrap().len(), 0);
}

#[test]
fn wal_switching_and_background_checkpoints() {
    // WAL を何度も切り替え（裏でチェックポイント）ながら書き、途中で落ちても全部戻る
    let f = TempFile::new();
    let wal2 = PathBuf::from(format!("{}2", f.wal().display()));
    let mut db = Database::open(&f.0).unwrap();
    db.set_checkpoint_bytes(64 * 1024);
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)").unwrap();
    let mut used2 = false;
    for i in 0..400 {
        db.execute(&format!("INSERT INTO t VALUES ({i}, {i})")).unwrap();
        if i % 7 == 0 {
            db.execute(&format!("UPDATE t SET v = v + 1 WHERE id = {}", i / 2)).unwrap();
        }
        used2 |= std::fs::metadata(&wal2).map(|m| m.len() > 0).unwrap_or(false);
    }
    assert!(used2, "-wal2 が使われていません");
    db.simulate_crash();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(400));
    assert_eq!(one(&mut db, "SELECT SUM(v) FROM t"), int((0..400).sum::<i64>() + 58));
    // 閉じると両方とも空になる
    db.execute("INSERT INTO t VALUES (1000, 0)").unwrap();
    drop(db);
    assert_eq!(std::fs::metadata(f.wal()).unwrap().len(), 0);
    assert_eq!(std::fs::metadata(&wal2).unwrap().len(), 0);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(401));
}

#[test]
fn flush_log_at_trx_commit_2() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("SET GLOBAL innodb_flush_log_at_trx_commit = 2").unwrap();
    assert_eq!(one(&mut db, "SELECT @@innodb_flush_log_at_trx_commit"), int(2));
    db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    for i in 0..100 {
        db.execute(&format!("INSERT INTO t VALUES ({i})")).unwrap();
    }
    // プログラムが落ちても（OS は生きている）、確定したものは失われない
    db.simulate_crash();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(100));
    assert_eq!(one(&mut db, "SELECT @@innodb_flush_log_at_trx_commit"), int(1));
    assert!(db.execute("SET GLOBAL innodb_flush_log_at_trx_commit = 3").is_err());
}

#[test]
fn torn_pages_come_back_from_full_images_and_diffs() {
    // チェックポイントの後に書き換わったページが、本体で全部壊れていても（書きかけ）、
    // WAL のページ丸ごと＋差分から戻る
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, cat INT, v VARCHAR(50), INDEX (cat))").unwrap();
    let vals: Vec<String> = (0..3000).map(|i| format!("({i}, {}, 'v{i}')", i % 10)).collect();
    db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    db.checkpoint().unwrap();
    let before = std::fs::read(&f.0).unwrap();
    // 同じページを何度も書き換える（2 回目からは WAL に差分で書かれる）
    for k in 0..20 {
        db.execute(&format!("UPDATE t SET v = 'k{k}' WHERE cat = {}", k % 10)).unwrap();
        db.execute(&format!("INSERT INTO t VALUES ({}, 1, 'n')", 10000 + k)).unwrap();
        db.execute(&format!("DELETE FROM t WHERE id = {}", k * 7)).unwrap();
    }
    let expect_sum = one(&mut db, "SELECT SUM(LENGTH(v)) FROM t");
    let expect_k = one(&mut db, "SELECT COUNT(*) FROM t WHERE v = 'k19'");
    // 本体に書いた（同期はしていない）ところで落ちたことにする
    db.flush_pages().unwrap();
    db.simulate_crash();
    let after = std::fs::read(&f.0).unwrap();
    // 差分で書いているので、WAL は全ページを毎回書くより十分小さい
    // （WAL は前もって 0 で埋めて確保することがあるので、大きさではなく書いた量＝0 でないバイトで見る）
    let wal2 = PathBuf::from(format!("{}2", f.wal().display()));
    let wal_len: usize = [f.wal(), wal2].iter().map(|p| std::fs::read(p).map(|d| d.iter().filter(|&&b| b != 0).count()).unwrap_or(0)).sum();
    assert!(wal_len < 4 * 1024 * 1024, "WAL {wal_len} バイト");
    // 変わったページを全部こわす
    let mut torn = after.clone();
    let mut broken = 0;
    for (p, chunk) in torn.chunks_mut(4096).enumerate() {
        let old = before.get(p * 4096..(p + 1) * 4096);
        if old != Some(&*chunk) {
            chunk.fill(0xAB);
            broken += 1;
        }
    }
    assert!(broken > 10, "{broken}");
    std::fs::write(&f.0, &torn).unwrap();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT SUM(LENGTH(v)) FROM t"), expect_sum);
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE v = 'k19'"), expect_k);
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE cat = 1"), int(300 + 20 - 2));
    assert!(matches!(db.execute("CHECK TABLE t").unwrap().pop().unwrap(), Output::Rows { .. }));
}

#[test]
fn deferred_page_writes_survive_crashes() {
    // 本体へ書くのを後回しにしたページ・書きかけのページがあっても、落ちた後に戻る
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.set_unflushed_max(8);
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, cat INT, v VARCHAR(40), INDEX (cat))").unwrap();
    let vals: Vec<String> = (0..2000).map(|i| format!("({i}, {}, 'v{i}')", i % 20)).collect();
    db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    for k in 0..20 {
        db.execute(&format!("UPDATE t SET v = 'k{k}' WHERE cat = {k}")).unwrap();
    }
    db.execute("DELETE FROM t WHERE id < 100").unwrap();
    db.simulate_crash();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(1900));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE v = 'k7'"), int(95));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE cat = 7"), int(95));
    // 閉じると全部本体に書かれ、WAL は空
    db.execute("UPDATE t SET v = 'z' WHERE id = 500").unwrap();
    drop(db);
    assert_eq!(std::fs::metadata(f.wal()).unwrap().len(), 0);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT v FROM t WHERE id = 500"), text("z"));
}

#[test]
fn torn_doublewrite_falls_back_to_the_wal() {
    // ダブルライトの写しを書いている途中で落ちた（写しが欠けていて、本体は古いまま）：WAL の差分から戻る
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)").unwrap();
    let vals: Vec<String> = (0..2000).map(|i| format!("({i}, 0)")).collect();
    db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    db.checkpoint().unwrap();
    let old = std::fs::read(&f.0).unwrap();
    for k in 1..=5 {
        db.execute(&format!("UPDATE t SET v = v + {k} WHERE id % 3 = 0")).unwrap();
    }
    db.flush_pages().unwrap();
    db.simulate_crash();
    let dblwr = PathBuf::from(format!("{}-dblwr", f.0.display()));
    let d = std::fs::read(&dblwr).unwrap();
    assert!(d.len() > 4096);
    std::fs::write(&dblwr, &d[..d.len() / 2]).unwrap();
    std::fs::write(&f.0, &old).unwrap();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT SUM(v) FROM t"), int(667 * 15));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(2000));
}

#[test]
fn tiny_buffer_pool_stays_correct() {
    // バッファプールがとても小さく（1MB = 256 ページ）、入れ替えが絶えず起きても結果は同じ
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.set_buffer_pool_size(1024 * 1024);
    db.set_unflushed_max(16);
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, cat INT, v VARCHAR(100), INDEX (cat))").unwrap();
    for b in 0..20 {
        let vals: Vec<String> = (b * 1000..(b + 1) * 1000).map(|i| format!("({i}, {}, '{}')", i % 50, "x".repeat(60))).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    }
    for k in 0..10 {
        db.execute(&format!("UPDATE t SET v = 'k{k}' WHERE cat = {k}")).unwrap();
    }
    db.execute("DELETE FROM t WHERE id % 7 = 0").unwrap();
    let expect = 20000 - (0..20000).filter(|i| i % 7 == 0).count() as i64;
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(expect));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE v LIKE 'k%'"), int((0..20000).filter(|i| i % 50 < 10 && i % 7 != 0).count() as i64));
    assert_eq!(one(&mut db, "SELECT SUM(id) FROM t WHERE cat = 3"), int((0..20000).filter(|i| i % 50 == 3 && i % 7 != 0).sum::<i64>()));
    // 大きさは変えられ、状態に出る
    assert_eq!(one(&mut db, "SELECT @@innodb_buffer_pool_size"), int(1024 * 1024));
    db.execute("SET GLOBAL innodb_buffer_pool_size = 8388608").unwrap();
    assert_eq!(one(&mut db, "SELECT @@innodb_buffer_pool_size"), int(8 * 1024 * 1024));
    assert!(db.execute("SET GLOBAL innodb_buffer_pool_size = 100").is_err());
    match db.execute("SHOW STATUS LIKE 'Innodb_buffer_pool_pages_total'").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => assert_eq!(rows[0][1], text("2048")),
        o => panic!("{o:?}"),
    }
    db.execute("SET GLOBAL innodb_buffer_pool_size = DEFAULT").unwrap();
    // WAL の大きさ（2 本の合計。既定 512MB）
    assert_eq!(one(&mut db, "SELECT @@innodb_redo_log_capacity"), int(512 * 1024 * 1024));
    db.execute("SET GLOBAL innodb_redo_log_capacity = 33554432").unwrap();
    assert_eq!(one(&mut db, "SELECT @@innodb_redo_log_capacity"), int(32 * 1024 * 1024));
    assert_eq!(db.checkpoint_bytes(), 16 * 1024 * 1024);
    assert!(db.execute("SET GLOBAL innodb_redo_log_capacity = 1000").is_err());
    db.execute("SET GLOBAL innodb_redo_log_capacity = DEFAULT").unwrap();
    assert_eq!(db.checkpoint_bytes(), 256 * 1024 * 1024);
    // まだ書いていないページをためる上限
    assert_eq!(one(&mut db, "SELECT @@kurasql_dirty_limit"), int(db.unflushed_max() as i64 * 4096));
    db.execute("SET GLOBAL kurasql_dirty_limit = 1073741824").unwrap();
    assert_eq!(db.unflushed_max(), 262144);
    db.execute("SET GLOBAL kurasql_dirty_limit = DEFAULT").unwrap();
    assert_eq!(db.unflushed_max(), 131072);
    assert_eq!(one(&mut db, "SELECT @@innodb_buffer_pool_size"), int(128 * 1024 * 1024));
    // 開き直しても同じ
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(expect));
}

#[test]
fn swapped_updates_survive_crashes_and_large_rows() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, cat INT, v INT, big TEXT, INDEX (cat))").unwrap();
    let vals: Vec<String> = (0..500).map(|i| format!("({i}, {}, {i}, '{}')", i % 5, if i % 50 == 0 { "z".repeat(5000) } else { "s".into() })).collect();
    db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    // 大きな値の行（入れ替えできない）もまぜる
    db.execute("UPDATE t SET v = v + 1000 WHERE cat = 0").unwrap();
    db.execute("UPDATE t SET big = REPEAT('y', 6000) WHERE id = 5").unwrap();
    db.execute("BEGIN; UPDATE t SET v = -1 WHERE cat = 1").unwrap();
    // 確定していない変更を持ったまま落ちる
    db.simulate_crash();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE v = -1"), int(0));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE cat = 0 AND v >= 1000"), int(100));
    assert_eq!(one(&mut db, "SELECT SUM(v) FROM t WHERE cat = 0"), int((0..500).filter(|i| i % 5 == 0).map(|i| i + 1000).sum::<i64>()));
    assert_eq!(one(&mut db, "SELECT LENGTH(big) FROM t WHERE id = 5"), int(6000));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(500));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE cat = 1"), int(100));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t ALL VERSIONS WHERE id = 0"), int(2));
    assert!(matches!(db.execute("CHECK TABLE t").unwrap().pop().unwrap(), Output::Rows { .. }));
}

#[test]
fn reused_wal_files_recover_at_any_point() {
    // WAL は切り詰めずに使い回す（後ろに前の周回の記録が残る）。どこで落ちても、確定した分だけが戻る
    for stop in [37, 150, 333] {
        let f = TempFile::new();
        let mut db = Database::open(&f.0).unwrap();
        db.set_checkpoint_bytes(48 * 1024);
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT, s TEXT)").unwrap();
        for i in 0..stop {
            // 記録の大きさを変える（前の周回の記録の途中から、新しい記録が始まるように）
            db.execute(&format!("INSERT INTO t VALUES ({i}, {i}, '{}')", "x".repeat(i % 7 * 300))).unwrap();
            if i % 5 == 0 {
                db.execute(&format!("UPDATE t SET v = v + 1 WHERE id <= {i}")).unwrap();
            }
        }
        let sum = one(&mut db, "SELECT SUM(v) FROM t");
        db.simulate_crash();
        let mut db = Database::open(&f.0).unwrap();
        assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(stop as i64), "{stop} で落ちた");
        assert_eq!(one(&mut db, "SELECT SUM(v) FROM t"), sum, "{stop} で落ちた");
    }
}

#[test]
fn opens_v12_files_and_rebuilds_btrees_in_the_new_layout() {
    // 前の形式（B+木の項目を前から詰めて並べる）のファイルは、開くときにインデックスを今の形で作り直す
    let f = TempFile::new();
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/v12.hdb");
    std::fs::copy(&src, &f.0).unwrap();
    std::fs::copy(format!("{}-seq", src.display()), format!("{}-seq", f.0.display())).unwrap();
    let check = |db: &mut Database| {
        assert_eq!(one(db, "SELECT COUNT(*) FROM t"), int(515));
        assert_eq!(one(db, "SELECT SUM(id) FROM t"), int(154715));
        assert_eq!(one(db, "SELECT COUNT(*) FROM t WHERE cat = 110"), int(2));
        assert_eq!(one(db, "SELECT COUNT(*) FROM t WHERE MATCH(body) AGAINST('さくら')"), int(515));
        assert_eq!(one(db, "SELECT id FROM t WHERE name = '名前300'"), int(300));
        // 履歴のインデックスも作り直している
        assert_eq!(one(db, "SELECT COUNT(*) FROM t ALL VERSIONS WHERE id = 10"), int(2));
    };
    let mut db = Database::open(&f.0).unwrap();
    check(&mut db);
    assert_eq!(one(&mut db, "SELECT NEXTVAL(s)"), int(2));
    // 一意のインデックスも効いている
    assert!(db.execute("INSERT INTO t VALUES (9001, '名前300', 1, 'x')").is_err());
    // 書き足して開き直す
    db.execute("INSERT INTO t VALUES (9002, '新しい', 1, 'さくら'); DELETE FROM t WHERE id = 9002").unwrap();
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    check(&mut db);
}

/// 表・索引のページはまとめて取る（取っておいただけのページはファイルより先にあってよい）。
/// 落ちてから開き直しても、OPTIMIZE で使っていない分を返しても、中身は変わらない
#[test]
fn page_extents_survive_crash_and_optimize() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE a (id INT PRIMARY KEY, v INT, s TEXT, INDEX (v))").unwrap();
    db.execute("CREATE TABLE b (id INT PRIMARY KEY, v INT, INDEX (v))").unwrap();
    // 2 つの表に交互に入れる（まとめて取らないと、ページが交互に並ぶ）
    for k in 0..40 {
        let va: Vec<String> = (k * 500..(k + 1) * 500).map(|i| format!("({i}, {}, '{}')", (i * 7919) % 20000, "x".repeat(40))).collect();
        let vb: Vec<String> = (k * 500..(k + 1) * 500).map(|i| format!("({i}, {})", (i * 104729) % 20000)).collect();
        db.execute(&format!("INSERT INTO a VALUES {}", va.join(","))).unwrap();
        db.execute(&format!("INSERT INTO b VALUES {}", vb.join(","))).unwrap();
    }
    let pages = db.page_count();
    db.simulate_crash();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(db.page_count(), pages);
    for t in ["a", "b"] {
        assert_eq!(one(&mut db, &format!("SELECT COUNT(*) FROM {t}")), int(20000));
        assert_eq!(one(&mut db, &format!("SELECT COUNT(*) FROM {t} WHERE v + 0 >= 0")), int(20000));
        assert_eq!(one(&mut db, &format!("SELECT COUNT(*) FROM {t} WHERE v >= 0")), int(20000));
    }
    // 表を消して OPTIMIZE すると、取っておいただけのページも返してファイルが縮む
    db.execute("DROP TABLE a").unwrap();
    db.execute("OPTIMIZE TABLE b").unwrap();
    assert!(db.page_count() < pages, "{} < {pages}", db.page_count());
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT SUM(v) FROM b"), one(&mut db, "SELECT SUM(v + 0) FROM b WHERE id >= 0"));
    // 縮んだあとも入れられる
    db.execute("INSERT INTO b VALUES (100000, 1)").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM b"), int(20001));
}
