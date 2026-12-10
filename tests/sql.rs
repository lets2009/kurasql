//! JOIN・GROUP BY・サブクエリ・UNION・WITH・関数のテスト
use kurasql::{Database, Output, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!(
            "kurasql-sql-{}-{}.hdb",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let t = TempFile(p);
        t.clean();
        t
    }
    fn clean(&self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
        let _ = std::fs::remove_file(format!("{}-wal2", self.0.display()));
        let _ = std::fs::remove_file(format!("{}-dblwr", self.0.display()));
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        self.clean();
    }
}

fn table(db: &mut Database, sql: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    match db.execute(sql).unwrap_or_else(|e| panic!("{sql}\n→ {e}")).pop().unwrap() {
        Output::Rows { columns, rows } => (columns, rows),
        o => panic!("表が返りませんでした: {o:?}"),
    }
}
fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    table(db, sql).1
}
fn one(db: &mut Database, sql: &str) -> Value {
    rows(db, sql).remove(0).remove(0)
}
/// 1 列目だけを文字にして並べる
fn col(db: &mut Database, sql: &str) -> Vec<String> {
    rows(db, sql).into_iter().map(|r| r[0].to_string()).collect()
}
fn err(db: &mut Database, sql: &str) -> String {
    db.execute(sql).unwrap_err().to_string()
}
fn int(i: i64) -> Value {
    Value::Int(i)
}
fn text(s: &str) -> Value {
    Value::Text(s.into())
}

fn setup() -> (TempFile, Database) {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE emp (id INT PRIMARY KEY, name TEXT, dept_id INT, salary INT, boss_id INT);
         INSERT INTO emp VALUES
           (1, '山田', 10, 500, NULL), (2, '佐藤', 10, 400, 1), (3, '鈴木', 20, 300, 1),
           (4, '高橋', 20, 350, 3), (5, '田中', NULL, 200, NULL);
         CREATE TABLE dept (id INT PRIMARY KEY, name TEXT);
         INSERT INTO dept VALUES (10, '営業'), (20, '開発'), (30, '総務');
         CREATE TABLE dept2 (dept_id INT, dname TEXT);
         INSERT INTO dept2 VALUES (10, '営業'), (20, '開発');",
    )
    .unwrap();
    (f, db)
}

#[test]
fn joins() {
    let (_f, mut db) = setup();
    let on = "ON e.dept_id = d.id";
    assert_eq!(one(&mut db, &format!("SELECT COUNT(*) FROM emp e JOIN dept d {on}")), int(4));
    assert_eq!(one(&mut db, &format!("SELECT COUNT(*) FROM emp e INNER JOIN dept d {on}")), int(4));
    assert_eq!(
        rows(&mut db, &format!("SELECT e.name, d.name FROM emp e LEFT JOIN dept d {on} WHERE e.id = 5")),
        vec![vec![text("田中"), Value::Null]]
    );
    assert_eq!(one(&mut db, &format!("SELECT COUNT(*) FROM emp e LEFT JOIN dept d {on}")), int(5));
    assert_eq!(
        col(&mut db, &format!("SELECT d.name FROM emp e RIGHT JOIN dept d {on} WHERE e.id IS NULL")),
        vec!["総務"]
    );
    assert_eq!(one(&mut db, &format!("SELECT COUNT(*) FROM emp e FULL OUTER JOIN dept d {on}")), int(6));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM emp CROSS JOIN dept"), int(15));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM emp, dept WHERE emp.dept_id = dept.id"), int(4));
    // LEFT JOIN の右側への WHERE は結合の後で当てる
    assert_eq!(
        one(&mut db, &format!("SELECT COUNT(*) FROM emp e LEFT JOIN dept d {on} WHERE d.name IS NULL")),
        int(1)
    );
    // 自分自身との結合
    assert_eq!(
        col(&mut db, "SELECT b.name FROM emp e LEFT JOIN emp b ON e.boss_id = b.id ORDER BY e.id"),
        vec!["NULL", "山田", "山田", "鈴木", "NULL"]
    );
    // USING・NATURAL では重なった列を 1 つにする
    let (h, r) = table(&mut db, "SELECT * FROM emp JOIN dept2 USING (dept_id)");
    assert_eq!(h, vec!["id", "name", "dept_id", "salary", "boss_id", "dname"]);
    assert_eq!(r.len(), 4);
    assert_eq!(table(&mut db, "SELECT * FROM emp NATURAL JOIN dept2").0.len(), 6);
    assert_eq!(one(&mut db, "SELECT dept_id FROM emp JOIN dept2 USING (dept_id) WHERE id = 3"), int(20));
    // t.*
    assert_eq!(table(&mut db, &format!("SELECT d.* FROM emp e JOIN dept d {on}")).0, vec!["id", "name"]);
    // どの表の列か分からない
    assert!(err(&mut db, "SELECT id FROM emp JOIN dept ON emp.dept_id = dept.id").contains("どの表"));
    assert!(err(&mut db, "SELECT * FROM emp JOIN emp ON 1 = 1").contains("2 回"));
}

#[test]
fn join_plan_uses_hash_and_index() {
    let (_f, mut db) = setup();
    let plan = col(
        &mut db,
        "EXPLAIN SELECT * FROM emp e JOIN dept d ON e.dept_id = d.id WHERE d.id = 10 AND e.salary > 100",
    )
    .join(" / ");
    assert!(plan.contains("ハッシュ結合"), "{plan}");
    assert!(plan.contains("インデックス PRIMARY で id = 10"), "{plan}");
}

#[test]
fn group_by_and_having() {
    let (_f, mut db) = setup();
    assert_eq!(
        rows(
            &mut db,
            "SELECT d.name, COUNT(*), SUM(e.salary) FROM emp e JOIN dept d ON e.dept_id = d.id
             GROUP BY d.name ORDER BY d.name"
        ),
        vec![vec![text("営業"), int(2), int(900)], vec![text("開発"), int(2), int(650)]]
    );
    assert_eq!(
        col(&mut db, "SELECT dept_id FROM emp GROUP BY dept_id HAVING SUM(salary) > 700"),
        vec!["10"]
    );
    assert_eq!(
        rows(&mut db, "SELECT dept_id AS d, COUNT(*) AS n FROM emp GROUP BY d ORDER BY 1"),
        vec![vec![Value::Null, int(1)], vec![int(10), int(2)], vec![int(20), int(2)]]
    );
    // HAVING で別名を使える。n が無ければエラー
    assert_eq!(
        col(&mut db, "SELECT dept_id, COUNT(*) AS n FROM emp GROUP BY dept_id HAVING n >= 2 ORDER BY dept_id DESC"),
        vec!["20", "10"]
    );
    assert!(err(&mut db, "SELECT dept_id FROM emp GROUP BY dept_id HAVING n >= 2").contains("列 n"));
}

#[test]
fn group_by_errors_and_distinct() {
    let (_f, mut db) = setup();
    assert!(err(&mut db, "SELECT name, COUNT(*) FROM emp GROUP BY dept_id").contains("GROUP BY"));
    assert_eq!(one(&mut db, "SELECT COUNT(DISTINCT dept_id) FROM emp"), int(2));
    assert_eq!(
        one(&mut db, "SELECT GROUP_CONCAT(name SEPARATOR '/') FROM emp WHERE dept_id = 10"),
        text("山田/佐藤")
    );
    assert_eq!(rows(&mut db, "SELECT DISTINCT dept_id FROM emp").len(), 3);
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM emp WHERE id > 100"), int(0));
    assert_eq!(rows(&mut db, "SELECT dept_id, COUNT(*) FROM emp WHERE id > 100 GROUP BY dept_id").len(), 0);
}

#[test]
fn functions() {
    let (_f, mut db) = setup();
    let cases: &[(&str, Value)] = &[
        ("CASE WHEN 400 >= 400 THEN '高' ELSE '低' END", text("高")),
        ("CASE 2 WHEN 1 THEN 'a' WHEN 2 THEN 'b' END", text("b")),
        ("CAST('42' AS INT)", int(42)),
        ("CAST(3.7 AS SIGNED)", int(4)),
        ("CAST(12 AS CHAR)", text("12")),
        ("SUBSTRING('こんにちは', 2, 3)", text("んにち")),
        ("SUBSTR('abcdef', -2)", text("ef")),
        ("LEFT('あいう', 2)", text("あい")),
        ("RIGHT('あいう', 1)", text("う")),
        ("LPAD('7', 3, '0')", text("007")),
        ("CONCAT_WS('-', 'a', NULL, 'b')", text("a-b")),
        ("IF(1 > 2, 'x', 'y')", text("y")),
        ("NULLIF(1, 1)", Value::Null),
        ("COALESCE(NULL, 3)", int(3)),
        ("ROUND(2.567e0, 2)", Value::Real(2.57)),
        ("FLOOR(-1.5)", int(-2)),
        ("GREATEST(3, 9, 2)", int(9)),
        ("INSTR('abcabc', 'ca')", int(3)),
        ("LOCATE('c', 'abcabc', 4)", int(6)),
        ("REPLACE('aXbX', 'X', '-')", text("a-b-")),
        ("TRIM('  x  ')", text("x")),
        ("LENGTH('日本語')", int(3)),
        ("OCTET_LENGTH('日本語')", int(9)),
        ("UPPER('abc') || LOWER('DEF')", text("ABCdef")),
        ("MOD(7, 3)", int(1)),
        ("ABS(-5)", int(5)),
        ("1 IN (1, NULL)", Value::Bool(true)),
        ("2 IN (1, NULL)", Value::Null),
    ];
    for (e, want) in cases {
        assert_eq!(&one(&mut db, &format!("SELECT {e}")), want, "{e}");
    }
    assert_eq!(one(&mut db, "SELECT 1 FROM DUAL"), int(1));
}

