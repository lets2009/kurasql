//! 履歴の差分（終わった版は、次の版と違う列だけを残す）
use hakodb::{Database, Output, Session};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("hakodb-hd-{}-{}.hdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let t = TempFile(p);
        t.clean();
        t
    }
    fn clean(&self) {
        for s in ["", "-wal", "-wal2", "-dblwr", "-seq"] {
            let _ = std::fs::remove_file(format!("{}{s}", self.0.display()));
        }
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        self.clean();
    }
}

fn lines(db: &mut Database, sql: &str) -> Vec<String> {
    match db.execute(sql).unwrap_or_else(|e| panic!("{sql}\n→ {e}")).pop().unwrap() {
        Output::Rows { rows, .. } => rows.into_iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect(),
        o => panic!("{o:?}"),
    }
}

fn data_len(db: &mut Database, t: &str) -> i64 {
    lines(db, &format!("SELECT data_length FROM information_schema.tables WHERE table_name = '{t}'"))[0].parse().unwrap()
}

/// 期待する版の並び（_since の順）
fn history(db: &mut Database, id: i64) -> Vec<String> {
    lines(db, &format!("SELECT a, n, LENGTH(body), tag FROM t ALL VERSIONS WHERE id = {id} ORDER BY _since"))
}

fn setup(db: &mut Database) {
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, n INT, body TEXT, tag VARCHAR(10), KEY ix_a (a))").unwrap();
    let big = "あ".repeat(3000);
    db.execute(&format!("INSERT INTO t VALUES (1, 10, 0, '{big}', 'x'), (2, 20, 0, 'short', NULL), (3, 30, 0, '{big}', 'y')")).unwrap();
}

#[test]
fn versions_come_back_exactly() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    // 索引の列が変わらない更新（入れ替え）と、変わる更新（付け替え）、本文の更新、NULL への更新
    for i in 1..=5 {
        db.execute(&format!("UPDATE t SET n = {i} WHERE id IN (1, 2, 3)")).unwrap();
    }
    db.execute("UPDATE t SET a = a + 1 WHERE id = 1").unwrap();
    db.execute("UPDATE t SET body = 'changed', tag = NULL WHERE id = 1").unwrap();
    db.execute("UPDATE t SET n = 99, tag = 'z' WHERE id = 1").unwrap();
    // トランザクションの中で 2 回変えた版は、確定した最後だけが残る
    db.execute("BEGIN; UPDATE t SET n = 50 WHERE id = 2; UPDATE t SET n = 51 WHERE id = 2; COMMIT").unwrap();
    // 消した行
    db.execute("UPDATE t SET n = 7 WHERE id = 3; DELETE FROM t WHERE id = 3").unwrap();
    let mut want1: Vec<String> = (0..=5).map(|n| format!("10|{n}|3000|x")).collect();
    want1.extend(["11|5|3000|x".to_string(), "11|5|7|NULL".to_string(), "11|99|7|z".to_string()]);
    assert_eq!(history(&mut db, 1), want1);
    let mut want2: Vec<String> = (0..=5).map(|n| format!("20|{n}|5|NULL")).collect();
    want2.push("20|51|5|NULL".into());
    assert_eq!(history(&mut db, 2), want2);
    let mut want3: Vec<String> = (0..=5).map(|n| format!("30|{n}|3000|y")).collect();
    want3.push("30|7|3000|y".into());
    assert_eq!(history(&mut db, 3), want3);
    // 主キーの条件なしの全部の版・時点の指定
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM t ALL VERSIONS"), ["23"]);
    let s = lines(&mut db, "SELECT _since FROM t ALL VERSIONS WHERE id = 1 ORDER BY _since")[3].clone();
    assert_eq!(lines(&mut db, &format!("SELECT id, n FROM t AS OF '{s}' ORDER BY id")), ["1|3", "2|3", "3|3"]);
    assert_eq!(lines(&mut db, &format!("SELECT n FROM t AS OF '{s}' WHERE id = 3")), ["3"]);
    // 開き直しても同じ
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(history(&mut db, 1), want1);
    assert_eq!(history(&mut db, 3), want3);
    // 表を作り直す変更（列を足す）・OPTIMIZE の後も同じ
    db.execute("ALTER TABLE t ADD COLUMN extra INT DEFAULT 5 AFTER a").unwrap();
    assert_eq!(history(&mut db, 1), want1);
    db.execute("UPDATE t SET n = 100 WHERE id = 1").unwrap();
    db.execute("OPTIMIZE TABLE t").unwrap();
    want1.push("11|100|7|z".into());
    assert_eq!(history(&mut db, 1), want1);
    // 古い履歴を消しても、残りの版は戻せる
    let cut = lines(&mut db, "SELECT _until FROM t ALL VERSIONS WHERE id = 1 ORDER BY _since")[2].clone();
    db.execute(&format!("PURGE HISTORY t BEFORE '{cut}'")).unwrap();
    assert_eq!(history(&mut db, 1), want1[3..].to_vec());
    // 主キーを変えると履歴のインデックスを作り直す（差分は先に元に戻す）
    db.execute("ALTER TABLE t DROP PRIMARY KEY, ADD PRIMARY KEY (id, a)").unwrap();
    assert_eq!(history(&mut db, 1), want1[3..].to_vec());
    // 履歴を残さない表にする・戻す
    db.execute("ALTER TABLE t HISTORY = OFF").unwrap();
    db.execute("ALTER TABLE t HISTORY = ON").unwrap();
    assert_eq!(lines(&mut db, "SELECT id, n FROM t ORDER BY id"), ["1|100", "2|51"]);
}

