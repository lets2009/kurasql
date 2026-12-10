//! ストアドプロシージャ（CREATE PROCEDURE・CALL）とストアド関数（CREATE FUNCTION）
use kurasql::{Database, Output};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("kurasql-sp-{}-{}.hdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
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

fn code(db: &mut Database, sql: &str) -> u16 {
    kurasql::server::error_code(&db.execute(sql).unwrap_err()).0
}

fn setup(db: &mut Database) {
    db.execute(
        "CREATE TABLE emp (id INT PRIMARY KEY, name VARCHAR(20), dept VARCHAR(10), sal INT);
         INSERT INTO emp VALUES (1,'a','dev',300),(2,'b','dev',400),(3,'c','ops',250),(4,'d','ops',350)",
    )
    .unwrap();
}

#[test]
fn procedures_with_in_out_inout_and_result_sets() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    db.execute(
        "CREATE PROCEDURE dept_stats(IN d VARCHAR(10), OUT cnt INT, INOUT tot INT)
         BEGIN
           SELECT COUNT(*), SUM(sal) INTO cnt, @s FROM emp WHERE dept = d;
           SET tot = tot + @s;
           SELECT name, sal FROM emp WHERE dept = d ORDER BY id;
           SELECT 'done' AS note;
         END",
    )
    .unwrap();
    db.execute("SET @t = 1000").unwrap();
    // 中の SELECT の結果を順に、最後に OK
    match db.execute("CALL dept_stats('dev', @c, @t)").unwrap().pop().unwrap() {
        Output::Results(v) => {
            assert_eq!(v.len(), 3);
            assert!(matches!(&v[0], Output::Rows { rows, .. } if rows.len() == 2));
            assert!(matches!(&v[1], Output::Rows { rows, .. } if rows[0][0].to_string() == "done"));
            assert!(matches!(v[2], Output::Affected(0)));
        }
        o => panic!("{o:?}"),
    }
    assert_eq!(rows(&mut db, "SELECT @c, @t"), vec![vec!["2", "1700"]]);
    // 入れ子の CALL の結果も外の CALL で返す。DECLARE した変数を OUT に渡せる
    db.execute(
        "CREATE PROCEDURE outer_p(OUT n INT) BEGIN DECLARE c INT; DECLARE t INT DEFAULT 0; CALL dept_stats('ops', c, t); SET n = c * 100 + t; END",
    )
    .unwrap();
    match db.execute("CALL outer_p(@n)").unwrap().pop().unwrap() {
        Output::Results(v) => assert_eq!(v.len(), 3),
        o => panic!("{o:?}"),
    }
    assert_eq!(col(&mut db, "SELECT @n"), vec!["800"]);
    // 結果の無い CALL は OK だけ
    db.execute("CREATE PROCEDURE noop() BEGIN END").unwrap();
    assert!(matches!(db.execute("CALL noop").unwrap().pop().unwrap(), Output::Affected(0)));
    // 引数の数・OUT の行き先
    assert_eq!(code(&mut db, "CALL dept_stats('dev')"), 1318);
    assert_eq!(code(&mut db, "CALL dept_stats('dev', 1, @t)"), 1414);
    assert_eq!(code(&mut db, "CALL nope()"), 1305);
}