#[test]
fn subqueries() {
    let (_f, mut db) = setup();
    assert_eq!(col(&mut db, "SELECT name FROM emp WHERE salary = (SELECT MAX(salary) FROM emp)"), vec!["山田"]);
    assert_eq!(
        one(&mut db, "SELECT COUNT(*) FROM emp WHERE dept_id IN (SELECT id FROM dept WHERE name = '開発')"),
        int(2)
    );
    // NOT IN の中に NULL があると何も当たらない（SQL の決まり）
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM dept WHERE id NOT IN (SELECT dept_id FROM emp)"), int(0));
    // 外側の列を参照するサブクエリ
    assert_eq!(
        col(&mut db, "SELECT name FROM dept d WHERE NOT EXISTS (SELECT 1 FROM emp e WHERE e.dept_id = d.id)"),
        vec!["総務"]
    );
    assert_eq!(
        col(
            &mut db,
            "SELECT e.name FROM emp e
             WHERE e.salary > (SELECT AVG(salary) FROM emp x WHERE x.dept_id = e.dept_id) ORDER BY e.id"
        ),
        vec!["山田", "高橋"]
    );
    assert_eq!(
        rows(&mut db, "SELECT d.name, (SELECT COUNT(*) FROM emp e WHERE e.dept_id = d.id) FROM dept d ORDER BY d.id")
            .into_iter()
            .map(|r| r[1].clone())
            .collect::<Vec<_>>(),
        vec![int(2), int(2), int(0)]
    );
    // FROM のサブクエリ
    assert_eq!(
        one(&mut db, "SELECT MAX(t) FROM (SELECT dept_id, SUM(salary) AS t FROM emp GROUP BY dept_id) AS s"),
        int(900)
    );
    assert!(err(&mut db, "SELECT (SELECT id FROM emp)").contains("2 行以上"));
}

#[test]
fn subqueries_in_update_delete_insert() {
    let (_f, mut db) = setup();
    db.execute("UPDATE emp SET salary = salary + (SELECT COUNT(*) FROM dept WHERE dept.id = emp.dept_id)")
        .unwrap();
    assert_eq!(one(&mut db, "SELECT SUM(salary) FROM emp"), int(1750 + 4));
    db.execute("INSERT INTO dept VALUES ((SELECT MAX(id) FROM dept) + 10, '新規')").unwrap();
    assert_eq!(one(&mut db, "SELECT name FROM dept WHERE id = 40"), text("新規"));
    assert_eq!(
        db.execute("DELETE FROM dept WHERE NOT EXISTS (SELECT 1 FROM emp WHERE emp.dept_id = dept.id)")
            .unwrap(),
        vec![Output::Affected(2)]
    );
    assert_eq!(col(&mut db, "SELECT name FROM dept ORDER BY id"), vec!["営業", "開発"]);
}

#[test]
fn set_operations() {
    let (_f, mut db) = setup();
    assert_eq!(rows(&mut db, "SELECT dept_id FROM emp UNION SELECT id FROM dept").len(), 4);
    assert_eq!(rows(&mut db, "SELECT dept_id FROM emp UNION ALL SELECT id FROM dept").len(), 8);
    assert_eq!(rows(&mut db, "SELECT dept_id FROM emp INTERSECT SELECT id FROM dept").len(), 2);
    assert_eq!(col(&mut db, "SELECT id FROM dept EXCEPT SELECT dept_id FROM emp"), vec!["30"]);
    assert_eq!(
        col(&mut db, "SELECT id FROM dept UNION SELECT 99 ORDER BY 1 DESC LIMIT 2"),
        vec!["99", "30"]
    );
    assert_eq!(
        rows(&mut db, "SELECT dept_id FROM emp INTERSECT ALL SELECT 10 UNION ALL SELECT 10").len(),
        2
    );
    assert!(err(&mut db, "SELECT id, name FROM dept UNION SELECT id FROM emp").contains("列の数"));
}

#[test]
fn with_and_recursive() {
    let (_f, mut db) = setup();
    assert_eq!(
        one(&mut db, "WITH big AS (SELECT * FROM emp WHERE salary >= 400) SELECT COUNT(*) FROM big"),
        int(2)
    );
    assert_eq!(
        one(&mut db, "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 10) SELECT SUM(x) FROM n"),
        int(55)
    );
    // 部下をたどる
    assert_eq!(
        col(
            &mut db,
            "WITH RECURSIVE sub(id) AS (
               SELECT id FROM emp WHERE id = 1
               UNION SELECT e.id FROM emp e JOIN sub s ON e.boss_id = s.id)
             SELECT e.name FROM sub JOIN emp e ON e.id = sub.id ORDER BY e.id"
        ),
        vec!["山田", "佐藤", "鈴木", "高橋"]
    );
    // サブクエリから WITH の表を使う
    assert_eq!(
        one(
            &mut db,
            "WITH d10 AS (SELECT id FROM emp WHERE dept_id = 10)
             SELECT COUNT(*) FROM emp WHERE id IN (SELECT id FROM d10)"
        ),
        int(2)
    );
}

#[test]
fn history_in_joins() {
    let (_f, mut db) = setup();
    std::thread::sleep(std::time::Duration::from_millis(3));
    let t = one(&mut db, "SELECT NOW(6)").to_string();
    std::thread::sleep(std::time::Duration::from_millis(3));
    db.execute("UPDATE dept SET name = '営業部' WHERE id = 10").unwrap();
    let q = |when: &str| {
        format!("SELECT d.name FROM emp e JOIN dept {when} d ON e.dept_id = d.id WHERE e.id = 1")
    };
    assert_eq!(one(&mut db, &q("")), text("営業部"));
    assert_eq!(one(&mut db, &q(&format!("AS OF '{t}'"))), text("営業"));
    assert_eq!(
        one(&mut db, "SELECT COUNT(*) FROM dept ALL VERSIONS d WHERE d._until IS NOT NULL"),
        int(1)
    );
}

#[test]
fn decorrelated_matches_row_by_row() {
    let (_f, mut db) = setup();
    // LIMIT を付けると準結合に直さず行ごとに実行する。結果は同じはず
    for (q, lim) in [
        ("SELECT name FROM dept d WHERE EXISTS (SELECT 1 FROM emp e WHERE e.dept_id = d.id{L}) ORDER BY id", ""),
        ("SELECT d.id, (SELECT COUNT(*) FROM emp e WHERE e.dept_id = d.id{L}) FROM dept d ORDER BY 1", ""),
        ("SELECT d.id, (SELECT SUM(salary) FROM emp e WHERE e.dept_id = d.id AND e.salary > 300{L}) FROM dept d ORDER BY 1", ""),
        ("SELECT e.id FROM emp e WHERE e.salary >= (SELECT MAX(x.salary) FROM emp x WHERE x.dept_id = e.dept_id{L}) ORDER BY 1", ""),
        ("SELECT e.id FROM emp e WHERE e.id IN (SELECT b.boss_id FROM emp b WHERE b.dept_id = e.dept_id{L}) ORDER BY 1", ""),
    ] {
        let _ = lim;
        let fast = rows(&mut db, &q.replace("{L}", ""));
        let slow = rows(&mut db, &q.replace("{L}", " LIMIT 1000000"));
        assert_eq!(fast, slow, "{q}");
        let plan = col(&mut db, &format!("EXPLAIN {}", q.replace("{L}", ""))).join(" / ");
        assert!(plan.contains("準結合"), "{plan}");
    }
}

