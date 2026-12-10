//! 表の定義（DEFAULT・AUTO_INCREMENT・制約・外部キー・ALTER など）のテスト
use kurasql::{Database, Output, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("kurasql-ddl-{}-{}.hdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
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

fn open() -> (TempFile, Database) {
    let f = TempFile::new();
    let db = Database::open(&f.0).unwrap();
    (f, db)
}
fn ok(db: &mut Database, sql: &str) {
    db.execute(sql).unwrap_or_else(|e| panic!("{sql}\n→ {e}"));
}
fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql).unwrap_or_else(|e| panic!("{sql}\n→ {e}")).pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        o => panic!("表が返りませんでした: {o:?}"),
    }
}
fn s(db: &mut Database, sql: &str) -> String {
    rows(db, sql).remove(0).remove(0).to_string()
}
/// 各行を "a|b|c" にする
fn lines(db: &mut Database, sql: &str) -> Vec<String> {
    rows(db, sql).iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect()
}
fn err(db: &mut Database, sql: &str) -> String {
    match db.execute(sql) {
        Ok(_) => panic!("エラーになるはずでした: {sql}"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn defaults_and_auto_increment() {
    let (_f, mut db) = open();
    ok(
        &mut db,
        "CREATE TABLE 会員 (
           id INT AUTO_INCREMENT PRIMARY KEY,
           名前 VARCHAR(20) NOT NULL,
           ランク VARCHAR(10) NOT NULL DEFAULT '一般',
           点数 INT DEFAULT 0,
           登録 DATETIME DEFAULT CURRENT_TIMESTAMP,
           更新 DATETIME DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP,
           メモ TEXT
         ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='会員の表'",
    );
    ok(&mut db, "INSERT INTO 会員 (名前) VALUES ('山田'), ('佐藤')");
    assert_eq!(db.last_insert_id(), 1);
    assert_eq!(s(&mut db, "SELECT LAST_INSERT_ID()"), "1");
    ok(&mut db, "INSERT INTO 会員 VALUES (NULL, '鈴木', DEFAULT, 5, DEFAULT, DEFAULT, NULL)");
    assert_eq!(db.last_insert_id(), 3);
    ok(&mut db, "INSERT INTO 会員 (id, 名前) VALUES (10, '高橋')");
    ok(&mut db, "INSERT INTO 会員 (名前) VALUES ('田中')");
    assert_eq!(
        lines(&mut db, "SELECT id, 名前, ランク, 点数, メモ FROM 会員 ORDER BY id"),
        vec!["1|山田|一般|0|NULL", "2|佐藤|一般|0|NULL", "3|鈴木|一般|5|NULL", "10|高橋|一般|0|NULL", "11|田中|一般|0|NULL"]
    );
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM 会員 WHERE 登録 IS NOT NULL AND 登録 <= NOW()"), "5");
    // 値の無い NOT NULL の列
    assert!(err(&mut db, "INSERT INTO 会員 (点数) VALUES (1)").contains("名前"));
    // UPDATE で DEFAULT に戻す・ON UPDATE
    std::thread::sleep(std::time::Duration::from_millis(1100));
    ok(&mut db, "UPDATE 会員 SET 点数 = 9, ランク = 'ゴールド' WHERE id = 1");
    ok(&mut db, "UPDATE 会員 SET ランク = DEFAULT WHERE id = 1");
    assert_eq!(s(&mut db, "SELECT ランク FROM 会員 WHERE id = 1"), "一般");
    assert_eq!(s(&mut db, "SELECT 更新 > 登録 FROM 会員 WHERE id = 1"), "TRUE");
    assert_eq!(s(&mut db, "SELECT 更新 = 登録 FROM 会員 WHERE id = 2"), "TRUE");
    // 失敗した INSERT では番号を使わない（文ごと取り消すので）
    assert!(db.execute("INSERT INTO 会員 (名前, 点数) VALUES ('x', 'abc')").is_err());
    ok(&mut db, "INSERT INTO 会員 (名前) VALUES ('伊藤')");
    assert_eq!(db.last_insert_id(), 12);
    // 既定値の誤り・AUTO_INCREMENT の誤り
    assert!(err(&mut db, "CREATE TABLE x (a INT DEFAULT 'abc')").contains("既定値"));
    assert!(err(&mut db, "CREATE TABLE x (a TEXT AUTO_INCREMENT PRIMARY KEY)").contains("整数"));
    assert!(err(&mut db, "CREATE TABLE x (a INT AUTO_INCREMENT, b INT)").contains("キー"));
}

#[test]
fn checks_and_unique() {
    let (_f, mut db) = open();
    ok(
        &mut db,
        "CREATE TABLE 商品 (
           コード VARCHAR(10) UNIQUE,
           価格 INT CHECK (価格 >= 0),
           割引 INT,
           CONSTRAINT 割引の範囲 CHECK (割引 BETWEEN 0 AND 価格)
         )",
    );
    ok(&mut db, "INSERT INTO 商品 VALUES ('A1', 100, 10), ('B2', 0, NULL)");
    assert!(err(&mut db, "INSERT INTO 商品 VALUES ('C3', -1, 0)").contains("CHECK"));
    assert!(err(&mut db, "INSERT INTO 商品 VALUES ('C3', 50, 60)").contains("割引の範囲"));
    assert!(err(&mut db, "UPDATE 商品 SET 価格 = 5 WHERE コード = 'A1'").contains("割引の範囲"));
    // 大文字・小文字を区別しないので 'a1' は 'A1' と重なる
    assert!(err(&mut db, "INSERT INTO 商品 VALUES ('a1', 1, 0)").contains("既に"));
    assert_eq!(s(&mut db, "SELECT 価格 FROM 商品 WHERE コード = 'a1'"), "100");
    ok(&mut db, "ALTER TABLE 商品 DROP CHECK 割引の範囲");
    ok(&mut db, "INSERT INTO 商品 VALUES ('C3', 50, 60)");
}

#[test]
fn composite_keys() {
    let (_f, mut db) = open();
    ok(
        &mut db,
        "CREATE TABLE 在庫 (倉庫 INT, 品番 VARCHAR(10), 数 INT, 更新日 DATE, PRIMARY KEY (倉庫, 品番), KEY ix_日 (倉庫, 更新日))",
    );
    ok(&mut db, "BEGIN");
    for w in 1..=5 {
        for p in 0..80 {
            ok(&mut db, &format!("INSERT INTO 在庫 VALUES ({w}, 'P{p:03}', {}, DATE '2026-12-01' + INTERVAL {} DAY)", w * p, p % 30));
        }
    }
    ok(&mut db, "COMMIT");
    assert!(err(&mut db, "INSERT INTO 在庫 VALUES (3, 'p010', 0, NULL)").contains("主キー"));
    let plan = |db: &mut Database, w: &str| s(db, &format!("EXPLAIN SELECT * FROM 在庫 WHERE {w}"));
    assert!(plan(&mut db, "倉庫 = 3 AND 品番 = 'P010'").contains("PRIMARY で 倉庫 = 3 AND 品番 = 'P010'"));
    assert!(plan(&mut db, "倉庫 = 2").contains("倉庫 = 2"));
    assert!(plan(&mut db, "倉庫 = 2 AND 更新日 >= '2026-12-20'").contains("ix_日"));
    assert!(plan(&mut db, "品番 = 'P010'").contains("全件"));
    assert_eq!(s(&mut db, "SELECT 数 FROM 在庫 WHERE 倉庫 = 3 AND 品番 = 'P010'"), "30");
    assert_eq!(
        rows(&mut db, "SELECT COUNT(*) FROM 在庫 WHERE 倉庫 = 2 AND 更新日 >= '2026-12-20'"),
        rows(&mut db, "SELECT COUNT(*) FROM 在庫 WHERE 倉庫 + 0 = 2 AND DATE(更新日) >= '2026-12-20'")
    );
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM 在庫 WHERE 倉庫 = 2 AND 品番 > 'P070'"), "9");
}

#[test]
fn foreign_keys() {
    let (_f, mut db) = open();
    ok(
        &mut db,
        "CREATE TABLE 部署 (id INT PRIMARY KEY, 名前 TEXT);
         CREATE TABLE 社員 (
           id INT PRIMARY KEY,
           部署 INT,
           上司 INT,
           FOREIGN KEY (部署) REFERENCES 部署 (id) ON DELETE SET NULL ON UPDATE CASCADE,
           CONSTRAINT fk_上司 FOREIGN KEY (上司) REFERENCES 社員 (id) ON DELETE CASCADE
         );
         CREATE TABLE 勤怠 (社員 INT NOT NULL REFERENCES 社員 (id), 日 DATE);
         INSERT INTO 部署 VALUES (10, '営業'), (20, '開発');
         INSERT INTO 社員 VALUES (1, 10, NULL), (2, 10, 1), (3, 20, 2), (4, 20, NULL);
         INSERT INTO 勤怠 VALUES (4, '2026-12-07');",
    );
    // 親に無い値
    assert!(err(&mut db, "INSERT INTO 社員 VALUES (5, 99, NULL)").contains("部署"));
    assert!(err(&mut db, "UPDATE 社員 SET 上司 = 42 WHERE id = 4").contains("fk_上司"));
    // ON UPDATE CASCADE
    ok(&mut db, "UPDATE 部署 SET id = 11 WHERE id = 10");
    assert_eq!(lines(&mut db, "SELECT id, 部署 FROM 社員 WHERE 部署 IS NOT NULL ORDER BY id"), vec!["1|11", "2|11", "3|20", "4|20"]);
    // ON DELETE SET NULL
    ok(&mut db, "DELETE FROM 部署 WHERE id = 20");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM 社員 WHERE 部署 IS NULL"), "2");
    // 勤怠（既定は NO ACTION）が参照している社員は消せない
    assert!(err(&mut db, "DELETE FROM 社員 WHERE id = 4").contains("勤怠"));
    // 自分の表への ON DELETE CASCADE（1 を消すと 2、2 の部下 3 も消える）
    ok(&mut db, "DELETE FROM 社員 WHERE id = 1");
    assert_eq!(lines(&mut db, "SELECT id FROM 社員 ORDER BY id"), vec!["4"]);
    // 参照されている表は消せない・空にできない
    assert!(err(&mut db, "DROP TABLE 社員").contains("参照"));
    assert!(err(&mut db, "TRUNCATE 社員").contains("参照"));
    ok(&mut db, "DROP TABLE 勤怠, 社員");
    // 参照先にインデックスが無い・型が違う
    ok(&mut db, "CREATE TABLE p (a INT, b TEXT)");
    assert!(err(&mut db, "CREATE TABLE c (x INT REFERENCES p (a))").contains("インデックス"));
    assert!(err(&mut db, "CREATE TABLE c (x TEXT REFERENCES 部署 (id))").contains("型"));
    // ALTER で後から足すと今ある行も確かめる
    ok(&mut db, "CREATE TABLE c (x INT); INSERT INTO c VALUES (11), (12)");
    assert!(err(&mut db, "ALTER TABLE c ADD FOREIGN KEY (x) REFERENCES 部署 (id)").contains("12"));
    ok(&mut db, "DELETE FROM c WHERE x = 12; ALTER TABLE c ADD CONSTRAINT fk_c FOREIGN KEY (x) REFERENCES 部署 (id)");
    ok(&mut db, "ALTER TABLE c DROP FOREIGN KEY fk_c");
    ok(&mut db, "INSERT INTO c VALUES (999)");
}

#[test]
fn alter_table_keeps_history() {
    let (_f, mut db) = open();
    ok(&mut db, "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, price INT); INSERT INTO t VALUES (1, 'a', 100), (2, 'b', 200)");
    std::thread::sleep(std::time::Duration::from_millis(3));
    let t0 = s(&mut db, "SELECT NOW(6)");
    std::thread::sleep(std::time::Duration::from_millis(3));
    ok(&mut db, "UPDATE t SET price = 150 WHERE id = 1");
    ok(&mut db, "ALTER TABLE t ADD COLUMN stock INT NOT NULL DEFAULT 5 AFTER name, ADD COLUMN memo VARCHAR(10)");
    assert_eq!(lines(&mut db, "SELECT * FROM t ORDER BY id"), vec!["1|a|5|150|NULL", "2|b|5|200|NULL"]);
    // 列を足す前の時点も、新しい形で見える
    assert_eq!(lines(&mut db, &format!("SELECT id, price, stock FROM t AS OF '{t0}' ORDER BY id")), vec!["1|100|5", "2|200|5"]);
    ok(&mut db, "ALTER TABLE t MODIFY price DECIMAL(8,2)");
    assert_eq!(s(&mut db, "SELECT price FROM t WHERE id = 1"), "150.00");
    ok(&mut db, "ALTER TABLE t CHANGE name 名前 VARCHAR(5) NOT NULL FIRST");
    assert_eq!(lines(&mut db, "SELECT * FROM t WHERE id = 2"), vec!["b|2|5|200.00|NULL"]);
    ok(&mut db, "ALTER TABLE t RENAME COLUMN memo TO 備考, DROP COLUMN stock");
    assert_eq!(lines(&mut db, "SHOW COLUMNS FROM t").iter().map(|l| l.split('|').next().unwrap().to_string()).collect::<Vec<_>>(), vec!["名前", "id", "price", "備考"]);
    // 入らない変更は全体を取り消す
    ok(&mut db, "INSERT INTO t VALUES ('long', 3, 1, NULL)");
    assert!(err(&mut db, "ALTER TABLE t MODIFY 名前 VARCHAR(2)").contains("2 文字"));
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM t"), "3");
    // 主キーはそのまま使える
    assert!(err(&mut db, "INSERT INTO t VALUES ('x', 3, 1, NULL)").contains("主キー"));
    ok(&mut db, "ALTER TABLE t RENAME TO 品物");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM 品物 ALL VERSIONS"), "4");
    ok(&mut db, "ALTER TABLE 品物 ADD UNIQUE KEY ux_名前 (名前)");
    assert!(err(&mut db, "INSERT INTO 品物 VALUES ('A', 9, 1, NULL)").contains("ux_名前"));
    ok(&mut db, "ALTER TABLE 品物 DROP INDEX ux_名前");
    ok(&mut db, "INSERT INTO 品物 VALUES ('A', 9, 1, NULL)");
    // AUTO_INCREMENT の列を後から足すと、今の行に番号が入る
    ok(&mut db, "CREATE TABLE n (v TEXT); INSERT INTO n VALUES ('x'), ('y'); ALTER TABLE n ADD COLUMN id INT AUTO_INCREMENT PRIMARY KEY FIRST");
    assert_eq!(lines(&mut db, "SELECT * FROM n ORDER BY id"), vec!["1|x", "2|y"]);
    ok(&mut db, "INSERT INTO n (v) VALUES ('z')");
    assert_eq!(db.last_insert_id(), 3);
}

#[test]
fn other_ddl() {
    let (_f, mut db) = open();
    ok(&mut db, "CREATE TABLE a (id INT AUTO_INCREMENT PRIMARY KEY, v TEXT, KEY ix_v (v)); INSERT INTO a (v) VALUES ('x'), ('y')");
    ok(&mut db, "CREATE TABLE b LIKE a");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM b"), "0");
    ok(&mut db, "INSERT INTO b (v) VALUES ('z')");
    assert_eq!(s(&mut db, "SELECT id FROM b"), "1");
    ok(&mut db, "CREATE TABLE c AS SELECT id, UPPER(v) AS 大文字, id * 1.5 AS 小数, NOW() AS 日時 FROM a");
    assert_eq!(lines(&mut db, "SELECT id, 大文字, 小数 FROM c ORDER BY id"), vec!["1|X|1.5", "2|Y|3.0"]);
    ok(&mut db, "TRUNCATE TABLE a");
    ok(&mut db, "INSERT INTO a (v) VALUES ('again')");
    assert_eq!(s(&mut db, "SELECT id FROM a"), "1");
    ok(&mut db, "RENAME TABLE a TO a2, b TO b2");
    assert_eq!(lines(&mut db, "SHOW TABLES"), vec!["a2", "b2", "c"]);
    ok(&mut db, "CREATE INDEX ix_two ON c (大文字, 小数)");
    assert_eq!(
        lines(&mut db, "SHOW INDEX FROM c").iter().map(|l| l.split('|').take(5).collect::<Vec<_>>().join("|")).collect::<Vec<_>>(),
        vec!["c|1|ix_two|1|大文字", "c|1|ix_two|2|小数"]
    );
    let create = rows(&mut db, "SHOW CREATE TABLE a2").remove(0).remove(1).to_string();
    assert!(create.contains("`id` int NOT NULL AUTO_INCREMENT"), "{create}");
    assert!(create.contains("PRIMARY KEY (`id`)"), "{create}");
    assert!(create.contains("KEY `ix_v` (`v`)"), "{create}");
    assert!(create.contains("AUTO_INCREMENT=2"), "{create}");
    // SHOW CREATE TABLE の結果でそのまま作り直せる
    ok(&mut db, "DROP TABLE a2");
    ok(&mut db, &create);
    assert_eq!(lines(&mut db, "SHOW COLUMNS FROM a2"), vec!["id|int|NO|PRI|NULL|auto_increment", "v|text|YES|MUL|NULL|"]);
    ok(&mut db, "DROP TABLE IF EXISTS nothing, b2");
    assert!(err(&mut db, "DROP TABLE nothing").contains("ありません"));
}

#[test]
fn generated_columns() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE item (id INT PRIMARY KEY AUTO_INCREMENT, price INT NOT NULL, qty INT NOT NULL,
           total INT AS (price * qty) STORED,
           label VARCHAR(50) GENERATED ALWAYS AS (CONCAT('#', price, ':', total)) VIRTUAL,
           INDEX (total));
         INSERT INTO item (price, qty) VALUES (100, 2), ('250', 3);
         INSERT INTO item (price, qty, total) VALUES (1, 1, DEFAULT);",
    )
    .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT total, label FROM item ORDER BY id"),
        vec![
            vec![Value::Int(200), Value::Text("#100:200".into())],
            vec![Value::Int(750), Value::Text("#250:750".into())],
            vec![Value::Int(1), Value::Text("#1:1".into())],
        ]
    );
    // 値は指定できない（DEFAULT はよい）
    assert!(err(&mut db, "INSERT INTO item (price, qty, total) VALUES (1, 1, 5)").contains("値を指定できません"));
    assert!(err(&mut db, "UPDATE item SET total = 3").contains("値を指定できません"));
    db.execute("UPDATE item SET total = DEFAULT, qty = 10 WHERE id = 1").unwrap();
    // 更新で計算し直し、インデックスでも引ける
    assert_eq!(rows(&mut db, "SELECT id FROM item WHERE total = 1000"), vec![vec![Value::Int(1)]]);
    assert!(rows(&mut db, "SELECT id FROM item WHERE total = 200").is_empty());
    // 列を足すと、今ある行も計算する
    db.execute("ALTER TABLE item ADD COLUMN tax INT AS (total DIV 10)").unwrap();
    assert_eq!(rows(&mut db, "SELECT tax FROM item WHERE id = 2"), vec![vec![Value::Int(75)]]);
    let ddl = rows(&mut db, "SHOW CREATE TABLE item")[0][1].to_string();
    assert!(ddl.contains("GENERATED ALWAYS AS (price * qty) STORED"), "{ddl}");
    // 作り直しても残る
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    db.execute("UPDATE item SET price = 2 WHERE id = 3").unwrap();
    assert_eq!(rows(&mut db, "SELECT total, tax FROM item WHERE id = 3"), vec![vec![Value::Int(2), Value::Int(0)]]);
    // 使えない式
    assert!(err(&mut db, "CREATE TABLE b1 (a INT, b INT AS (NOW()))").contains("NOW"));
    assert!(err(&mut db, "CREATE TABLE b2 (a INT, b INT AS (c + 1))").contains("列 c"));
    assert!(err(&mut db, "CREATE TABLE b3 (a INT AS (b), b INT AS (1))").contains("後ろ"));
    assert!(err(&mut db, "CREATE TABLE b4 (a INT, b INT AS (a) DEFAULT 1)").contains("DEFAULT"));
}