#[test]
fn functions_inline_and_compound() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    db.execute("CREATE FUNCTION tax(x INT) RETURNS INT DETERMINISTIC RETURN x * 10 / 100").unwrap();
    db.execute("CREATE FUNCTION twice_tax(x INT) RETURNS INT DETERMINISTIC RETURN tax(x) * 2").unwrap();
    db.execute(
        "CREATE FUNCTION label(x INT) RETURNS VARCHAR(10) DETERMINISTIC
         BEGIN
           DECLARE r VARCHAR(10) DEFAULT 'low';
           IF x >= 350 THEN SET r = 'high'; END IF;
           RETURN r;
         END",
    )
    .unwrap();
    // RETURN 式 だけの関数は、行ごとの値でも使える（戻り値の型にそろう：30.0 でなく 30）
    assert_eq!(
        rows(&mut db, "SELECT name, tax(sal), twice_tax(sal) FROM emp WHERE tax(sal) > 26 ORDER BY id"),
        vec![vec!["a", "30", "60"], vec!["b", "40", "80"], vec!["d", "35", "70"]]
    );
    // BEGIN ... END の関数は、引数が定数なら使える
    assert_eq!(rows(&mut db, "SELECT label(350), label(1)"), vec![vec!["high", "low"]]);
    db.execute("SET @x = label(400)").unwrap();
    db.execute("INSERT INTO emp VALUES (5, label(10), 'x', tax(1000))").unwrap();
    assert_eq!(rows(&mut db, "SELECT name, sal FROM emp WHERE id = 5"), vec![vec!["low", "100"]]);
    assert_eq!(col(&mut db, "SELECT @x"), vec!["high"]);
    // 列を渡すと、同じ文の中では引数ごとに 1 回呼んだ値を使う（WHERE・GROUP BY・UPDATE でも）
    assert_eq!(col(&mut db, "SELECT label(sal) FROM emp ORDER BY id"), vec!["low", "high", "low", "high", "low"]);
    assert_eq!(
        rows(&mut db, "SELECT label(sal) AS l, COUNT(*) FROM emp WHERE label(sal + 100) = 'high' GROUP BY label(sal) ORDER BY l"),
        vec![vec!["high", "2"], vec!["low", "2"]]
    );
    db.execute("UPDATE emp SET dept = label(sal + twice_tax(sal)) WHERE id <= 2").unwrap();
    assert_eq!(col(&mut db, "SELECT dept FROM emp WHERE id <= 2 ORDER BY id"), vec!["high", "high"]);
    // 書き込む関数も、同じ引数なら 1 回だけ
    db.execute("CREATE TABLE calls (x INT)").unwrap();
    db.execute("CREATE FUNCTION logged(x INT) RETURNS INT BEGIN INSERT INTO calls VALUES (x); RETURN x * 2; END").unwrap();
    db.execute("INSERT INTO emp VALUES (6, 'f', 'dev', 400)").unwrap();
    assert_eq!(col(&mut db, "SELECT SUM(logged(sal)) FROM emp"), vec!["3600"]);
    assert_eq!(col(&mut db, "SELECT COUNT(*) FROM calls"), vec!["5"]);
    // SET から呼んだ関数の書き込みも残る
    db.execute("SET @z = logged(7)").unwrap();
    assert_eq!(rows(&mut db, "SELECT @z, COUNT(*) FROM calls WHERE x = 7"), vec![vec!["14", "1"]]);
    // 組み込みの関数が先（MySQL と同じ）
    db.execute("CREATE FUNCTION upper(x VARCHAR(10)) RETURNS VARCHAR(10) RETURN 'mine'").unwrap();
    assert_eq!(col(&mut db, "SELECT upper('a')"), vec!["A"]);
    // 作る時点で確かめる
    assert_eq!(code(&mut db, "CREATE FUNCTION f0(x INT) RETURNS INT BEGIN SET @a = x; END"), 1320);
    assert_eq!(code(&mut db, "CREATE PROCEDURE p0() RETURN 1"), 1313);
    assert_eq!(code(&mut db, "CREATE FUNCTION f1() RETURNS INT BEGIN SELECT 1; RETURN 1; END"), 1415);
    assert_eq!(code(&mut db, "CREATE FUNCTION tax(x INT) RETURNS INT RETURN 1"), 1304);
    db.execute("CREATE FUNCTION f2(x INT) RETURNS INT BEGIN IF x > 0 THEN RETURN 1; END IF; END").unwrap();
    assert_eq!(code(&mut db, "SELECT f2(0)"), 1321);
}