#[test]
fn any_all_comparisons() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, v INT);
         INSERT INTO t VALUES (1,10),(2,20),(3,30),(4,NULL);
         CREATE TABLE s (x INT);
         INSERT INTO s VALUES (15),(25);",
    )
    .unwrap();
    assert_eq!(
        col(
            &mut db,
            "SELECT id FROM t WHERE v > ANY (SELECT x FROM s) ORDER BY id"
        ),
        ["2", "3"]
    );
    assert_eq!(
        col(
            &mut db,
            "SELECT id FROM t WHERE v > ALL (SELECT x FROM s) ORDER BY id"
        ),
        ["3"]
    );
    assert_eq!(
        col(
            &mut db,
            "SELECT id FROM t WHERE v < SOME (SELECT x FROM s) ORDER BY id"
        ),
        ["1", "2"]
    );
    // 空なら ANY は偽・ALL は真（x が NULL でも）
    assert_eq!(
        rows(
            &mut db,
            "SELECT v > ALL (SELECT x FROM s WHERE x > 100), v = ANY (SELECT x FROM s WHERE x > 100) FROM t WHERE id = 4"
        ),
        vec![vec![Value::Bool(true), Value::Bool(false)]]
    );
    // NULL を含むと、決まらないときは NULL
    assert_eq!(
        col(
            &mut db,
            "SELECT v > ALL (SELECT v FROM t) FROM t ORDER BY id"
        ),
        ["FALSE", "FALSE", "FALSE", "NULL"]
    );
    assert_eq!(
        one(&mut db, "SELECT 5 <> ALL (SELECT x FROM s)"),
        Value::Bool(true)
    );
    assert_eq!(
        one(&mut db, "SELECT 15 = ANY (SELECT x FROM s)"),
        Value::Bool(true)
    );
    // 外側を参照する形
    assert_eq!(
        col(
            &mut db,
            "SELECT id FROM t WHERE v >= ALL (SELECT t2.v FROM t t2 WHERE t2.v IS NOT NULL AND t2.id <= t.id) ORDER BY id"
        ),
        ["1", "2", "3"]
    );
    assert!(err(&mut db, "SELECT 1 = ANY (1, 2)").contains("サブクエリ"));
}

#[test]
fn update_delete_ignore_and_warnings() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE t (id INT PRIMARY KEY, v INT);
         INSERT INTO t VALUES (1,1),(2,2),(3,3),(4,4);
         CREATE TABLE p (id INT PRIMARY KEY);
         CREATE TABLE c (pid INT, FOREIGN KEY (pid) REFERENCES p(id));
         INSERT INTO p VALUES (1),(2),(3);
         INSERT INTO c VALUES (2);",
    )
    .unwrap();
    // 重複になる行は飛ばす（前から順に。MySQL と同じ結果）
    assert!(matches!(
        db.execute("UPDATE IGNORE t SET id = id + 1").unwrap().pop(),
        Some(Output::Affected(1))
    ));
    let w = rows(&mut db, "SHOW WARNINGS");
    assert_eq!(w.len(), 3);
    assert_eq!(w[0][1], int(1062));
    assert_eq!(
        col(&mut db, "SELECT id FROM t ORDER BY id"),
        ["1", "2", "3", "5"]
    );
    // 次の文で警告は消える
    col(&mut db, "SELECT 1");
    assert!(rows(&mut db, "SHOW WARNINGS").is_empty());
    // 参照されている親は消さずに残す
    assert!(matches!(
        db.execute("DELETE IGNORE FROM p").unwrap().pop(),
        Some(Output::Affected(2))
    ));
    assert_eq!(rows(&mut db, "SHOW WARNINGS")[0][1], int(1451));
    assert_eq!(col(&mut db, "SELECT id FROM p"), ["2"]);
    // IGNORE なしは全部取り消し
    assert!(err(&mut db, "UPDATE t SET id = 1").contains("既に"));
    assert_eq!(
        col(&mut db, "SELECT id FROM t ORDER BY id"),
        ["1", "2", "3", "5"]
    );
    // トランザクションの中でも、取り消せば元どおり
    db.execute("BEGIN; UPDATE IGNORE t SET id = id + 10; ROLLBACK")
        .unwrap();
    assert_eq!(
        col(&mut db, "SELECT id FROM t ORDER BY id"),
        ["1", "2", "3", "5"]
    );
    // 確定した後も整合している（インデックスで引ける）
    db.execute("UPDATE IGNORE t SET v = v * 10 WHERE id > 1")
        .unwrap();
    assert_eq!(one(&mut db, "SELECT v FROM t WHERE id = 5"), int(40));
    db.execute("INSERT IGNORE INTO t VALUES (1, 0), (9, 9)")
        .unwrap();
    assert_eq!(rows(&mut db, "SHOW WARNINGS")[0][1], int(1062));
}

#[test]
fn hashes_json_table_and_lateral() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT MD5('abc'), SHA1('日本'), CRC32('abc'), SHA2('abc', 224), SHA2('abc', 7), MD5(NULL)"),
        vec![vec![
            text("900150983cd24fb0d6963f7d28e17f72"),
            text("44da6bbcf285cdb317aa91174217990d1b94d64d"),
            int(891568578),
            text("23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7"),
            Value::Null,
            Value::Null,
        ]]
    );
    assert_eq!(one(&mut db, "SELECT SHA2('abc', 512)").to_string().len(), 128);
    db.execute(
        r#"CREATE TABLE o (id INT PRIMARY KEY, doc JSON);
           INSERT INTO o VALUES (1, '{"who":"山田","items":[{"sku":"A","qty":2,"tags":["x","y"]},{"sku":"B","qty":"3"}]}'), (2, '{"items":[]}'), (3, NULL);
           CREATE TABLE d (id INT PRIMARY KEY, name VARCHAR(10));
           CREATE TABLE e (id INT, d_id INT, sal INT);
           INSERT INTO d VALUES (1,'dev'),(2,'ops'),(3,'hr');
           INSERT INTO e VALUES (1,1,300),(2,1,500),(3,2,200),(4,1,400);"#,
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, r#"SELECT o.id, j.* FROM o, JSON_TABLE(o.doc, '$.items[*]' COLUMNS (n FOR ORDINALITY, sku VARCHAR(5) PATH '$.sku', qty INT PATH '$.qty', has_tags INT EXISTS PATH '$.tags', note VARCHAR(10) PATH '$.note' DEFAULT '"なし"' ON EMPTY, NESTED PATH '$.tags[*]' COLUMNS (tag VARCHAR(5) PATH '$'))) AS j ORDER BY o.id, j.n, tag"#),
        vec![
            vec![int(1), int(1), text("A"), int(2), int(1), text("なし"), text("x")],
            vec![int(1), int(1), text("A"), int(2), int(1), text("なし"), text("y")],
            vec![int(1), int(2), text("B"), int(3), int(0), text("なし"), Value::Null],
        ]
    );
    assert_eq!(
        col(&mut db, "SELECT j.sku FROM o LEFT JOIN JSON_TABLE(o.doc, '$.items[*]' COLUMNS (sku VARCHAR(5) PATH '$.sku')) AS j ON TRUE ORDER BY o.id, j.sku"),
        ["A", "B", "NULL", "NULL"]
    );
    assert_eq!(col(&mut db, "SELECT v FROM JSON_TABLE('[1,2,3]', '$[*]' COLUMNS (v INT PATH '$')) AS t WHERE v > 1"), ["2", "3"]);
    assert!(err(&mut db, "SELECT * FROM JSON_TABLE('[1]', '$[*]' COLUMNS (v INT PATH '$.x' DEFAULT 'なし' ON EMPTY)) AS t").contains("JSON"));
    assert_eq!(
        rows(&mut db, "SELECT d.name, top.id FROM d, LATERAL (SELECT id, sal FROM e WHERE e.d_id = d.id ORDER BY sal DESC LIMIT 2) AS top ORDER BY d.name, top.sal DESC"),
        vec![vec![text("dev"), int(2)], vec![text("dev"), int(4)], vec![text("ops"), int(3)]]
    );
    assert_eq!(
        col(&mut db, "SELECT x.c FROM d LEFT JOIN LATERAL (SELECT COUNT(*) AS c FROM e WHERE e.d_id = d.id) AS x ON TRUE ORDER BY d.id"),
        ["3", "1", "0"]
    );
}

#[test]
fn compound_intervals_regex_and_set() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    // MySQL 8.0 と照らし合わせた結果
    assert_eq!(
        col(&mut db, "SELECT CAST('2026-12-07 10:00:00' + INTERVAL '1 2' DAY_HOUR AS CHAR) UNION ALL SELECT CAST('2026-12-07 10:00:00' - INTERVAL '1 1:1:1' DAY_SECOND AS CHAR) UNION ALL SELECT CAST('2026-12-07' + INTERVAL '2-6' YEAR_MONTH AS CHAR) UNION ALL SELECT CAST('2026-12-07 10:00:00' + INTERVAL '-1 5' DAY_HOUR AS CHAR) UNION ALL SELECT CAST('2026-12-07 10:00:00' + INTERVAL '1.5' SECOND_MICROSECOND AS CHAR)"),
        ["2026-12-08 12:00:00", "2026-12-06 08:58:59", "2029-06-07", "2026-12-06 05:00:00", "2026-12-07 10:00:01.500000"]
    );
    assert_eq!(
        rows(&mut db, "SELECT 'abab' REGEXP '^(ab)\\\\1$', 'abac' REGEXP '^(ab)\\\\1$', REGEXP_SUBSTR('<a><b>', '<.+?>'), REGEXP_REPLACE('2026-12-07', '(\\\\d+)-(\\\\d+)-(\\\\d+)', '$3/$2/$1'), REGEXP_REPLACE('a1b2c3', '[0-9]', 'X', 1, 2), REGEXP_INSTR('foobarbar', 'bar', 1, 2, 1), REGEXP_SUBSTR('a1b22c333', '[0-9]+', 3)"),
        vec![vec![Value::Bool(true), Value::Bool(false), text("<a>"), text("07/12/2026"), text("a1bXc3"), int(10), text("22")]]
    );
    db.execute("CREATE TABLE t (id INT, s SET('a','b','c')); INSERT INTO t VALUES (1,'c,a,a'),(2,'')").unwrap();
    assert_eq!(col(&mut db, "SELECT s FROM t ORDER BY id"), ["a,c", ""]);
    assert!(err(&mut db, "INSERT INTO t VALUES (3, 'a,x')").contains("選択肢"));
}

