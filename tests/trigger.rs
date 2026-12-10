//! トリガー（CREATE TRIGGER）と複合文（BEGIN ... END）
use kurasql::{Database, Output, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("kurasql-trg-{}-{}.hdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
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

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<String>> {
    match db.execute(sql).unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows.into_iter().map(|r| r.into_iter().map(|v| v.to_string()).collect()).collect(),
        o => panic!("{o:?}"),
    }
}

fn col(db: &mut Database, sql: &str) -> Vec<String> {
    rows(db, sql).into_iter().map(|mut r| r.remove(0)).collect()
}

fn err(db: &mut Database, sql: &str) -> String {
    db.execute(sql).unwrap_err().to_string()
}

fn setup(db: &mut Database) {
    db.execute(
        "CREATE TABLE acct (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(20), bal INT NOT NULL DEFAULT 0, note VARCHAR(50));
         CREATE TABLE lg (n INT AUTO_INCREMENT PRIMARY KEY, msg VARCHAR(200))",
    )
    .unwrap();
}

#[test]
fn before_and_after_triggers_on_each_row() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    db.execute(
        "CREATE TRIGGER acct_bi BEFORE INSERT ON acct FOR EACH ROW
         BEGIN
           DECLARE c INT DEFAULT 0;
           IF NEW.bal < 0 THEN
             SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = '残高はマイナスにできません', MYSQL_ERRNO = 3100;
           END IF;
           SET NEW.name = UPPER(NEW.name);
           SELECT COUNT(*) INTO c FROM acct;
           INSERT INTO lg (msg) VALUES (CONCAT('bi id=', NEW.id, ' before=', c));
         END",
    )
    .unwrap();
    db.execute("CREATE TRIGGER acct_ai AFTER INSERT ON acct FOR EACH ROW INSERT INTO lg (msg) VALUES (CONCAT('ai id=', NEW.id))").unwrap();
    db.execute("CREATE TRIGGER acct_bu BEFORE UPDATE ON acct FOR EACH ROW SET NEW.note = CONCAT(OLD.bal, '->', NEW.bal)").unwrap();
    db.execute("CREATE TRIGGER acct_au AFTER UPDATE ON acct FOR EACH ROW INSERT INTO lg (msg) VALUES (CONCAT('au ', OLD.bal, '->', NEW.bal))").unwrap();
    db.execute("CREATE TRIGGER acct_bd BEFORE DELETE ON acct FOR EACH ROW INSERT INTO lg (msg) VALUES (CONCAT('bd ', OLD.name))").unwrap();
    db.execute("INSERT INTO acct (name, bal) VALUES ('alice', 100), ('bob', 50)").unwrap();
    // SIGNAL：書いた番号・文。文の全体（それまでの行とトリガーの書き込みも）が取り消される
    let e = db.execute("INSERT INTO acct (name, bal) VALUES ('carol', 1), ('eve', -5)").unwrap_err();
    assert!(e.to_string().contains("残高はマイナスにできません"));
    assert_eq!(kurasql::server::error_code(&e).0, 3100);
    assert_eq!(col(&mut db, "SELECT COUNT(*) FROM acct"), vec!["2"]);
    db.execute("UPDATE acct SET bal = bal + 10").unwrap();
    // 変わらない行も AFTER UPDATE は動く（書き換えはしない）
    db.execute("UPDATE acct SET bal = bal WHERE id = 2").unwrap();
    db.execute("DELETE FROM acct WHERE id = 2").unwrap();
    assert_eq!(rows(&mut db, "SELECT name, bal, note FROM acct"), vec![vec!["ALICE", "110", "100->110"]]);
    assert_eq!(
        col(&mut db, "SELECT msg FROM lg ORDER BY n"),
        // BEFORE INSERT の間、振った AUTO_INCREMENT の番号は 0（MySQL と同じ）
        vec!["bi id=0 before=0", "ai id=1", "bi id=0 before=1", "ai id=2", "au 100->110", "au 50->60", "au 60->60", "bd BOB"]
    );
}