#[test]
fn rename_index_and_add_many_columns() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, INDEX ia (a)); INSERT INTO t VALUES (1, 5)").unwrap();
    db.execute("ALTER TABLE t RENAME INDEX ia TO idx_a, ADD (b INT DEFAULT 7, c VARCHAR(10) DEFAULT 'x')").unwrap();
    assert_eq!(rows(&mut db, "SELECT a, b, c FROM t"), vec![vec![Value::Int(5), Value::Int(7), Value::Text("x".into())]]);
    let names: Vec<String> = rows(&mut db, "SHOW INDEX FROM t").into_iter().map(|r| r[2].to_string()).collect();
    assert!(names.contains(&"idx_a".to_string()) && !names.contains(&"ia".to_string()), "{names:?}");
    assert!(err(&mut db, "ALTER TABLE t RENAME KEY nai TO x").contains("ありません"));
    assert!(err(&mut db, "ALTER TABLE t RENAME INDEX idx_a TO PRIMARY").contains("PRIMARY"));
    db.execute("DROP INDEX idx_a ON t").unwrap();
}

#[test]
fn updatable_views() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE emp (id INT PRIMARY KEY AUTO_INCREMENT, name VARCHAR(20), dept VARCHAR(10), salary INT);
         INSERT INTO emp (name, dept, salary) VALUES ('a','dev',300),('b','dev',400),('c','ops',200);
         CREATE VIEW dev AS SELECT id, name AS 氏名, salary, salary * 12 AS 年収 FROM emp e WHERE e.dept = 'dev';
         CREATE VIEW dev_chk AS SELECT * FROM emp WHERE dept = 'dev' WITH CHECK OPTION;
         CREATE VIEW rich AS SELECT id, 氏名, salary FROM dev WHERE salary > 350 WITH CHECK OPTION;
         CREATE VIEW agg AS SELECT dept, COUNT(*) AS n FROM emp GROUP BY dept;",
    )
    .unwrap();
    // ビューの条件の外の行は変わらない
    db.execute("UPDATE dev SET salary = salary + 1 WHERE 氏名 = 'a'").unwrap();
    db.execute("UPDATE dev SET salary = 999 WHERE 氏名 = 'c'").unwrap();
    assert_eq!(rows(&mut db, "SELECT salary FROM emp ORDER BY id"), vec![vec![Value::Int(301)], vec![Value::Int(400)], vec![Value::Int(200)]]);
    // 式の列には入れられない
    assert!(err(&mut db, "UPDATE dev SET 年収 = 1").contains("式"));
    // 列名はビューの名前で
    db.execute("INSERT INTO dev (氏名, salary) VALUES ('d', 500)").unwrap();
    assert_eq!(rows(&mut db, "SELECT dept FROM emp WHERE name = 'd'"), vec![vec![Value::Null]]);
    // WITH CHECK OPTION
    assert!(err(&mut db, "INSERT INTO dev_chk (name, dept, salary) VALUES ('x', 'ops', 1)").contains("CHECK OPTION"));
    db.execute("INSERT INTO dev_chk (name, dept, salary) VALUES ('y', 'dev', 1)").unwrap();
    assert!(err(&mut db, "UPDATE dev_chk SET dept = 'ops' WHERE name = 'y'").contains("CHECK OPTION"));
    // 入れ子のビュー（CASCADED は内側の条件も）
    assert!(err(&mut db, "UPDATE rich SET salary = 100").contains("CHECK OPTION"));
    db.execute("UPDATE rich SET salary = 401 WHERE 氏名 = 'b'").unwrap();
    assert_eq!(rows(&mut db, "SELECT 氏名, salary FROM rich"), vec![vec![Value::Text("b".into()), Value::Int(401)]]);
    db.execute("DELETE FROM rich").unwrap();
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM emp"), vec![vec![Value::Int(4)]]);
    // 書き換えられないビュー
    assert!(err(&mut db, "DELETE FROM agg").contains("集計"));
    assert!(rows(&mut db, "SHOW CREATE VIEW rich")[0][1].to_string().contains("CHECK OPTION"));
}