#[test]
fn mysqldump_output_can_be_loaded() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    // MySQL 8.0 の mysqldump が出す形（版つきコメント・LOCK TABLES・DISABLE KEYS・_binary・仮のビュー）
    let dump = r#"
-- MySQL dump 10.13  Distrib 8.0.46, for Linux (aarch64)
/*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;
/*!50503 SET NAMES utf8mb4 */;
/*!40103 SET @OLD_TIME_ZONE=@@TIME_ZONE */;
/*!40103 SET TIME_ZONE='+00:00' */;
/*!40014 SET @OLD_UNIQUE_CHECKS=@@UNIQUE_CHECKS, UNIQUE_CHECKS=0 */;
/*!40014 SET @OLD_FOREIGN_KEY_CHECKS=@@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS=0 */;
/*!40101 SET @OLD_SQL_MODE=@@SQL_MODE, SQL_MODE='NO_AUTO_VALUE_ON_ZERO' */;
/*!40111 SET @OLD_SQL_NOTES=@@SQL_NOTES, SQL_NOTES=0 */;
DROP TABLE IF EXISTS `商品`;
/*!40101 SET @saved_cs_client     = @@character_set_client */;
/*!50503 SET character_set_client = utf8mb4 */;
CREATE TABLE `商品` (
  `id` int NOT NULL AUTO_INCREMENT,
  `名前` varchar(100) COLLATE utf8mb4_bin NOT NULL,
  `画像` blob,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB AUTO_INCREMENT=3 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci;
/*!40101 SET character_set_client = @saved_cs_client */;
LOCK TABLES `商品` WRITE;
/*!40000 ALTER TABLE `商品` DISABLE KEYS */;
INSERT INTO `商品` VALUES (1,'りんご',_binary '\0A\n'),(2,'It\'s',NULL);
/*!40000 ALTER TABLE `商品` ENABLE KEYS */;
UNLOCK TABLES;
/*!50001 DROP VIEW IF EXISTS `v`*/;
/*!50001 CREATE VIEW `v` AS SELECT
 1 AS `名前`*/;
/*!50001 DROP VIEW IF EXISTS `v`*/;
/*!50001 CREATE ALGORITHM=UNDEFINED */
/*!50013 DEFINER=`root`@`%` SQL SECURITY DEFINER */
/*!50001 VIEW `v` AS select `商品`.`名前` AS `名前` from `商品` */;
/*!40101 SET SQL_MODE=@OLD_SQL_MODE */;
/*!40014 SET FOREIGN_KEY_CHECKS=@OLD_FOREIGN_KEY_CHECKS */;
/*!40111 SET SQL_NOTES=@OLD_SQL_NOTES */;
/*!99999 THIS IS NOT RUN */;
"#;
    db.execute(dump).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(one(&mut db, "SELECT HEX(画像) FROM 商品 WHERE id = 1"), text("00410A"));
    assert_eq!(one(&mut db, "SELECT 名前 FROM 商品 WHERE id = 2"), text("It's"));
    assert_eq!(rows(&mut db, "SELECT * FROM v ORDER BY 名前").len(), 2);
    assert_eq!(one(&mut db, "SELECT @@foreign_key_checks"), int(1));
    // mysqldump が書き出すときに使う文
    db.execute("SET SQL_MODE = ''").unwrap();
    let (cols, r) = table(&mut db, "SHOW TABLE STATUS LIKE '商品'");
    assert_eq!(cols[0], "Name");
    assert_eq!(cols[17], "Comment");
    assert_eq!(r.len(), 1);
    assert_eq!(r[0][1], text("InnoDB"));
    assert_eq!(rows(&mut db, "SHOW TABLE STATUS").len(), 2);
    let (cols, r) = table(&mut db, "SHOW CREATE TABLE v");
    assert_eq!(cols[0], "View");
    assert_eq!(r[0][0], text("v"));
    assert_eq!(col(&mut db, "SHOW FIELDS FROM v"), vec!["名前"]);
    assert_eq!(rows(&mut db, "SELECT /*!40001 SQL_NO_CACHE */ * FROM `商品`").len(), 2);
    assert_eq!(rows(&mut db, "SELECT SQL_NO_CACHE DISTINCT 名前 FROM 商品").len(), 2);
    assert!(rows(&mut db, "SELECT * FROM information_schema.FILES").is_empty());
    assert!(rows(&mut db, "SELECT * FROM information_schema.COLUMN_STATISTICS").is_empty());
    assert!(rows(&mut db, "SHOW EVENTS").is_empty());
    assert!(rows(&mut db, "SHOW FUNCTION STATUS WHERE Db = 'x'").is_empty());
    db.execute("LOCK TABLES `商品` READ /*!32311 LOCAL */; UNLOCK TABLES").unwrap();
    // sql_mode に ONLY_FULL_GROUP_BY が無ければ、GROUP BY に無い列も使える（MySQL と同じ）
    assert_eq!(rows(&mut db, "SELECT 名前, COUNT(*) FROM 商品 GROUP BY id").len(), 2);
    db.execute("SET sql_mode = default").unwrap();
    // 主キーで GROUP BY すれば、同じ表の列は 1 つに決まるので使える（MySQL と同じ）。ほかの列で GROUP BY すれば断る
    assert_eq!(rows(&mut db, "SELECT 名前, COUNT(*) FROM 商品 GROUP BY id").len(), 2);
    assert_eq!(rows(&mut db, "SELECT s.名前, COUNT(*) FROM 商品 s JOIN 商品 t ON t.id >= s.id GROUP BY s.id").len(), 2);
    assert!(db.execute("SELECT id, COUNT(*) FROM 商品 GROUP BY 名前").is_err());
    assert!(db.execute("SELECT t.名前, COUNT(*) FROM 商品 s JOIN 商品 t ON t.id >= s.id GROUP BY s.id").is_err());
    db.execute("SET autocommit = OFF").unwrap();
    assert_eq!(one(&mut db, "SELECT @@autocommit"), int(0));
    db.execute("SET autocommit = ON").unwrap();
}

#[test]
fn like_patterns() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE w (s TEXT)").unwrap();
    db.execute("INSERT INTO w VALUES ('ガラス'), ('カラス'), ('abc'), ('ABCD'), ('a_c'), ('ab'), (''), ('İstanbul'), ('りんご100%'), (NULL)").unwrap();
    let n = |db: &mut Database, sql: &str| -> i64 {
        match one(db, sql) {
            Value::Int(i) => i,
            v => panic!("{v:?}"),
        }
    };
    // 前方一致（_ も入る）・半角カナの濁点・ひらがな
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE 'ｶﾞ%'"), 1);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE 'が_す%'"), 1);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE 'ab%'"), 3);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE 'ab_%'"), 2);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE 'abcde%'"), 0);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE '%'"), 9);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE ''"), 1);
    // エスケープ
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE 'a\\_c'"), 1);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE 'a!_%' ESCAPE '!'"), 1);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE '%100!%' ESCAPE '!'"), 1);
    // 途中・後ろ・完全一致
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE '%ラス'"), 2);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE '%B%'"), 4);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE 'abc'"), 1);
    // 小文字にすると 2 文字になる文字
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE 'i̇st%'"), 1);
    // 完全に一致の比較・否定・パターンが行ごとに変わる
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s NOT LIKE 'ab%'"), 6);
    db.execute("SET kurasql_exact_compare = 1").unwrap();
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w WHERE s LIKE 'ab%'"), 2);
    db.execute("SET kurasql_exact_compare = 0").unwrap();
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM w a, w b WHERE a.s LIKE CONCAT(b.s, '%') AND b.s = 'ab'"), 3);
}

