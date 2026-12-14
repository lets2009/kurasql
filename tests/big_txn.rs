//! 大きな書き換え：確定していない変更がメモリの上限を超えると、一時ファイル（<データファイル>-spill）に逃がし、
//! 確定では WAL も本体も少しずつ書く。上限をとても小さくした DB と、ふつうの DB で同じことをして、結果が同じかを見る
use kurasql::{Database, Output};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("kurasql-big-{}-{}.hdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let t = TempFile(p);
        t.clean();
        t
    }
    fn side(&self, s: &str) -> PathBuf {
        PathBuf::from(format!("{}{s}", self.0.display()))
    }
    fn clean(&self) {
        for s in ["", "-wal", "-wal2", "-dblwr", "-seq", "-spill", "-lock"] {
            let _ = std::fs::remove_file(self.side(s));
        }
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        self.clean();
    }
}

/// 表の中身を全部、文字にする（比べる用）
fn dump(db: &mut Database) -> Vec<String> {
    let mut out = Vec::new();
    let tables: Vec<String> = match db.execute("SHOW TABLES").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows.into_iter().map(|r| r[0].to_string()).collect(),
        o => panic!("{o:?}"),
    };
    for t in tables {
        for q in [format!("SELECT * FROM {t} ORDER BY 1"), format!("SELECT COUNT(*) FROM {t} ALL VERSIONS"), format!("SHOW CREATE TABLE {t}")] {
            match db.execute(&q) {
                Ok(mut o) => match o.pop().unwrap() {
                    Output::Rows { rows, .. } => {
                        for r in rows {
                            out.push(format!("{t}: {}", r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")));
                        }
                    }
                    o => out.push(format!("{o:?}")),
                },
                Err(e) => out.push(format!("{q}: {e}")),
            }
        }
    }
    out
}

/// 同じ文を流して、結果（成功・エラー）を並べる
fn run(db: &mut Database, sqls: &[String]) -> Vec<String> {
    sqls.iter()
        .map(|q| match db.execute(q) {
            Ok(o) => format!("ok {:?}", o.last().map(|x| match x {
                Output::Affected(n) => n.to_string(),
                Output::Rows { rows, .. } => format!("{} rows", rows.len()),
                _ => String::new(),
            })),
            // どの行で先にぶつかるかは処理の順番で変わる（MySQL も同じ）ので、エラーの文の中の数字は比べない
            Err(e) => format!("err {}", e.to_string().chars().map(|c| if c.is_ascii_digit() { '#' } else { c }).collect::<String>()),
        })
        .collect()
}

fn workload() -> Vec<String> {
    let mut v: Vec<String> = vec![
        "CREATE TABLE p (id INT PRIMARY KEY, name VARCHAR(40) UNIQUE)".into(),
        "CREATE TABLE c (id INT PRIMARY KEY, pid INT, body TEXT, n INT, KEY (n), FOREIGN KEY (pid) REFERENCES p (id) ON DELETE CASCADE)".into(),
        "CREATE TABLE log (id INT AUTO_INCREMENT PRIMARY KEY, msg VARCHAR(100))".into(),
        "CREATE TRIGGER c_au AFTER UPDATE ON c FOR EACH ROW BEGIN IF NEW.n % 97 = 0 THEN INSERT INTO log (msg) VALUES (CONCAT('n=', NEW.n)); END IF; END".into(),
    ];
    // 大きなトランザクション：親 200・子 3000 行
    v.push("BEGIN".into());
    for i in 0..200 {
        v.push(format!("INSERT INTO p VALUES ({i}, 'p{i}')"));
    }
    for b in 0..30 {
        let vals: Vec<String> = (0..100).map(|k| {
            let i = b * 100 + k;
            format!("({i}, {}, '{}', {})", i % 200, "あ".repeat(50 + i % 40), i)
        }).collect();
        v.push(format!("INSERT INTO c VALUES {}", vals.join(",")));
    }
    v.push("COMMIT".into());
    // 1 文で全部書き換え（トリガーつき）・重複で失敗する文（文の取り消し）・続けて成功
    v.push("UPDATE c SET body = CONCAT(body, 'x'), n = n + 1".into());
    v.push("BEGIN".into());
    v.push("UPDATE c SET n = n * 2 WHERE id < 2000".into());
    v.push("INSERT INTO p VALUES (5, 'dup')".into()); // 失敗（文だけ取り消す）
    v.push("UPDATE p SET name = 'p1' WHERE id = 2".into()); // UNIQUE で失敗
    v.push("INSERT IGNORE INTO p VALUES (300, 'p300'), (301, 'p1'), (302, 'p302')".into());
    v.push("DELETE FROM p WHERE id % 3 = 0".into()); // 子もまとめて消える
    v.push("SAVEPOINT s1".into());
    v.push("UPDATE c SET body = 'savepoint' WHERE id % 2 = 0".into());
    v.push("ROLLBACK TO SAVEPOINT s1".into());
    v.push("UPDATE c SET body = REPEAT('z', 300) WHERE id % 5 = 0".into());
    v.push("COMMIT".into());
    // 大きなトランザクションの取り消し
    v.push("BEGIN".into());
    v.push("UPDATE c SET body = 'gone'".into());
    v.push("DELETE FROM p".into());
    v.push("ROLLBACK".into());
    // 際どい形：IGNORE で一部だけ失敗・RESTRICT で消せない行・主キーの書き換え
    v.push("CREATE TABLE r (id INT PRIMARY KEY, pid INT, FOREIGN KEY (pid) REFERENCES p (id))".into());
    v.push("INSERT INTO r SELECT id, id FROM p WHERE id % 10 = 1".into());
    v.push("UPDATE IGNORE p SET name = 'p7' WHERE id > 100".into());
    v.push("DELETE IGNORE FROM p WHERE id < 150".into());
    v.push("UPDATE c SET id = id + 1".into());
    v.push("UPDATE c SET id = id + 100000 WHERE id % 2 = 1".into());
    v.push("UPDATE c SET n = NULL WHERE n > 1000000".into());
    v.push("DELETE FROM c WHERE body LIKE '%z%'".into());
    // 表の形を変える（作り直し）・索引を足す
    v.push("ALTER TABLE c ADD COLUMN extra VARCHAR(20) DEFAULT 'e'".into());
    v.push("CREATE INDEX c_body ON c (body(20))".into());
    v.push("DELETE FROM c WHERE n % 7 = 0".into());
    v.push("OPTIMIZE TABLE c".into());
    v
}

#[test]
fn spilled_transactions_match_normal_ones() {
    let (fa, fb) = (TempFile::new(), TempFile::new());
    let mut a = Database::open(&fa.0).unwrap();
    let mut b = Database::open(&fb.0).unwrap();
    // b は確定していない変更を 8 ページ（32KB）までしかメモリに置かない（ほぼ全部が一時ファイルと大きな確定を通る）
    b.set_txn_mem_max(8);
    // a は UPDATE・DELETE を全部先に集める（今までの流れ）、b は 50 行より多ければ少しずつ
    a.set_chunk_min(usize::MAX);
    b.set_chunk_min(50);
    let w = workload();
    let ra = run(&mut a, &w);
    let rb = run(&mut b, &w);
    for (i, (x, y)) in ra.iter().zip(&rb).enumerate() {
        assert_eq!(x, y, "{}", w[i]);
    }
    let (da, db_) = (dump(&mut a), dump(&mut b));
    assert_eq!(da.len(), db_.len());
    for (x, y) in da.iter().zip(&db_) {
        assert_eq!(x, y);
    }
    // 一時ファイルと大きな確定を本当に通ったか
    let status = |db: &mut Database, name: &str| -> u64 {
        match db.execute(&format!("SHOW STATUS LIKE '{name}'")).unwrap().pop().unwrap() {
            Output::Rows { rows, .. } => rows[0][1].to_string().parse().unwrap(),
            o => panic!("{o:?}"),
        }
    };
    assert!(status(&mut b, "Kurasql_spilled_pages") > 1000);
    assert!(status(&mut b, "Kurasql_big_commits") > 5);
    // 確定・取り消しの後は一時ファイルが残らない
    assert!(!fb.side("-spill").exists());
    // 開き直しても同じ
    drop(b);
    let mut b = Database::open(&fb.0).unwrap();
    assert_eq!(dump(&mut b), da);
}

#[test]
fn big_commit_survives_a_crash() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.set_txn_mem_max(8);
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT, k INT, KEY (k))").unwrap();
    db.execute("INSERT INTO t VALUES (0, 'start', 0)").unwrap();
    db.checkpoint().unwrap();
    let snapshot = std::fs::read(&f.0).unwrap();
    db.execute("BEGIN").unwrap();
    for b in 0..20 {
        let vals: Vec<String> = (1..=100).map(|k| format!("({}, '{}', {})", b * 100 + k, "v".repeat(200), k)).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    }
    db.execute("UPDATE t SET k = k + 1000 WHERE id % 2 = 0").unwrap();
    db.execute("COMMIT").unwrap();
    let want = dump(&mut db);
    db.simulate_crash();
    // 本体への書き込みが届いていなかったことにする（WAL から戻す）
    std::fs::write(&f.0, &snapshot).unwrap();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(dump(&mut db), want);
    // もう一度大きく書き換えて、今度はそのまま落ちる（本体には書いてある）
    db.set_txn_mem_max(8);
    db.execute("UPDATE t SET v = 'after'").unwrap();
    let want = dump(&mut db);
    db.simulate_crash();
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(dump(&mut db), want);
}

