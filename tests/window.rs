//! 窓関数・ビュー・複数表の UPDATE/DELETE のテスト
use kurasql::{Database, Output, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("kurasql-win-{}-{}.hdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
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

fn ok(db: &mut Database, sql: &str) -> Vec<Output> {
    db.execute(sql).unwrap_or_else(|e| panic!("{sql}\n→ {e}"))
}
fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match ok(db, sql).pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        o => panic!("表が返りませんでした: {o:?}"),
    }
}
fn lines(db: &mut Database, sql: &str) -> Vec<String> {
    rows(db, sql).iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}
/// 2 列目だけを id の順に
fn col2(db: &mut Database, sql: &str) -> Vec<String> {
    rows(db, sql).iter().map(|r| r[1].to_string()).collect()
}
fn err(db: &mut Database, sql: &str) -> String {
    match db.execute(sql) {
        Ok(_) => panic!("エラーになるはずでした: {sql}"),
        Err(e) => e.to_string(),
    }
}
fn affected(db: &mut Database, sql: &str) -> usize {
    match ok(db, sql).pop().unwrap() {
        Output::Affected(n) => n,
        o => panic!("{o:?}"),
    }
}

fn sales() -> (TempFile, Database) {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    ok(
        &mut db,
        "CREATE TABLE sales (id INT PRIMARY KEY, shop TEXT, month INT, amount INT);
         INSERT INTO sales VALUES (1, 'A', 1, 100), (2, 'A', 2, 200), (3, 'A', 3, 150),
                                  (4, 'B', 1, 300), (5, 'B', 2, 300), (6, 'B', 3, 50);",
    );
    (f, db)
}

#[test]
fn ranking() {
    let (_f, mut db) = sales();
    let q = |w: &str| format!("SELECT id, {w} FROM sales ORDER BY id");
    assert_eq!(col2(&mut db, &q("ROW_NUMBER() OVER (PARTITION BY shop ORDER BY amount DESC)")), ["3", "1", "2", "1", "2", "3"]);
    assert_eq!(col2(&mut db, &q("RANK() OVER (PARTITION BY shop ORDER BY amount DESC)")), ["3", "1", "2", "1", "1", "3"]);
    assert_eq!(col2(&mut db, &q("DENSE_RANK() OVER (PARTITION BY shop ORDER BY amount DESC)")), ["3", "1", "2", "1", "1", "2"]);
    assert_eq!(col2(&mut db, &q("NTILE(2) OVER (ORDER BY id)")), ["1", "1", "1", "2", "2", "2"]);
    assert_eq!(col2(&mut db, &q("NTILE(4) OVER (ORDER BY id)")), ["1", "1", "2", "2", "3", "4"]);
    assert_eq!(col2(&mut db, &q("PERCENT_RANK() OVER (ORDER BY amount)")), ["0.2", "0.6", "0.4", "0.8", "0.8", "0"]);
    assert_eq!(col2(&mut db, &q("CUME_DIST() OVER (ORDER BY amount)")), ["0.3333333333333333", "0.6666666666666666", "0.5", "1", "1", "0.16666666666666666"]);
}

#[test]
fn aggregates_and_frames() {
    let (_f, mut db) = sales();
    let q = |w: &str| format!("SELECT id, {w} FROM sales ORDER BY id");
    // 累計（ORDER BY があれば先頭から今の行まで）
    assert_eq!(col2(&mut db, &q("SUM(amount) OVER (PARTITION BY shop ORDER BY month)")), ["100", "300", "450", "300", "600", "650"]);
    // ORDER BY が無ければパーティション全体
    assert_eq!(col2(&mut db, &q("SUM(amount) OVER (PARTITION BY shop)")), ["450", "450", "450", "650", "650", "650"]);
    assert_eq!(col2(&mut db, &q("SUM(amount) OVER ()")), ["1100"; 6]);
    assert_eq!(col2(&mut db, &q("COUNT(*) OVER (PARTITION BY shop ORDER BY month)")), ["1", "2", "3", "1", "2", "3"]);
    // RANGE（既定）では同じ値の行（ピア）を一緒に数える
    assert_eq!(col2(&mut db, &q("SUM(amount) OVER (ORDER BY amount)")), ["150", "500", "300", "1100", "1100", "50"]);
    assert_eq!(col2(&mut db, &q("SUM(amount) OVER (ORDER BY amount ROWS UNBOUNDED PRECEDING)")).len(), 6);
    // 移動平均
    assert_eq!(
        col2(&mut db, &q("AVG(amount) OVER (PARTITION BY shop ORDER BY month ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)")),
        ["100.0000", "150.0000", "175.0000", "300.0000", "300.0000", "175.0000"]
    );
    assert_eq!(
        col2(&mut db, &q("MAX(amount) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)")),
        ["200", "200", "300", "300", "300", "300"]
    );
    assert_eq!(col2(&mut db, &q("MIN(amount) OVER (PARTITION BY shop ORDER BY month DESC)")), ["100", "150", "150", "50", "50", "50"]);
}

