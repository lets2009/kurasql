//! 書き込みどうしの同時実行（行ごとのロック）。接続を session の入れ替えで再現する
use kurasql::error::DbError;
use kurasql::{Database, Output, Session, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("kurasql-cc-{}-{}.hdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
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

/// 2 つの接続を持つ Database（as_a・as_b で切り替える）
struct Two {
    db: Database,
    other: Session,
    on_a: bool,
}
impl Two {
    fn new(path: &PathBuf) -> Two {
        Two { db: Database::open(path).unwrap(), other: Session::default(), on_a: true }
    }
    fn switch(&mut self, a: bool) {
        if self.on_a != a {
            std::mem::swap(&mut self.db.session, &mut self.other);
            self.on_a = a;
        }
    }
    fn a(&mut self, sql: &str) -> Result<Vec<Output>, DbError> {
        self.switch(true);
        self.db.execute(sql)
    }
    fn b(&mut self, sql: &str) -> Result<Vec<Output>, DbError> {
        self.switch(false);
        self.db.execute(sql)
    }
    fn col(&mut self, a: bool, sql: &str) -> Vec<String> {
        self.switch(a);
        match self.db.execute(sql).unwrap().pop().unwrap() {
            Output::Rows { rows, .. } => rows.into_iter().map(|r| r[0].to_string()).collect(),
            o => panic!("{o:?}"),
        }
    }
}

fn waits(r: Result<Vec<Output>, DbError>) -> bool {
    matches!(r, Err(DbError::LockWait(_)))
}

#[test]
fn different_rows_do_not_wait() {
    let f = TempFile::new();
    let mut t = Two::new(&f.0);
    t.a("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 10), (2, 20), (3, 30)").unwrap();
    t.a("BEGIN; UPDATE t SET v = 11 WHERE id = 1").unwrap();
    // B は別の行なら待たずに書ける
    t.b("BEGIN; UPDATE t SET v = 22 WHERE id = 2; INSERT INTO t VALUES (4, 40)").unwrap();
    // 確定していない変更は、お互いに見えない
    assert_eq!(t.col(true, "SELECT v FROM t ORDER BY id"), ["11", "20", "30"]);
    assert_eq!(t.col(false, "SELECT v FROM t ORDER BY id"), ["10", "22", "30", "40"]);
    // 同じ行は待つ
    assert!(waits(t.b("UPDATE t SET v = 99 WHERE id = 1")));
    assert!(waits(t.a("DELETE FROM t WHERE id = 2")));
    // 待った文は取り消されて、それまでの変更は残る
    assert_eq!(t.col(false, "SELECT v FROM t ORDER BY id"), ["10", "22", "30", "40"]);
    t.a("COMMIT").unwrap();
    t.b("UPDATE t SET v = 99 WHERE id = 1").unwrap();
    t.b("COMMIT").unwrap();
    assert_eq!(t.col(true, "SELECT v FROM t ORDER BY id"), ["99", "22", "30", "40"]);
}

#[test]
fn rollback_keeps_others_changes() {
    let f = TempFile::new();
    {
        let mut t = Two::new(&f.0);
        t.a("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(10), INDEX (v))").unwrap();
        // 同じページに A と B の行が混ざる
        t.a("BEGIN").unwrap();
        t.b("BEGIN").unwrap();
        for i in 0..50 {
            t.a(&format!("INSERT INTO t VALUES ({}, 'a')", i * 2)).unwrap();
            t.b(&format!("INSERT INTO t VALUES ({}, 'b')", i * 2 + 1)).unwrap();
        }
        t.b("COMMIT").unwrap();
        t.a("UPDATE t SET v = 'x' WHERE id < 10").unwrap();
        t.a("ROLLBACK").unwrap();
        assert_eq!(t.col(true, "SELECT COUNT(*) FROM t"), ["50"]);
        assert_eq!(t.col(true, "SELECT COUNT(*) FROM t WHERE v = 'b'"), ["50"]);
        assert_eq!(t.col(true, "SELECT COUNT(*) FROM t WHERE v = 'a'"), ["0"]);
    }
    // 開き直しても同じ
    let mut db = Database::open(&f.0).unwrap();
    match db.execute("SELECT COUNT(*), MIN(id) FROM t").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => assert_eq!(rows[0], vec![Value::Int(50), Value::Int(1)]),
        o => panic!("{o:?}"),
    }
}

#[test]
fn unique_keys_wait_for_the_other() {
    let f = TempFile::new();
    let mut t = Two::new(&f.0);
    t.a("CREATE TABLE t (id INT PRIMARY KEY, email VARCHAR(50) UNIQUE)").unwrap();
    t.a("BEGIN; INSERT INTO t VALUES (1, 'x@example.com')").unwrap();
    // A が入れかけた値：B は待つ
    assert!(waits(t.b("INSERT INTO t VALUES (2, 'x@example.com')")));
    assert!(waits(t.b("INSERT INTO t VALUES (1, 'y@example.com')")));
    // A が取り消せば B は入れられる
    t.a("ROLLBACK").unwrap();
    t.b("INSERT INTO t VALUES (2, 'x@example.com')").unwrap();
    // 確定済みの値とぶつかれば重複のエラー
    assert!(matches!(t.a("INSERT INTO t VALUES (3, 'x@example.com')"), Err(DbError::Exec(m)) if m.contains("既に")));
    // 自分のトランザクションの中で入れ替えるのはよい
    t.a("BEGIN; UPDATE t SET email = 'z@example.com' WHERE id = 2; INSERT INTO t VALUES (4, 'x@example.com'); COMMIT").unwrap();
    assert_eq!(t.col(false, "SELECT email FROM t ORDER BY id"), ["z@example.com", "x@example.com"]);
}

#[test]
fn select_for_update_and_savepoints() {
    let f = TempFile::new();
    let mut t = Two::new(&f.0);
    t.a("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 10), (2, 20)").unwrap();
    t.a("BEGIN; SELECT * FROM t WHERE id = 1 FOR UPDATE").unwrap();
    assert!(waits(t.b("UPDATE t SET v = 0 WHERE id = 1")));
    t.b("UPDATE t SET v = 21 WHERE id = 2").unwrap();
    // SAVEPOINT まで戻す
    t.a("UPDATE t SET v = 11 WHERE id = 1; SAVEPOINT s; UPDATE t SET v = 12 WHERE id = 1; INSERT INTO t VALUES (3, 30)").unwrap();
    t.a("ROLLBACK TO SAVEPOINT s").unwrap();
    assert_eq!(t.col(true, "SELECT v FROM t ORDER BY id"), ["11", "21"]);
    t.a("COMMIT").unwrap();
    t.b("UPDATE t SET v = 0 WHERE id = 1").unwrap();
    assert_eq!(t.col(true, "SELECT v FROM t ORDER BY id"), ["0", "21"]);
    // 履歴は確定した版だけ
    assert_eq!(t.col(true, "SELECT v FROM t ALL VERSIONS WHERE id = 1 ORDER BY _since"), ["10", "11", "0"]);
}

#[test]
fn ddl_waits_for_writers() {
    let f = TempFile::new();
    let mut t = Two::new(&f.0);
    t.a("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 10)").unwrap();
    t.a("BEGIN; UPDATE t SET v = 11").unwrap();
    // 表の形を変えるのは、ほかの書き込みが終わってから
    assert!(waits(t.b("ALTER TABLE t ADD COLUMN w INT")));
    t.a("COMMIT").unwrap();
    t.b("BEGIN; ALTER TABLE t ADD COLUMN w INT DEFAULT 5; UPDATE t SET w = 6").unwrap();
    // 形を変えている間は、ほかのトランザクションの書き込みが待つ
    assert!(waits(t.a("INSERT INTO t (id, v) VALUES (2, 20)")));
    // 取り消すと形も元に戻る
    t.b("ROLLBACK").unwrap();
    t.a("INSERT INTO t (id, v) VALUES (2, 20)").unwrap();
    assert!(t.a("SELECT w FROM t").is_err());
    assert_eq!(t.col(false, "SELECT v FROM t ORDER BY id"), ["11", "20"]);
    // 形を変えて確定する（作り直した表の行も確定される）
    t.b("BEGIN; UPDATE t SET v = 12 WHERE id = 1; ALTER TABLE t ADD COLUMN w INT DEFAULT 5; RENAME TABLE t TO t2; COMMIT").unwrap();
    assert_eq!(t.col(true, "SELECT v + w FROM t2 ORDER BY id"), ["17", "25"]);
}

#[test]
fn unfinished_transactions_are_cleaned_on_open() {
    let f = TempFile::new();
    {
        let mut t = Two::new(&f.0);
        t.a("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 10)").unwrap();
        t.a("BEGIN; INSERT INTO t VALUES (2, 20); UPDATE t SET v = 11 WHERE id = 1").unwrap();
        // B の確定で、A の確定していない版もファイルに書かれる
        t.b("INSERT INTO t VALUES (3, 30)").unwrap();
        // A は確定しないまま終わる
    }
    let mut db = Database::open(&f.0).unwrap();
    match db.execute("SELECT GROUP_CONCAT(id ORDER BY id), SUM(v) FROM t").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => assert_eq!(rows[0], vec![Value::Text("1,3".into()), Value::Int(40)]),
        o => panic!("{o:?}"),
    }
    // A の入れかけた値は使える
    db.execute("INSERT INTO t VALUES (2, 2); UPDATE t SET v = 12 WHERE id = 1").unwrap();
}