#[test]
fn big_transaction_rollback_leaves_nothing() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.set_txn_mem_max(8);
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)").unwrap();
    db.execute("INSERT INTO t VALUES (1, 'keep')").unwrap();
    let before = dump(&mut db);
    db.execute("BEGIN").unwrap();
    for b in 0..20 {
        let vals: Vec<String> = (0..100).map(|k| format!("({}, '{}')", 10 + b * 100 + k, "w".repeat(300))).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    }
    assert!(f.side("-spill").exists(), "上限が小さいので一時ファイルを使うはず");
    db.execute("ROLLBACK").unwrap();
    assert!(!f.side("-spill").exists());
    assert_eq!(dump(&mut db), before);
}

/// 読む時点を決めたトランザクションの中の集計（読みながら集計する経路）：ほかの接続が後から変えても、見る時点の値
#[test]
fn snapshot_aggregates_stream_old_versions() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE s (id INT PRIMARY KEY, g INT, v INT, body TEXT, KEY (g), FULLTEXT (body))").unwrap();
    let vals: Vec<String> = (1..=500).map(|i| format!("({i}, {}, {i}, '本文 {i}')", i % 5)).collect();
    db.execute(&format!("INSERT INTO s VALUES {}", vals.join(","))).unwrap();
    let qs = [
        "SELECT COUNT(*), SUM(v) FROM s",
        "SELECT g, COUNT(*), SUM(v) FROM s GROUP BY g ORDER BY g",
        "SELECT COUNT(*) FROM s WHERE id > 100",
        "SELECT SUM(v) FROM s WHERE g = 3",
        "SELECT MAX(v), MIN(v) FROM s WHERE v BETWEEN 10 AND 400",
    ];
    let snap = |db: &mut Database| -> Vec<Vec<String>> {
        qs.iter()
            .map(|q| match db.execute(q).unwrap().pop().unwrap() {
                Output::Rows { rows, .. } => rows.into_iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect(),
                o => panic!("{o:?}"),
            })
            .collect()
    };
    let before = snap(&mut db);
    let mut other = kurasql::Session::default();
    std::mem::swap(&mut db.session, &mut other);
    db.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ; START TRANSACTION WITH CONSISTENT SNAPSHOT").unwrap();
    assert_eq!(snap(&mut db), before);
    std::mem::swap(&mut db.session, &mut other);
    // ほかの接続：書き換え・足す・消す（索引の値も変える）
    db.execute("UPDATE s SET v = v * 10, g = g + 1 WHERE id % 3 = 0").unwrap();
    db.execute("INSERT INTO s VALUES (1001, 3, 7, 'new'), (1002, 9, 8, 'new')").unwrap();
    db.execute("DELETE FROM s WHERE id BETWEEN 200 AND 260").unwrap();
    let after = snap(&mut db);
    assert_ne!(after, before);
    // 見る時点を決めた接続：前の値のまま
    std::mem::swap(&mut db.session, &mut other);
    assert_eq!(snap(&mut db), before);
    db.execute("COMMIT").unwrap();
    assert_eq!(snap(&mut db), after);
}