#[test]
fn fulltext_index() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE a (id INT PRIMARY KEY AUTO_INCREMENT, title VARCHAR(100), body TEXT, FULLTEXT KEY ft (title, body) WITH PARSER ngram);
         INSERT INTO a (title, body) VALUES ('東京都の天気', '明日の東京は晴れ'), ('京都の観光', '清水寺と金閣寺'),
           ('MySQL Tutorial', 'DBMS stands for DataBase management system'), ('Rust 入門', 'Rust で データベース を作る'),
           ('Optimizing MySQL','In this tutorial we show how to optimize mysql');",
    )
    .unwrap();
    let ids = |db: &mut Database, sql: &str| -> Vec<i64> {
        rows(db, sql).into_iter().map(|r| match r[0] { Value::Int(i) => i, _ => panic!() }).collect()
    };
    // かな・漢字は 2 文字ずつ（「京都」は「東京都」にも当たる。MySQL の ngram と同じ）
    assert_eq!(ids(&mut db, "SELECT id FROM a WHERE MATCH(title, body) AGAINST ('東京')"), [1]);
    assert_eq!(ids(&mut db, "SELECT id FROM a WHERE MATCH(title, body) AGAINST ('京都') ORDER BY id"), [1, 2]);
    // ブールモード：+ - "語句" 語*
    assert_eq!(ids(&mut db, "SELECT id FROM a WHERE MATCH(title, body) AGAINST ('+mysql -optimizing' IN BOOLEAN MODE)"), [3]);
    assert_eq!(ids(&mut db, "SELECT id FROM a WHERE MATCH(title, body) AGAINST ('\"management system\"' IN BOOLEAN MODE)"), [3]);
    assert_eq!(ids(&mut db, "SELECT id FROM a WHERE MATCH(title, body) AGAINST ('tutor*' IN BOOLEAN MODE) ORDER BY id"), [3, 5]);
    // 関連度の順
    assert_eq!(ids(&mut db, "SELECT id FROM a WHERE MATCH(title, body) AGAINST ('mysql tutorial') ORDER BY MATCH(title, body) AGAINST ('mysql tutorial') DESC, id"), [5, 3]);
    // 索引で候補を絞る
    let plan = rows(&mut db, "EXPLAIN SELECT id FROM a WHERE MATCH(title, body) AGAINST ('東京')")[0][0].to_string();
    assert!(plan.contains("FULLTEXT"), "{plan}");
    assert!(err(&mut db, "SELECT id FROM a WHERE MATCH(title) AGAINST ('東京')").contains("FULLTEXT"));
    // 更新・削除・ALTER の後もそろっている
    db.execute("UPDATE a SET body = '大阪は雨' WHERE id = 1").unwrap();
    assert!(ids(&mut db, "SELECT id FROM a WHERE MATCH(title, body) AGAINST ('晴れ')").is_empty());
    db.execute("DELETE FROM a WHERE MATCH(title, body) AGAINST ('金閣寺')").unwrap();
    db.execute("ALTER TABLE a ADD COLUMN x INT").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM a WHERE MATCH(title, body) AGAINST ('rust')"), [4]);
    db.execute("CREATE FULLTEXT INDEX ft2 ON a (body)").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM a WHERE MATCH(body) AGAINST ('大阪')"), [1]);
    assert!(rows(&mut db, "SHOW CREATE TABLE a")[0][1].to_string().contains("FULLTEXT KEY `ft2`"));
    db.execute("DROP INDEX ft2 ON a").unwrap();
    db.execute("TRUNCATE a").unwrap();
    db.execute("INSERT INTO a (title, body) VALUES ('全文検索', 'テスト')").unwrap();
    // 開き直しても使える
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM a WHERE MATCH(title, body) AGAINST ('検索')"), vec![vec![Value::Int(1)]]);
    assert!(err(&mut db, "CREATE FULLTEXT INDEX bad ON a (id)").contains("文字の列"));
}