#[test]
fn compound_statements() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    db.execute(
        "CREATE TRIGGER t BEFORE INSERT ON acct FOR EACH ROW
         main: BEGIN
           DECLARE i, s INT DEFAULT 0;
           DECLARE w VARCHAR(50) DEFAULT '';
           lp: WHILE i < 10 DO
             SET i = i + 1;
             IF i = 3 THEN ITERATE lp; ELSEIF i > 6 THEN LEAVE lp; END IF;
             SET s = s + i;
           END WHILE lp;
           REPEAT SET w = CONCAT(w, 'r'); UNTIL LENGTH(w) >= 3 END REPEAT;
           l2: LOOP SET w = CONCAT(w, 'l'); IF LENGTH(w) >= 5 THEN LEAVE l2; END IF; END LOOP l2;
           CASE NEW.bal WHEN 1 THEN SET w = CONCAT(w, '-one'); WHEN 2 THEN SET w = CONCAT(w, '-two'); ELSE SET w = CONCAT(w, '-many'); END CASE;
           CASE WHEN NEW.bal > 1 THEN SET @big = 1; ELSE SET @big = 0; END CASE;
           SET NEW.note = CONCAT(s, ' ', w), @last = NEW.bal;
           IF NEW.bal = 9 THEN LEAVE main; END IF;
           SET NEW.name = 'reached';
         END main",
    )
    .unwrap();
    db.execute("INSERT INTO acct (name, bal) VALUES ('a', 1), ('b', 2), ('c', 9)").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT name, note FROM acct ORDER BY id"),
        vec![vec!["reached", "18 rrrll-one"], vec!["reached", "18 rrrll-two"], vec!["c", "18 rrrll-many"]]
    );
    assert_eq!(rows(&mut db, "SELECT @last, @big"), vec![vec!["9", "1"]]);
}

#[test]
fn errors_like_mysql() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    let code = |db: &mut Database, sql: &str| kurasql::server::error_code(&db.execute(sql).unwrap_err()).0;
    // 作る時点で確かめる
    assert_eq!(code(&mut db, "CREATE TRIGGER x BEFORE DELETE ON acct FOR EACH ROW SET @a = NEW.bal"), 1363);
    assert_eq!(code(&mut db, "CREATE TRIGGER x BEFORE INSERT ON acct FOR EACH ROW SET @a = OLD.bal"), 1363);
    assert_eq!(code(&mut db, "CREATE TRIGGER x AFTER INSERT ON acct FOR EACH ROW SET NEW.bal = 1"), 1362);
    assert_eq!(code(&mut db, "CREATE TRIGGER x BEFORE UPDATE ON acct FOR EACH ROW SET OLD.bal = 1"), 1362);
    assert!(err(&mut db, "CREATE TRIGGER x BEFORE INSERT ON acct FOR EACH ROW SET @a = NEW.nope").contains("Unknown column 'nope' in 'NEW'"));
    assert_eq!(code(&mut db, "CREATE TRIGGER x BEFORE INSERT ON nope FOR EACH ROW SET @a = 1"), 1146);
    db.execute("CREATE TRIGGER x BEFORE INSERT ON acct FOR EACH ROW SET @a = 1").unwrap();
    assert_eq!(code(&mut db, "CREATE TRIGGER x BEFORE INSERT ON acct FOR EACH ROW SET @a = 1"), 1359);
    db.execute("CREATE TRIGGER IF NOT EXISTS x BEFORE INSERT ON acct FOR EACH ROW SET @a = 1").unwrap();
    assert_eq!(code(&mut db, "DROP TRIGGER nope"), 1360);
    db.execute("DROP TRIGGER IF EXISTS nope").unwrap();
    assert_eq!(rows(&mut db, "SHOW WARNINGS"), vec![vec!["Note", "1360", "Trigger does not exist"]]);
    // トリガーを動かした表を本文から書き換えると 1442
    db.execute("CREATE TRIGGER lg_ai AFTER INSERT ON lg FOR EACH ROW INSERT INTO lg (msg) VALUES ('again')").unwrap();
    assert_eq!(code(&mut db, "INSERT INTO lg (msg) VALUES ('x')"), 1442);
    assert_eq!(col(&mut db, "SELECT COUNT(*) FROM lg"), vec!["0"]);
    // 確定・表の形の変更は本文では使えない
    db.execute("CREATE TRIGGER acct_bd BEFORE DELETE ON acct FOR EACH ROW CREATE TABLE z (a INT)").unwrap();
    db.execute("INSERT INTO acct (name) VALUES ('a')").unwrap();
    assert!(err(&mut db, "DELETE FROM acct").contains("not allowed in stored function or trigger"));
    // SIGNAL の既定の番号は 1644。'01' で始まる SQLSTATE は警告で、文は続く
    db.execute("CREATE TRIGGER acct_bu BEFORE UPDATE ON acct FOR EACH ROW BEGIN IF NEW.bal > 100 THEN SIGNAL SQLSTATE '45000'; END IF; IF NEW.bal > 50 THEN SIGNAL SQLSTATE '01000' SET MESSAGE_TEXT = 'big'; END IF; END").unwrap();
    assert_eq!(code(&mut db, "UPDATE acct SET bal = 200"), 1644);
    db.execute("UPDATE acct SET bal = 60").unwrap();
    assert_eq!(rows(&mut db, "SHOW WARNINGS")[0][2], "big");
}