/// 消してから VACUUM すると、ファイルが縮む（大きな確定の経路でも）
#[test]
fn vacuum_shrinks_file_even_with_big_commits() {
    for small in [false, true] {
        let f = TempFile::new();
        let mut db = Database::open(&f.0).unwrap();
        if small {
            db.set_txn_mem_max(8);
        }
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(1000), k INT, KEY (k)) HISTORY = OFF; CREATE TABLE u (id INT PRIMARY KEY, v VARCHAR(1000)) HISTORY = OFF").unwrap();
        let x = "x".repeat(900);
        // 50 回に分けて入れる（確定のたびに変更の通知の記録も増え、その置き場がファイルの終わりにできる）
        for b in 0..50 {
            let vals: Vec<String> = (b * 1000..b * 1000 + 1000).map(|i| format!("({i}, '{x}', {})", i % 100)).collect();
            db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
        }
        let vals: Vec<String> = (0..1000).map(|i| format!("({i}, '{x}')")).collect();
        db.execute(&format!("INSERT INTO u VALUES {}", vals.join(","))).unwrap();
        let full = db.page_count();
        db.execute("DELETE FROM t WHERE id % 10 <> 0").unwrap();
        db.execute("VACUUM").unwrap();
        let after = db.page_count();
        db.checkpoint().unwrap();
        let len = std::fs::metadata(&f.0).unwrap().len();
        eprintln!("small={small}: ページ {full} → {after}、ファイル {len}");
        // 残るのは 1 割の行と u だけ（変更の通知の置き場・カタログも前の方へ移して、終わりを切り詰める）
        assert!(after * 5 < full, "small={small}: {full} → {after}");
        assert!(len <= after as u64 * 4096 + 4096, "small={small}: ファイル {len} ページ {after}");
        assert_eq!(dump(&mut db).len(), dump(&mut db).len());
    }
}

