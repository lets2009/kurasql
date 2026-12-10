//! UPSERT・SET と変数・SAVEPOINT・USE・information_schema のテスト
use kurasql::{Database, Output, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("kurasql-sess-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let _ = std::fs::create_dir_all(&p);
        TempFile(p)
    }
    fn file(&self) -> PathBuf {
        self.0.join("shop.hdb")
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open() -> (TempFile, Database) {
    let f = TempFile::new();
    let db = Database::open(f.file()).unwrap();
    (f, db)
}
fn ok(db: &mut Database, sql: &str) -> Vec<Output> {
    db.execute(sql).unwrap_or_else(|e| panic!("{sql}\n→ {e}"))
}
fn affected(db: &mut Database, sql: &str) -> usize {
    match ok(db, sql).pop().unwrap() {
        Output::Affected(n) => n,
        o => panic!("{o:?}"),
    }
}
fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match ok(db, sql).pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        o => panic!("表が返りませんでした: {o:?}"),
    }
}
fn s(db: &mut Database, sql: &str) -> String {
    rows(db, sql).remove(0).remove(0).to_string()
}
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
fn upserts() {
    let (_f, mut db) = open();
    ok(&mut db, "CREATE TABLE 在庫 (品番 VARCHAR(10) PRIMARY KEY, 数 INT NOT NULL, 更新回数 INT DEFAULT 0)");
    assert_eq!(affected(&mut db, "INSERT INTO 在庫 (品番, 数) VALUES ('A', 5), ('B', 3)"), 2);
    // ON DUPLICATE KEY UPDATE（MySQL と同じく：新しく入れたら 1、書き換えたら 2、変わらなければ 0）
    assert_eq!(
        affected(&mut db, "INSERT INTO 在庫 (品番, 数) VALUES ('A', 2), ('C', 1) ON DUPLICATE KEY UPDATE 数 = 数 + VALUES(数), 更新回数 = 更新回数 + 1"),
        3
    );
    assert_eq!(affected(&mut db, "INSERT INTO 在庫 (品番, 数) VALUES ('B', 3) ON DUPLICATE KEY UPDATE 数 = VALUES(数)"), 0);
    assert_eq!(affected(&mut db, "INSERT INTO 在庫 (品番, 数) VALUES ('b', 10) AS new ON DUPLICATE KEY UPDATE 数 = new.数 * 2"), 2);
    assert_eq!(lines(&mut db, "SELECT * FROM 在庫 ORDER BY 品番"), vec!["A|7|1", "B|20|0", "C|1|0"]);
    // INSERT IGNORE：ぶつかる行だけ飛ばす
    assert_eq!(affected(&mut db, "INSERT IGNORE INTO 在庫 (品番, 数) VALUES ('A', 0), ('D', 4)"), 1);
    // REPLACE：消してから入れる（消した数 + 入れた数）
    assert_eq!(affected(&mut db, "REPLACE INTO 在庫 VALUES ('A', 100, 9), ('E', 1, 0)"), 3);
    assert_eq!(lines(&mut db, "SELECT * FROM 在庫 WHERE 品番 IN ('A', 'D', 'E') ORDER BY 品番"), vec!["A|100|9", "D|4|0", "E|1|0"]);
    // INSERT ... SET
    ok(&mut db, "INSERT INTO 在庫 SET 品番 = 'F', 数 = 6");
    assert_eq!(s(&mut db, "SELECT 数 FROM 在庫 WHERE 品番 = 'F'"), "6");
    // AUTO_INCREMENT と ON DUPLICATE KEY UPDATE
    ok(&mut db, "CREATE TABLE u (id INT AUTO_INCREMENT PRIMARY KEY, mail VARCHAR(50) UNIQUE, n INT DEFAULT 1)");
    ok(&mut db, "INSERT INTO u (mail) VALUES ('a@x') ON DUPLICATE KEY UPDATE n = n + 1");
    ok(&mut db, "INSERT INTO u (mail) VALUES ('A@X') ON DUPLICATE KEY UPDATE n = n + 1");
    assert_eq!(lines(&mut db, "SELECT id, mail, n FROM u"), vec!["1|a@x|2"]);
    ok(&mut db, "INSERT INTO u () VALUES ()");
    ok(&mut db, "INSERT INTO u DEFAULT VALUES");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM u WHERE mail IS NULL"), "2");
}

#[test]
fn replace_with_foreign_keys() {
    let (_f, mut db) = open();
    ok(
        &mut db,
        "CREATE TABLE p (id INT PRIMARY KEY, v TEXT);
         CREATE TABLE c (pid INT, FOREIGN KEY (pid) REFERENCES p (id) ON DELETE CASCADE);
         INSERT INTO p VALUES (1, 'a'); INSERT INTO c VALUES (1), (1);",
    );
    // REPLACE は削除を伴うので、子の行も CASCADE で消える（MySQL と同じ）
    ok(&mut db, "REPLACE INTO p VALUES (1, 'b')");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM c"), "0");
    // INSERT IGNORE は外部キーに合わない行も飛ばす
    assert_eq!(affected(&mut db, "INSERT IGNORE INTO c VALUES (1), (2)"), 1);
}