#[test]
fn value_functions() {
    let (_f, mut db) = sales();
    let q = |w: &str| format!("SELECT id, {w} FROM sales ORDER BY id");
    assert_eq!(col2(&mut db, &q("LAG(amount) OVER (PARTITION BY shop ORDER BY month)")), ["NULL", "100", "200", "NULL", "300", "300"]);
    assert_eq!(col2(&mut db, &q("LEAD(amount, 1, 0) OVER (PARTITION BY shop ORDER BY month)")), ["200", "150", "0", "300", "50", "0"]);
    assert_eq!(col2(&mut db, &q("LAG(amount, 2) OVER (ORDER BY id)")), ["NULL", "NULL", "100", "200", "150", "300"]);
    assert_eq!(col2(&mut db, &q("FIRST_VALUE(amount) OVER (PARTITION BY shop ORDER BY month)")), ["100", "100", "100", "300", "300", "300"]);
    assert_eq!(col2(&mut db, &q("LAST_VALUE(amount) OVER (PARTITION BY shop ORDER BY month)")), ["100", "200", "150", "300", "300", "50"]);
    assert_eq!(
        col2(&mut db, &q("LAST_VALUE(amount) OVER (PARTITION BY shop ORDER BY month ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)")),
        ["150", "150", "150", "50", "50", "50"]
    );
    assert_eq!(col2(&mut db, &q("NTH_VALUE(amount, 2) OVER (PARTITION BY shop ORDER BY month)")), ["NULL", "200", "200", "NULL", "300", "300"]);
    // 前月との差
    assert_eq!(col2(&mut db, &q("amount - LAG(amount) OVER (PARTITION BY shop ORDER BY month)")), ["NULL", "100", "-50", "NULL", "0", "-250"]);
}

#[test]
fn windows_with_group_by_names_and_order() {
    let (_f, mut db) = sales();
    assert_eq!(
        lines(&mut db, "SELECT shop, SUM(amount) AS total, RANK() OVER (ORDER BY SUM(amount) DESC) AS r FROM sales GROUP BY shop ORDER BY r"),
        vec!["B|650|1", "A|450|2"]
    );
    assert_eq!(
        lines(&mut db, "SELECT shop, SUM(amount), SUM(SUM(amount)) OVER () FROM sales GROUP BY shop ORDER BY shop"),
        vec!["A|450|1100", "B|650|1100"]
    );
    assert_eq!(
        lines(&mut db, "SELECT id, SUM(amount) OVER w, COUNT(*) OVER w FROM sales WHERE shop = 'A' WINDOW w AS (ORDER BY month) ORDER BY id"),
        vec!["1|100|1", "2|300|2", "3|450|3"]
    );
    assert_eq!(
        lines(&mut db, "SELECT id, ROW_NUMBER() OVER (w ORDER BY amount) FROM sales WINDOW w AS (PARTITION BY shop) ORDER BY id"),
        vec!["1|1", "2|3", "3|2", "4|2", "5|3", "6|1"]
    );
    assert_eq!(lines(&mut db, "SELECT id FROM sales ORDER BY ROW_NUMBER() OVER (ORDER BY amount DESC, id) LIMIT 2"), vec!["4", "5"]);
    // 店ごとの 1 位（よくある使い方）
    assert_eq!(
        lines(
            &mut db,
            "SELECT shop, id FROM (SELECT shop, id, ROW_NUMBER() OVER (PARTITION BY shop ORDER BY amount DESC, id) AS rn FROM sales) x
             WHERE rn = 1 ORDER BY shop"
        ),
        vec!["A|2", "B|4"]
    );
    assert!(err(&mut db, "SELECT id FROM sales WHERE ROW_NUMBER() OVER () = 1").contains("WHERE"));
    assert!(err(&mut db, "SELECT ROW_NUMBER() FROM sales").contains("OVER"));
    assert!(err(&mut db, "SELECT UPPER(shop) OVER () FROM sales").contains("窓関数"));
    assert!(err(&mut db, "SELECT SUM(amount) OVER nothing FROM sales").contains("WINDOW"));
}