#[test]
fn chained_and_ordered_triggers() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    db.execute("CREATE TABLE audit (msg VARCHAR(100))").unwrap();
    // acct → lg → audit と続けて動く
    db.execute("CREATE TRIGGER a1 AFTER INSERT ON acct FOR EACH ROW INSERT INTO lg (msg) VALUES (CONCAT('a1 ', NEW.name))").unwrap();
    db.execute("CREATE TRIGGER l1 AFTER INSERT ON lg FOR EACH ROW INSERT INTO audit VALUES (CONCAT('l1 ', NEW.msg))").unwrap();
    // 同じ時・操作のものは、作った順。FOLLOWS・PRECEDES で並べられる
    db.execute("CREATE TRIGGER a2 AFTER INSERT ON acct FOR EACH ROW INSERT INTO audit VALUES ('a2')").unwrap();
    db.execute("CREATE TRIGGER a0 AFTER INSERT ON acct FOR EACH ROW PRECEDES a1 INSERT INTO audit VALUES ('a0')").unwrap();
    db.execute("CREATE TRIGGER a15 AFTER INSERT ON acct FOR EACH ROW FOLLOWS a1 INSERT INTO audit VALUES ('a15')").unwrap();
    assert!(err(&mut db, "CREATE TRIGGER a9 AFTER INSERT ON acct FOR EACH ROW FOLLOWS nope SET @a = 1").contains("Referenced trigger 'nope'"));
    db.execute("INSERT INTO acct (name) VALUES ('x')").unwrap();
    assert_eq!(col(&mut db, "SELECT msg FROM audit"), vec!["a0", "l1 a1 x", "a15", "a2"]);
    assert_eq!(
        rows(&mut db, "SELECT TRIGGER_NAME, ACTION_ORDER FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_TABLE = 'acct'"),
        vec![vec!["a0", "1"], vec!["a1", "2"], vec!["a15", "3"], vec!["a2", "4"]]
    );
    // 取り消すと、トリガーが書いた分も戻る
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO acct (name) VALUES ('y')").unwrap();
    db.execute("ROLLBACK").unwrap();
    assert_eq!(col(&mut db, "SELECT COUNT(*) FROM audit"), vec!["4"]);
}