#[test]
fn update_delete_with_order_limit() {
    let (_f, mut db) = open();
    ok(&mut db, "CREATE TABLE q (id INT PRIMARY KEY, done BOOL DEFAULT FALSE, pri INT)");
    ok(&mut db, "INSERT INTO q (id, pri) VALUES (1, 3), (2, 1), (3, 2), (4, 5)");
    assert_eq!(affected(&mut db, "UPDATE q SET done = TRUE WHERE done = FALSE ORDER BY pri DESC LIMIT 2"), 2);
    assert_eq!(lines(&mut db, "SELECT id FROM q WHERE done ORDER BY id"), vec!["1", "4"]);
    assert_eq!(affected(&mut db, "DELETE FROM q ORDER BY pri LIMIT 1"), 1);
    assert_eq!(s(&mut db, "SELECT ROW_COUNT()"), "1");
    assert_eq!(lines(&mut db, "SELECT id FROM q ORDER BY id"), vec!["1", "3", "4"]);
    assert_eq!(s(&mut db, "SELECT ROW_COUNT()"), "-1");
}

#[test]
fn variables() {
    let (_f, mut db) = open();
    ok(&mut db, "SET @a = 10, @名前 := 'ハコ'");
    assert_eq!(lines(&mut db, "SELECT @a * 2, @名前, @未設定"), vec!["20|ハコ|NULL"]);
    ok(&mut db, "CREATE TABLE t (x INT); INSERT INTO t VALUES (3), (4), (5)");
    // := で行ごとに足していく
    ok(&mut db, "SET @sum = 0");
    assert_eq!(lines(&mut db, "SELECT x, @sum := @sum + x AS 累計 FROM t"), vec!["3|3", "4|7", "5|12"]);
    assert_eq!(s(&mut db, "SELECT @sum"), "12");
    ok(&mut db, "SET @m = (SELECT MAX(x) FROM t)");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM t WHERE x < @m"), "2");
    // システム変数
    assert!(s(&mut db, "SELECT @@version").contains("kurasql"));
    assert_eq!(s(&mut db, "SELECT @@session.autocommit"), "1");
    assert_eq!(s(&mut db, "SELECT @@max_allowed_packet"), "67108864");
    ok(&mut db, "SET NAMES utf8mb4 COLLATE utf8mb4_unicode_ci");
    ok(&mut db, "SET SESSION sql_mode = 'STRICT_ALL_TABLES', time_zone = '+09:00'");
    assert_eq!(s(&mut db, "SELECT @@sql_mode"), "STRICT_ALL_TABLES");
    ok(&mut db, "SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED");
    assert!(err(&mut db, "SELECT @@nothing_like_this").contains("システム変数"));
    assert!(err(&mut db, "SET NAMES latin1").contains("utf8mb4"));
    assert_eq!(
        lines(&mut db, "SHOW VARIABLES LIKE 'character_set_c%'"),
        vec!["character_set_client|utf8mb4", "character_set_connection|utf8mb4"]
    );
    assert_eq!(s(&mut db, "SELECT DATABASE()"), "shop");
}

#[test]
fn autocommit_and_savepoints() {
    let (f, mut db) = open();
    ok(&mut db, "CREATE TABLE t (x INT)");
    ok(&mut db, "SET autocommit = 0");
    ok(&mut db, "INSERT INTO t VALUES (1)");
    assert!(db.in_transaction());
    ok(&mut db, "ROLLBACK");
    ok(&mut db, "INSERT INTO t VALUES (2); COMMIT");
    ok(&mut db, "INSERT INTO t VALUES (3)");
    // autocommit = 1 に戻すと確定する
    ok(&mut db, "SET autocommit = 1");
    assert!(!db.in_transaction());
    ok(&mut db, "BEGIN; INSERT INTO t VALUES (4); SAVEPOINT a; INSERT INTO t VALUES (5); SAVEPOINT b; INSERT INTO t VALUES (6)");
    ok(&mut db, "ROLLBACK TO SAVEPOINT b");
    assert_eq!(lines(&mut db, "SELECT x FROM t ORDER BY x"), vec!["2", "3", "4", "5"]);
    ok(&mut db, "ROLLBACK TO a; INSERT INTO t VALUES (7); RELEASE SAVEPOINT a");
    assert!(err(&mut db, "ROLLBACK TO a").contains("SAVEPOINT"));
    ok(&mut db, "COMMIT");
    drop(db);
    let mut db = Database::open(f.file()).unwrap();
    assert_eq!(lines(&mut db, "SELECT x FROM t ORDER BY x"), vec!["2", "3", "4", "7"]);
}