#[test]
fn rename_fulltext_index_and_sum_type_hint() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE logs (id INT PRIMARY KEY, msg TEXT, n INT, FULLTEXT KEY logs_msg_fulltext (msg))").unwrap();
    db.execute("INSERT INTO logs VALUES (1, 'rust database', 3), (2, 'php', 5)").unwrap();
    // FULLTEXT のインデックスも名前を変えられる（Laravel の renameIndex）
    db.execute("ALTER TABLE logs RENAME INDEX logs_msg_fulltext TO logs_msg_ft").unwrap();
    let create = rows(&mut db, "SHOW CREATE TABLE logs").remove(0).remove(1).to_string();
    assert!(create.contains("FULLTEXT KEY `logs_msg_ft` (`msg`)"), "{create}");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM logs WHERE MATCH(msg) AGAINST('rust')"), "1");
    // SUM の結果は、通信では DECIMAL として返す印が付く（副問い合わせ・IFNULL で包んでも）
    db.execute("SELECT SUM(n), (SELECT SUM(n) FROM logs), IFNULL(SUM(n), 0), COUNT(*) FROM logs").unwrap();
    let o = kurasql::resultmeta::take_result_origins();
    assert_eq!(o.iter().map(|x| x.as_ref().is_some_and(|c| c.sum)).collect::<Vec<_>>(), vec![true, true, true, false]);
}