/// 大きな確定で広げた WAL は、使い終わったら元の大きさに戻る
#[test]
fn wal_shrinks_back_after_big_commit() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.set_checkpoint_bytes(1 << 20);
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, v TEXT)").unwrap();
    db.execute("BEGIN").unwrap();
    for b in 0..20 {
        let vals: Vec<String> = (b * 500..b * 500 + 500).map(|i| format!("({i}, '{}')", "w".repeat(900))).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(","))).unwrap();
    }
    db.execute("COMMIT").unwrap();
    let big = std::fs::metadata(f.side("-wal")).unwrap().len().max(std::fs::metadata(f.side("-wal2")).unwrap().len());
    assert!(big > 4 << 20, "大きな確定で WAL が広がるはず {big}");
    // 小さな確定を重ねて WAL を何度か切り替える
    for i in 0..200 {
        db.execute(&format!("UPDATE t SET v = '{}' WHERE id = {i}", "z".repeat(800))).unwrap();
    }
    db.checkpoint().unwrap();
    let w1 = std::fs::metadata(f.side("-wal")).unwrap().len();
    let w2 = std::fs::metadata(f.side("-wal2")).unwrap().len();
    assert!(w1.min(w2) <= 2 << 20 && w1.max(w2) <= big, "WAL {w1} / {w2}（大きな確定のとき {big}）");
}