#[test]
fn deltas_make_history_small() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    let before = data_len(&mut db, "t");
    for i in 1..=300 {
        db.execute(&format!("UPDATE t SET n = {i} WHERE id = 1")).unwrap();
    }
    let grew = data_len(&mut db, "t") - before;
    // 丸ごと残すと 300 × 9KB ほど。差分なら 300 × 数十バイト
    assert!(grew < 300 * 200, "履歴が大きすぎる：{grew} バイト");
    assert_eq!(lines(&mut db, "SELECT COUNT(*), MIN(n), MAX(n), MIN(LENGTH(body)) FROM t ALL VERSIONS WHERE id = 1"), ["301|0|300|3000"]);
}

#[test]
fn snapshot_reader_sees_old_values_through_deltas() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    let mut other = Session::default();
    // 接続 B：見る時点を決める
    std::mem::swap(&mut db.session, &mut other);
    db.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ; START TRANSACTION WITH CONSISTENT SNAPSHOT").unwrap();
    assert_eq!(lines(&mut db, "SELECT n FROM t WHERE id = 1"), ["0"]);
    std::mem::swap(&mut db.session, &mut other);
    // 接続 A：何度も変えて確定する
    for i in 1..=10 {
        db.execute(&format!("UPDATE t SET n = {i}, tag = 'k{i}' WHERE id IN (1, 2)")).unwrap();
    }
    db.execute("DELETE FROM t WHERE id = 3").unwrap();
    // 接続 B：見る時点の値のまま（差分から戻した値）
    std::mem::swap(&mut db.session, &mut other);
    assert_eq!(lines(&mut db, "SELECT id, n, tag, LENGTH(body) FROM t ORDER BY id"), ["1|0|x|3000", "2|0|NULL|5", "3|0|y|3000"]);
    assert_eq!(lines(&mut db, "SELECT n, tag FROM t WHERE id = 1"), ["0|x"]);
    assert_eq!(lines(&mut db, "SELECT SUM(n) FROM t"), ["0"]);
    db.execute("COMMIT").unwrap();
    assert_eq!(lines(&mut db, "SELECT id, n, tag FROM t ORDER BY id"), ["1|10|k10", "2|10|k10"]);
}