#[test]
fn other_statements_fire_triggers() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    for (n, t, e, row) in [
        ("bi", "BEFORE", "INSERT", "NEW"),
        ("ai", "AFTER", "INSERT", "NEW"),
        ("bu", "BEFORE", "UPDATE", "NEW"),
        ("au", "AFTER", "UPDATE", "NEW"),
        ("bd", "BEFORE", "DELETE", "OLD"),
        ("ad", "AFTER", "DELETE", "OLD"),
    ] {
        db.execute(&format!("CREATE TRIGGER t_{n} {t} {e} ON acct FOR EACH ROW INSERT INTO lg (msg) VALUES (CONCAT('{n} ', {row}.id, ' ', {row}.bal))"))
            .unwrap();
    }
    db.execute("INSERT INTO acct (id, bal) VALUES (1, 10), (2, 20)").unwrap();
    db.execute("DELETE FROM lg").unwrap();
    // ON DUPLICATE KEY UPDATE：INSERT の BEFORE の後、ぶつかった行の UPDATE
    db.execute("INSERT INTO acct (id, bal) VALUES (1, 0) ON DUPLICATE KEY UPDATE bal = bal + 1").unwrap();
    // REPLACE：ぶつかった行の DELETE の後に INSERT
    db.execute("REPLACE INTO acct (id, bal) VALUES (2, 5)").unwrap();
    // 複数表の UPDATE・DELETE
    db.execute("CREATE TABLE k (id INT PRIMARY KEY)").unwrap();
    db.execute("INSERT INTO k VALUES (1)").unwrap();
    db.execute("UPDATE acct JOIN k ON acct.id = k.id SET acct.bal = 7").unwrap();
    db.execute("DELETE acct FROM acct JOIN k ON acct.id = k.id").unwrap();
    assert_eq!(
        col(&mut db, "SELECT msg FROM lg ORDER BY n"),
        vec!["bi 1 0", "bu 1 11", "au 1 11", "bi 2 5", "bd 2 20", "ad 2 20", "ai 2 5", "bu 1 7", "au 1 7", "bd 1 7", "ad 1 7"]
    );
}

#[test]
fn trigger_definitions_are_kept() {
    let f = TempFile::new();
    {
        let mut db = Database::open(&f.0).unwrap();
        setup(&mut db);
        db.execute("CREATE TRIGGER t_au AFTER UPDATE ON acct FOR EACH ROW INSERT INTO lg (msg) VALUES ('u')").unwrap();
        db.execute("CREATE TRIGGER t_bi BEFORE INSERT ON acct FOR EACH ROW SET NEW.note = 'auto'").unwrap();
        db.execute("CREATE TRIGGER l_bi BEFORE INSERT ON lg FOR EACH ROW SET NEW.msg = UPPER(NEW.msg)").unwrap();
    }
    // 開き直しても残る
    let mut db = Database::open(&f.0).unwrap();
    // SHOW TRIGGERS は表・操作・時の順。LIKE は表の名前で絞る
    assert_eq!(col(&mut db, "SHOW TRIGGERS"), vec!["t_bi", "t_au", "l_bi"]);
    assert_eq!(col(&mut db, "SHOW TRIGGERS LIKE 'ac%'"), vec!["t_bi", "t_au"]);
    let sc = rows(&mut db, "SHOW CREATE TRIGGER t_bi");
    assert_eq!(sc[0][2], "CREATE DEFINER=`root`@`localhost` TRIGGER `t_bi` BEFORE INSERT ON `acct` FOR EACH ROW SET NEW.note = 'auto'");
    db.execute("INSERT INTO acct (name) VALUES ('a')").unwrap();
    assert_eq!(col(&mut db, "SELECT note FROM acct"), vec!["auto"]);
    // 表の名前を変えると付いて行き、表を消すと消える
    db.execute("RENAME TABLE acct TO acct2").unwrap();
    assert_eq!(rows(&mut db, "SHOW TRIGGERS")[0][2], "acct2");
    db.execute("INSERT INTO acct2 (name) VALUES ('b')").unwrap();
    assert_eq!(col(&mut db, "SELECT note FROM acct2 WHERE name = 'b'"), vec!["auto"]);
    db.execute("DROP TABLE acct2").unwrap();
    assert_eq!(col(&mut db, "SELECT TRIGGER_NAME FROM information_schema.TRIGGERS"), vec!["l_bi"]);
    db.execute("DROP TRIGGER l_bi").unwrap();
    db.execute("INSERT INTO lg (msg) VALUES ('low')").unwrap();
    assert_eq!(col(&mut db, "SELECT msg FROM lg"), vec!["low"]);
    // DECLARE した変数は、同じ名前の列より先に見る（MySQL と同じ）
    db.execute("CREATE TABLE v (bal INT)").unwrap();
    db.execute("CREATE TRIGGER v_bi BEFORE INSERT ON v FOR EACH ROW BEGIN DECLARE bal INT DEFAULT 42; SET NEW.bal = bal; END").unwrap();
    db.execute("INSERT INTO v VALUES (1)").unwrap();
    assert_eq!(col(&mut db, "SELECT bal FROM v"), vec!["42"]);
    let _ = Value::Null;
}
