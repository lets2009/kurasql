//! MySQL の通信方式のテスト（小さなクライアントを自前で書いて確かめる）
use kurasql::server::{serve, ServerConfig};
use kurasql::Database;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

static N: AtomicUsize = AtomicUsize::new(0);

fn start(password: &str, lock_wait: Duration) -> (u16, PathBuf) {
    start_with(ServerConfig { user: "root".into(), password: password.into(), quiet: true, lock_wait, ..Default::default() })
}

fn start_with(cfg: ServerConfig) -> (u16, PathBuf) {
    let dir = std::env::temp_dir().join(format!("kurasql-srv-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::open(dir.join("app.hdb")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || serve(listener, db, cfg));
    (port, dir)
}

fn sha256(d: &[u8]) -> Vec<u8> {
    // テスト側は外部の道具を使わずに、OS の shasum で計算する
    let mut c = std::process::Command::new("shasum")
        .args(["-a", "256"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(d).unwrap();
    let out = c.wait_with_output().unwrap();
    let h = String::from_utf8(out.stdout).unwrap();
    (0..32).map(|i| u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).unwrap()).collect()
}

/// 最小限の MySQL クライアント
struct Client {
    s: TcpStream,
    seq: u8,
}

#[derive(Debug)]
enum Reply {
    Ok {
        affected: u64,
        insert_id: u64,
        #[allow(dead_code)]
        info: String,
    },
    Err {
        code: u16,
        #[allow(dead_code)]
        msg: String,
    },
    Rows { columns: Vec<String>, rows: Vec<Vec<Option<String>>> },
}

fn lenenc(b: &[u8], p: &mut usize) -> u64 {
    let f = b[*p];
    *p += 1;
    match f {
        0xfc => {
            let v = u16::from_le_bytes([b[*p], b[*p + 1]]) as u64;
            *p += 2;
            v
        }
        0xfd => {
            let v = u32::from_le_bytes([b[*p], b[*p + 1], b[*p + 2], 0]) as u64;
            *p += 3;
            v
        }
        0xfe => {
            let v = u64::from_le_bytes(b[*p..*p + 8].try_into().unwrap());
            *p += 8;
            v
        }
        n => n as u64,
    }
}

fn lenenc_str(b: &[u8], p: &mut usize) -> String {
    let n = lenenc(b, p) as usize;
    let s = String::from_utf8_lossy(&b[*p..*p + n]).to_string();
    *p += n;
    s
}

impl Client {
    fn connect(port: u16, user: &str, password: &str, db: &str) -> Result<Client, (u16, String)> {
        let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let mut c = Client { s, seq: 0 };
        let hs = c.read();
        // 挨拶からスクランブル（20 バイト）を取り出す
        let mut p = 1;
        while hs[p] != 0 {
            p += 1;
        }
        p += 1 + 4;
        let mut scramble = hs[p..p + 8].to_vec();
        p += 8 + 1 + 2 + 1 + 2 + 2 + 1 + 10;
        scramble.extend_from_slice(&hs[p..p + 12]);
        let auth = if password.is_empty() {
            vec![]
        } else {
            let h1 = sha256(password.as_bytes());
            let mut m = sha256(&h1);
            m.extend_from_slice(&scramble);
            h1.iter().zip(sha256(&m)).map(|(a, b)| a ^ b).collect()
        };
        let caps: u32 = 1 | 4 | 8 | 128 | 512 | 8192 | 32768 | (1 << 16) | (1 << 17) | (1 << 19) | (1 << 21);
        let mut b = caps.to_le_bytes().to_vec();
        b.extend_from_slice(&(16u32 << 20).to_le_bytes());
        b.push(255);
        b.extend_from_slice(&[0; 23]);
        b.extend_from_slice(user.as_bytes());
        b.push(0);
        b.push(auth.len() as u8);
        b.extend_from_slice(&auth);
        b.extend_from_slice(db.as_bytes());
        b.push(0);
        b.extend_from_slice(b"caching_sha2_password\0");
        c.write(&b);
        loop {
            let r = c.read();
            match r[0] {
                0x00 => return Ok(c),
                0x01 => continue, // 速い照合で通った
                0xff => return Err((u16::from_le_bytes([r[1], r[2]]), String::from_utf8_lossy(&r[9..]).to_string())),
                x => panic!("思わぬ返事 {x:#x}"),
            }
        }
    }

    /// 16MB を超える返事は、いくつかのパケットに分かれて届く
    fn read(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let mut h = [0u8; 4];
            self.s.read_exact(&mut h).unwrap();
            let n = u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize;
            self.seq = h[3].wrapping_add(1);
            let start = out.len();
            out.resize(start + n, 0);
            self.s.read_exact(&mut out[start..]).unwrap();
            if n < 0xFFFFFF {
                return out;
            }
        }
    }

    fn write(&mut self, b: &[u8]) {
        let mut rest = b;
        loop {
            let n = rest.len().min(0xFFFFFF);
            let mut h = (n as u32).to_le_bytes();
            h[3] = self.seq;
            self.seq = self.seq.wrapping_add(1);
            self.s.write_all(&h).unwrap();
            self.s.write_all(&rest[..n]).unwrap();
            rest = &rest[n..];
            if n < 0xFFFFFF {
                return;
            }
        }
    }

    /// 返事を 1 つ読む。続きがあるか（SERVER_MORE_RESULTS_EXISTS）も返す
    fn reply(&mut self) -> (Reply, bool) {
        let r = self.read();
        match r[0] {
            0x00 => {
                let mut p = 1;
                let affected = lenenc(&r, &mut p);
                let insert_id = lenenc(&r, &mut p);
                let st = u16::from_le_bytes([r[p], r[p + 1]]);
                // 状態 2 バイト・警告の数 2 バイトの後は、文の情報（長さつき）
                p += 4;
                let info = if p < r.len() { lenenc_str(&r, &mut p) } else { String::new() };
                (Reply::Ok { affected, insert_id, info }, st & 8 != 0)
            }
            0xff => (Reply::Err { code: u16::from_le_bytes([r[1], r[2]]), msg: String::from_utf8_lossy(&r[9..]).to_string() }, false),
            _ => {
                let mut p = 0;
                let n = lenenc(&r, &mut p) as usize;
                let mut columns = Vec::new();
                for _ in 0..n {
                    let d = self.read();
                    let mut p = 0;
                    for _ in 0..4 {
                        lenenc_str(&d, &mut p);
                    }
                    columns.push(lenenc_str(&d, &mut p));
                }
                assert_eq!(self.read()[0], 0xfe);
                let mut rows = Vec::new();
                loop {
                    let d = self.read();
                    if d[0] == 0xfe && d.len() < 9 {
                        let st = u16::from_le_bytes([d[3], d[4]]);
                        return (Reply::Rows { columns, rows }, st & 8 != 0);
                    }
                    let mut p = 0;
                    let mut row = Vec::new();
                    for _ in 0..n {
                        if d[p] == 0xfb {
                            p += 1;
                            row.push(None);
                        } else {
                            row.push(Some(lenenc_str(&d, &mut p)));
                        }
                    }
                    rows.push(row);
                }
            }
        }
    }

    fn query(&mut self, sql: &str) -> Vec<Reply> {
        self.seq = 0;
        let mut b = vec![0x03];
        b.extend_from_slice(sql.as_bytes());
        self.write(&b);
        let mut out = Vec::new();
        loop {
            let (r, more) = self.reply();
            out.push(r);
            if !more {
                return out;
            }
        }
    }

    /// UTF-8 ではないバイトを含む文を送る（mysqldump の _binary '...'）
    fn query_raw(&mut self, sql: &[u8]) -> Reply {
        self.seq = 0;
        let mut b = vec![0x03];
        b.extend_from_slice(sql);
        self.write(&b);
        self.reply().0
    }

    fn one(&mut self, sql: &str) -> Reply {
        self.query(sql).pop().unwrap()
    }

    fn value(&mut self, sql: &str) -> Option<String> {
        match self.one(sql) {
            Reply::Rows { rows, .. } => rows[0][0].clone(),
            r => panic!("{sql} → {r:?}"),
        }
    }
}

#[test]
fn login_query_and_errors() {
    let (port, dir) = start("himitsu", Duration::from_secs(5));
    // パスワード違い・データベース違い
    assert_eq!(Client::connect(port, "root", "chigau", "app").err().unwrap().0, 1045);
    assert_eq!(Client::connect(port, "admin", "himitsu", "app").err().unwrap().0, 1045);
    assert_eq!(Client::connect(port, "root", "himitsu", "other").err().unwrap().0, 1049);
    let mut c = Client::connect(port, "root", "himitsu", "app").unwrap();
    assert!(c.value("SELECT VERSION()").unwrap().contains("kurasql"));
    assert!(matches!(c.one("CREATE TABLE t (id INT AUTO_INCREMENT PRIMARY KEY, name VARCHAR(20) UNIQUE, n INT)"), Reply::Ok { .. }));
    match c.one("INSERT INTO t (name, n) VALUES ('a', 1), ('b', NULL)") {
        Reply::Ok { affected, insert_id, .. } => assert_eq!((affected, insert_id), (2, 1)),
        r => panic!("{r:?}"),
    }
    match c.one("SELECT id, name, n FROM t ORDER BY id") {
        Reply::Rows { columns, rows } => {
            assert_eq!(columns, vec!["id", "name", "n"]);
            assert_eq!(rows, vec![vec![Some("1".into()), Some("a".into()), Some("1".into())], vec![Some("2".into()), Some("b".into()), None]]);
        }
        r => panic!("{r:?}"),
    }
    // MySQL と同じエラー番号
    let codes: Vec<u16> = [
        "INSERT INTO t (name) VALUES ('A')",
        "SELECT * FROM nai",
        "SELEC 1",
        "SELECT nai FROM t",
        "CREATE TABLE t (x INT)",
        "SELECT @@nai",
    ]
    .iter()
    .map(|q| match c.one(q) {
        Reply::Err { code, .. } => code,
        r => panic!("{q} → {r:?}"),
    })
    .collect();
    assert_eq!(codes, vec![1062, 1146, 1064, 1054, 1050, 1193]);
    // 複数の文（途中でエラーならそこで止まる）
    let rs = c.query("SELECT 1; SELECT 2; SELECT nai FROM t; SELECT 4");
    assert_eq!(rs.len(), 3);
    assert!(matches!(rs[2], Reply::Err { code: 1054, .. }));
    // 日本語
    c.one("INSERT INTO t (name) VALUES ('日本語の名前')");
    // 上の重複キーの失敗で番号 3 は使ったので 4（MySQL と同じ）
    assert_eq!(c.value("SELECT name FROM t WHERE id = 4").unwrap(), "日本語の名前");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn many_readers_while_writing() {
    let (port, dir) = start("", Duration::from_secs(10));
    let mut w = Client::connect(port, "root", "", "app").unwrap();
    w.one("CREATE TABLE t (id INT PRIMARY KEY, v INT); BEGIN");
    for c in 0..20 {
        let vals: Vec<String> = (0..500).map(|i| format!("({}, {})", c * 500 + i, i % 10)).collect();
        w.one(&format!("INSERT INTO t VALUES {}", vals.join(",")));
    }
    w.one("COMMIT");
    // 書き込み側が長いトランザクションの途中でも、8 本の接続が同時に読み続けられる
    w.one("BEGIN");
    w.one("UPDATE t SET v = v + 100 WHERE id < 5000");
    let start = std::time::Instant::now();
    let handles: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(move || {
                let mut r = Client::connect(port, "root", "", "app").unwrap();
                let mut sums = Vec::new();
                for _ in 0..20 {
                    sums.push(r.value("SELECT SUM(v) FROM t").unwrap());
                }
                sums
            })
        })
        .collect();
    for h in handles {
        // 読む側には確定済みの値（10000 行 × 平均 4.5 = 45000）だけが見える
        assert!(h.join().unwrap().iter().all(|s| s == "45000"));
    }
    assert!(start.elapsed() < Duration::from_secs(10), "読み取りが待たされています: {:?}", start.elapsed());
    w.one("COMMIT");
    let mut r = Client::connect(port, "root", "", "app").unwrap();
    assert_eq!(r.value("SELECT SUM(v) FROM t").unwrap(), "545000");
    // 確定の最中に読んでも、半端な状態は見えない（書き込みと読み取りを同時に繰り返す）
    let reader = std::thread::spawn(move || {
        let mut r = Client::connect(port, "root", "", "app").unwrap();
        (0..200).map(|_| r.value("SELECT SUM(v) FROM t").unwrap()).collect::<Vec<_>>()
    });
    for i in 0..50 {
        w.query(&format!("BEGIN; UPDATE t SET v = v + 1 WHERE id = {i}; UPDATE t SET v = v - 1 WHERE id = {}; COMMIT", 9999 - i));
    }
    for c in reader.join().unwrap() {
        assert_eq!(c, "545000");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn sessions_are_separate_and_transactions_wait() {
    let (port, dir) = start("", Duration::from_millis(800));
    let mut a = Client::connect(port, "root", "", "app").unwrap();
    let mut b = Client::connect(port, "root", "", "").unwrap();
    a.one("CREATE TABLE t (x INT); INSERT INTO t VALUES (1)");
    // 変数は接続ごと
    a.one("SET @v = 'A'");
    b.one("SET @v = 'B'");
    assert_eq!(a.value("SELECT @v").unwrap(), "A");
    assert_eq!(b.value("SELECT @v").unwrap(), "B");
    // A のトランザクションの間も、B の SELECT は待たずに確定済みの値を読む
    a.one("BEGIN");
    a.one("UPDATE t SET x = 2");
    assert_eq!(b.value("SELECT x FROM t").unwrap(), "1");
    assert_eq!(a.value("SELECT x FROM t").unwrap(), "2");
    // B の書き込みは待ち、時間を過ぎたら 1205。FOR UPDATE も書き込みと同じく待つ
    assert!(matches!(b.one("UPDATE t SET x = 9"), Reply::Err { code: 1205, .. }));
    assert!(matches!(b.one("SELECT x FROM t FOR UPDATE"), Reply::Err { code: 1205, .. }));
    // A が確定すると B にも見える
    a.one("COMMIT");
    assert_eq!(b.value("SELECT x FROM t").unwrap(), "2");
    // A が確定しないまま切れたら取り消して、B は進める
    a.one("BEGIN; UPDATE t SET x = 3");
    drop(a);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(b.value("SELECT x FROM t").unwrap(), "2");
    // autocommit = 0 でも同じ
    let mut c = Client::connect(port, "root", "", "app").unwrap();
    c.one("SET autocommit = 0");
    c.one("UPDATE t SET x = 4");
    assert_eq!(b.value("SELECT x FROM t").unwrap(), "2");
    assert!(matches!(b.one("DELETE FROM t"), Reply::Err { code: 1205, .. }));
    c.one("COMMIT");
    assert_eq!(b.value("SELECT x FROM t").unwrap(), "4");
    let _ = std::fs::remove_dir_all(dir);
}

fn err_code(r: Reply) -> u16 {
    match r {
        Reply::Err { code, .. } => code,
        r => panic!("エラーになるはずでした: {r:?}"),
    }
}

#[test]
fn users_and_privileges() {
    let (port, dir) = start("root-pw", Duration::from_secs(5));
    let mut root = Client::connect(port, "root", "root-pw", "app").unwrap();
    root.query("CREATE TABLE 商品 (id INT PRIMARY KEY, 価格 INT); CREATE TABLE 給与 (id INT PRIMARY KEY, 額 INT);
                INSERT INTO 商品 VALUES (1, 100); INSERT INTO 給与 VALUES (1, 300000)");
    assert!(matches!(root.one("CREATE USER 'web'@'%' IDENTIFIED BY 'web-pw', 'ro'@'localhost' IDENTIFIED BY 'ro-pw'"), Reply::Ok { .. }));
    assert!(matches!(root.one("CREATE USER 'web'@'%' IDENTIFIED BY 'x'"), Reply::Err { .. }));
    assert!(matches!(root.one("CREATE USER IF NOT EXISTS 'web'@'%' IDENTIFIED BY 'x'"), Reply::Ok { .. }));
    root.one("GRANT SELECT, INSERT, UPDATE ON app.商品 TO 'web'@'%'");
    root.one("GRANT SELECT ON app.* TO 'ro'@'localhost'");
    // パスワード違い・いないユーザー
    assert_eq!(Client::connect(port, "web", "chigau", "app").err().unwrap().0, 1045);
    assert_eq!(Client::connect(port, "nobody", "x", "app").err().unwrap().0, 1045);
    let mut web = Client::connect(port, "web", "web-pw", "app").unwrap();
    assert_eq!(web.value("SELECT CURRENT_USER()").unwrap(), "web@%");
    assert_eq!(web.value("SELECT 価格 FROM 商品 WHERE id = 1").unwrap(), "100");
    assert!(matches!(web.one("UPDATE 商品 SET 価格 = 120"), Reply::Ok { .. }));
    assert_eq!(err_code(web.one("DELETE FROM 商品")), 1142);
    assert_eq!(err_code(web.one("SELECT * FROM 給与")), 1142);
    assert_eq!(err_code(web.one("SELECT * FROM 商品 WHERE id IN (SELECT id FROM 給与)")), 1142);
    assert_eq!(err_code(web.one("DROP TABLE 商品")), 1142);
    assert_eq!(err_code(web.one("CREATE USER 'x'@'%'")), 1227);
    // 見えるのは権限のある表だけ
    match web.one("SHOW TABLES") {
        Reply::Rows { rows, .. } => assert_eq!(rows, vec![vec![Some("商品".to_string())]]),
        r => panic!("{r:?}"),
    }
    assert_eq!(web.value("SELECT COUNT(*) FROM information_schema.tables").unwrap(), "1");
    // 読み取り専用のユーザー
    let mut ro = Client::connect(port, "ro", "ro-pw", "app").unwrap();
    assert_eq!(ro.value("SELECT 額 FROM 給与").unwrap(), "300000");
    assert_eq!(err_code(ro.one("INSERT INTO 給与 VALUES (2, 1)")), 1142);
    match ro.one("SHOW GRANTS") {
        Reply::Rows { rows, .. } => {
            let g: Vec<String> = rows.into_iter().map(|r| r[0].clone().unwrap()).collect();
            assert_eq!(g, vec!["GRANT USAGE ON *.* TO `ro`@`localhost`", "GRANT SELECT ON `app`.* TO `ro`@`localhost`"]);
        }
        r => panic!("{r:?}"),
    }
    // 自分のパスワードは変えられる
    assert!(matches!(ro.one("SET PASSWORD = 'new-pw'"), Reply::Ok { .. }));
    assert!(Client::connect(port, "ro", "ro-pw", "app").is_err());
    assert!(Client::connect(port, "ro", "new-pw", "app").is_ok());
    // 取り消しはすぐ効く
    root.one("REVOKE UPDATE ON app.商品 FROM 'web'@'%'");
    assert_eq!(err_code(web.one("UPDATE 商品 SET 価格 = 130")), 1142);
    // GRANT OPTION で、ほかのユーザーにも渡せる
    root.one("GRANT ALL ON app.* TO 'ro'@'localhost' WITH GRANT OPTION");
    let mut ro = Client::connect(port, "ro", "new-pw", "app").unwrap();
    assert!(matches!(ro.one("GRANT DELETE ON app.商品 TO 'web'@'%'"), Reply::Ok { .. }));
    // app.* の ALL があっても、全体の権限（CREATE USER など）は無い
    assert_eq!(err_code(ro.one("CREATE USER 'x'@'%'")), 1227);
    assert_eq!(err_code(ro.one("GRANT SELECT ON *.* TO 'web'@'%'")), 1227);
    assert!(matches!(web.one("DELETE FROM 商品 WHERE id = 99"), Reply::Ok { .. }));
    root.one("DROP USER 'web'@'%'");
    assert!(Client::connect(port, "web", "web-pw", "app").is_err());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn require_tls_rejects_plain_connections() {
    let dir = std::env::temp_dir().join(format!("kurasql-tls-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let (cert, key) = (dir.join("c.pem"), dir.join("k.pem"));
    assert!(kurasql::server::ensure_self_signed(&cert, &key).unwrap());
    assert!(!kurasql::server::ensure_self_signed(&cert, &key).unwrap());
    let tls = kurasql::server::tls_config(&cert, &key).unwrap();
    let (port, d2) = start_with(ServerConfig { quiet: true, tls: Some(tls), require_tls: true, ..Default::default() });
    assert_eq!(Client::connect(port, "root", "", "app").err().unwrap().0, 3159);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(d2);
}

#[test]
fn load_data_local() {
    let (port, _dir) = start("himitsu", Duration::from_secs(5));
    let mut c = Client::connect(port, "root", "himitsu", "app").unwrap();
    assert!(matches!(c.one("CREATE TABLE p (id INT PRIMARY KEY, name VARCHAR(20))"), Reply::Ok { .. }));
    // サーバーがファイルを頼む（0xFB ＋ ファイル名）→ 中身を送り、空のパケットで終える
    c.seq = 0;
    let mut b = vec![0x03];
    b.extend_from_slice("LOAD DATA LOCAL INFILE 'x.csv' INTO TABLE p FIELDS TERMINATED BY ','".as_bytes());
    c.write(&b);
    let req = c.read();
    assert_eq!(req[0], 0xfb);
    assert_eq!(&req[1..], b"x.csv");
    c.write("1,あ\n2,".as_bytes());
    c.write("い\n1,dup\n".as_bytes());
    c.write(&[]);
    match c.reply().0 {
        Reply::Ok { affected, info, .. } => {
            assert_eq!(affected, 2);
            assert_eq!(info, "Records: 3  Deleted: 0  Skipped: 1  Warnings: 1");
        }
        r => panic!("{r:?}"),
    }
    // 重複は飛ばして警告に残る（LOCAL の既定は IGNORE）
    match c.one("SHOW WARNINGS") {
        Reply::Rows { rows, .. } => assert_eq!(rows[0][1].as_deref(), Some("1062")),
        r => panic!("{r:?}"),
    }
    assert_eq!(c.value("SELECT GROUP_CONCAT(name ORDER BY id) FROM p").unwrap(), "あ,い");
}

#[test]
fn row_locks_wait_and_deadlocks() {
    let (port, dir) = start("", Duration::from_secs(5));
    let mut a = Client::connect(port, "root", "", "app").unwrap();
    let mut b = Client::connect(port, "root", "", "app").unwrap();
    a.one("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 0), (2, 0)");
    // 別の行は待たない
    a.one("BEGIN");
    b.one("BEGIN");
    assert!(matches!(a.one("UPDATE t SET v = 1 WHERE id = 1"), Reply::Ok { .. }));
    let t0 = Instant::now();
    assert!(matches!(b.one("UPDATE t SET v = 2 WHERE id = 2"), Reply::Ok { .. }));
    assert!(t0.elapsed() < Duration::from_millis(500));
    // B が A の行に触ると待ち、A が確定したら進む
    let h = std::thread::spawn(move || {
        let r = b.one("UPDATE t SET v = v + 10 WHERE id = 1");
        (b, r)
    });
    std::thread::sleep(Duration::from_millis(300));
    a.one("COMMIT");
    let (mut b, r) = h.join().unwrap();
    assert!(matches!(r, Reply::Ok { affected: 1, .. }), "{r:?}");
    b.one("COMMIT");
    assert_eq!(a.value("SELECT GROUP_CONCAT(v ORDER BY id) FROM t").unwrap(), "11,2");
    // デッドロック：A は 1 → 2、B は 2 → 1 の順に触る
    a.one("BEGIN");
    b.one("BEGIN");
    a.one("UPDATE t SET v = 100 WHERE id = 1");
    b.one("UPDATE t SET v = 200 WHERE id = 2");
    let h = std::thread::spawn(move || {
        let r = a.one("UPDATE t SET v = 101 WHERE id = 2");
        (a, r)
    });
    std::thread::sleep(Duration::from_millis(300));
    let rb = b.one("UPDATE t SET v = 201 WHERE id = 1");
    let (mut a, ra) = h.join().unwrap();
    // どちらか一方が 1213 で取り消され、もう一方は進む
    let codes = [&ra, &rb].map(|r| match r {
        Reply::Err { code, .. } => *code,
        _ => 0,
    });
    assert!(codes.contains(&1213) && codes.contains(&0), "{ra:?} {rb:?}");
    a.one("COMMIT");
    b.one("COMMIT");
    let v = a.value("SELECT GROUP_CONCAT(v ORDER BY id) FROM t").unwrap();
    assert!(v == "100,101" || v == "201,200", "{v}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn concurrent_transfers_keep_the_total() {
    let (port, dir) = start("", Duration::from_secs(10));
    let mut c = Client::connect(port, "root", "", "app").unwrap();
    c.one("CREATE TABLE acc (id INT PRIMARY KEY, bal INT)");
    let vals: Vec<String> = (0..20).map(|i| format!("({i}, 1000)")).collect();
    c.one(&format!("INSERT INTO acc VALUES {}", vals.join(",")));
    let mut hs = Vec::new();
    for w in 0..8u64 {
        hs.push(std::thread::spawn(move || {
            let mut cl = Client::connect(port, "root", "", "app").unwrap();
            let mut x = w * 7919 + 1;
            let (mut ok, mut dead) = (0, 0);
            while ok < 60 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let a = (x >> 33) % 20;
                let b = (a + 1 + (x >> 40) % 19) % 20;
                let amt = (x >> 50) % 50;
                cl.one("BEGIN");
                let r1 = cl.one(&format!("UPDATE acc SET bal = bal - {amt} WHERE id = {a}"));
                let r2 = if matches!(r1, Reply::Ok { .. }) { cl.one(&format!("UPDATE acc SET bal = bal + {amt} WHERE id = {b}")) } else { r1 };
                match r2 {
                    Reply::Ok { .. } => {
                        cl.one("COMMIT");
                        ok += 1;
                    }
                    Reply::Err { code: 1213, .. } => dead += 1,
                    r => panic!("{r:?}"),
                }
            }
            dead
        }));
    }
    let dead: u32 = hs.into_iter().map(|h| h.join().unwrap()).sum();
    assert_eq!(c.value("SELECT SUM(bal) FROM acc").unwrap(), "20000");
    assert_eq!(c.value("SELECT COUNT(*) FROM acc").unwrap(), "20");
    eprintln!("デッドロックで取り消し：{dead} 回");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn change_notifications() {
    let (port, dir) = start("", Duration::from_secs(5));
    let mut a = Client::connect(port, "root", "", "app").unwrap();
    let mut b = Client::connect(port, "root", "", "app").unwrap();
    a.one("CREATE TABLE item (id INT PRIMARY KEY, name VARCHAR(20)); CREATE TABLE other (x INT)");
    a.one("LISTEN item");
    // 待っている間に B が変えると、すぐに返る
    let h = std::thread::spawn(move || {
        let t0 = Instant::now();
        let r = a.one("WAIT FOR CHANGES TIMEOUT 10");
        (a, r, t0.elapsed())
    });
    std::thread::sleep(Duration::from_millis(300));
    b.one("INSERT INTO other VALUES (1)");
    std::thread::sleep(Duration::from_millis(200));
    b.one("INSERT INTO item VALUES (1, 'a'), (2, 'b')");
    let (mut a, r, took) = h.join().unwrap();
    assert!(took < Duration::from_secs(3), "{took:?}");
    match r {
        Reply::Rows { columns, rows } => {
            assert_eq!(columns[2], "table_name");
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0][2].as_deref(), Some("item"));
            assert_eq!(rows[0][4].as_deref(), Some("2"));
            assert!(rows[0][7].as_deref().unwrap().contains("[1, 2]"));
            assert_eq!(rows[0][8].as_deref(), Some("0"));
        }
        r => panic!("{r:?}"),
    }
    // 何も無ければ時間まで待って空で返る
    let t0 = Instant::now();
    match a.one("WAIT FOR CHANGES TIMEOUT 0.3") {
        Reply::Rows { rows, .. } => assert!(rows.is_empty()),
        r => panic!("{r:?}"),
    }
    assert!(t0.elapsed() >= Duration::from_millis(250));
    // 自分の変更には own = 1。更新・削除と表の形の変更も
    a.one("UPDATE item SET name = 'B' WHERE id = 2");
    b.one("DELETE FROM item WHERE id = 1");
    b.one("ALTER TABLE item ADD COLUMN x INT");
    match a.one("SHOW CHANGES") {
        Reply::Rows { rows, .. } => {
            let got: Vec<(String, String, String)> = rows
                .iter()
                .map(|r| (r[3].clone().unwrap(), r[8].clone().unwrap(), r[7].clone().unwrap_or_default()))
                .collect();
            assert_eq!(got.len(), 3, "{got:?}");
            assert_eq!((got[0].0.as_str(), got[0].1.as_str()), ("data", "1"));
            assert!(got[0].2.contains("\"updated\": [2]"));
            assert!(got[1].2.contains("\"deleted\": [1]"));
            assert_eq!(got[2].0, "alter");
        }
        r => panic!("{r:?}"),
    }
    // 接続し直しても、番号の続きから受け取れる（取りこぼさない）
    drop(a);
    let mut c = Client::connect(port, "root", "", "app").unwrap();
    c.one("LISTEN item");
    let t0 = Instant::now();
    match c.one("WAIT FOR CHANGES SINCE 0 TIMEOUT 5") {
        Reply::Rows { rows, .. } => assert!(rows.len() >= 4, "{rows:?}"),
        r => panic!("{r:?}"),
    }
    assert!(t0.elapsed() < Duration::from_secs(2));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn admin_web_ui() {
    // 空いているポートを探して、管理画面を開く
    let http = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let (_port, dir) = start_with(ServerConfig { user: "root".into(), password: "pw".into(), quiet: true, http: Some(("127.0.0.1".into(), http)), ..Default::default() });
    std::thread::sleep(Duration::from_millis(200));
    let req = |method: &str, path: &str, body: &str, cookie: &str, mark: bool| -> String {
        let mut s = TcpStream::connect(("127.0.0.1", http)).unwrap();
        let mut r = format!("{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n", body.len());
        if mark {
            r.push_str("X-KuraSQL: 1\r\n");
        }
        if !cookie.is_empty() {
            r.push_str(&format!("Cookie: {cookie}\r\n"));
        }
        r.push_str("\r\n");
        r.push_str(body);
        s.write_all(r.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    };
    assert!(req("GET", "/", "", "", false).contains("KuraSQL 管理画面"));
    assert!(req("GET", "/api/me", "", "", false).contains("\"login\": false"));
    assert!(req("POST", "/api/login", r#"{"user":"root","password":"x"}"#, "", true).starts_with("HTTP/1.1 401"));
    let login = req("POST", "/api/login", r#"{"user":"root","password":"pw"}"#, "", true);
    let cookie = login.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).unwrap().split(';').next().unwrap().to_string();
    // 印のヘッダーが無い書き換えの要求は断る
    assert!(req("POST", "/api/run", r#"{"text":"SELECT 1"}"#, &cookie, false).contains("画面からの要求ではありません"));
    let r = req("POST", "/api/run", r#"{"text":"CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 10)"}"#, &cookie, true);
    assert!(r.contains("\"affected\": 1"), "{r}");
    let r = req("POST", "/api/run", r#"{"text":"SELECT v FROM t"}"#, &cookie, true);
    assert!(r.contains("\"rows\": [[10]]"), "{r}");
    let r = req("GET", "/api/changes?wait=0", "", &cookie, false);
    assert!(r.contains("\"rows\""), "{r}");
    // 表を開いて、1 行ずつ直す・足す・消す（SQL はサーバー側で組み立てる）
    let r = req("GET", "/api/table?name=t&offset=0&limit=10", "", &cookie, false);
    assert!(r.contains("\"pk\": true") && r.contains("\"rows\": [[1, 10]]"), "{r}");
    let r = req("POST", "/api/edit", r#"{"table":"t","key":[1],"column":"v","value":"20"}"#, &cookie, true);
    assert!(r.contains("\"affected\": 1"), "{r}");
    let r = req("POST", "/api/insert", r#"{"table":"t","values":{"id":"2","v":"x'); DROP TABLE t; --"}}"#, &cookie, true);
    assert!(r.contains("error"), "{r}");
    let r = req("POST", "/api/insert", r#"{"table":"t","values":{"id":"2","v":"30"}}"#, &cookie, true);
    assert!(r.contains("\"affected\": 1"), "{r}");
    let r = req("POST", "/api/delete", r#"{"table":"t","key":[1]}"#, &cookie, true);
    assert!(r.contains("\"affected\": 1"), "{r}");
    let r = req("GET", "/api/table?name=t", "", &cookie, false);
    assert!(r.contains("\"rows\": [[2, 30]]"), "{r}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn large_values_over_16mb() {
    let (port, _dir) = start("", Duration::from_secs(5));
    let mut c = Client::connect(port, "root", "", "app").unwrap();
    c.one("CREATE TABLE f (id INT PRIMARY KEY, data LONGBLOB)");
    // 20MB の値を SQL の文で送る（パケットが 2 つに分かれる）
    let big: String = (0..20_000_000).map(|i| (b'a' + (i % 26) as u8) as char).collect();
    let r = c.one(&format!("INSERT INTO f VALUES (1, '{big}')"));
    assert!(matches!(r, Reply::Ok { affected: 1, .. }), "{r:?}");
    assert_eq!(c.value("SELECT OCTET_LENGTH(data) FROM f").as_deref(), Some("20000000"));
    // 読み出しも 16MB を超える
    let got = c.value("SELECT data FROM f WHERE id = 1").unwrap();
    assert!(got == big, "長さ {}", got.len());
    assert_eq!(c.value("SELECT 1").as_deref(), Some("1"));
}

#[test]
fn backup_while_writing() {
    let (port, dir) = start("root-pw", Duration::from_secs(5));
    let mut root = Client::connect(port, "root", "root-pw", "app").unwrap();
    root.one("CREATE TABLE acc (id INT PRIMARY KEY, bal INT)");
    let vals: Vec<String> = (0..200).map(|i| format!("({i}, 100)")).collect();
    root.one(&format!("INSERT INTO acc VALUES {}", vals.join(",")));
    // 別の接続が振り替えを続けている間に、何度も写す
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let st = stop.clone();
    let writer = std::thread::spawn(move || {
        let mut w = Client::connect(port, "root", "root-pw", "app").unwrap();
        let mut n = 0;
        while !st.load(Ordering::SeqCst) {
            let (a, b) = (n % 200, (n * 7 + 3) % 200);
            w.query(&format!("BEGIN; UPDATE acc SET bal = bal - 1 WHERE id = {a}; UPDATE acc SET bal = bal + 1 WHERE id = {b}; COMMIT"));
            n += 1;
        }
        n
    });
    let mut files = Vec::new();
    for k in 0..5 {
        std::thread::sleep(Duration::from_millis(100));
        let p = dir.join(format!("copy{k}.hdb"));
        let r = root.one(&format!("BACKUP TO '{}'", p.display().to_string().replace('\\', "\\\\")));
        assert!(matches!(r, Reply::Rows { .. }), "{r:?}");
        files.push(p);
    }
    stop.store(true, Ordering::SeqCst);
    let n = writer.join().unwrap();
    assert!(n > 0);
    // どの写しも、合計が合っている（振り替えの途中の状態は入らない）
    for p in &files {
        let mut db = Database::open(p).unwrap();
        let out = db.execute("SELECT SUM(bal), COUNT(*) FROM acc").unwrap().pop().unwrap();
        match out {
            kurasql::Output::Rows { rows, .. } => {
                assert_eq!(rows[0][0].to_string(), "20000", "{}", p.display());
                assert_eq!(rows[0][1].to_string(), "200");
            }
            o => panic!("{o:?}"),
        }
    }
    // FILE 権限の無いユーザーは写せない
    root.one("CREATE USER 'ro'@'%' IDENTIFIED BY 'ro-pw'");
    root.one("GRANT SELECT ON *.* TO 'ro'@'%'");
    let mut ro = Client::connect(port, "ro", "ro-pw", "app").unwrap();
    let p = dir.join("ro.hdb");
    assert!(matches!(ro.one(&format!("BACKUP TO '{}'", p.display().to_string().replace('\\', "\\\\"))), Reply::Err { .. }));
    assert!(!p.exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn binary_bytes_in_sql_text() {
    let (port, dir) = start("", Duration::from_secs(5));
    let mut c = Client::connect(port, "root", "", "app").unwrap();
    c.one("CREATE TABLE b (id INT PRIMARY KEY, data BLOB, t TEXT)");
    // 0x80〜0xFF を含む、UTF-8 として読めないバイト列をそのまま送る
    let mut sql = b"INSERT INTO b VALUES (1, _binary '".to_vec();
    let bytes: Vec<u8> = (0u8..=255).filter(|&x| x != b'\\' && x != b'\'' && x != 0).collect();
    sql.extend_from_slice(&bytes);
    sql.extend_from_slice("', 'あ')".as_bytes());
    let r = c.query_raw(&sql);
    assert!(matches!(r, Reply::Ok { affected: 1, .. }), "{r:?}");
    let hex: String = bytes.iter().map(|x| format!("{x:02X}")).collect();
    assert_eq!(c.value("SELECT HEX(data) FROM b").unwrap(), hex);
    assert_eq!(c.value("SELECT t FROM b").unwrap(), "あ");
    // 文字の列に入れても、BLOB に変えればバイトが戻る
    let r = c.query_raw(b"INSERT INTO b VALUES (2, '\xff\xfe', NULL)");
    assert!(matches!(r, Reply::Ok { .. }), "{r:?}");
    assert_eq!(c.value("SELECT HEX(data) FROM b WHERE id = 2").unwrap(), "FFFE");
    let _ = std::fs::remove_dir_all(dir);
}

/// 別のスレッドで問い合わせを流し、(返事, かかった時間) を受け取る
fn run_bg(mut c: Client, sql: &'static str) -> std::thread::JoinHandle<(Client, Reply, Duration)> {
    std::thread::spawn(move || {
        let t0 = Instant::now();
        let r = c.one(sql);
        (c, r, t0.elapsed())
    })
}

#[test]
fn processlist_and_kill() {
    let (port, dir) = start("root-pw", Duration::from_secs(10));
    let mut root = Client::connect(port, "root", "root-pw", "app").unwrap();
    root.one("CREATE TABLE t (x INT)");
    let vals: Vec<String> = (0..5000).map(|i| format!("({i})")).collect();
    root.one(&format!("INSERT INTO t VALUES {}", vals.join(",")));
    let mut a = Client::connect(port, "root", "root-pw", "app").unwrap();
    let a_id: u64 = a.value("SELECT CONNECTION_ID()").unwrap().parse().unwrap();
    let root_id: u64 = root.value("SELECT CONNECTION_ID()").unwrap().parse().unwrap();
    assert_ne!(a_id, root_id);
    // 重い問い合わせ（5000 × 5000 の総当たり）を流している間に、一覧に出る
    let h = run_bg(a, "SELECT COUNT(*) FROM t p, t q WHERE p.x + q.x = -1");
    std::thread::sleep(Duration::from_millis(300));
    match root.one("SHOW FULL PROCESSLIST") {
        Reply::Rows { columns, rows } => {
            assert_eq!(columns, vec!["Id", "User", "Host", "db", "Command", "Time", "State", "Info"]);
            let me = rows.iter().find(|r| r[0].as_deref() == Some(&*a_id.to_string())).expect("一覧に無い");
            assert_eq!(me[4].as_deref(), Some("Query"));
            assert_eq!(me[7].as_deref(), Some("SELECT COUNT(*) FROM t p, t q WHERE p.x + q.x = -1"));
            let mine = rows.iter().find(|r| r[0].as_deref() == Some(&*root_id.to_string())).unwrap();
            assert_eq!(mine[7].as_deref(), Some("SHOW FULL PROCESSLIST"));
        }
        r => panic!("{r:?}"),
    }
    assert_eq!(root.value(&format!("SELECT COMMAND FROM information_schema.PROCESSLIST WHERE ID = {a_id}")).as_deref(), Some("Query"));
    // KILL QUERY：実行中の文だけ止まる（接続は残る）
    assert!(matches!(root.one(&format!("KILL QUERY {a_id}")), Reply::Ok { .. }));
    let (mut a, r, took) = h.join().unwrap();
    assert_eq!(err_code(r), 1317);
    assert!(took < Duration::from_secs(3), "{took:?}");
    assert_eq!(a.value("SELECT 1").as_deref(), Some("1"));
    // SLEEP も止まる（MySQL と同じく 1 を返す）
    let h = run_bg(a, "SELECT SLEEP(20)");
    std::thread::sleep(Duration::from_millis(200));
    root.one(&format!("KILL QUERY {a_id}"));
    let (mut a, r, took) = h.join().unwrap();
    assert!(took < Duration::from_secs(3), "{took:?}");
    match r {
        Reply::Rows { rows, .. } => assert_eq!(rows[0][0].as_deref(), Some("1")),
        r => panic!("{r:?}"),
    }
    // max_execution_time：ヒントと変数。SELECT だけに効く
    let t0 = Instant::now();
    assert_eq!(err_code(a.one("SELECT /*+ MAX_EXECUTION_TIME(200) */ COUNT(*) FROM t p, t q WHERE p.x + q.x = -1")), 3024);
    assert!(t0.elapsed() < Duration::from_secs(3));
    a.one("SET max_execution_time = 200");
    assert_eq!(err_code(a.one("SELECT COUNT(*) FROM t p, t q WHERE p.x + q.x = -1")), 3024);
    assert_eq!(a.value("SELECT SLEEP(5)").as_deref(), Some("1"));
    assert_eq!(a.value("SELECT COUNT(*) FROM t").as_deref(), Some("5000"));
    a.one("SET max_execution_time = 0");
    // ロック待ちも KILL QUERY で止まる
    let mut b = Client::connect(port, "root", "root-pw", "app").unwrap();
    let b_id: u64 = b.value("SELECT CONNECTION_ID()").unwrap().parse().unwrap();
    a.query("CREATE TABLE k (id INT PRIMARY KEY, v INT); INSERT INTO k VALUES (1, 0); BEGIN; UPDATE k SET v = 1 WHERE id = 1");
    let h = run_bg(b, "UPDATE k SET v = 2 WHERE id = 1");
    std::thread::sleep(Duration::from_millis(300));
    match root.one("SHOW PROCESSLIST") {
        Reply::Rows { rows, .. } => {
            let r = rows.iter().find(|r| r[0].as_deref() == Some(&*b_id.to_string())).unwrap();
            assert_eq!(r[6].as_deref(), Some("Waiting for row lock"));
        }
        r => panic!("{r:?}"),
    }
    root.one(&format!("KILL QUERY {b_id}"));
    let (mut b, r, took) = h.join().unwrap();
    assert_eq!(err_code(r), 1317);
    assert!(took < Duration::from_secs(3), "{took:?}");
    a.one("COMMIT");
    assert_eq!(b.value("SELECT v FROM k").as_deref(), Some("1"));
    // KILL CONNECTION：待っている接続も切れ、確定していない変更は捨てられる
    b.query("BEGIN; INSERT INTO k VALUES (2, 2)");
    root.one(&format!("KILL {b_id}"));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(root.value("SELECT COUNT(*) FROM k").as_deref(), Some("1"));
    match root.one("SHOW PROCESSLIST") {
        Reply::Rows { rows, .. } => assert!(rows.iter().all(|r| r[0].as_deref() != Some(&*b_id.to_string()))),
        r => panic!("{r:?}"),
    }
    // いない接続
    assert_eq!(err_code(root.one("KILL 99999")), 1094);
    // ほかのユーザー：一覧には自分の接続だけ、ほかの人の接続は止められない
    root.one("CREATE USER 'u1'@'%' IDENTIFIED BY 'u1-pw'");
    root.one("GRANT SELECT ON app.* TO 'u1'@'%'");
    let mut u = Client::connect(port, "u1", "u1-pw", "app").unwrap();
    match u.one("SHOW PROCESSLIST") {
        Reply::Rows { rows, .. } => {
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0][1].as_deref(), Some("u1"));
        }
        r => panic!("{r:?}"),
    }
    assert_eq!(err_code(u.one(&format!("KILL QUERY {root_id}"))), 1095);
    assert_eq!(root.value("SELECT 1").as_deref(), Some("1"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn slow_query_log() {
    let dir0 = std::env::temp_dir().join(format!("kurasql-slow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir0);
    std::fs::create_dir_all(&dir0).unwrap();
    let log = dir0.join("slow.log");
    let (port, dir) = start_with(ServerConfig {
        user: "root".into(),
        password: String::new(),
        quiet: true,
        slow_log: Some(log.clone()),
        long_query_time: Duration::from_millis(150),
        ..Default::default()
    });
    let mut c = Client::connect(port, "root", "", "app").unwrap();
    c.one("SELECT 1");
    c.one("SELECT SLEEP(0.3)");
    assert_eq!(c.value("SELECT @@slow_query_log").as_deref(), Some("1"));
    assert_eq!(c.value("SELECT @@long_query_time").as_deref(), Some("0.15"));
    let text = std::fs::read_to_string(&log).unwrap();
    assert_eq!(text.matches("# Query_time:").count(), 1, "{text}");
    assert!(text.contains("SELECT SLEEP(0.3);"), "{text}");
    assert!(text.contains("# User@Host: root[root]"), "{text}");
    assert!(text.contains("Rows_sent: 1"), "{text}");
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(dir0);
}

#[test]
fn shared_page_cache_sees_commits() {
    let (port, dir) = start("", Duration::from_secs(5));
    let mut a = Client::connect(port, "root", "", "app").unwrap();
    let mut b = Client::connect(port, "root", "", "app").unwrap();
    a.one("CREATE TABLE t (id INT PRIMARY KEY, v VARCHAR(100), INDEX (v))");
    let vals: Vec<String> = (0..3000).map(|i| format!("({i}, 'x{i}')")).collect();
    a.one(&format!("INSERT INTO t VALUES {}", vals.join(",")));
    for round in 0..5 {
        // 読む（ページが共有の置き場に入る）→ ほかの接続が変える → 読み直すと新しい値
        assert_eq!(b.value("SELECT v FROM t WHERE id = 1500").unwrap(), if round == 0 { "x1500".to_string() } else { format!("r{}", round - 1) });
        assert_eq!(b.value("SELECT COUNT(*) FROM t").unwrap(), (3000 + round).to_string());
        a.one(&format!("UPDATE t SET v = 'r{round}' WHERE id = 1500"));
        a.one(&format!("INSERT INTO t VALUES ({}, 'new')", 10000 + round));
        assert_eq!(b.value("SELECT v FROM t WHERE id = 1500").unwrap(), format!("r{round}"));
        assert_eq!(b.value(&format!("SELECT id FROM t WHERE v = 'r{round}'")).unwrap(), "1500");
    }
    // 取り消した変更は見えない
    a.query("BEGIN; UPDATE t SET v = 'tmp' WHERE id = 1500");
    assert_eq!(b.value("SELECT v FROM t WHERE id = 1500").unwrap(), "r4");
    a.one("ROLLBACK");
    assert_eq!(b.value("SELECT v FROM t WHERE id = 1500").unwrap(), "r4");
    // 詰め直してファイルが縮んでも、正しく読める
    a.one("DELETE FROM t WHERE id < 2900");
    a.one("PURGE HISTORY FROM t");
    a.one("OPTIMIZE TABLE t");
    assert_eq!(b.value("SELECT COUNT(*) FROM t").unwrap(), "105");
    assert_eq!(b.value("SELECT MIN(id) FROM t").unwrap(), "2900");
    a.one("INSERT INTO t VALUES (1, 'again')");
    assert_eq!(b.value("SELECT v FROM t WHERE id = 1").unwrap(), "again");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn group_commit_with_many_writers() {
    // 1 文ずつ自動で確定する書き込みを、8 接続から同時に（確定の同期はまとめて行う）
    let (port, dir) = start("", Duration::from_secs(10));
    let mut c = Client::connect(port, "root", "", "app").unwrap();
    c.one("CREATE TABLE g (id INT PRIMARY KEY, n INT)");
    c.one("INSERT INTO g VALUES (0, 0)");
    let hs: Vec<_> = (0..8)
        .map(|k| {
            std::thread::spawn(move || {
                let mut w = Client::connect(port, "root", "", "app").unwrap();
                for i in 0..25 {
                    let r = w.one(&format!("INSERT INTO g VALUES ({}, 1)", 1 + k * 100 + i));
                    assert!(matches!(r, Reply::Ok { affected: 1, .. }), "{r:?}");
                    let r = w.one("UPDATE g SET n = n + 1 WHERE id = 0");
                    assert!(matches!(r, Reply::Ok { affected: 1, .. }), "{r:?}");
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    assert_eq!(c.value("SELECT COUNT(*) FROM g").as_deref(), Some("201"));
    assert_eq!(c.value("SELECT n FROM g WHERE id = 0").as_deref(), Some("200"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn index_only_respects_other_transactions() {
    let (port, dir) = start("", Duration::from_secs(5));
    let mut a = Client::connect(port, "root", "", "app").unwrap();
    let mut b = Client::connect(port, "root", "", "app").unwrap();
    a.one("CREATE TABLE q (id INT PRIMARY KEY, cat INT, INDEX (cat))");
    let vals: Vec<String> = (0..100).map(|i| format!("({i}, {})", i % 5)).collect();
    a.one(&format!("INSERT INTO q VALUES {}", vals.join(",")));
    assert_eq!(b.value("SELECT COUNT(*) FROM q WHERE cat = 1").as_deref(), Some("20"));
    // A が確定していない変更を持っている間、B（読み取りの窓口）には見えない
    a.query("BEGIN; INSERT INTO q VALUES (1000, 1), (1001, 1); DELETE FROM q WHERE id = 1; UPDATE q SET cat = 9 WHERE id = 6");
    assert_eq!(b.value("SELECT COUNT(*) FROM q WHERE cat = 1").as_deref(), Some("20"));
    assert_eq!(b.value("SELECT COUNT(*) FROM q WHERE cat IN (1, 9)").as_deref(), Some("20"));
    assert_eq!(a.value("SELECT COUNT(*) FROM q WHERE cat = 1").as_deref(), Some("20"));
    a.one("COMMIT");
    assert_eq!(b.value("SELECT COUNT(*) FROM q WHERE cat = 1").as_deref(), Some("20"));
    assert_eq!(b.value("SELECT COUNT(*) FROM q WHERE cat = 9").as_deref(), Some("1"));
    assert_eq!(b.value("SELECT COUNT(*) FROM q WHERE cat IN (1, 9)").as_deref(), Some("21"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn deferred_page_writes_are_seen_by_readers_and_backups() {
    // 本体への書き込みを後回しにしている間・書いている間も、読み手とバックアップは確定した内容を見る
    let dir = std::env::temp_dir().join(format!("kurasql-defer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Database::open(dir.join("app.hdb")).unwrap();
    db.set_unflushed_max(16);
    db.set_checkpoint_bytes(256 * 1024);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || serve(listener, db, ServerConfig { user: "root".into(), quiet: true, ..Default::default() }));
    let mut w = Client::connect(port, "root", "", "app").unwrap();
    let mut r = Client::connect(port, "root", "", "app").unwrap();
    w.one("CREATE TABLE d (id INT PRIMARY KEY, cat INT, v VARCHAR(100), INDEX (cat))");
    let vals: Vec<String> = (0..3000).map(|i| format!("({i}, {}, '{}')", i % 30, "x".repeat(40))).collect();
    w.one(&format!("INSERT INTO d VALUES {}", vals.join(",")));
    for k in 0..30 {
        w.one(&format!("UPDATE d SET v = 'r{k}' WHERE cat = {k}"));
        assert_eq!(r.value(&format!("SELECT COUNT(*) FROM d WHERE v = 'r{k}'")).as_deref(), Some("100"));
        assert_eq!(r.value("SELECT COUNT(*) FROM d").as_deref(), Some("3000"));
        if k % 10 == 9 {
            let p = dir.join(format!("b{k}.hdb"));
            assert!(matches!(r.one(&format!("BACKUP TO '{}'", p.display().to_string().replace('\\', "\\\\"))), Reply::Rows { .. }));
            let mut b = Database::open(&p).unwrap();
            match b.execute("SELECT COUNT(*), SUM(LENGTH(v)) FROM d").unwrap().pop().unwrap() {
                kurasql::Output::Rows { rows, .. } => {
                    assert_eq!(rows[0][0].to_string(), "3000");
                    // r0〜r(k) は 2 文字、ほかは 40 文字（k が 2 桁なら 3 文字）
                    let short: i64 = (0..=k).map(|j| if j < 10 { 2 } else { 3 }).sum::<i64>() * 100;
                    assert_eq!(rows[0][1].to_string(), (short + (29 - k) as i64 * 100 * 40).to_string(), "k = {k}");
                }
                o => panic!("{o:?}"),
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn tiny_buffer_pool_with_concurrent_readers_and_writers() {
    let dir = std::env::temp_dir().join(format!("kurasql-pool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Database::open(dir.join("app.hdb")).unwrap();
    db.set_buffer_pool_size(1024 * 1024);
    // 確定したページをすぐ本体に書く（バッファプールとファイルから読む道を通す）
    db.set_unflushed_max(16);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || serve(listener, db, ServerConfig { user: "root".into(), quiet: true, ..Default::default() }));
    let mut c = Client::connect(port, "root", "", "app").unwrap();
    c.one("CREATE TABLE acc (id INT PRIMARY KEY, bal INT, pad VARCHAR(200))");
    for b in 0..10 {
        let vals: Vec<String> = (b * 1000..(b + 1) * 1000).map(|i| format!("({i}, 100, '{}')", "p".repeat(150))).collect();
        c.one(&format!("INSERT INTO acc VALUES {}", vals.join(",")));
    }
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|k| {
            let st = stop.clone();
            std::thread::spawn(move || {
                let mut w = Client::connect(port, "root", "", "app").unwrap();
                let mut n = 0u64;
                while !st.load(Ordering::SeqCst) {
                    let (a, b) = ((n * 7919 + k) % 10000, (n * 104729 + 3 * k) % 10000);
                    w.query(&format!("BEGIN; UPDATE acc SET bal = bal - 1 WHERE id = {a}; UPDATE acc SET bal = bal + 1 WHERE id = {b}; COMMIT"));
                    n += 1;
                }
            })
        })
        .collect();
    // 読み手は何度読んでも合計が合う（確定の途中の状態や、古いページは見えない）
    let mut r = Client::connect(port, "root", "", "app").unwrap();
    for _ in 0..30 {
        assert_eq!(r.value("SELECT SUM(bal) FROM acc").as_deref(), Some("1000000"));
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::SeqCst);
    for h in writers {
        h.join().unwrap();
    }
    assert_eq!(r.value("SELECT SUM(bal) FROM acc").as_deref(), Some("1000000"));
    assert_eq!(r.value("SELECT COUNT(*) FROM acc").as_deref(), Some("10000"));
    match r.one("SHOW STATUS LIKE 'Innodb_buffer_pool_reads'") {
        Reply::Rows { rows, .. } => assert!(rows[0][1].as_deref().unwrap().parse::<u64>().unwrap() > 0),
        o => panic!("{o:?}"),
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn roles_and_column_privileges() {
    let (port, dir) = start("root-pw", Duration::from_secs(5));
    let mut root = Client::connect(port, "root", "root-pw", "app").unwrap();
    root.query("CREATE TABLE emp (id INT PRIMARY KEY, name VARCHAR(20), salary INT, dept INT);
                INSERT INTO emp VALUES (1, '山田', 500, 1), (2, '佐藤', 600, 2)");
    let grants = |c: &mut Client, sql: &str| -> Vec<String> {
        match c.one(sql) {
            Reply::Rows { rows, .. } => rows.into_iter().map(|r| r[0].clone().unwrap()).collect(),
            r => panic!("{r:?}"),
        }
    };
    // ロールを作り、権限をまとめて与える
    assert!(matches!(root.one("CREATE ROLE 'reader', 'writer'"), Reply::Ok { .. }));
    assert!(matches!(root.one("CREATE ROLE 'reader'"), Reply::Err { .. }));
    root.one("CREATE ROLE IF NOT EXISTS 'reader'");
    root.one("GRANT SELECT ON app.emp TO 'reader'");
    root.one("GRANT INSERT, UPDATE ON app.emp TO 'writer'");
    root.one("GRANT 'reader' TO 'writer'");
    root.one("CREATE USER 'u1'@'%' IDENTIFIED BY 'pw1'");
    root.one("GRANT 'writer' TO 'u1'@'%'");
    // ロールではログインできない
    assert_eq!(Client::connect(port, "reader", "", "app").err().unwrap().0, 1045);
    let mut u1 = Client::connect(port, "u1", "pw1", "app").unwrap();
    // 既定のロールが無いので、まだ使えない（MySQL と同じ）
    assert_eq!(u1.value("SELECT CURRENT_ROLE()").unwrap(), "NONE");
    assert_eq!(err_code(u1.one("SELECT * FROM emp")), 1142);
    // SET ROLE で有効にすると、ロールのロール（reader）の権限も使える
    assert!(matches!(u1.one("SET ROLE 'writer'"), Reply::Ok { .. }));
    assert_eq!(u1.value("SELECT CURRENT_ROLE()").unwrap(), "`writer`@`%`");
    assert_eq!(u1.value("SELECT COUNT(*) FROM emp").unwrap(), "2");
    assert!(matches!(u1.one("UPDATE emp SET salary = salary + 1 WHERE id = 1"), Reply::Ok { .. }));
    assert_eq!(err_code(u1.one("DELETE FROM emp")), 1142);
    assert!(matches!(u1.one("SET ROLE 'reader'"), Reply::Err { .. }));
    u1.one("SET ROLE NONE");
    assert_eq!(err_code(u1.one("SELECT * FROM emp")), 1142);
    // 既定のロールにすると、ログインしたときから使える
    root.one("SET DEFAULT ROLE ALL TO 'u1'@'%'");
    let mut u1 = Client::connect(port, "u1", "pw1", "app").unwrap();
    assert_eq!(u1.value("SELECT COUNT(*) FROM emp").unwrap(), "2");
    assert_eq!(
        grants(&mut root, "SHOW GRANTS FOR 'u1'@'%'"),
        vec!["GRANT USAGE ON *.* TO `u1`@`%`", "GRANT `writer`@`%` TO `u1`@`%`"]
    );
    // ロールを外すとすぐに効く
    root.one("REVOKE 'writer' FROM 'u1'@'%'");
    assert_eq!(err_code(u1.one("SELECT COUNT(*) FROM emp")), 1142);
    // 列ごとの権限：salary は見せない
    root.one("CREATE USER 'u2'@'%' IDENTIFIED BY 'pw2'");
    root.one("GRANT SELECT (id, name), UPDATE (name) ON app.emp TO 'u2'@'%'");
    let mut u2 = Client::connect(port, "u2", "pw2", "app").unwrap();
    assert_eq!(u2.value("SELECT name FROM emp WHERE id = 2").unwrap(), "佐藤");
    assert_eq!(err_code(u2.one("SELECT salary FROM emp")), 1142);
    assert_eq!(err_code(u2.one("SELECT * FROM emp")), 1142);
    assert_eq!(err_code(u2.one("SELECT name FROM emp WHERE salary > 0")), 1142);
    assert_eq!(err_code(u2.one("SELECT name FROM emp e WHERE EXISTS (SELECT 1 FROM emp x WHERE x.id = e.id AND x.salary > 0)")), 1142);
    assert!(matches!(u2.one("UPDATE emp SET name = '鈴木' WHERE id = 2"), Reply::Ok { .. }));
    assert_eq!(err_code(u2.one("UPDATE emp SET salary = 0 WHERE id = 2")), 1142);
    assert_eq!(err_code(u2.one("UPDATE emp SET name = 'x' WHERE salary > 0")), 1142);
    assert_eq!(
        grants(&mut root, "SHOW GRANTS FOR 'u2'@'%'"),
        vec!["GRANT USAGE ON *.* TO `u2`@`%`", "GRANT SELECT (`id`, `name`), UPDATE (`name`) ON `app`.`emp` TO `u2`@`%`"]
    );
    // 表は見える（列の権限があるので）
    match u2.one("SHOW TABLES") {
        Reply::Rows { rows, .. } => assert_eq!(rows.len(), 1),
        r => panic!("{r:?}"),
    }
    // 開き直してもロール・列の権限は残る
    root.one("DROP ROLE 'reader'");
    assert_eq!(grants(&mut root, "SHOW GRANTS FOR 'writer'"), vec!["GRANT USAGE ON *.* TO `writer`@`%`", "GRANT INSERT, UPDATE ON `app`.`emp` TO `writer`@`%`"]);
    let _ = std::fs::remove_dir_all(dir);
}

/// SELECT ... INTO @変数 をサーバーで（読み取りの窓口で動いても、変数は接続に残る）
#[test]
fn select_into_over_the_wire() {
    let (port, dir) = start("himitsu", Duration::from_secs(5));
    let mut c = Client::connect(port, "root", "himitsu", "app").unwrap();
    c.one("CREATE TABLE t (id INT PRIMARY KEY, n INT)");
    c.one("INSERT INTO t VALUES (1, 10), (2, 20)");
    assert!(matches!(c.one("SELECT n INTO @a FROM t WHERE id = 2"), Reply::Ok { affected: 1, .. }));
    assert_eq!(c.value("SELECT @a").as_deref(), Some("20"));
    assert_eq!(err_code(c.one("SELECT n INTO @a FROM t")), 1172);
    assert_eq!(err_code(c.one("SELECT n, id INTO @a FROM t WHERE id = 1")), 1222);
    assert_eq!(err_code(c.one("SELECT * FROM (SELECT n INTO @z FROM t) x")), 3954);
    assert!(matches!(c.one("SELECT n INTO @a FROM t WHERE id = 9"), Reply::Ok { affected: 0, .. }));
    match c.one("SHOW WARNINGS") {
        Reply::Rows { rows, .. } => assert_eq!(rows[0][1].as_deref(), Some("1329")),
        r => panic!("{r:?}"),
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// OK の返事の文の情報（Records・Duplicates・Rows matched など。MySQL と同じ）
#[test]
fn ok_packet_info() {
    let (port, dir) = start("himitsu", Duration::from_secs(5));
    let mut c = Client::connect(port, "root", "himitsu", "app").unwrap();
    let info = |c: &mut Client, sql: &str| match c.one(sql) {
        Reply::Ok { info, .. } => info,
        r => panic!("{r:?}"),
    };
    c.one("CREATE TABLE t (id INT PRIMARY KEY, n INT)");
    assert_eq!(info(&mut c, "INSERT INTO t VALUES (1, 10)"), "");
    assert_eq!(info(&mut c, "INSERT INTO t VALUES (2, 20), (3, 30)"), "Records: 2  Duplicates: 0  Warnings: 0");
    assert_eq!(info(&mut c, "INSERT IGNORE INTO t VALUES (3, 0), (4, 40)"), "Records: 2  Duplicates: 1  Warnings: 1");
    assert_eq!(info(&mut c, "UPDATE t SET n = n WHERE id < 3"), "Rows matched: 2  Changed: 0  Warnings: 0");
    assert_eq!(info(&mut c, "UPDATE t SET n = 99 WHERE id < 4"), "Rows matched: 3  Changed: 3  Warnings: 0");
    assert_eq!(info(&mut c, "ALTER TABLE t ADD COLUMN m INT"), "Records: 0  Duplicates: 0  Warnings: 0");
    // 次の文には前の文の情報が残らない
    assert_eq!(info(&mut c, "DELETE FROM t WHERE id = 4"), "");
    let _ = std::fs::remove_dir_all(dir);
}

/// CALL の中の文がロックを待つとき：CALL 全体をやり直す（中の文は 1 回だけ効く）。
/// 中で COMMIT した後のロック待ちは、やり直せないので 1205（確定した分は残る）
#[test]
fn call_waits_for_locks() {
    let (port, dir) = start("", Duration::from_millis(1500));
    let mut a = Client::connect(port, "root", "", "app").unwrap();
    a.one("CREATE TABLE w (id INT PRIMARY KEY, n INT); INSERT INTO w VALUES (5, 0); CREATE TABLE lg (x INT)");
    a.one("CREATE PROCEDURE bump() BEGIN INSERT INTO lg VALUES (1); UPDATE w SET n = n + 1 WHERE id = 5; END");
    a.one("CREATE PROCEDURE bump2() BEGIN INSERT INTO lg VALUES (2); COMMIT; UPDATE w SET n = n + 1 WHERE id = 5; END");
    a.one("BEGIN");
    a.one("UPDATE w SET n = 100 WHERE id = 5");
    let h = std::thread::spawn(move || {
        let mut b = Client::connect(port, "root", "", "app").unwrap();
        let r = b.one("CALL bump()");
        (r, b)
    });
    std::thread::sleep(Duration::from_millis(300));
    a.one("COMMIT");
    let (r, mut b) = h.join().unwrap();
    assert!(matches!(r, Reply::Ok { .. }), "{r:?}");
    assert_eq!(a.value("SELECT COUNT(*) FROM lg").unwrap(), "1");
    assert_eq!(a.value("SELECT n FROM w").unwrap(), "101");
    // 中で COMMIT した後に待つことになったら 1205（待たない）。COMMIT した INSERT は残る
    a.one("BEGIN");
    a.one("UPDATE w SET n = 200 WHERE id = 5");
    assert!(matches!(b.one("CALL bump2()"), Reply::Err { code: 1205, .. }));
    a.one("COMMIT");
    assert_eq!(a.value("SELECT COUNT(*) FROM lg WHERE x = 2").unwrap(), "1");
    assert_eq!(a.value("SELECT n FROM w").unwrap(), "200");
    let _ = std::fs::remove_dir_all(dir);
}

/// ストアド関数を呼ぶ SELECT は書き込み側で動く（中で書き込む関数も使える）
#[test]
fn select_with_writing_function() {
    let (port, dir) = start("himitsu", Duration::from_secs(5));
    let mut c = Client::connect(port, "root", "himitsu", "app").unwrap();
    c.one("CREATE TABLE t (id INT PRIMARY KEY, v INT); INSERT INTO t VALUES (1, 10), (2, 20); CREATE TABLE lg (x INT)");
    c.one("CREATE FUNCTION f(x INT) RETURNS INT BEGIN INSERT INTO lg VALUES (x); RETURN x + 1; END");
    c.one("CREATE FUNCTION g(x INT) RETURNS INT DETERMINISTIC RETURN x * 3");
    match c.one("SELECT id, f(v), g(v) FROM t ORDER BY id") {
        Reply::Rows { rows, .. } => assert_eq!(rows, vec![vec![Some("1".into()), Some("11".into()), Some("30".into())], vec![Some("2".into()), Some("21".into()), Some("60".into())]]),
        r => panic!("{r:?}"),
    }
    assert_eq!(c.value("SELECT COUNT(*) FROM lg").as_deref(), Some("2"));
    let _ = std::fs::remove_dir_all(dir);
}