#[test]
fn foreign_key_parents_are_share_locked() {
    let f = TempFile::new();
    let mut t = Two::new(&f.0);
    t.a("CREATE TABLE p (id INT PRIMARY KEY); CREATE TABLE c (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES p(id)); INSERT INTO p VALUES (1), (2)").unwrap();
    // A が親 1 を参照する子を入れかけている間は、B は親 1 を消せない（親のいない子を作らない）
    t.a("BEGIN; INSERT INTO c VALUES (10, 1)").unwrap();
    assert!(waits(t.b("DELETE FROM p WHERE id = 1")));
    // 同じ親の子を入れるのは並べる（共有ロック）
    t.b("BEGIN; INSERT INTO c VALUES (11, 1)").unwrap();
    // 別の親は消せる
    t.b("DELETE FROM p WHERE id = 2").unwrap();
    t.a("COMMIT").unwrap();
    t.b("COMMIT").unwrap();
    assert!(t.b("DELETE FROM p WHERE id = 1").is_err());
    // FOR SHARE どうしは並べ、書き込みは待つ
    t.a("BEGIN; SELECT * FROM p WHERE id = 1 FOR SHARE").unwrap();
    t.b("BEGIN; SELECT * FROM p WHERE id = 1 LOCK IN SHARE MODE").unwrap();
    assert!(waits(t.b("UPDATE p SET id = 5 WHERE id = 1")));
    assert!(waits(t.a("SELECT * FROM p WHERE id = 1 FOR UPDATE")));
    t.a("ROLLBACK").unwrap();
    t.b("ROLLBACK").unwrap();
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM c"), ["2"]);
}

