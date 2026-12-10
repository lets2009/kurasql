//! シーケンス（CREATE SEQUENCE・NEXTVAL）のテスト
use kurasql::{Database, Output, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("kurasql-seq-{}-{}.hdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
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

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        o => panic!("{o:?}"),
    }
}
fn one(db: &mut Database, sql: &str) -> Value {
    rows(db, sql).remove(0).remove(0)
}
fn int(db: &mut Database, sql: &str) -> i64 {
    match one(db, sql) {
        Value::Int(i) => i,
        v => panic!("{sql} → {v:?}"),
    }
}
fn err(db: &mut Database, sql: &str) -> String {
    db.execute(sql).unwrap_err().to_string()
}

#[test]
fn basic_nextval_lastval_setval() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE SEQUENCE s").unwrap();
    assert_eq!(one(&mut db, "SELECT LASTVAL(s)"), Value::Null);
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 1);
    assert_eq!(int(&mut db, "SELECT NEXT VALUE FOR s"), 2);
    assert_eq!(int(&mut db, "SELECT PREVIOUS VALUE FOR s"), 2);
    assert_eq!(int(&mut db, "SELECT LASTVAL(s)"), 2);
    // 先へ進めるときだけ効く
    assert_eq!(int(&mut db, "SELECT SETVAL(s, 100)"), 100);
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 101);
    assert_eq!(one(&mut db, "SELECT SETVAL(s, 50)"), Value::Null);
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 102);
    assert_eq!(int(&mut db, "SELECT SETVAL(s, 200, 0)"), 200);
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 200);
    // 行ごとに番号が出る
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)").unwrap();
    db.execute("INSERT INTO t VALUES (NEXT VALUE FOR s, 'a'), (NEXTVAL(s), 'b')").unwrap();
    assert_eq!(rows(&mut db, "SELECT id FROM t ORDER BY id"), vec![vec![Value::Int(201)], vec![Value::Int(202)]]);
    assert_eq!(rows(&mut db, "SELECT NEXTVAL(s) FROM t ORDER BY 1"), vec![vec![Value::Int(203)], vec![Value::Int(204)]]);
    // 増え方・範囲・CYCLE
    db.execute("CREATE SEQUENCE d START WITH 10 INCREMENT BY -5 MINVALUE 0 MAXVALUE 10 CYCLE CACHE 2").unwrap();
    let got: Vec<i64> = (0..5).map(|_| int(&mut db, "SELECT NEXTVAL(d)")).collect();
    assert_eq!(got, vec![10, 5, 0, 10, 5]);
    db.execute("CREATE SEQUENCE e MAXVALUE 2").unwrap();
    int(&mut db, "SELECT NEXTVAL(e)");
    int(&mut db, "SELECT NEXTVAL(e)");
    assert!(err(&mut db, "SELECT NEXTVAL(e)").contains("has run out"));
    // 名前の誤り・矛盾した指定
    assert!(err(&mut db, "SELECT NEXTVAL(nope)").contains("Unknown SEQUENCE"));
    assert!(err(&mut db, "CREATE SEQUENCE x START WITH 0").contains("out of range value for options"));
    assert!(err(&mut db, "CREATE SEQUENCE x MINVALUE 5 MAXVALUE 5").contains("out of range value for options"));
    assert!(err(&mut db, "CREATE SEQUENCE s").contains("already exists"));
    assert!(err(&mut db, "CREATE SEQUENCE t").contains("already exists"));
    assert!(err(&mut db, "CREATE TABLE s (a INT)").contains("already exists"));
    db.execute("CREATE SEQUENCE IF NOT EXISTS s").unwrap();
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 205);
    // SHOW CREATE SEQUENCE
    let r = rows(&mut db, "SHOW CREATE SEQUENCE d");
    assert_eq!(
        r[0][1],
        Value::Text("CREATE SEQUENCE `d` start with 10 minvalue 0 maxvalue 10 increment by -5 cache 2 cycle ENGINE=InnoDB".into())
    );
    // DROP
    db.execute("DROP SEQUENCE d, e").unwrap();
    assert!(err(&mut db, "SELECT NEXTVAL(d)").contains("Unknown SEQUENCE"));
    db.execute("DROP SEQUENCE IF EXISTS d").unwrap();
}