#[test]
fn index_only_counts_and_in_lists() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE p (id INT PRIMARY KEY, cat INT, name VARCHAR(20), price DECIMAL(8,2), INDEX (cat), INDEX (name), INDEX (price))").unwrap();
    let vals: Vec<String> = (0..1000).map(|i| format!("({i}, {}, '{}', {}.50)", i % 10, if i % 2 == 0 { "Apple" } else { "りんご" }, i % 50)).collect();
    db.execute(&format!("INSERT INTO p VALUES {}", vals.join(","))).unwrap();
    db.execute("DELETE FROM p WHERE id < 20; UPDATE p SET cat = 99 WHERE id BETWEEN 20 AND 29").unwrap();
    let n = |db: &mut Database, sql: &str| -> i64 {
        match one(db, sql) {
            Value::Int(i) => i,
            v => panic!("{sql}: {v:?}"),
        }
    };
    // 索引だけで数える（消した行・変えた行は数えない）
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat = 7"), 97);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat = 99"), 10);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat = '7'"), 97);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat >= 3 AND cat < 5"), 194);
    assert_eq!(n(&mut db, "SELECT SUM(cat) FROM p WHERE cat = 7"), 679);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE price = 7.5"), 19);
    // 索引で決まらない条件・文字の列は本体を読む（結果は同じ）
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat = 7 AND id > 500"), 50);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE name = 'APPLE'"), 490);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE name = 'リンゴ'"), 490);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat = 7 OR cat = 8"), 194);
    assert_eq!(one(&mut db, "SELECT MAX(id) FROM p WHERE cat = 7"), int(997));
    // IN（値ごとに索引を引く）
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat IN (1, 2, NULL, 2)"), 194);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat IN ('1', 2.0)"), 194);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE id IN (5, 25, 500, 5000)"), 2);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat NOT IN (1, 2)"), 786);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat IN (1, 2) AND id < 100"), 14);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE name IN ('apple', 'x')"), 490);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat IN (SELECT cat FROM p WHERE id IN (100, 201))"), 194);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat IN (SELECT cat FROM p WHERE id = -1)"), 0);
    assert!(table(&mut db, "EXPLAIN SELECT * FROM p WHERE cat IN (1, 2)").1.iter().any(|r| r.iter().any(|v| v.to_string().contains("2 個の値"))));
    // 書き換えにも使える
    db.execute("UPDATE p SET price = 0 WHERE cat IN (3, 4)").unwrap();
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE price = 0"), 194);
    db.execute("DELETE FROM p WHERE id IN (30, 31, 32)").unwrap();
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p"), 977);
    // 自分のトランザクションの中の変更も数える
    db.execute("BEGIN; INSERT INTO p VALUES (5000, 7, 'x', 1); DELETE FROM p WHERE id = 997").unwrap();
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat = 7"), 97);
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat IN (7)"), 97);
    db.execute("ROLLBACK").unwrap();
    assert_eq!(n(&mut db, "SELECT COUNT(*) FROM p WHERE cat = 7"), 97);
    assert_eq!(one(&mut db, "SELECT MAX(id) FROM p WHERE cat = 7"), int(997));
}

#[test]
fn fast_paths_give_the_same_results() {
    // 近道（並べる列だけで先頭を選ぶ・行を数えるだけ）と、普通の読み方で結果が同じ
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE r (id INT PRIMARY KEY, a INT, b VARCHAR(10), c DECIMAL(6,2), d DATE, note TEXT)").unwrap();
    let names = ["あい", "アイ", "abc", "ABD", "ｱｲ", "b", "", "かき"];
    let vals: Vec<String> = (0..3000)
        .map(|i| {
            let c = if i % 13 == 0 { "NULL".to_string() } else { format!("{}.{}", i % 37, i % 10) };
            format!("({i}, {}, '{}', {c}, '2026-01-{:02}', 'n{i}')", (i * 7919) % 50, names[i % names.len()], 1 + i % 28)
        })
        .collect();
    db.execute(&format!("INSERT INTO r VALUES {}", vals.join(","))).unwrap();
    db.execute("DELETE FROM r WHERE id % 11 = 0; UPDATE r SET a = a + 100 WHERE id % 17 = 0").unwrap();
    for (order, cond) in [
        ("a", ""),
        ("a DESC", ""),
        ("b, a DESC", ""),
        ("b DESC, id", "WHERE a < 30"),
        ("c", ""),
        ("c DESC, d", "WHERE b LIKE 'a%'"),
        ("d DESC", "WHERE note <> 'n5'"),
        ("a + c", ""),
        ("r.a, r.id DESC", ""),
    ] {
        for (limit, offset) in [(1, 0), (10, 0), (7, 5), (40, 100), (0, 0)] {
            let fast = rows(&mut db, &format!("SELECT * FROM r {cond} ORDER BY {order} LIMIT {limit} OFFSET {offset}"));
            // LIMIT が大きいときは近道を使わない
            let all = rows(&mut db, &format!("SELECT * FROM r {cond} ORDER BY {order} LIMIT 1000000"));
            let expect: Vec<_> = all.into_iter().skip(offset).take(limit).collect();
            assert_eq!(fast, expect, "ORDER BY {order} {cond} LIMIT {limit} OFFSET {offset}");
        }
    }
    // 数えるだけ
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM r"), int(2727));
    assert_eq!(one(&mut db, "SELECT COUNT(*) AS n FROM r"), int(2727));
    db.execute("BEGIN; DELETE FROM r WHERE id < 100; INSERT INTO r (id) VALUES (5000)").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM r"), int(2727 - 90 + 1));
    db.execute("ROLLBACK").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM r"), int(2727));
    db.execute("CREATE VIEW vr AS SELECT * FROM r WHERE a < 10").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM vr"), one(&mut db, "SELECT COUNT(*) FROM r WHERE a < 10"));
    assert_eq!(one(&mut db, "WITH r AS (SELECT 1 AS x) SELECT COUNT(*) FROM r"), int(1));
}

#[test]
fn like_simple_shapes_do_not_mix() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE w (s TEXT); INSERT INTO w VALUES ('abc'), ('ab'), ('abcd'), ('xabc'), ('漢字かな'), ('ABC')").unwrap();
    let c = |db: &mut Database, p: &str| -> Value { one(db, &format!("SELECT COUNT(*) FROM w WHERE s LIKE '{p}'")) };
    // 同じ長さ・同じ先頭の文字のパターンを続けて使っても、形を取り違えない
    assert_eq!(c(&mut db, "ab%"), int(4));
    assert_eq!(c(&mut db, "ab_"), int(2));
    assert_eq!(c(&mut db, "abc"), int(2));
    assert_eq!(c(&mut db, "%bc%"), int(4));
    assert_eq!(c(&mut db, "%bc_"), int(1));
    assert_eq!(c(&mut db, "_bc%"), int(3));
    assert_eq!(c(&mut db, "%字か%"), int(1));
    assert_eq!(c(&mut db, "漢字%"), int(1));
    assert_eq!(c(&mut db, "漢字かな"), int(1));
    assert_eq!(c(&mut db, "ABC%"), int(3));
}