/// CREATE TABLE ... LIKE の表は元の表とページを共有しない（片方を消しても、もう片方は壊れない）
#[test]
fn create_like_does_not_share_pages() {
    let (_f, mut db) = open();
    ok(&mut db, "CREATE TABLE src (id INT PRIMARY KEY, name VARCHAR(30), body TEXT, KEY (name), FULLTEXT (body))");
    ok(&mut db, "INSERT INTO src VALUES (1, 'a', 'hello world'), (2, 'b', 'good morning')");
    ok(&mut db, "UPDATE src SET name = 'c' WHERE id = 2");
    ok(&mut db, "CREATE TABLE cp LIKE src");
    ok(&mut db, "INSERT INTO cp VALUES (9, 'z', 'other words')");
    ok(&mut db, "UPDATE cp SET name = 'y'");
    ok(&mut db, "RENAME TABLE cp TO cp2");
    ok(&mut db, "DROP TABLE cp2");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM src WHERE MATCH(body) AGAINST ('hello')"), "1");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM src ALL VERSIONS"), "3");
    ok(&mut db, "DROP TABLE src");
    ok(&mut db, "CREATE TABLE again (x INT)");
}

#[test]
fn index_prefix_desc_and_ctas_types_are_kept() {
    let (_f, mut db) = open();
    db.execute("CREATE TABLE p (id INT PRIMARY KEY, code CHAR(3) NOT NULL, body TEXT, n INT DEFAULT 0, KEY ix_b (body(20)), KEY ix_n (n DESC, code))").unwrap();
    let sct = |db: &mut Database, t: &str| match db.execute(&format!("SHOW CREATE TABLE {t}")).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows[0][1].to_string(),
        _ => panic!(),
    };
    let s = sct(&mut db, "p");
    assert!(s.contains("KEY `ix_b` (`body`(20))"), "{s}");
    assert!(s.contains("KEY `ix_n` (`n` DESC,`code`)"), "{s}");
    assert!(s.contains("`n` int DEFAULT '0'"), "{s}");
    // 列を消しても印は残りの列に合う
    db.execute("ALTER TABLE p DROP COLUMN code").unwrap();
    let s = sct(&mut db, "p");
    assert!(s.contains("KEY `ix_n` (`n` DESC)"), "{s}");
    // CREATE TABLE ... AS SELECT は元の列の型と NOT NULL を引き継ぐ
    db.execute("CREATE TABLE q (code CHAR(3) NOT NULL, v INT)").unwrap();
    db.execute("CREATE TABLE r AS SELECT code, v FROM q").unwrap();
    let s = sct(&mut db, "r");
    assert!(s.contains("`code` char(3) NOT NULL") && s.contains("`v` int DEFAULT NULL"), "{s}");
}