#[test]
fn alter_and_restart() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE SEQUENCE s").unwrap();
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 1);
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 2);
    // ALTER は確保していた分（CACHE 1000）を捨てて、その先から続ける（MariaDB と同じ）
    db.execute("ALTER SEQUENCE s INCREMENT BY 10").unwrap();
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 1001);
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 1011);
    db.execute("ALTER SEQUENCE s RESTART WITH 1000").unwrap();
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 1000);
    db.execute("ALTER SEQUENCE s RESTART").unwrap();
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 1);
    // 作り直すと最初から
    db.execute("CREATE OR REPLACE SEQUENCE s START WITH 5").unwrap();
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 5);
    assert!(err(&mut db, "ALTER SEQUENCE nope RESTART").contains("Unknown SEQUENCE"));
    db.execute("ALTER SEQUENCE IF EXISTS nope RESTART").unwrap();
}

#[test]
fn numbers_survive_reopen_and_crash_without_duplicates() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE SEQUENCE s CACHE 10").unwrap();
    db.execute("CREATE SEQUENCE n NOCACHE").unwrap();
    for i in 1..=3 {
        assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), i);
        assert_eq!(int(&mut db, "SELECT NEXTVAL(n)"), i);
    }
    // きちんと閉じたら続きから（飛ばない）
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(int(&mut db, "SELECT NEXTVAL(s)"), 4);
    assert_eq!(int(&mut db, "SELECT NEXTVAL(n)"), 4);
    // 落ちたら、確保した分は飛ぶが同じ番号は出さない
    let mut seen = vec![1, 2, 3, 4];
    for _ in 0..13 {
        seen.push(int(&mut db, "SELECT NEXTVAL(s)"));
    }
    assert_eq!(int(&mut db, "SELECT NEXTVAL(n)"), 5);
    db.simulate_crash();
    let mut db = Database::open(&f.0).unwrap();
    let v = int(&mut db, "SELECT NEXTVAL(s)");
    assert!(!seen.contains(&v) && v > 17, "{v}");
    assert_eq!(v, 24, "確保した 10 個の続き");
    // NOCACHE は飛ばない
    assert_eq!(int(&mut db, "SELECT NEXTVAL(n)"), 6);
    // 定義は確定に従う
    db.execute("BEGIN").unwrap();
    db.execute("CREATE SEQUENCE r").unwrap();
    db.execute("ROLLBACK").unwrap();
    assert!(err(&mut db, "SELECT NEXTVAL(r)").contains("Unknown SEQUENCE"));
}

#[test]
fn not_transactional_and_column_default() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE SEQUENCE s").unwrap();
    db.execute("CREATE TABLE t (id BIGINT NOT NULL DEFAULT NEXT VALUE FOR s PRIMARY KEY, v TEXT)").unwrap();
    db.execute("INSERT INTO t (v) VALUES ('a'), ('b')").unwrap();
    // 取り消しても番号は戻らない（MariaDB と同じ）
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO t (v) VALUES ('c')").unwrap();
    db.execute("ROLLBACK").unwrap();
    db.execute("INSERT INTO t (v) VALUES ('d')").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, v FROM t ORDER BY id"),
        vec![
            vec![Value::Int(1), Value::Text("a".into())],
            vec![Value::Int(2), Value::Text("b".into())],
            vec![Value::Int(4), Value::Text("d".into())],
        ]
    );
    let ct = match &rows(&mut db, "SHOW CREATE TABLE t")[0][1] {
        Value::Text(s) => s.clone(),
        v => panic!("{v:?}"),
    };
    assert!(ct.contains("DEFAULT NEXTVAL(s)"), "{ct}");
    // 接続ごとの LASTVAL
    assert_eq!(int(&mut db, "SELECT LASTVAL(s)"), 4);
    // 生成列には使えない
    assert!(db.execute("CREATE TABLE g (a INT, b INT AS (NEXTVAL(s)))").is_err());
}

#[test]
fn backup_keeps_sequence_position() {
    let f = TempFile::new();
    let dest = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE SEQUENCE s CACHE 5").unwrap();
    for _ in 0..3 {
        int(&mut db, "SELECT NEXTVAL(s)");
    }
    db.execute(&format!("BACKUP TO '{}'", dest.0.display().to_string().replace('\\', "\\\\"))).unwrap();
    drop(db);
    let mut b = Database::open(&dest.0).unwrap();
    // 写しは確保済みの先から（元で出した 1〜3 と重ならない）
    assert_eq!(int(&mut b, "SELECT NEXTVAL(s)"), 6);
}