#[test]
fn running_total_is_fast() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    ok(&mut db, "CREATE TABLE t (id INT PRIMARY KEY, g INT, v INT); BEGIN");
    for c in 0..20 {
        let vals: Vec<String> = (0..1000).map(|i| format!("({}, {}, {})", c * 1000 + i, i % 7, i % 13)).collect();
        ok(&mut db, &format!("INSERT INTO t VALUES {}", vals.join(",")));
    }
    ok(&mut db, "COMMIT");
    let start = std::time::Instant::now();
    let r = rows(&mut db, "SELECT MAX(c) FROM (SELECT COUNT(*) OVER (PARTITION BY g ORDER BY id) AS c, SUM(v) OVER (ORDER BY id) AS s FROM t) x");
    assert_eq!(r[0][0].to_string(), "2860");
    assert!(start.elapsed().as_secs_f64() < 5.0, "遅すぎます: {:?}", start.elapsed());
}

#[test]
fn views() {
    let (f, mut db) = sales();
    ok(&mut db, "CREATE VIEW shop_total AS SELECT shop, SUM(amount) AS total FROM sales GROUP BY shop");
    assert_eq!(lines(&mut db, "SELECT * FROM shop_total ORDER BY shop"), vec!["A|450", "B|650"]);
    ok(&mut db, "CREATE VIEW 大口 (店, 合計) AS SELECT shop, total FROM shop_total WHERE total > 500");
    assert_eq!(lines(&mut db, "SELECT 店, 合計 FROM 大口"), vec!["B|650"]);
    // ビューとテーブルの結合・データを変えると結果も変わる
    ok(&mut db, "UPDATE sales SET amount = 1000 WHERE id = 1");
    assert_eq!(
        lines(&mut db, "SELECT s.id, v.total FROM sales s JOIN shop_total v ON v.shop = s.shop WHERE s.month = 1 ORDER BY s.id"),
        vec!["1|1350", "4|650"]
    );
    assert_eq!(lines(&mut db, "SELECT 店 FROM 大口 ORDER BY 店"), vec!["A", "B"]);
    assert!(err(&mut db, "CREATE VIEW shop_total AS SELECT 1").contains("既にあります"));
    ok(&mut db, "CREATE OR REPLACE VIEW shop_total AS SELECT shop, COUNT(*) AS total FROM sales GROUP BY shop");
    assert_eq!(lines(&mut db, "SELECT * FROM shop_total ORDER BY shop"), vec!["A|3", "B|3"]);
    assert!(err(&mut db, "INSERT INTO shop_total VALUES ('C', 1)").contains("ビュー"));
    assert!(err(&mut db, "CREATE TABLE shop_total (x INT)").contains("ビュー"));
    assert!(err(&mut db, "CREATE VIEW sales AS SELECT 1").contains("テーブル"));
    assert!(err(&mut db, "CREATE VIEW bad AS SELECT nai FROM sales").contains("nai"));
    assert!(err(&mut db, "CREATE VIEW dup AS SELECT id, id FROM sales").contains("2 回"));
    let create = rows(&mut db, "SHOW CREATE VIEW 大口").remove(0).remove(1).to_string();
    assert!(create.starts_with("CREATE ALGORITHM=UNDEFINED SQL SECURITY DEFINER VIEW `大口` (`店`,`合計`) AS SELECT"), "{create}");
    assert_eq!(lines(&mut db, "SHOW FULL TABLES"), vec!["sales|BASE TABLE", "shop_total|VIEW", "大口|VIEW"]);
    assert_eq!(lines(&mut db, "SELECT table_name FROM information_schema.views ORDER BY 1"), vec!["shop_total", "大口"]);
    // 開き直しても残る
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM 大口"), vec!["0"]);
    assert_eq!(lines(&mut db, "SELECT * FROM shop_total ORDER BY shop"), vec!["A|3", "B|3"]);
    ok(&mut db, "DROP VIEW 大口");
    assert!(err(&mut db, "DROP VIEW sales").contains("テーブル"));
    ok(&mut db, "DROP VIEW IF EXISTS 大口, shop_total");
    assert_eq!(lines(&mut db, "SHOW TABLES"), vec!["sales"]);
    // 自分を参照するビューは深さの上限で止まる
    ok(&mut db, "CREATE VIEW v1 AS SELECT 1 AS a");
    ok(&mut db, "CREATE OR REPLACE VIEW v1 AS SELECT a FROM v1");
    assert!(err(&mut db, "SELECT * FROM v1").contains("深すぎ"));
}