#[test]
fn repeatable_read_keeps_the_first_view() {
    let f = TempFile::new();
    let mut t = Two::new(&f.0);
    t.a("CREATE TABLE t (id INT PRIMARY KEY, v INT, INDEX (v)); INSERT INTO t VALUES (1, 10), (2, 20)").unwrap();
    // 既定は REPEATABLE READ（MySQL と同じ）
    assert_eq!(t.col(true, "SELECT @@transaction_isolation"), ["REPEATABLE-READ"]);
    t.a("BEGIN").unwrap();
    assert_eq!(t.col(true, "SELECT v FROM t ORDER BY id"), ["10", "20"]);
    // B が変えて確定しても、A は最初の SELECT の時点の内容を読み続ける（主キー・インデックスで引いても）
    t.b("UPDATE t SET v = 11 WHERE id = 1; DELETE FROM t WHERE id = 2; INSERT INTO t VALUES (3, 30)").unwrap();
    assert_eq!(t.col(true, "SELECT v FROM t ORDER BY id"), ["10", "20"]);
    assert_eq!(t.col(true, "SELECT v FROM t WHERE id = 1"), ["10"]);
    assert_eq!(t.col(true, "SELECT id FROM t WHERE v = 20"), ["2"]);
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM t WHERE v > 25"), ["0"]);
    // 書き込みは最新の確定内容に対して動き、自分の変更は見える
    t.a("UPDATE t SET v = v + 100 WHERE id = 1").unwrap();
    assert_eq!(t.col(true, "SELECT v FROM t ORDER BY id"), ["111", "20"]);
    t.a("COMMIT").unwrap();
    assert_eq!(t.col(true, "SELECT v FROM t ORDER BY id"), ["111", "30"]);

    // READ COMMITTED にすると、文ごとに最新の確定内容
    t.a("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED").unwrap();
    assert_eq!(t.col(true, "SELECT @@transaction_isolation"), ["READ-COMMITTED"]);
    t.a("BEGIN").unwrap();
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM t"), ["2"]);
    t.b("INSERT INTO t VALUES (4, 40)").unwrap();
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM t"), ["3"]);
    t.a("COMMIT").unwrap();

    // 次のトランザクションだけ REPEATABLE READ、WITH CONSISTENT SNAPSHOT はすぐに時点を決める
    t.a("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").unwrap();
    t.a("START TRANSACTION WITH CONSISTENT SNAPSHOT").unwrap();
    t.b("INSERT INTO t VALUES (5, 50)").unwrap();
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM t"), ["3"]);
    t.a("COMMIT").unwrap();
    assert_eq!(t.col(true, "SELECT @@transaction_isolation"), ["READ-COMMITTED"]);
    t.a("SET transaction_isolation = 'SERIALIZABLE'").unwrap();

    // SERIALIZABLE：SELECT が読んだ行を押さえる
    t.a("BEGIN; SELECT * FROM t WHERE id = 5").unwrap();
    assert!(waits(t.b("UPDATE t SET v = 0 WHERE id = 5")));
    t.a("COMMIT").unwrap();
    assert!(t.a("SET transaction_isolation = 'X'").is_err());
}