#[test]
fn cursors_and_handlers() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    db.execute(
        "CREATE PROCEDURE walk(OUT total INT, OUT nm VARCHAR(100))
         BEGIN
           DECLARE done INT DEFAULT 0;
           DECLARE n VARCHAR(20);
           DECLARE s INT;
           DECLARE cur CURSOR FOR SELECT name, sal FROM emp WHERE sal > total ORDER BY id;
           DECLARE CONTINUE HANDLER FOR NOT FOUND SET done = 1;
           SET total = 0, nm = '';
           OPEN cur;
           rd: LOOP
             FETCH cur INTO n, s;
             IF done THEN LEAVE rd; END IF;
             SET total = total + s, nm = CONCAT(nm, n);
           END LOOP rd;
           CLOSE cur;
         END",
    )
    .unwrap();
    db.execute("CALL walk(@t, @n)").unwrap();
    assert_eq!(rows(&mut db, "SELECT @t, @n"), vec![vec!["1300", "abcd"]]);
    // 具体的なハンドラーが先。EXIT はそのブロックを抜ける。0 行の SELECT ... INTO は NOT FOUND
    db.execute(
        "CREATE PROCEDURE safe_insert(IN i INT, OUT msg VARCHAR(60))
         BEGIN
           DECLARE EXIT HANDLER FOR SQLEXCEPTION SET msg = 'other error';
           DECLARE EXIT HANDLER FOR 1062 SET msg = 'duplicate';
           BEGIN
             DECLARE x INT;
             DECLARE CONTINUE HANDLER FOR NOT FOUND SET msg = 'no row';
             SELECT sal INTO x FROM emp WHERE id = -1;
           END;
           INSERT INTO emp VALUES (i, 'x', 'dev', 1);
           SET msg = CONCAT(msg, ' then ok');
         END",
    )
    .unwrap();
    db.execute("CALL safe_insert(1, @m1)").unwrap();
    db.execute("CALL safe_insert(9, @m2)").unwrap();
    db.execute("CALL safe_insert(NULL, @m3)").unwrap();
    assert_eq!(rows(&mut db, "SELECT @m1, @m2, @m3"), vec![vec!["duplicate", "no row then ok", "other error"]]);
    // 名前を付けた状態・SIGNAL を受け止める
    db.execute(
        "CREATE PROCEDURE named(OUT r VARCHAR(20))
         BEGIN
           DECLARE oops CONDITION FOR SQLSTATE '45001';
           DECLARE CONTINUE HANDLER FOR oops SET r = 'caught';
           SIGNAL SQLSTATE '45001';
         END",
    )
    .unwrap();
    db.execute("CALL named(@r)").unwrap();
    assert_eq!(col(&mut db, "SELECT @r"), vec!["caught"]);
    // カーソルの誤り
    db.execute("CREATE PROCEDURE badc() BEGIN DECLARE x INT; DECLARE c CURSOR FOR SELECT 1; FETCH c INTO x; END").unwrap();
    assert_eq!(code(&mut db, "CALL badc()"), 1326);
    db.execute("CREATE PROCEDURE endc() BEGIN DECLARE x INT; DECLARE c CURSOR FOR SELECT 1 FROM emp WHERE 0; OPEN c; FETCH c INTO x; END").unwrap();
    assert_eq!(code(&mut db, "CALL endc()"), 1329);
}