#[test]
fn streaming_aggregation_matches() {
    // 逐次集計（行を溜めない）と、今までの集計（GROUP_CONCAT を混ぜると使う）の結果が同じ
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE s (id INT PRIMARY KEY, g INT, h VARCHAR(10), n BIGINT, d DECIMAL(10,2), r DOUBLE, t VARCHAR(10))").unwrap();
    db.execute("CREATE TABLE k (g INT PRIMARY KEY, name VARCHAR(10))").unwrap();
    let names = ["あ", "イ", "b", "A", "c"];
    let vals: Vec<String> = (0..2000)
        .map(|i| {
            let n = if i % 9 == 0 { "NULL".to_string() } else { ((i as i64 * 37) % 101 - 50).to_string() };
            let d = if i % 11 == 0 { "NULL".to_string() } else { format!("{}.{:02}", i % 97, i % 100) };
            format!("({i}, {}, '{}', {n}, {d}, {}, '{}')", i % 13, names[i % 5], (i as f64) / 7.0, names[(i / 3) % 5])
        })
        .collect();
    db.execute(&format!("INSERT INTO s VALUES {}", vals.join(","))).unwrap();
    db.execute("INSERT INTO k VALUES (0,'零'),(1,'一'),(2,'二'),(3,'三'),(5,'五'),(8,'八'),(20,'二十')").unwrap();
    db.execute("INSERT INTO s VALUES (9000, 99, 'x', 9223372036854775807, 1, 1, 'z'), (9001, 99, 'x', 9223372036854775807, 1, 1, 'z')").unwrap();
    let qs = [
        "SELECT g, COUNT(*), COUNT(n), SUM(n), AVG(n), MIN(n), MAX(n) {X} FROM s GROUP BY g ORDER BY g",
        "SELECT g, SUM(d), AVG(d), MIN(d), MAX(d), SUM(r), AVG(r) {X} FROM s GROUP BY g ORDER BY g",
        "SELECT h, MIN(t), MAX(t), COUNT(DISTINCT 1) {X} FROM s GROUP BY h ORDER BY h",
        "SELECT g, SUM(n) * 2 + COUNT(*) AS v {X} FROM s GROUP BY g HAVING SUM(n) > 0 AND MAX(d) > 10 ORDER BY v DESC, g LIMIT 5 OFFSET 1",
        "SELECT g, COUNT(*) AS c {X} FROM s GROUP BY g HAVING c > 150 ORDER BY c DESC, g",
        "SELECT COUNT(*), SUM(n), AVG(d), MIN(h), MAX(h) {X} FROM s WHERE id < 0",
        "SELECT COUNT(*), SUM(n), MAX(r) {X} FROM s",
        "SELECT k.name, COUNT(*), SUM(s.n), AVG(s.d) {X} FROM s JOIN k ON s.g = k.g GROUP BY k.name ORDER BY k.name",
        "SELECT k.name, COUNT(s.id), MAX(s.t) {X} FROM k LEFT JOIN s ON s.g = k.g GROUP BY k.name ORDER BY k.name",
        "SELECT s.h, k.name, COUNT(*) {X} FROM s JOIN k ON s.g = k.g WHERE s.n > 0 GROUP BY s.h, k.name ORDER BY COUNT(*) DESC, s.h, k.name LIMIT 7",
        "SELECT g + 1 AS gg, MIN(n + 1) {X} FROM s WHERE g <> 99 GROUP BY gg ORDER BY gg",
        "SELECT g, SUM(n) {X} FROM s WHERE g = 99 GROUP BY g",
    ];
    for q in qs {
        let fast = rows(&mut db, &q.replace(" {X}", ""));
        let slow: Vec<Vec<Value>> = rows(&mut db, &q.replace(" {X}", ", GROUP_CONCAT(NULL)"))
            .into_iter()
            .map(|mut r| {
                r.pop();
                r
            })
            .collect();
        assert_eq!(fast, slow, "{q}");
        assert!(!fast.is_empty() || q.contains("id < 0"), "{q}");
    }
    // DISTINCT 1 は逐次集計を使わない側（上の 3 つ目）。エラーも同じ
    assert!(db.execute("SELECT g, MIN(n) FROM s GROUP BY g HAVING MIN(t) < 1").is_err() == db.execute("SELECT g, MIN(n), GROUP_CONCAT(NULL) FROM s GROUP BY g HAVING MIN(t) < 1").is_err());
    let e = db.execute("SELECT h, n FROM s GROUP BY h").unwrap_err();
    assert!(e.to_string().contains("GROUP BY"), "{e}");
}

#[test]
fn with_before_update_delete_and_recursion_limit() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE emp (id INT PRIMARY KEY, boss INT, sal INT)").unwrap();
    db.execute("INSERT INTO emp VALUES (1, NULL, 100), (2, 1, 80), (3, 1, 70), (4, 2, 50), (5, 4, 30)").unwrap();
    // WITH ... UPDATE・DELETE（MySQL と同じ書き方）
    db.execute("WITH x AS (SELECT id FROM emp WHERE boss = 1) UPDATE emp SET sal = sal + 1 WHERE id IN (SELECT id FROM x)").unwrap();
    assert_eq!(one(&mut db, "SELECT SUM(sal) FROM emp WHERE boss = 1"), int(152));
    db.execute("WITH RECURSIVE sub AS (SELECT id FROM emp WHERE id = 4 UNION ALL SELECT e.id FROM emp e JOIN sub ON e.boss = sub.id) DELETE FROM emp WHERE id IN (SELECT id FROM sub)").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM emp"), int(3));
    db.execute("WITH x AS (SELECT id, sal FROM emp) UPDATE emp, x SET emp.sal = x.sal * 2 WHERE emp.id = x.id AND x.id = 1").unwrap();
    assert_eq!(one(&mut db, "SELECT sal FROM emp WHERE id = 1"), int(200));
    db.execute("WITH x AS (SELECT 3 AS id) DELETE emp FROM emp JOIN x ON emp.id = x.id").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM emp"), int(2));
    // WITH の表は文の間だけ
    assert!(db.execute("SELECT * FROM x").is_err());
    // 同じ名前は MySQL と同じくエラー
    assert!(err(&mut db, "WITH x AS (SELECT 1), x AS (SELECT 2) SELECT * FROM x").contains("Not unique table/alias"));
    // 再帰の上限（cte_max_recursion_depth、既定 1000）
    let deep = "WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 2000) SELECT COUNT(*) FROM s";
    assert!(err(&mut db, deep).contains("Recursive query aborted after 1001 iterations"));
    db.execute("SET cte_max_recursion_depth = 5000").unwrap();
    assert_eq!(one(&mut db, deep), int(2000));
}

#[test]
fn rollup_row_compare_and_mysql_functions() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE s (y INT, q INT, amt INT); INSERT INTO s VALUES (2025,1,10),(2025,1,20),(2025,2,5),(2026,1,7),(2026,2,3),(2026,2,4)").unwrap();
    // GROUP BY ... WITH ROLLUP：小計と総計。まとめた列は NULL、GROUPING は 1
    assert_eq!(
        rows(&mut db, "SELECT y, q, SUM(amt), GROUPING(y, q) FROM s GROUP BY y, q WITH ROLLUP"),
        vec![
            vec![int(2025), int(1), int(30), int(0)],
            vec![int(2025), int(2), int(5), int(0)],
            vec![int(2025), Value::Null, int(35), int(1)],
            vec![int(2026), int(1), int(7), int(0)],
            vec![int(2026), int(2), int(7), int(0)],
            vec![int(2026), Value::Null, int(14), int(1)],
            vec![Value::Null, Value::Null, int(49), int(3)],
        ]
    );
    assert_eq!(rows(&mut db, "SELECT y, SUM(amt) t FROM s GROUP BY y WITH ROLLUP HAVING t > 20 ORDER BY t DESC").len(), 2);
    // 行どうしの比較
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM s WHERE (y, q) = (2025, 1)"), int(2));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM s WHERE (y, q) > (2025, 2)"), int(3));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM s WHERE (y, q) IN ((2025, 2), (2026, 1))"), int(2));
    assert_eq!(one(&mut db, "SELECT (2, NULL) = (2, 1)"), Value::Null);
    assert!(err(&mut db, "SELECT (1, 2) = 1").contains("Operand should contain"));
    // 関数
    assert_eq!(one(&mut db, "SELECT BIN(10)"), Value::Text("1010".into()));
    assert_eq!(one(&mut db, "SELECT CONV('ff', 16, 10)"), Value::Text("255".into()));
    assert_eq!(one(&mut db, "SELECT ORD('あ')"), int(14909826));
    assert_eq!(one(&mut db, "SELECT BIT_COUNT(255)"), int(8));
    assert_eq!(one(&mut db, "SELECT CAST('12abc' AS UNSIGNED)"), int(12));
    assert_eq!(one(&mut db, "SELECT CAST(-1 AS UNSIGNED) = 18446744073709551615"), Value::Bool(true));
    assert_eq!(
        one(&mut db, "SELECT BIN_TO_UUID(UUID_TO_BIN('6ccd780c-baba-1026-9564-5b8c656024db', 1), 1)"),
        Value::Text("6ccd780c-baba-1026-9564-5b8c656024db".into())
    );
    assert_eq!(one(&mut db, "SELECT TIMEDIFF('10:00:00', '08:30:00')"), Value::Text("01:30:00".into()).coerce(kurasql::DataType::Time).unwrap());
    // 0 で割る：SELECT は NULL（警告）、書き込みの値は厳格モードでエラー
    assert_eq!(one(&mut db, "SELECT 1 / 0"), Value::Null);
    assert!(err(&mut db, "INSERT INTO s VALUES (1 / 0, 1, 1)").contains("Division by 0"));
    // 失敗した文は SHOW WARNINGS にエラーとして出る
    let w = rows(&mut db, "SHOW WARNINGS");
    assert_eq!((w[0][0].clone(), w[0][1].clone()), (Value::Text("Error".into()), int(1365)));
    // SHOW CREATE TABLE は MySQL と同じ形（MySQL へ戻せる）
    db.execute("CREATE TABLE ck (a INT CHECK (a > 0), b VARCHAR(5), CONSTRAINT bc CHECK (b <> 'x'))").unwrap();
    let ct = rows(&mut db, "SHOW CREATE TABLE ck").remove(0).remove(1).to_string();
    assert!(ct.contains("`a` int DEFAULT NULL") && ct.contains("`b` varchar(5)"), "{ct}");
    assert!(ct.contains("CONSTRAINT `bc` CHECK ((`b` <> 'x')),\n  CONSTRAINT `ck_chk_1` CHECK ((`a` > 0))"), "{ct}");
    assert!(ct.ends_with("ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci"), "{ct}");
    // 自分の出力を読み直せる
    db.execute(&ct.replace("`ck`", "`ck2`")).unwrap();
}