#[test]
fn updates_without_index_changes() {
    // 索引の値が変わらない UPDATE（索引を付け替えず、確定で中身を入れ替える）
    let f = TempFile::new();
    let mut t = Two::new(&f.0);
    t.a("CREATE TABLE p (id INT PRIMARY KEY, code VARCHAR(10) UNIQUE, cat INT, price INT, memo TEXT, INDEX (cat))").unwrap();
    let vals: Vec<String> = (1..=300).map(|i| format!("({i}, 'c{i}', {}, {i}, 'm')", i % 10)).collect();
    t.a(&format!("INSERT INTO p VALUES {}", vals.join(","))).unwrap();
    // 自分には新しい値が、索引から引いても見える。ほかの接続には古い値。ほかが同じ行を変えようとすると待つ
    t.a("BEGIN; UPDATE p SET price = price + 1000 WHERE cat = 3").unwrap();
    assert_eq!(t.col(true, "SELECT price FROM p WHERE id = 13"), ["1013"]);
    assert_eq!(t.col(true, "SELECT price FROM p WHERE code = 'c13'"), ["1013"]);
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM p WHERE cat = 3 AND price > 1000"), ["30"]);
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM p"), ["300"]);
    assert_eq!(t.col(false, "SELECT price FROM p WHERE id = 13"), ["13"]);
    assert_eq!(t.col(false, "SELECT SUM(price) FROM p WHERE cat = 3"), [(3..=300).step_by(10).sum::<i64>().to_string()]);
    assert!(waits(t.b("UPDATE p SET price = 0 WHERE id = 13")));
    // 同じ値の一意のキーは入れられない（自分が変えた行がまだ持っている）
    assert!(t.a("INSERT INTO p VALUES (999, 'c13', 1, 1, '')").is_err());
    // もう一度変える・SAVEPOINT・戻す
    t.a("UPDATE p SET price = price + 1 WHERE id = 13; SAVEPOINT s; UPDATE p SET price = 0 WHERE id = 13; UPDATE p SET memo = 'x' WHERE id = 23").unwrap();
    assert_eq!(t.col(true, "SELECT price FROM p WHERE id = 13"), ["0"]);
    t.a("ROLLBACK TO SAVEPOINT s").unwrap();
    assert_eq!(t.col(true, "SELECT price FROM p WHERE id IN (13, 23) ORDER BY id"), ["1014", "1023"]);
    assert_eq!(t.col(true, "SELECT memo FROM p WHERE id = 23"), ["m"]);
    // 変えてから消す
    t.a("UPDATE p SET price = 5 WHERE id = 33; DELETE FROM p WHERE id = 33").unwrap();
    t.a("COMMIT").unwrap();
    // 確定後：索引から引ける・数が合う・履歴も
    assert_eq!(t.col(false, "SELECT price FROM p WHERE id = 13"), ["1014"]);
    assert_eq!(t.col(false, "SELECT id FROM p WHERE code = 'c23'"), ["23"]);
    assert_eq!(t.col(false, "SELECT COUNT(*) FROM p WHERE cat = 3"), ["29"]);
    assert_eq!(t.col(false, "SELECT COUNT(*) FROM p"), ["299"]);
    assert_eq!(t.col(false, "SELECT price FROM p ALL VERSIONS WHERE id = 13 ORDER BY _since"), ["13", "1014"]);
    assert_eq!(t.col(false, "SELECT COUNT(*) FROM p WHERE id = 33"), ["0"]);
    // 確定後はほかの接続が変えられる（行の位置が変わらないので、ロックもそのまま効く）
    t.b("UPDATE p SET price = 7 WHERE id = 13").unwrap();
    t.a("BEGIN; SELECT * FROM p WHERE id = 13 FOR UPDATE").unwrap();
    assert!(waits(t.b("UPDATE p SET price = 8 WHERE id = 13")));
    t.a("UPDATE p SET price = 9 WHERE id = 13; COMMIT").unwrap();
    assert_eq!(t.col(false, "SELECT price FROM p WHERE id = 13"), ["9"]);
    assert_eq!(t.col(false, "SELECT price FROM p ALL VERSIONS WHERE id = 13 ORDER BY _since"), ["13", "1014", "7", "9"]);
    // 索引の値が変わる UPDATE（今までの方式）と混ぜても正しい
    t.a("BEGIN; UPDATE p SET cat = 77 WHERE id BETWEEN 40 AND 49; UPDATE p SET price = -1 WHERE cat = 77; COMMIT").unwrap();
    assert_eq!(t.col(false, "SELECT COUNT(*) FROM p WHERE cat = 77"), ["10"]);
    assert_eq!(t.col(false, "SELECT SUM(price) FROM p WHERE cat = 77"), ["-10"]);
    // 取り消し
    t.a("BEGIN; UPDATE p SET price = 123 WHERE cat = 5; ROLLBACK").unwrap();
    assert_eq!(t.col(false, "SELECT COUNT(*) FROM p WHERE price = 123"), ["0"]);
    assert_eq!(t.col(false, "SELECT COUNT(*) FROM p WHERE cat = 5"), ["29"]);
}