#[test]
fn recursion_and_definitions() {
    let f = TempFile::new();
    {
        let mut db = Database::open(&f.0).unwrap();
        setup(&mut db);
        db.execute("CREATE PROCEDURE rec(n INT, INOUT acc INT) BEGIN IF n > 0 THEN SET acc = acc + n; CALL rec(n - 1, acc); END IF; END").unwrap();
        db.execute("CREATE FUNCTION fx(x INT) RETURNS INT DETERMINISTIC COMMENT 'ふたつ' RETURN x + 2").unwrap();
    }
    // 開き直しても残る
    let mut db = Database::open(&f.0).unwrap();
    db.execute("SET @a = 0").unwrap();
    // 再帰は max_sp_recursion_depth まで（既定 0）
    assert_eq!(code(&mut db, "CALL rec(3, @a)"), 1456);
    db.execute("SET max_sp_recursion_depth = 10").unwrap();
    db.execute("CALL rec(3, @a)").unwrap();
    assert_eq!(col(&mut db, "SELECT @a"), vec!["6"]);
    assert_eq!(col(&mut db, "SELECT fx(1)"), vec!["3"]);
    assert_eq!(rows(&mut db, "SHOW PROCEDURE STATUS")[0][1..3], ["rec".to_string(), "PROCEDURE".to_string()]);
    assert_eq!(rows(&mut db, "SHOW FUNCTION STATUS LIKE 'f%'")[0][7], "ふたつ");
    assert_eq!(
        rows(&mut db, "SHOW CREATE FUNCTION fx")[0][2],
        "CREATE DEFINER=`root`@`localhost` FUNCTION `fx`(x INT) RETURNS int\n    DETERMINISTIC\n    COMMENT 'ふたつ'\nRETURN x + 2"
    );
    assert_eq!(
        rows(&mut db, "SELECT ROUTINE_NAME, ROUTINE_TYPE, DATA_TYPE, IS_DETERMINISTIC FROM information_schema.ROUTINES ORDER BY 1"),
        vec![vec!["fx", "FUNCTION", "int", "YES"], vec!["rec", "PROCEDURE", "", "NO"]]
    );
    db.execute("DROP FUNCTION fx").unwrap();
    assert_eq!(code(&mut db, "SELECT fx(1)"), 1305);
    db.execute("DROP PROCEDURE IF EXISTS nope").unwrap();
    assert_eq!(rows(&mut db, "SHOW WARNINGS")[0][..2], ["Note".to_string(), "1305".to_string()]);
}

/// プロシージャの中の文は 1 文ずつ：失敗した文だけ取り消し、前の文は残る（MySQL の自動確定と同じ結果）。
/// 中で START TRANSACTION・COMMIT・ROLLBACK・SAVEPOINT・表の形の変更も使える
#[test]
fn procedure_statements_commit_like_mysql() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(20))").unwrap();
    db.execute("CREATE PROCEDURE p_auto() BEGIN INSERT INTO t VALUES (1, 'first'); INSERT INTO t VALUES (1, 'dup'); INSERT INTO t VALUES (2, 'never'); END").unwrap();
    assert_eq!(code(&mut db, "CALL p_auto()"), 1062);
    assert_eq!(col(&mut db, "SELECT v FROM t"), vec!["first"]);
    db.execute(
        "CREATE PROCEDURE p_txn() BEGIN
           START TRANSACTION; INSERT INTO t VALUES (10, 'rolled back'); ROLLBACK;
           START TRANSACTION; INSERT INTO t VALUES (11, 'committed'); SAVEPOINT s1; INSERT INTO t VALUES (12, 'to s1'); ROLLBACK TO s1; COMMIT;
         END",
    )
    .unwrap();
    db.execute(
        "CREATE PROCEDURE p_ddl() BEGIN
           CREATE TABLE tmp_p (a INT);
           INSERT INTO tmp_p VALUES (1), (2);
           INSERT INTO t SELECT 20 + a, 'from tmp' FROM tmp_p;
           DROP TABLE tmp_p;
         END",
    )
    .unwrap();
    db.execute(
        "CREATE PROCEDURE p_handler() BEGIN
           DECLARE CONTINUE HANDLER FOR 1062 INSERT INTO t VALUES (31, 'handled');
           INSERT INTO t VALUES (30, 'ok'), (1, 'dup in middle'), (32, 'after dup');
         END",
    )
    .unwrap();
    db.execute("CALL p_txn()").unwrap();
    db.execute("CALL p_ddl()").unwrap();
    db.execute("CALL p_handler()").unwrap();
    assert_eq!(col(&mut db, "SELECT id FROM t ORDER BY id"), vec!["1", "11", "21", "22", "31"]);
    assert!(col(&mut db, "SHOW TABLES").iter().all(|t| t != "tmp_p"));
    // トランザクションの中で CALL した失敗は、その文だけ取り消す（トランザクションは続く）
    db.execute("BEGIN").unwrap();
    assert_eq!(code(&mut db, "CALL p_auto()"), 1062);
    db.execute("ROLLBACK").unwrap();
    assert_eq!(col(&mut db, "SELECT COUNT(*) FROM t"), vec!["5"]);
    // トリガーの中から呼んだプロシージャでは確定できない
    db.execute("CREATE TABLE z (a INT)").unwrap();
    db.execute("CREATE PROCEDURE p_commit() COMMIT").unwrap();
    db.execute("CREATE TRIGGER z_bi BEFORE INSERT ON z FOR EACH ROW CALL p_commit()").unwrap();
    assert_eq!(code(&mut db, "INSERT INTO z VALUES (1)"), 1422);
}