#[test]
fn wordpress_compat_zero_dates_loose_mode_found_rows() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    // 既定（厳格モード＋NO_ZERO_DATE）ではゼロの日付を断る
    assert!(err(&mut db, "CREATE TABLE z (d DATETIME NOT NULL DEFAULT '0000-00-00 00:00:00')").contains("Incorrect"));
    // WordPress と同じく外すと使える
    db.execute("SET SESSION sql_mode = 'NO_ENGINE_SUBSTITUTION'").unwrap();
    db.execute("CREATE TABLE z (id INT PRIMARY KEY, d DATETIME NOT NULL DEFAULT '0000-00-00 00:00:00', p DECIMAL(10,2), v LONGTEXT)").unwrap();
    db.execute("INSERT INTO z (id, p, v) VALUES (1, '', '1796740912'), (2, '12abc', 'a:4:{x}'), (3, 5, '7')").unwrap();
    assert_eq!(one(&mut db, "SELECT d FROM z WHERE id = 1").to_string(), "0000-00-00 00:00:00");
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM z WHERE d = '0000-00-00 00:00:00'"), int(3));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM z WHERE d < '2000-01-01'"), int(3));
    // 厳格モードでないので、数でない文字は先頭の数（無ければ 0）にして警告
    assert_eq!(one(&mut db, "SELECT p FROM z WHERE id = 1").to_string(), "0.00");
    assert_eq!(one(&mut db, "SELECT p FROM z WHERE id = 2").to_string(), "12.00");
    // 文字と数の比較は、文字を数として読む（読めなければ 0）
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM z WHERE v < 1796740913"), int(3));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM z WHERE v > 100"), int(1));
    // SQL_CALC_FOUND_ROWS と FOUND_ROWS()
    assert_eq!(rows(&mut db, "SELECT SQL_CALC_FOUND_ROWS id FROM z ORDER BY id LIMIT 1, 1"), vec![vec![int(2)]]);
    assert_eq!(one(&mut db, "SELECT FOUND_ROWS()"), int(3));
    rows(&mut db, "SELECT id FROM z WHERE id > 1");
    assert_eq!(one(&mut db, "SELECT FOUND_ROWS()"), int(2));
    // DESCRIBE は MySQL と同じ見出し
    let Output::Rows { columns, rows: r } = db.execute("DESCRIBE z").unwrap().pop().unwrap() else { panic!() };
    assert_eq!(columns, vec!["Field", "Type", "Null", "Key", "Default", "Extra"]);
    assert_eq!(r[0][3], Value::Text("PRI".into()));
    // information_schema.TABLES に行数と大きさ
    let t = rows(&mut db, "SELECT ENGINE, TABLE_ROWS, DATA_LENGTH > 0 FROM information_schema.TABLES WHERE TABLE_NAME = 'z'");
    assert_eq!(t[0], vec![Value::Text("InnoDB".into()), int(3), Value::Bool(true)]);
}

/// 索引の範囲が表の大部分なら全件を読み、狭ければ索引を使う（大きい表だけ。範囲の割合を木の上の段から見積もる）
#[test]
fn wide_ranges_read_the_whole_table() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE ev (id INT PRIMARY KEY, d INT, v INT, INDEX ix_d (d))").unwrap();
    db.execute("BEGIN").unwrap();
    for b in 0..60 {
        let vals: Vec<String> = (b * 1000..(b + 1) * 1000).map(|i| format!("({i}, {}, {})", (i * 7919) % 60000, i % 10)).collect();
        db.execute(&format!("INSERT INTO ev VALUES {}", vals.join(","))).unwrap();
    }
    db.execute("COMMIT").unwrap();
    let plan = |db: &mut Database, w: &str| one(db, &format!("EXPLAIN SELECT SUM(v) FROM ev WHERE {w}"));
    assert!(plan(&mut db, "d >= 100 AND d < 50000").to_string().contains("全件"));
    assert!(plan(&mut db, "d >= 100 AND d < 1000").to_string().contains("ix_d"));
    assert!(plan(&mut db, "d > 59000").to_string().contains("ix_d"));
    assert!(plan(&mut db, "d > 1000").to_string().contains("全件"));
    // 索引の中身だけで答えられるなら、広くても索引
    assert!(one(&mut db, "EXPLAIN SELECT COUNT(*) FROM ev WHERE d >= 100 AND d < 50000").to_string().contains("ix_d"));
    // 結果はどちらでも同じ
    assert_eq!(
        one(&mut db, "SELECT SUM(v) FROM ev WHERE d >= 100 AND d < 50000"),
        one(&mut db, "SELECT SUM(v) FROM ev WHERE d + 0 >= 100 AND d + 0 < 50000")
    );
}

/// USE INDEX・IGNORE INDEX・FORCE INDEX（MySQL と同じ書き方。無い索引の名前はエラー）
#[test]
fn index_hints() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, INDEX ix_a (a), INDEX ix_b (b))").unwrap();
    let vals: Vec<String> = (0..200).map(|i| format!("({i}, {}, {})", i % 10, i % 7)).collect();
    db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    let plan = |db: &mut Database, q: &str| one(db, &format!("EXPLAIN {q}")).to_string();
    assert!(plan(&mut db, "SELECT * FROM t WHERE a = 3 AND b = 2").contains("ix_"));
    assert!(plan(&mut db, "SELECT * FROM t IGNORE INDEX (ix_a, ix_b) WHERE a = 3 AND b = 2").contains("全件"));
    assert!(plan(&mut db, "SELECT * FROM t USE INDEX (ix_b) WHERE a = 3 AND b = 2").contains("ix_b"));
    assert!(plan(&mut db, "SELECT * FROM t AS x FORCE KEY (ix_a) WHERE x.a = 3 AND x.b = 2").contains("ix_a"));
    assert!(plan(&mut db, "SELECT * FROM t x USE INDEX () WHERE a = 3").contains("全件"));
    assert!(plan(&mut db, "SELECT * FROM t IGNORE INDEX FOR ORDER BY (ix_a) WHERE a = 3").contains("ix_a"));
    assert!(plan(&mut db, "SELECT * FROM t IGNORE INDEX (PRIMARY) WHERE id = 3").contains("全件"));
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t IGNORE INDEX (ix_a) WHERE a = 3"), one(&mut db, "SELECT COUNT(*) FROM t WHERE a = 3"));
    assert!(db.execute("SELECT * FROM t USE INDEX (nope) WHERE a = 1").unwrap_err().to_string().contains("Key 'nope' doesn't exist in table 't'"));
    // 別名としての use・ignore はそのまま使える
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM t ignore WHERE ignore.a = 3"), Value::Int(20));
}

/// 日付・時刻を数として使う（MySQL と同じく数字を並べた数）
#[test]
fn temporal_values_in_numeric_context() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    let q = |db: &mut Database, e: &str| one(db, &format!("SELECT {e}")).to_string();
    assert_eq!(q(&mut db, "DATE '2026-06-21' + 0"), "20260621");
    assert_eq!(q(&mut db, "TIMESTAMP '2026-06-21 04:41:00' + 0"), "20260621044100");
    assert_eq!(q(&mut db, "TIME '04:41:05' + 0"), "44105");
    assert_eq!(q(&mut db, "TIME '-01:02:03' + 0"), "-10203");
    assert_eq!(q(&mut db, "CAST('2026-06-21 04:41:00.5' AS DATETIME(1)) + 0"), "20260621044100.5");
    db.execute("CREATE TABLE d (x DATETIME)").unwrap();
    db.execute("INSERT INTO d VALUES ('2026-01-02 03:04:05'), ('2026-03-01 00:00:00')").unwrap();
    assert_eq!(one(&mut db, "SELECT COUNT(*) FROM d WHERE x + 0 >= 20260201000000"), Value::Int(1));
}