#[test]
fn repeatable_read_sees_old_versions_after_swap() {
    let f = TempFile::new();
    let mut t = Two::new(&f.0);
    t.a("CREATE TABLE q (id INT PRIMARY KEY, cat INT, v INT, INDEX (cat)); INSERT INTO q VALUES (1, 1, 10), (2, 1, 20), (3, 2, 30)").unwrap();
    t.b("BEGIN; SELECT * FROM q").unwrap();
    t.a("UPDATE q SET v = v + 1 WHERE cat = 1").unwrap();
    // B は最初に見た時点のまま（主キーでも、索引でも、全件でも）
    assert_eq!(t.col(false, "SELECT v FROM q WHERE id = 1"), ["10"]);
    assert_eq!(t.col(false, "SELECT SUM(v) FROM q WHERE cat = 1"), ["30"]);
    assert_eq!(t.col(false, "SELECT SUM(v) FROM q"), ["60"]);
    t.b("COMMIT").unwrap();
    assert_eq!(t.col(false, "SELECT SUM(v) FROM q WHERE cat = 1"), ["32"]);
}

#[test]
fn history_off_tables_drop_old_versions_once_nobody_reads_them() {
    let f = TempFile::new();
    let mut t = Two::new(&f.0);
    t.a("CREATE TABLE t (id INT PRIMARY KEY, v INT, c INT, INDEX (c)) HISTORY = OFF").unwrap();
    t.a("INSERT INTO t VALUES (1, 10, 1), (2, 20, 2), (3, 30, 3)").unwrap();
    // 履歴の問い合わせは使えない
    assert!(t.a("SELECT * FROM t ALL VERSIONS").unwrap_err().to_string().contains("HISTORY = OFF"));
    // b が REPEATABLE READ で見る時点を決める
    t.b("BEGIN").unwrap();
    assert_eq!(t.col(false, "SELECT v FROM t WHERE id = 1"), vec!["10"]);
    // a が更新・削除して確定（索引の付け替えあり・なし、削除）
    t.a("UPDATE t SET v = 11 WHERE id = 1").unwrap();
    t.a("UPDATE t SET c = 9 WHERE id = 2").unwrap();
    t.a("DELETE FROM t WHERE id = 3").unwrap();
    // b にはまだ古い版が見える（消していない）
    assert_eq!(t.col(false, "SELECT v FROM t ORDER BY id"), vec!["10", "20", "30"]);
    assert_eq!(t.col(false, "SELECT id FROM t WHERE c = 2"), vec!["2"]);
    t.b("COMMIT").unwrap();
    // b が終わった後の確定で、古い版を消す
    t.a("UPDATE t SET v = 12 WHERE id = 1").unwrap();
    assert_eq!(t.col(true, "SELECT v FROM t ORDER BY id"), vec!["12", "20"]);
    assert_eq!(t.col(true, "SELECT id FROM t WHERE c = 9"), vec!["2"]);
    // 置き場に残っている版は、今の 2 行だけ（PURGE HISTORY で消すものが無い）
    t.switch(true);
    match t.db.execute("PURGE HISTORY t").unwrap().pop().unwrap() {
        Output::Affected(n) => assert_eq!(n, 0),
        o => panic!("{o:?}"),
    }
    // SHOW CREATE TABLE は MySQL が読み飛ばす印で出し、KuraSQL は読み直せる
    let ct = match t.db.execute("SHOW CREATE TABLE t").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows[0][1].to_string(),
        o => panic!("{o:?}"),
    };
    assert!(ct.ends_with("/*!999999 HISTORY=OFF */"), "{ct}");
    t.a(&ct.replace("`t`", "`t2`")).unwrap();
    assert!(t.a("SELECT * FROM t2 ALL VERSIONS").is_err());
    // 履歴を残すように戻すと、AS OF も使える
    t.a("ALTER TABLE t HISTORY = ON").unwrap();
    t.a("UPDATE t SET v = 13 WHERE id = 1").unwrap();
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM t ALL VERSIONS WHERE id = 1"), vec!["2"]);
    // また OFF にすると、残っている履歴は消える
    t.a("ALTER TABLE t HISTORY = OFF").unwrap();
    t.a("UPDATE t SET v = 14 WHERE id = 2").unwrap();
    t.switch(true);
    match t.db.execute("PURGE HISTORY t").unwrap().pop().unwrap() {
        Output::Affected(n) => assert_eq!(n, 0),
        o => panic!("{o:?}"),
    }
    // 開き直しても OFF のまま
    drop(t);
    let mut db = Database::open(&f.0).unwrap();
    assert!(db.execute("SELECT * FROM t ALL VERSIONS").is_err());
}

