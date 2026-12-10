//! 履歴の差分（終わった版は、次の版と違う列だけを残す）
use kurasql::{Database, Output, Session};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("kurasql-hd-{}-{}.hdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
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

#[test]
fn space_from_deltas_is_reused() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE p (id INT PRIMARY KEY, n INT, body VARCHAR(2000))").unwrap();
    let body = "x".repeat(1500);
    let mut sql = String::from("INSERT INTO p VALUES ");
    for i in 1..=200 {
        if i > 1 {
            sql.push(',');
        }
        sql.push_str(&format!("({i}, 0, '{body}')"));
    }
    db.execute(&sql).unwrap();
    // 1 行ずつ更新：古い版は差分になって空きができる
    for round in 1..=3 {
        for i in 1..=200 {
            db.execute(&format!("UPDATE p SET n = {round} WHERE id = {i}")).unwrap();
        }
    }
    let after_updates = data_len(&mut db, "p");
    // 丸ごと残すと 600 版 × 1.5KB ≈ 900KB 増える。空きを使い回せば、行の分（200 × 1.5KB × 4 ほど）に収まる
    assert!(after_updates < 200 * 1600 * 5, "{after_updates}");
    assert_eq!(lines(&mut db, "SELECT COUNT(*), SUM(n), MIN(LENGTH(body)) FROM p ALL VERSIONS"), ["800|1200|1500"]);
    assert_eq!(lines(&mut db, "SELECT SUM(n) FROM p"), ["600"]);
}

#[test]
fn long_delta_chains_are_fast() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE acc (id INT PRIMARY KEY, bal INT, memo VARCHAR(100))").unwrap();
    db.execute("INSERT INTO acc VALUES (1, 0, 'a'), (2, 0, 'b')").unwrap();
    for i in 1..=3000 {
        db.execute(&format!("UPDATE acc SET bal = {i} WHERE id = 1")).unwrap();
    }
    let mut other = Session::default();
    std::mem::swap(&mut db.session, &mut other);
    db.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ; START TRANSACTION WITH CONSISTENT SNAPSHOT").unwrap();
    assert_eq!(lines(&mut db, "SELECT bal FROM acc WHERE id = 1"), ["3000"]);
    std::mem::swap(&mut db.session, &mut other);
    for i in 3001..=3100 {
        db.execute(&format!("UPDATE acc SET bal = {i} WHERE id = 1")).unwrap();
    }
    std::mem::swap(&mut db.session, &mut other);
    let t0 = std::time::Instant::now();
    for _ in 0..50 {
        assert_eq!(lines(&mut db, "SELECT bal FROM acc WHERE id = 1"), ["3000"]);
        assert_eq!(lines(&mut db, "SELECT SUM(bal) FROM acc"), ["3000"]);
    }
    db.execute("COMMIT").unwrap();
    let t1 = std::time::Instant::now();
    assert_eq!(lines(&mut db, "SELECT COUNT(*), SUM(bal) FROM acc ALL VERSIONS WHERE id = 1"), [format!("3101|{}", 3100 * 3101 / 2)]);
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM acc ALL VERSIONS"), ["3102"]);
    let (a, b) = (t1 - t0, t1.elapsed());
    assert!(a.as_secs_f64() < 5.0 && b.as_secs_f64() < 5.0, "遅い：見る時点 {a:?}、全部の版 {b:?}");
    // 開き直し（キーの形の印を読む）
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM acc ALL VERSIONS WHERE id = 1"), ["3101"]);
}