/// SELECT ... INTO @変数（列の後にも、文の終わりにも書ける。行は返さない。MySQL と同じ）
#[test]
fn select_into_user_variables() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, name VARCHAR(10), n INT)").unwrap();
    db.execute("INSERT INTO t VALUES (1, 'a', 10), (2, 'b', 20), (3, 'c', 30)").unwrap();
    assert!(matches!(db.execute("SELECT name, n INTO @nm, @n FROM t WHERE id = 2").unwrap().pop().unwrap(), Output::Affected(1)));
    assert_eq!(one(&mut db, "SELECT CONCAT(@nm, @n)"), text("b20"));
    db.execute("SELECT MAX(n) FROM t INTO @mx").unwrap();
    assert_eq!(one(&mut db, "SELECT @mx"), int(30));
    db.execute("SELECT id FROM t WHERE id = 3 FOR UPDATE INTO @x").unwrap();
    db.execute("SELECT id INTO @y FROM t WHERE id = 1 FOR UPDATE").unwrap();
    assert_eq!(one(&mut db, "SELECT @x + @y"), int(4));
    // 0 行：変数はそのまま・警告
    assert!(matches!(db.execute("SELECT n INTO @n FROM t WHERE id = 99").unwrap().pop().unwrap(), Output::Affected(0)));
    assert!(rows(&mut db, "SHOW WARNINGS").iter().any(|r| r.iter().any(|v| v.to_string().contains("No data"))));
    assert_eq!(one(&mut db, "SELECT @n"), int(20));
    // 2 行以上・列と変数の数の違いはエラー
    assert!(err(&mut db, "SELECT n INTO @n FROM t").contains("more than one row"));
    assert!(err(&mut db, "SELECT n, id INTO @n FROM t WHERE id = 1").contains("different number of columns"));
    // 副問い合わせの中の INTO は書けない
    assert!(err(&mut db, "SELECT * FROM (SELECT n INTO @z FROM t) x").contains("Misplaced INTO"));
    // IF EXISTS・IF NOT EXISTS で何もしなかったときは Note（MySQL と同じ）
    db.execute("DROP TABLE IF EXISTS nope").unwrap();
    let w = rows(&mut db, "SHOW WARNINGS");
    assert_eq!((w[0][0].to_string(), w[0][1].to_string()), ("Note".to_string(), "1051".to_string()));
    db.execute("CREATE TABLE IF NOT EXISTS t (x INT)").unwrap();
    let w = rows(&mut db, "SHOW WARNINGS");
    assert_eq!((w[0][0].to_string(), w[0][1].to_string()), ("Note".to_string(), "1050".to_string()));
    // 副問い合わせを含む SELECT の INTO
    db.execute("SELECT (SELECT COUNT(*) FROM t), 'x' INTO @c, @s").unwrap();
    assert_eq!(one(&mut db, "SELECT CONCAT(@c, @s)"), text("3x"));
    assert!(err(&mut db, "SELECT n FROM t INTO OUTFILE '/tmp/x'").contains("OUTFILE"));
}

/// プリペアド文の LIMIT ?・OFFSET ?（MySQL と同じく書ける。値は文字の '2' でもよい：PDO は文字で送る）
#[test]
fn prepared_limit_placeholders() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    db.execute("INSERT INTO t VALUES (1), (2), (3), (4), (5)").unwrap();
    // 準備の時点で読め、? の数も数える
    for (sql, n) in [
        ("SELECT id FROM t ORDER BY id LIMIT ?", 1),
        ("SELECT id FROM t WHERE id > ? ORDER BY id LIMIT ?, ?", 3),
        ("SELECT id FROM t ORDER BY id LIMIT ? OFFSET ?", 2),
        ("DELETE FROM t WHERE id > ? ORDER BY id LIMIT ?", 2),
    ] {
        assert_eq!(kurasql::parse_with_params(sql).unwrap().1, n, "{sql}");
    }
    let run = |db: &mut Database, sql: &str, vals: &[Value]| -> Vec<String> {
        let st = kurasql::parse_bound(sql, vals).unwrap().remove(0);
        match db.execute_statement(st).unwrap() {
            Output::Rows { rows, .. } => rows.into_iter().map(|r| r[0].to_string()).collect(),
            o => panic!("{o:?}"),
        }
    };
    assert_eq!(run(&mut db, "SELECT id FROM t ORDER BY id LIMIT ?", &[int(2)]), vec!["1", "2"]);
    assert_eq!(run(&mut db, "SELECT id FROM t ORDER BY id LIMIT ?", &[text("2")]), vec!["1", "2"]);
    assert_eq!(run(&mut db, "SELECT id FROM t ORDER BY id LIMIT ?, ?", &[text("1"), int(2)]), vec!["2", "3"]);
    assert_eq!(run(&mut db, "SELECT id FROM t ORDER BY id LIMIT ? OFFSET ?", &[Value::Real(2.0), text("3")]), vec!["4", "5"]);
    // 整数にならない値はエラー
    assert!(kurasql::parse_bound("SELECT id FROM t LIMIT ?", &[text("x")]).is_err());
    assert!(kurasql::parse_bound("SELECT id FROM t LIMIT ?", &[int(-1)]).is_err());
    // ? でない LIMIT '2' は今までどおり構文エラー（MySQL と同じ）
    assert!(db.execute("SELECT id FROM t LIMIT '2'").is_err());
}

#[test]
fn unsigned_range_and_distinct_order() {
    let (_f, mut db) = setup();
    assert_eq!(one(&mut db, "SELECT CAST(9223372036854775807 AS UNSIGNED) + 1").to_string(), "9223372036854775808");
    assert_eq!(one(&mut db, "SELECT 4294967296 * 4294967295").to_string(), "18446744069414584320");
    assert!(err(&mut db, "SELECT -9223372036854775807 - 2").contains("out of range"));
    db.execute("CREATE TABLE dd (a INT, b INT); INSERT INTO dd VALUES (1, 2), (1, 3), (2, 1)").unwrap();
    assert!(err(&mut db, "SELECT DISTINCT a FROM dd ORDER BY b").contains("incompatible with DISTINCT"));
    assert_eq!(col(&mut db, "SELECT DISTINCT a FROM dd ORDER BY a DESC"), ["2", "1"]);
    assert_eq!(col(&mut db, "SELECT DISTINCT dd.* FROM dd ORDER BY b").len(), 3);
    assert_eq!(col(&mut db, "SELECT DISTINCT a AS x FROM dd ORDER BY x"), ["1", "2"]);
}

#[test]
fn auto_increment_is_not_given_back() {
    let (_f, mut db) = setup();
    db.execute("CREATE TABLE ai (id INT AUTO_INCREMENT PRIMARY KEY, u INT UNIQUE)").unwrap();
    db.execute("INSERT INTO ai (u) VALUES (1)").unwrap();
    assert!(db.execute("INSERT INTO ai (u) VALUES (1)").is_err());
    db.execute("BEGIN; INSERT INTO ai (u) VALUES (5); ROLLBACK").unwrap();
    db.execute("INSERT INTO ai (u) VALUES (2)").unwrap();
    // 失敗した文・取り消したトランザクションで使った番号は飛ぶ（MySQL と同じ）
    assert_eq!(col(&mut db, "SELECT id FROM ai ORDER BY id"), ["1", "4"]);
}

#[test]
fn order_limit_and_min_max_use_index_order() {
    let (_f, mut db) = setup();
    db.execute("CREATE TABLE big (id INT PRIMARY KEY, g INT, v INT, KEY ix_g (g, id))").unwrap();
    let mut sql = String::from("INSERT INTO big VALUES ");
    for i in 1..=3000 {
        if i > 1 {
            sql.push(',');
        }
        sql.push_str(&format!("({i}, {}, {})", i % 7, if i % 10 == 0 { "NULL".to_string() } else { i.to_string() }));
    }
    db.execute(&sql).unwrap();
    db.execute("DELETE FROM big WHERE id IN (3000, 2999, 5); UPDATE big SET g = 100 WHERE id = 2998").unwrap();
    assert_eq!(col(&mut db, "SELECT id FROM big ORDER BY id DESC LIMIT 3"), ["2998", "2997", "2996"]);
    assert_eq!(col(&mut db, "SELECT id FROM big ORDER BY id LIMIT 2 OFFSET 3"), ["4", "6"]);
    assert_eq!(col(&mut db, "SELECT id FROM big WHERE v > 2000 ORDER BY id DESC LIMIT 2"), ["2998", "2997"]);
    assert_eq!(col(&mut db, "SELECT id FROM big WHERE id >= 1500 LIMIT 3"), ["1500", "1501", "1502"]);
    assert_eq!(col(&mut db, "SELECT id FROM big WHERE id <= 10 ORDER BY id DESC LIMIT 2"), ["10", "9"]);
    assert_eq!(col(&mut db, "SELECT g FROM big ORDER BY g DESC, id DESC LIMIT 1"), ["100"]);
    let r = rows(&mut db, "SELECT MAX(id), MIN(id), MAX(g) FROM big");
    assert_eq!(r[0].iter().map(|v| v.to_string()).collect::<Vec<_>>(), ["2998", "1", "100"]);
    assert_eq!(one(&mut db, "SELECT MAX(v) FROM big").to_string(), "2998");
    let plan: Vec<String> = col(&mut db, "EXPLAIN SELECT id FROM big ORDER BY id DESC LIMIT 5");
    assert!(plan.iter().any(|l| l.contains("順に読み")), "{plan:?}");
    // トランザクションの中で消した行・足した行も正しく見える
    db.execute("BEGIN; DELETE FROM big WHERE id = 2998; INSERT INTO big VALUES (5000, 1, 1)").unwrap();
    assert_eq!(col(&mut db, "SELECT id FROM big ORDER BY id DESC LIMIT 2"), ["5000", "2997"]);
    assert_eq!(one(&mut db, "SELECT MAX(id) FROM big").to_string(), "5000");
    db.execute("ROLLBACK").unwrap();
    assert_eq!(one(&mut db, "SELECT MAX(id) FROM big").to_string(), "2998");
}