/// 読み手は開いた時点の内容を見続ける（後の確定はページの古い版で避ける。確定は読み手を待たない）
#[test]
fn readers_keep_their_view_while_commits_go_on() {
    fn one(db: &mut Database, sql: &str) -> String {
        match db.execute(sql).unwrap().pop().unwrap() {
            Output::Rows { rows, .. } => rows[0].iter().map(|v| v.to_string()).collect::<Vec<_>>().join(","),
            o => panic!("{o:?}"),
        }
    }
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT, s VARCHAR(200), INDEX (v))").unwrap();
    let pad = "x".repeat(150);
    for b in 0..10 {
        let vals: Vec<String> = (b * 500..(b + 1) * 500).map(|i| format!("({i}, {}, '{pad}')", i % 97)).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    }
    let lock = std::sync::Arc::new(std::sync::RwLock::new(()));
    let h = db.reader_handle(lock);
    let before = one(&mut db, "SELECT COUNT(*), SUM(v), MAX(id) FROM t");
    let mut old = Database::open_reader(&h).unwrap();
    // 読み手が開いている間に、ページの分割・削除をまたぐ確定をたくさんする
    for b in 10..20 {
        let vals: Vec<String> = (b * 500..(b + 1) * 500).map(|i| format!("({i}, {}, '{pad}')", i % 97)).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    }
    db.execute("DELETE FROM t WHERE id % 3 = 0").unwrap();
    db.execute("UPDATE t SET v = v + 1000 WHERE id % 5 = 0").unwrap();
    let after = one(&mut db, "SELECT COUNT(*), SUM(v), MAX(id) FROM t");
    assert_ne!(before, after);
    // 古い読み手は、開いた時点の内容（表を丸ごと・索引でも）
    assert_eq!(one(&mut old, "SELECT COUNT(*), SUM(v), MAX(id) FROM t"), before);
    assert_eq!(one(&mut old, "SELECT COUNT(*) FROM t WHERE v >= 0"), before.split(',').next().unwrap());
    drop(old);
    // 新しい読み手は今の内容
    let mut new = Database::open_reader(&h).unwrap();
    assert_eq!(one(&mut new, "SELECT COUNT(*), SUM(v), MAX(id) FROM t"), after);
}