#[test]
fn main_heap_keeps_only_current_rows() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE acc (id INT PRIMARY KEY, bal INT, name VARCHAR(20))").unwrap();
    let mut sql = String::from("INSERT INTO acc VALUES ");
    for i in 1..=50 {
        if i > 1 {
            sql.push(',');
        }
        sql.push_str(&format!("({i}, 1000, 'n{i}')"));
    }
    db.execute(&sql).unwrap();
    let before = data_len(&mut db, "acc");
    let mut other = Session::default();
    std::mem::swap(&mut db.session, &mut other);
    db.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ; START TRANSACTION WITH CONSISTENT SNAPSHOT").unwrap();
    assert_eq!(lines(&mut db, "SELECT SUM(bal) FROM acc"), ["50000"]);
    std::mem::swap(&mut db.session, &mut other);
    // 送金を 2000 回（合計は変わらない）と、行の削除・入れ直し
    for k in 0..2000 {
        let (a, b) = (k % 50 + 1, (k * 7) % 50 + 1);
        if a != b {
            db.execute(&format!("BEGIN; UPDATE acc SET bal = bal - 3 WHERE id = {a}; UPDATE acc SET bal = bal + 3 WHERE id = {b}; COMMIT")).unwrap();
        }
    }
    db.execute("DELETE FROM acc WHERE id = 50; INSERT INTO acc VALUES (50, 1000, 'again')").unwrap();
    // 本体は今の行だけ：大きさがほとんど変わらない（古い版は履歴の置き場）
    let after = data_len(&mut db, "acc");
    assert!(after <= before + 8192, "本体が大きくなった：{before} → {after}");
    assert_eq!(lines(&mut db, "SELECT SUM(bal), COUNT(*) FROM acc"), ["50000|50"]);
    // 見る時点の合計（履歴の置き場から）
    std::mem::swap(&mut db.session, &mut other);
    assert_eq!(lines(&mut db, "SELECT SUM(bal), COUNT(*) FROM acc"), ["50000|50"]);
    assert_eq!(lines(&mut db, "SELECT bal, name FROM acc WHERE id = 50"), ["1000|n50"]);
    db.execute("COMMIT").unwrap();
    std::mem::swap(&mut db.session, &mut other);
    // 全部の版：どの時点でも合計は 50000（同じ時刻に始まった版どうしで見る）
    let n: i64 = lines(&mut db, "SELECT COUNT(*) FROM acc ALL VERSIONS")[0].parse().unwrap();
    assert_eq!(n, 50 + 1920 * 2 + 1);
    let s = lines(&mut db, "SELECT _since FROM acc ALL VERSIONS WHERE id = 7 ORDER BY _since")[10].clone();
    assert_eq!(lines(&mut db, &format!("SELECT SUM(bal), COUNT(*) FROM acc AS OF '{s}'")), ["50000|50"]);
    // 消して入れ直した行：最後が入れ直した版、その前は消す前の版
    let names = lines(&mut db, "SELECT name FROM acc ALL VERSIONS WHERE id = 50 ORDER BY _since");
    assert_eq!(names.last().map(String::as_str), Some("again"));
    assert!(names.len() >= 2 && names[..names.len() - 1].iter().all(|n| n == "n50"), "{names:?}");
    // 開き直し・TRUNCATE・DROP
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(lines(&mut db, &format!("SELECT SUM(bal) FROM acc AS OF '{s}'")), ["50000"]);
    db.execute("OPTIMIZE TABLE acc").unwrap();
    assert_eq!(lines(&mut db, &format!("SELECT SUM(bal) FROM acc AS OF '{s}'")), ["50000"]);
    db.execute("TRUNCATE TABLE acc").unwrap();
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM acc ALL VERSIONS"), ["0"]);
    db.execute("DROP TABLE acc").unwrap();
}

#[test]
fn emptied_pages_leave_the_chain() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE big (id INT PRIMARY KEY, body VARCHAR(500))").unwrap();
    db.execute("CREATE TABLE tick (id INT PRIMARY KEY, n INT); INSERT INTO tick VALUES (1, 0)").unwrap();
    let body = "x".repeat(400);
    for chunk in 0..10 {
        let mut sql = String::from("INSERT INTO big VALUES ");
        for i in 1..=300 {
            if i > 1 {
                sql.push(',');
            }
            sql.push_str(&format!("({}, '{body}')", chunk * 300 + i));
        }
        db.execute(&sql).unwrap();
    }
    let full = data_len(&mut db, "big");
    db.execute("DELETE FROM big WHERE id < 2990").unwrap();
    // 見回り（確定のついでに 1 秒に 1 回、64 ページずつ）
    for _ in 0..6 {
        std::thread::sleep(std::time::Duration::from_millis(1050));
        db.execute("UPDATE tick SET n = n + 1").unwrap();
    }
    let after = data_len(&mut db, "big");
    assert!(after * 5 < full, "空のページが残っている：{full} → {after}");
    assert_eq!(lines(&mut db, "SELECT COUNT(*), MIN(id) FROM big"), ["11|2990"]);
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM big ALL VERSIONS"), ["3000"]);
    db.execute("INSERT INTO big VALUES (5000, 'new')").unwrap();
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM big"), ["12"]);
}