#[test]
fn multi_table_update_delete() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    ok(
        &mut db,
        "CREATE TABLE dept (id INT PRIMARY KEY, rate DECIMAL(4,2));
         CREATE TABLE emp (id INT PRIMARY KEY, dept INT, salary INT);
         INSERT INTO dept VALUES (10, 1.10), (20, 1.00), (30, 2.00);
         INSERT INTO emp VALUES (1, 10, 100), (2, 10, 200), (3, 20, 300), (4, 99, 400), (5, 30, 500);",
    );
    // JOIN して、もう一方の表の値で書き換える
    assert_eq!(affected(&mut db, "UPDATE emp e JOIN dept d ON e.dept = d.id SET e.salary = e.salary * d.rate WHERE d.id = 10"), 2);
    assert_eq!(lines(&mut db, "SELECT id, salary FROM emp WHERE dept = 10 ORDER BY id"), vec!["1|110", "2|220"]);
    // 2 つの表を一度に
    assert_eq!(affected(&mut db, "UPDATE emp, dept SET emp.salary = 0, dept.rate = 9 WHERE emp.dept = dept.id AND dept.id = 20"), 2);
    assert_eq!(lines(&mut db, "SELECT salary FROM emp WHERE id = 3"), vec!["0"]);
    assert_eq!(lines(&mut db, "SELECT rate FROM dept WHERE id = 20"), vec!["9.00"]);
    // 結合で何度当たっても 1 回だけ（MySQL と同じ）
    ok(&mut db, "CREATE TABLE bonus (dept INT, amount INT); INSERT INTO bonus VALUES (10, 5), (10, 7)");
    assert_eq!(affected(&mut db, "UPDATE emp JOIN bonus b ON b.dept = emp.dept SET salary = salary + b.amount"), 2);
    assert_eq!(lines(&mut db, "SELECT id, salary FROM emp WHERE dept = 10 ORDER BY id"), vec!["1|115", "2|225"]);
    // 別名付きの 1 表
    ok(&mut db, "UPDATE emp AS x SET x.salary = 1 WHERE x.id = 5");
    assert_eq!(lines(&mut db, "SELECT salary FROM emp WHERE id = 5"), vec!["1"]);
    assert!(err(&mut db, "UPDATE emp, dept SET id = 1").contains("どの表"));
    // DELETE：JOIN で絞る・部署の無い社員を消す・別名付き
    assert_eq!(affected(&mut db, "DELETE e FROM emp e JOIN dept d ON e.dept = d.id WHERE d.rate > 5"), 1);
    assert_eq!(affected(&mut db, "DELETE FROM emp USING emp LEFT JOIN dept ON emp.dept = dept.id WHERE dept.id IS NULL"), 1);
    assert_eq!(lines(&mut db, "SELECT id FROM emp ORDER BY id"), vec!["1", "2", "5"]);
    assert_eq!(affected(&mut db, "DELETE FROM emp AS x WHERE x.id = 5"), 1);
    assert_eq!(affected(&mut db, "DELETE emp, bonus FROM emp JOIN bonus ON bonus.dept = emp.dept"), 4);
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM emp"), vec!["0"]);
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM bonus"), vec!["0"]);
    // 履歴にも残る
    assert_eq!(lines(&mut db, "SELECT COUNT(*) FROM emp ALL VERSIONS WHERE id = 1"), vec!["3"]);
}

#[test]
fn range_offsets() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    ok(
        &mut db,
        "CREATE TABLE s (d DATE, v INT, x INT);
         INSERT INTO s VALUES ('2026-12-01',10,1),('2026-12-02',20,2),('2026-12-04',40,4),('2026-12-08',80,8),('2026-12-08',5,8),(NULL,1,NULL);",
    );
    // MySQL 8.0 と照らし合わせた結果
    assert_eq!(
        lines(&mut db, "SELECT x, SUM(v) OVER (ORDER BY x RANGE BETWEEN 2 PRECEDING AND 1 FOLLOWING) a, MAX(v) OVER (ORDER BY d DESC RANGE BETWEEN CURRENT ROW AND INTERVAL 3 DAY FOLLOWING) b, FIRST_VALUE(v) OVER (ORDER BY x RANGE 3 PRECEDING) c FROM s ORDER BY x, v"),
        ["NULL|1|1|1", "1|30|10|10", "2|30|20|10", "4|60|40|10", "8|85|80|80", "8|85|80|80"]
    );
    assert_eq!(
        lines(&mut db, "SELECT SUM(v) OVER (ORDER BY d RANGE BETWEEN INTERVAL 2 DAY PRECEDING AND CURRENT ROW) FROM s ORDER BY d, v"),
        ["1", "10", "30", "60", "85", "85"]
    );
    assert!(err(&mut db, "SELECT SUM(v) OVER (ORDER BY d, v RANGE 1 PRECEDING) FROM s").contains("ORDER BY を 1 つ"));
    assert!(err(&mut db, "SELECT SUM(v) OVER (ORDER BY x RANGE 'a' PRECEDING) FROM s").contains("RANGE の幅"));
}