/// COUNT(*) は索引の数で数える（確定していない版があるときは本体を数える）。どちらも見える行の数と同じ
#[test]
fn count_star_by_index_matches_visible_rows() {
    let f = TempFile::new();
    let mut t = Two::new(&f.0);
    t.a("CREATE TABLE c (id INT PRIMARY KEY, v INT, s VARCHAR(100), INDEX (v))").unwrap();
    for b in 0..30 {
        let vals: Vec<String> = (b * 1000..(b + 1) * 1000).map(|i| format!("({i}, {}, 'x{i}')", i % 13)).collect();
        t.a(&format!("INSERT INTO c VALUES {}", vals.join(","))).unwrap();
    }
    t.a("DELETE FROM c WHERE id % 7 = 0").unwrap();
    t.a("UPDATE c SET v = v + 100 WHERE id % 5 = 0").unwrap();
    t.a("UPDATE c SET s = 'y' WHERE id % 3 = 0").unwrap();
    let scan = |t: &mut Two, a: bool| t.col(a, "SELECT COUNT(*) FROM c WHERE id + 0 >= 0");
    assert!(t.col(true, "EXPLAIN SELECT COUNT(*) FROM c")[0].contains("数える"));
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM c"), scan(&mut t, true));
    // B が確定していない行を足している間：A からは見えない・B からは見える
    t.b("BEGIN").unwrap();
    t.b("INSERT INTO c VALUES (100000, 1, 'z'), (100001, 2, 'z')").unwrap();
    t.b("DELETE FROM c WHERE id = 1").unwrap();
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM c"), scan(&mut t, true));
    assert_eq!(t.col(false, "SELECT COUNT(*) FROM c"), scan(&mut t, false));
    t.b("COMMIT").unwrap();
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM c"), scan(&mut t, true));
    assert_eq!(t.col(true, "SELECT COUNT(*) FROM c")[0], (30000 - (0..30000).filter(|i| i % 7 == 0).count() - 1 + 2).to_string());
}
