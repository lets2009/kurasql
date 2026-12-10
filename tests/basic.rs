use kurasql::{Database, Output, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

/// テストごとに別のファイルを使う
struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!(
            "kurasql-test-{}-{}.hdb",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_file(&p);
        TempFile(p)
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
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

#[test]
fn create_insert_select() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL, age INT);
         INSERT INTO users VALUES (1, '太郎', 30), (2, '花子', 25), (3, 'Bob', NULL);",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT name FROM users WHERE age >= 25 ORDER BY age DESC"),
        vec![vec![text("太郎")], vec![text("花子")]]
    );
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM users"), int(3));
    assert_eq!(one(&mut db, "SELECT COUNT(age) FROM users"), int(2));
    assert_eq!(one(&mut db, "SELECT SUM(age) FROM users"), int(55));
    assert_eq!(one(&mut db, "SELECT name FROM users WHERE age IS NULL"), text("Bob"));
    assert_eq!(one(&mut db, "SELECT name FROM users WHERE name LIKE 'b%'"), text("Bob"));
    assert_eq!(
        rows(&mut db, "SELECT id FROM users ORDER BY id LIMIT 1 OFFSET 1"),
        vec![vec![int(2)]]
    );
    assert_eq!(one(&mut db, "SELECT 1 + 2 * 3"), int(7));
    assert_eq!(one(&mut db, "SELECT 7 / 2").to_string(), "3.5000");
}

#[test]
fn japanese_names() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE 社員 (番号 INT PRIMARY KEY, 氏名 TEXT);
         INSERT INTO 社員 (番号, 氏名) VALUES (1, '山田');",
    )
    .unwrap();
    assert_eq!(one(&mut db, "SELECT 氏名 FROM 社員 WHERE 番号 = 1"), text("山田"));
}

#[test]
fn data_survives_reopen() {
    let f = TempFile::new();
    {
        let mut db = Database::open(&f.0).unwrap();
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, body TEXT)").unwrap();
        // 何ページにもまたがる量を入れる
        for chunk in 0..20 {
            let values: Vec<String> = (0..100)
                .map(|i| {
                    let id = chunk * 100 + i;
                    format!("({id}, '{}')", "あ".repeat(20))
                })
                .collect();
            db.execute(&format!("INSERT INTO t VALUES {}", values.join(","))).unwrap();
        }
        assert!(db.page_count() > 10);
    }
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(2000));
    assert_eq!(one(&mut db, "SELECT MAX(id) FROM t"), int(1999));
}

#[test]
fn primary_key_violation_rolls_back_whole_statement() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)").unwrap();
    // 2 行目が重複 → 1 行目も入らない
    assert!(db.execute("INSERT INTO t VALUES (2), (1)").is_err());
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(1));
    assert!(db.execute("INSERT INTO t VALUES (NULL)").is_err());
    assert!(db.execute("INSERT INTO t VALUES ('x')").is_err());
}

#[test]
fn update_and_delete() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, n INT);
         INSERT INTO t VALUES (1, 10), (2, 20), (3, 30);",
    )
    .unwrap();
    db.execute("UPDATE t SET n = n + 1 WHERE id >= 2").unwrap();
    assert_eq!(one(&mut db, "SELECT SUM(n) FROM t"), int(10 + 21 + 31));
    // 主キーを既存の値に変えようとすると失敗し、何も変わらない
    assert!(db.execute("UPDATE t SET id = 1 WHERE id = 2").is_err());
    assert_eq!(one(&mut db, "SELECT n FROM t WHERE id = 2"), int(21));
    // 全行の主キーをずらすのは OK
    db.execute("UPDATE t SET id = id + 10").unwrap();
    assert_eq!(one(&mut db, "SELECT MIN(id) FROM t"), int(11));
    assert_eq!(db.execute("DELETE FROM t WHERE n > 20").unwrap(), vec![Output::Affected(2)]);
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(1));
    db.execute("DELETE FROM t").unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM t"), Vec::<Vec<Value>>::new());
    db.execute("INSERT INTO t VALUES (5, 5)").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t"), int(1));
}

#[test]
fn drop_table_reuses_pages() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    let fill = |db: &mut Database| {
        db.execute("CREATE TABLE big (id INT, s TEXT); BEGIN").unwrap();
        for i in 0..300 {
            db.execute(&format!("INSERT INTO big VALUES ({i}, '{}')", "x".repeat(100)))
                .unwrap();
        }
        db.execute("COMMIT").unwrap();
    };
    fill(&mut db);
    let pages = db.page_count();
    db.execute("DROP TABLE big").unwrap();
    fill(&mut db);
    assert_eq!(db.page_count(), pages, "削除したページが使い回されていない");
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM big"), int(300));
}

#[test]
fn null_logic_and_in_between() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE t (id INT, v INT);
         INSERT INTO t VALUES (1, 1), (2, NULL), (3, 3), (4, 4);",
    )
    .unwrap();
    // NULL は = でも <> でも当たらない
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE v <> 1"), int(2));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE v IN (1, 3)"), int(2));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE v NOT IN (1, 3)"), int(1));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t WHERE v BETWEEN 2 AND 4"), int(2));
    assert_eq!(one(&mut db, "SELECT NULL OR TRUE"), Value::Bool(true));
    assert_eq!(one(&mut db, "SELECT NULL AND TRUE"), Value::Null);
}

#[test]
fn order_by_alias_and_position() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE t (a INT, b TEXT);
         INSERT INTO t VALUES (2, 'x'), (1, 'y'), (3, 'z');",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT a * 10 AS big FROM t ORDER BY big DESC"),
        vec![vec![int(30)], vec![int(20)], vec![int(10)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT b, a FROM t ORDER BY 2"),
        vec![vec![text("y"), int(1)], vec![text("x"), int(2)], vec![text("z"), int(3)]]
    );
}

#[test]
fn errors_are_japanese() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    let e = db.execute("SELECT * FROM nai").unwrap_err().to_string();
    assert!(e.contains("テーブル nai がありません"), "{e}");
    let e = db.execute("SELEC 1").unwrap_err().to_string();
    assert!(e.starts_with("構文エラー"), "{e}");
}

#[test]
fn rejects_non_kurasql_file() {
    let f = TempFile::new();
    std::fs::write(&f.0, vec![1u8; 4096]).unwrap();
    assert!(Database::open(&f.0).is_err());
}
