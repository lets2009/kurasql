//! 履歴を残す期間（HISTORY_RETENTION・kurasql_history_retention）。
//! 既定の期間はプロセス全体の値なので、このファイルのテストは 1 つにまとめる（並んで走らせない）
use kurasql::{Database, Output, Session};
use std::path::PathBuf;
use std::time::Duration;

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("kurasql-rt-{}.hdb", std::process::id()));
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

fn one(db: &mut Database, sql: &str) -> String {
    lines(db, sql).remove(0)
}

#[test]
fn retention_hides_and_purges_old_versions() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    // 既定の期間の変数
    assert_eq!(one(&mut db, "SELECT @@kurasql_history_retention"), (30 * 86400).to_string());
    db.execute("SET GLOBAL kurasql_history_retention = '12h'").unwrap();
    assert_eq!(one(&mut db, "SELECT @@kurasql_history_retention"), "43200");
    db.execute("SET GLOBAL kurasql_history_retention = DEFAULT").unwrap();
    assert_eq!(one(&mut db, "SELECT @@kurasql_history_retention"), "2592000");

    // 表ごとの期間：2 秒
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, n INT, body VARCHAR(3000)) HISTORY_RETENTION = 2 SECOND").unwrap();
    db.execute("CREATE TABLE keep (id INT PRIMARY KEY, n INT)").unwrap();
    let big = "あ".repeat(800);
    db.execute(&format!("INSERT INTO t VALUES (1, 0, '{big}'), (2, 0, 'x'); INSERT INTO keep VALUES (1, 0)")).unwrap();
    for i in 1..=5 {
        db.execute(&format!("UPDATE t SET n = {i}; UPDATE keep SET n = {i}")).unwrap();
    }
    assert!(one(&mut db, "SHOW CREATE TABLE t").contains("HISTORY_RETENTION=2 */"));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t ALL VERSIONS"), "12");
    std::thread::sleep(Duration::from_millis(2300));
    // 期間を過ぎた版は、消す前でも見えない（今の版だけ）。期間の無い表は全部見える
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t ALL VERSIONS"), "2");
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM keep ALL VERSIONS"), "6");
    // 期間内の新しい版は、差分から戻せる（古い版が消えても）
    for i in 6..=8 {
        db.execute(&format!("UPDATE t SET n = {i} WHERE id = 1")).unwrap();
    }
    std::thread::sleep(Duration::from_millis(1100));
    // 確定のついでに消える（1 秒に 1 回）
    db.execute("UPDATE keep SET n = 100").unwrap();
    assert_eq!(lines(&mut db, "SELECT n, LENGTH(body) FROM t ALL VERSIONS WHERE id = 1 ORDER BY _since"), ["5|800", "6|800", "7|800", "8|800"]);
    // 無期限に戻しても、消えた版は戻らない（本当に消えている）
    db.execute("ALTER TABLE t HISTORY_RETENTION = 0").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t ALL VERSIONS WHERE id = 2"), "1");
    assert_eq!(lines(&mut db, "SELECT n FROM t ALL VERSIONS WHERE id = 1 ORDER BY _since"), ["5", "6", "7", "8"]);
    // 開き直しても期間の設定は残る
    db.execute("ALTER TABLE t HISTORY_RETENTION = 1 DAY").unwrap();
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert!(one(&mut db, "SHOW CREATE TABLE t").contains("HISTORY_RETENTION=86400 */"));
    db.execute("ALTER TABLE t HISTORY_RETENTION = DEFAULT").unwrap();
    assert!(!one(&mut db, "SHOW CREATE TABLE t").contains("HISTORY_RETENTION"));

    // REPEATABLE READ で見ている時点の版は、期間を過ぎても消さない
    db.execute("ALTER TABLE t HISTORY_RETENTION = 1").unwrap();
    let mut other = Session::default();
    std::mem::swap(&mut db.session, &mut other);
    db.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ; START TRANSACTION WITH CONSISTENT SNAPSHOT").unwrap();
    assert_eq!(one(&mut db, "SELECT n FROM t WHERE id = 1"), "8");
    std::mem::swap(&mut db.session, &mut other);
    db.execute("UPDATE t SET n = 9 WHERE id = 1").unwrap();
    std::thread::sleep(Duration::from_millis(2200));
    db.execute("UPDATE t SET n = 10 WHERE id = 1").unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    db.execute("UPDATE keep SET n = 101").unwrap();
    std::mem::swap(&mut db.session, &mut other);
    assert_eq!(one(&mut db, "SELECT n FROM t WHERE id = 1"), "8");
    assert_eq!(one(&mut db, "SELECT SUM(n) FROM t"), "13");
    db.execute("COMMIT").unwrap();
    assert_eq!(one(&mut db, "SELECT n FROM t WHERE id = 1"), "10");
}