#[test]
fn foreign_key_checks_off() {
    let (_f, mut db) = open();
    ok(&mut db, "CREATE TABLE p (id INT PRIMARY KEY); CREATE TABLE c (pid INT REFERENCES p (id))");
    assert!(db.execute("INSERT INTO c VALUES (9)").is_err());
    ok(&mut db, "SET FOREIGN_KEY_CHECKS = 0; INSERT INTO c VALUES (9); DROP TABLE p; SET FOREIGN_KEY_CHECKS = 1");
    assert_eq!(s(&mut db, "SELECT @@foreign_key_checks"), "1");
}

/// mysqldump の写しは表を名前順に作るので、参照先が後から来る（FOREIGN_KEY_CHECKS=0 なら作れる）
#[test]
fn foreign_key_to_later_table_when_checks_off() {
    let (_f, mut db) = open();
    assert!(db.execute("CREATE TABLE a (id INT PRIMARY KEY, uid INT, CONSTRAINT a_u FOREIGN KEY (uid) REFERENCES users (id) ON DELETE CASCADE)").is_err());
    ok(
        &mut db,
        "SET FOREIGN_KEY_CHECKS = 0;
         CREATE TABLE a (id INT PRIMARY KEY, uid INT, CONSTRAINT a_u FOREIGN KEY (uid) REFERENCES users (id) ON DELETE CASCADE);
         CREATE TABLE users (id INT PRIMARY KEY);
         INSERT INTO a VALUES (1, 7);
         INSERT INTO users VALUES (7);
         SET FOREIGN_KEY_CHECKS = 1",
    );
    // 後から作った参照先で、ふつうの外部キーとして効く
    assert!(db.execute("INSERT INTO a VALUES (2, 99)").is_err());
    ok(&mut db, "DELETE FROM users WHERE id = 7");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM a"), "0");
}

#[test]
fn databases_and_information_schema() {
    let (_f, mut db) = open();
    ok(
        &mut db,
        "CREATE TABLE users (id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY, email VARCHAR(255) NOT NULL UNIQUE, name VARCHAR(100), created_at DATETIME NULL);
         CREATE TABLE posts (id INT AUTO_INCREMENT PRIMARY KEY, user_id BIGINT UNSIGNED, title TEXT,
           CONSTRAINT posts_user_id_foreign FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE CASCADE);",
    );
    ok(&mut db, "USE shop");
    assert!(err(&mut db, "USE other").contains("データベース"));
    assert_eq!(lines(&mut db, "SHOW DATABASES"), vec!["information_schema", "shop"]);
    assert_eq!(lines(&mut db, "SHOW TABLES LIKE 'u%'"), vec!["users"]);
    assert_eq!(lines(&mut db, "SHOW FULL TABLES FROM shop WHERE Tables_in_shop = 'posts'"), vec!["posts|BASE TABLE"]);
    // データベース名.表名
    ok(&mut db, "INSERT INTO shop.users (email) VALUES ('a@x')");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM shop.users"), "1");
    assert!(err(&mut db, "SELECT * FROM other.users").contains("データベース"));
    // Laravel などが使う問い合わせ
    assert_eq!(
        lines(
            &mut db,
            "SELECT table_name AS name, table_type FROM information_schema.tables WHERE table_schema = DATABASE() ORDER BY table_name"
        ),
        vec!["posts|BASE TABLE", "users|BASE TABLE"]
    );
    assert_eq!(
        lines(
            &mut db,
            "SELECT column_name, data_type, column_type, is_nullable, column_key, extra FROM information_schema.columns
             WHERE table_schema = 'shop' AND table_name = 'users' ORDER BY ordinal_position"
        ),
        vec![
            "id|bigint|bigint unsigned|NO|PRI|auto_increment",
            "email|varchar|varchar(255)|NO|UNI|",
            "name|varchar|varchar(100)|YES||",
            "created_at|datetime|datetime|YES||"
        ]
    );
    assert_eq!(
        lines(
            &mut db,
            "SELECT kc.column_name, kc.referenced_table_name, kc.referenced_column_name, rc.delete_rule
             FROM information_schema.key_column_usage kc
             JOIN information_schema.referential_constraints rc ON rc.constraint_name = kc.constraint_name
             WHERE kc.table_name = 'posts'"
        ),
        vec!["user_id|users|id|CASCADE"]
    );
    assert_eq!(
        lines(&mut db, "SELECT index_name, column_name, non_unique FROM information_schema.statistics WHERE table_name = 'users' ORDER BY index_name"),
        vec!["email|email|0", "PRIMARY|id|0"]
    );
}