#[test]
fn sql_prepare_execute_deallocate() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    setup(&mut db);
    db.execute("PREPARE p FROM 'SELECT name FROM emp WHERE sal > ? ORDER BY id LIMIT ?'; SET @s = 300, @n = 1").unwrap();
    assert_eq!(col(&mut db, "EXECUTE p USING @s, @n"), ["b"]);
    assert_eq!(code(&mut db, "EXECUTE p USING @s"), 1210);
    db.execute("SET @q = 'UPDATE emp SET sal = sal + ? WHERE id = 1'; PREPARE u FROM @q; SET @d = 5; EXECUTE u USING @d").unwrap();
    assert_eq!(col(&mut db, "SELECT sal FROM emp WHERE id = 1"), ["305"]);
    db.execute("DEALLOCATE PREPARE u").unwrap();
    assert_eq!(code(&mut db, "EXECUTE u USING @d"), 1243);
    assert_eq!(code(&mut db, "DROP PREPARE u"), 1243);
    // プロシージャの中の動的 SQL（変数からも @変数からも）
    db.execute(
        "CREATE PROCEDURE cnt(IN tbl VARCHAR(10), IN d VARCHAR(10))
         BEGIN
           DECLARE q VARCHAR(100);
           SET q = CONCAT('SELECT COUNT(*) FROM ', tbl, ' WHERE dept = ?');
           SET @dd = d;
           PREPARE st FROM q;
           EXECUTE st USING @dd;
           DEALLOCATE PREPARE st;
         END",
    )
    .unwrap();
    match db.execute("CALL cnt('emp', 'ops')").unwrap().pop().unwrap() {
        Output::Results(v) => assert!(matches!(&v[0], Output::Rows { rows, .. } if rows[0][0].to_string() == "2"), "{v:?}"),
        o => panic!("{o:?}"),
    }
}

/// WHERE の EXISTS と SELECT の列の値 1 つのサブクエリを同時に使う（プリペアドでも）。
/// 前は、式の写しを捨てた跡に別のサブクエリが入ると、結果の使い回しで取り違えていた
#[test]
fn scalar_and_exists_subqueries_are_not_mixed_up() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE u (id INT PRIMARY KEY, name VARCHAR(10));
         CREATE TABLE m (id INT PRIMARY KEY, user_id INT, hidden_at DATETIME NULL, created_at DATETIME);
         INSERT INTO u VALUES (1,'a'),(2,'b'),(3,'c');
         INSERT INTO m VALUES (1,1,NULL,'2026-12-01'),(2,2,NULL,'2026-12-02'),(3,2,NULL,'2026-12-05');
         SET @a = 3, @b = '2026-10-11 13:55:51'",
    )
    .unwrap();
    let q = "SELECT u.*, (SELECT MAX(m.created_at) FROM m WHERE u.id = m.user_id) AS mx FROM u \
             WHERE id NOT IN (?) AND EXISTS (SELECT * FROM m WHERE u.id = m.user_id AND hidden_at IS NULL AND created_at >= ?) \
             ORDER BY mx DESC LIMIT 10";
    db.execute(&format!("PREPARE s FROM \"{q}\"")).unwrap();
    let want = vec![vec!["2", "b", "2026-12-05 00:00:00"], vec!["1", "a", "2026-12-01 00:00:00"]];
    for _ in 0..20 {
        assert_eq!(rows(&mut db, "EXECUTE s USING @a, @b"), want);
        let lit = q.replacen('?', "3", 1).replacen('?', "'2026-10-11 13:55:51'", 1);
        assert_eq!(rows(&mut db, &lit), want);
    }
}
