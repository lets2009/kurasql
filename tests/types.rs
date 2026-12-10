//! 型（DATE・DECIMAL・JSON・ENUM・BLOB など）と関数・演算子のテスト
use kurasql::{Database, Output, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!(
            "kurasql-types-{}-{}.hdb",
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

fn open() -> (TempFile, Database) {
    let f = TempFile::new();
    let db = Database::open(&f.0).unwrap();
    (f, db)
}
fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql).unwrap_or_else(|e| panic!("{sql}\n→ {e}")).pop().unwrap() {
        Output::Rows { rows, .. } => rows,
        o => panic!("表が返りませんでした: {o:?}"),
    }
}
/// 1 行 1 列目を文字にする
fn s(db: &mut Database, sql: &str) -> String {
    rows(db, sql).remove(0).remove(0).to_string()
}
fn err(db: &mut Database, sql: &str) -> String {
    db.execute(sql).unwrap_err().to_string()
}

#[test]
fn expressions() {
    let (_f, mut db) = open();
    let cases: &[(&str, &str)] = &[
        // DECIMAL（MySQL と同じ）
        ("7 / 2", "3.5000"),
        ("1 / 3", "0.3333"),
        ("0.1 + 0.2", "0.3"),
        ("1.50 * 2", "3.00"),
        ("7 DIV 2", "3"),
        ("7 MOD 3", "1"),
        ("-7 DIV 2", "-3"),
        ("ROUND(2.675, 2)", "2.68"),
        ("ROUND(1234.5, -2)", "1200"),
        ("TRUNCATE(2.679, 2)", "2.67"),
        ("FLOOR(-1.5)", "-2"),
        ("CEIL(1.2)", "2"),
        ("1e3", "1000"),
        ("2.5e0 * 2", "5"),
        ("99999999999999999999 + 1", "100000000000000000000"),
        ("FORMAT(1234567.891, 2)", "1,234,567.89"),
        // 数字の文字列と数
        ("'5' + 1", "6"),
        ("'10' = 10", "TRUE"),
        ("'abc' = 'ABC'", "TRUE"),
        ("'Ａｂｃ' = 'abc'", "TRUE"),
        ("BINARY 'abc' = 'ABC'", "FALSE"),
        ("'abc' = 'ABC' COLLATE utf8mb4_bin", "FALSE"),
        // 演算子
        ("5 & 3", "1"),
        ("5 | 3", "7"),
        ("5 ^ 3", "6"),
        ("1 << 4", "16"),
        ("~0 = 18446744073709551615", "TRUE"),
        ("TRUE XOR FALSE", "TRUE"),
        ("NULL <=> NULL", "TRUE"),
        ("1 <=> NULL", "FALSE"),
        ("NULL IS UNKNOWN", "TRUE"),
        ("(1 > 0) IS TRUE", "TRUE"),
        ("'a_b' LIKE 'a\\_b'", "TRUE"),
        ("'axb' LIKE 'a\\_b'", "FALSE"),
        ("'10%' LIKE '10!%' ESCAPE '!'", "TRUE"),
        // 正規表現
        ("'090-1234-5678' REGEXP '^0[0-9]0-[0-9]{4}-[0-9]{4}$'", "TRUE"),
        ("'東京都港区' REGEXP '^東京'", "TRUE"),
        ("REGEXP_REPLACE('a1b22c', '[0-9]+', '#')", "a#b#c"),
        ("REGEXP_SUBSTR('注文番号 A-123', '[A-Z]-[0-9]+')", "A-123"),
        // 文字の関数
        ("SUBSTRING_INDEX('a.b.c', '.', 2)", "a.b"),
        ("SUBSTRING_INDEX('a.b.c', '.', -1)", "c"),
        ("SUBSTRING('kurasql' FROM 2 FOR 3)", "ura"),
        ("TRIM(LEADING '0' FROM '00123')", "123"),
        ("POSITION('b' IN 'abc')", "2"),
        ("FIELD('b', 'a', 'b', 'c')", "2"),
        ("FIND_IN_SET('b', 'a,b,c')", "2"),
        ("ELT(2, 'x', 'y')", "y"),
        ("HEX('AB')", "4142"),
        ("TO_BASE64('kurasql')", "a3VyYXNxbA=="),
        ("CAST(FROM_BASE64('a3VyYXNxbA==') AS CHAR)", "kurasql"),
        ("INSERT('abcdef', 2, 3, 'XY')", "aXYef"),
        ("LENGTH(UUID())", "36"),
        // MySQL にあって足したもの
        ("MAKE_SET(5, 'a', 'b', 'c')", "a,c"),
        ("EXPORT_SET(5, 'Y', 'N', ',', 4)", "Y,N,Y,N"),
        ("SOUNDEX('Robert')", "R163"),
        ("'Robert' SOUNDS LIKE 'Rupert'", "TRUE"),
        ("INTERVAL(5, 1, 3, 7)", "2"),
        ("!0", "TRUE"),
        ("'a' 'b' 'c'", "abc"),
        ("HEX(b'1000001')", "41"),
        ("CHAR(65, 66)", "AB"),
        ("CHAR(0xE38182 USING utf8mb4)", "あ"),
        ("INET_NTOA(INET_ATON('10.0.0.1'))", "10.0.0.1"),
        ("INET6_NTOA(INET6_ATON('::1'))", "::1"),
        ("IS_UUID('123e4567-e89b-12d3-a456-426614174000')", "1"),
        ("YEARWEEK('2026-01-01')", "202552"),
        ("DATE_FORMAT('2021-01-01', '%V %v %X %x')", "52 53 2020 2020"),
        ("CONVERT_TZ('2026-01-01 00:00:00', '+00:00', '+09:00')", "2026-01-01 09:00:00"),
        ("TIMESTAMP('2026-01-01', '01:00:00')", "2026-01-01 01:00:00"),
        ("GET_FORMAT(DATE, 'ISO')", "%Y-%m-%d"),
        ("TIME_FORMAT('25:30:00', '%H %k %h')", "25 25 01"),
        ("PERIOD_ADD(202601, 3)", "202604"),
        ("PERIOD_DIFF(202603, 202512)", "3"),
        ("JSON_SEARCH('[\"a\",\"b\"]', 'one', 'b')", "\"$[1]\""),
        ("JSON_MERGE_PRESERVE('{\"a\":1}', '{\"a\":2}')", "{\"a\": [1, 2]}"),
        ("JSON_OVERLAPS('[1,2]', '[2,3]')", "1"),
        ("CAST('3.7' AS SIGNED)", "3"),
        ("'a' + 1", "1"),
        // CAST
        ("CAST('2026-12-07' AS DATE)", "2026-12-07"),
        ("CAST('12.345' AS DECIMAL(5,2))", "12.35"),
        ("CAST('abcdef' AS CHAR(3))", "abc"),
        ("CAST(-1 AS SIGNED)", "-1"),
        ("CAST(1.7 AS UNSIGNED)", "2"),
        ("CONVERT('42', SIGNED)", "42"),
        // 日付
        ("DATE '2026-12-07' + INTERVAL 1 DAY", "2026-12-08"),
        ("'2026-01-31' + INTERVAL 1 MONTH", "2026-02-28"),
        ("DATE_ADD('2026-12-07 10:00:00', INTERVAL 90 MINUTE)", "2026-12-07 11:30:00"),
        ("DATE_SUB(DATE '2026-03-01', INTERVAL 1 DAY)", "2026-02-28"),
        ("DATEDIFF('2026-12-25', '2026-12-07')", "18"),
        ("TIMESTAMPDIFF(YEAR, '2000-12-08', '2026-12-07')", "25"),
        ("TIMESTAMPDIFF(MINUTE, '2026-12-07 10:00', '2026-12-07 12:30')", "150"),
        ("YEAR('2026-12-07')", "2026"),
        ("MONTH(DATE '2026-12-07')", "12"),
        ("DAYOFWEEK('2026-12-06')", "1"),
        ("WEEKDAY('2026-12-07')", "0"),
        ("QUARTER('2026-08-01')", "3"),
        ("LAST_DAY('2024-02-10')", "2024-02-29"),
        ("EXTRACT(HOUR FROM TIMESTAMP '2026-12-07 15:04:05')", "15"),
        ("DATE_FORMAT('2026-12-07 15:04:05', '%Y/%m/%d %H:%i')", "2026/12/07 15:04"),
        ("DATE_FORMAT('2026-12-07', '%W %D %M')", "Monday 7th December"),
        ("STR_TO_DATE('07/12/2026', '%d/%m/%Y')", "2026-12-07"),
        ("STR_TO_DATE('10:20', '%H:%i')", "10:20:00"),
        ("STR_TO_DATE('2026', '%Y') IS NULL", "TRUE"),
        ("STR_TO_DATE('2026年12月7日 9時5分', '%Y年%m月%d日 %H時%i分')", "2026-12-07 09:05:00"),
        ("TIME('2026-12-07 15:04:05')", "15:04:05"),
        ("TIME_TO_SEC('01:00:30')", "3630"),
        ("SEC_TO_TIME(3630)", "01:00:30"),
        ("TIMEDIFF('2026-12-07 12:00:00', '2026-12-07 10:30:00')", "01:30:00"),
        ("MAKEDATE(2026, 341)", "2026-12-07"),
        ("DATE('2026-12-07 23:59:59') = '2026-12-07'", "TRUE"),
        ("DATE '2026-12-07' < '2026-12-08'", "TRUE"),
        ("FROM_DAYS(TO_DAYS('2026-12-07'))", "2026-12-07"),
        // JSON
        (r#"JSON_EXTRACT('{"a": {"b": [10, 20]}}', '$.a.b[1]')"#, "20"),
        (r#"JSON_UNQUOTE(JSON_EXTRACT('{"name": "山田"}', '$.name'))"#, "山田"),
        (r#"JSON_EXTRACT('{"name": "山田"}', '$.name')"#, "\"山田\""),
        ("JSON_OBJECT('id', 1, 'tags', JSON_ARRAY('a', 'b'))", r#"{"id": 1, "tags": ["a", "b"]}"#),
        (r#"JSON_SET('{"a": 1}', '$.b', 2, '$.a', 9)"#, r#"{"a": 9, "b": 2}"#),
        (r#"JSON_INSERT('{"a": 1}', '$.a', 5, '$.c', 3)"#, r#"{"a": 1, "c": 3}"#),
        (r#"JSON_REMOVE('[1, 2, 3]', '$[0]')"#, "[2, 3]"),
        (r#"JSON_LENGTH('{"a": 1, "b": [1, 2]}')"#, "2"),
        (r#"JSON_KEYS('{"b": 1, "a": 2}')"#, r#"["a", "b"]"#),
        (r#"JSON_CONTAINS('[1, 2, 3]', '2')"#, "1"),
        (r#"JSON_TYPE('[1]')"#, "ARRAY"),
        ("JSON_VALID('{bad')", "0"),
        (r#"JSON_ARRAY_APPEND('{"a": [1]}', '$.a', 2)"#, r#"{"a": [1, 2]}"#),
        (r#"JSON_MERGE_PATCH('{"a": 1, "b": 2}', '{"b": null, "c": 3}')"#, r#"{"a": 1, "c": 3}"#),
        (r#"JSON_EXTRACT('[{"x": 1}, {"x": 2}]', '$[*].x')"#, "[1, 2]"),
    ];
    let mut bad = Vec::new();
    for (e, want) in cases {
        match db.execute(&format!("SELECT {e}")) {
            Ok(mut o) => {
                let got = match o.pop().unwrap() {
                    Output::Rows { mut rows, .. } => rows.remove(0).remove(0).to_string(),
                    _ => unreachable!(),
                };
                if got != *want {
                    bad.push(format!("{e} → {got}（期待 {want}）"));
                }
            }
            Err(x) => bad.push(format!("{e} → エラー {x}")),
        }
    }
    assert!(bad.is_empty(), "\n{}", bad.join("\n"));
}

#[test]
fn column_types_and_limits() {
    let (f, mut db) = open();
    db.execute(
        "CREATE TABLE 商品 (
           id INT UNSIGNED PRIMARY KEY,
           名前 VARCHAR(10) NOT NULL,
           価格 DECIMAL(8,2),
           在庫 SMALLINT,
           状態 ENUM('販売中', '停止'),
           発売日 DATE,
           更新 DATETIME(3),
           開店 TIME,
           画像 VARBINARY(4),
           属性 JSON,
           率 DOUBLE
         )",
    )
    .unwrap();
    db.execute(
        "INSERT INTO 商品 VALUES
           (1, 'りんご', 120.555, 30, '販売中', '2026-12-07', '2026-12-07 10:00:00.12345', '09:30', X'CAFE', '{\"色\": \"赤\"}', 0.5),
           (2, 'みかん', '80', '5', '停止', 20261201, NOW(), '101530', 'ab', '[1, 2]', 1)",
    )
    .unwrap();
    assert_eq!(s(&mut db, "SELECT 価格 FROM 商品 WHERE id = 1"), "120.56");
    assert_eq!(s(&mut db, "SELECT 価格 FROM 商品 WHERE id = 2"), "80.00");
    assert_eq!(s(&mut db, "SELECT 更新 FROM 商品 WHERE id = 1"), "2026-12-07 10:00:00.123000");
    assert_eq!(s(&mut db, "SELECT 開店 FROM 商品 WHERE id = 2"), "10:15:30");
    assert_eq!(s(&mut db, "SELECT 発売日 FROM 商品 WHERE id = 2"), "2026-12-01");
    assert_eq!(s(&mut db, "SELECT HEX(画像) FROM 商品 WHERE id = 1"), "CAFE");
    assert_eq!(s(&mut db, "SELECT 属性->>'$.色' FROM 商品 WHERE id = 1"), "赤");
    assert_eq!(s(&mut db, "SELECT 属性->'$[1]' FROM 商品 WHERE id = 2"), "2");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM 商品 WHERE 属性->'$[0]' = 1"), "1");
    assert_eq!(s(&mut db, "SELECT SUM(価格) FROM 商品"), "200.56");
    assert_eq!(s(&mut db, "SELECT AVG(価格) FROM 商品"), "100.280000");
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM 商品 WHERE 発売日 BETWEEN '2026-12-01' AND '2026-12-31'"), "2");
    assert_eq!(s(&mut db, "SELECT 名前 FROM 商品 WHERE 発売日 > DATE '2026-12-01'"), "りんご");
    assert_eq!(s(&mut db, "SELECT 名前 FROM 商品 WHERE id = '2'"), "みかん");
    let d = rows(&mut db, "DESCRIBE 商品");
    let types: Vec<String> = d.iter().map(|r| r[1].to_string()).collect();
    assert_eq!(types[0], "int unsigned");
    assert_eq!(types[1], "varchar(10)");
    assert_eq!(types[2], "decimal(8,2)");
    assert_eq!(types[4], "enum('販売中','停止')");

    // 入らない値
    let bad = [
        ("INSERT INTO 商品 (id, 名前) VALUES (-1, 'x')", "範囲"),
        ("INSERT INTO 商品 (id, 名前) VALUES (3, 'あいうえおかきくけこさ')", "10 文字"),
        ("INSERT INTO 商品 (id, 名前, 価格) VALUES (3, 'x', 1234567.0)", "範囲"),
        ("INSERT INTO 商品 (id, 名前, 在庫) VALUES (3, 'x', 40000)", "範囲"),
        ("INSERT INTO 商品 (id, 名前, 状態) VALUES (3, 'x', '廃番')", "選択肢"),
        ("INSERT INTO 商品 (id, 名前, 発売日) VALUES (3, 'x', '2026-02-30')", "入れられません"),
        ("INSERT INTO 商品 (id, 名前, 属性) VALUES (3, 'x', '{bad')", "入れられません"),
        ("INSERT INTO 商品 (id, 名前, 画像) VALUES (3, 'x', 'abcde')", "4 バイト"),
        ("INSERT INTO 商品 (id, 名前) VALUES ('abc', 'x')", "入れられません"),
    ];
    for (q, want) in bad {
        let e = err(&mut db, q);
        assert!(e.contains(want), "{q}\n→ {e}");
    }
    // 開き直しても同じ
    drop(db);
    let mut db = Database::open(&f.0).unwrap();
    assert_eq!(s(&mut db, "SELECT 価格 + 0.44 FROM 商品 WHERE id = 1"), "121.00");
    assert_eq!(s(&mut db, "SELECT 状態 FROM 商品 WHERE id = 2"), "停止");
    assert_eq!(s(&mut db, "SELECT DATE_FORMAT(発売日, '%Y年%c月%e日') FROM 商品 WHERE id = 1"), "2026年12月7日");
}

#[test]
fn indexes_on_new_types() {
    let (_f, mut db) = open();
    db.execute(
        "CREATE TABLE 売上 (id INT PRIMARY KEY, 日 DATE, 金額 DECIMAL(10,2), 時刻 DATETIME);
         CREATE INDEX ix_日 ON 売上 (日); CREATE INDEX ix_金額 ON 売上 (金額); CREATE INDEX ix_時刻 ON 売上 (時刻);
         BEGIN;",
    )
    .unwrap();
    for i in 0..400 {
        db.execute(&format!(
            "INSERT INTO 売上 VALUES ({i}, DATE '2026-01-01' + INTERVAL {} DAY, {}.{:02}, '2026-12-07 00:00:00' + INTERVAL {i} MINUTE)",
            i % 365,
            (i * 37) % 1000 - 300,
            i % 100
        ))
        .unwrap();
    }
    db.execute("COMMIT").unwrap();
    let plan = |db: &mut Database, w: &str| s(db, &format!("EXPLAIN SELECT * FROM 売上 WHERE {w}"));
    for (w, ix) in [
        ("日 = '2026-03-01'", "ix_日"),
        ("日 BETWEEN '2026-02-01' AND '2026-02-28'", "ix_日"),
        ("金額 > 500", "ix_金額"),
        ("金額 = 12.5", "ix_金額"),
        ("時刻 >= '2026-12-07 03:00'", "ix_時刻"),
    ] {
        assert!(plan(&mut db, w).contains(ix), "{w}");
        // インデックスを使わない書き方（+ 0 や関数）と結果が同じか
        let col = w.split_whitespace().next().unwrap();
        let slow = w.replacen(col, &format!("COALESCE({col}, NULL)"), 1);
        assert_eq!(
            rows(&mut db, &format!("SELECT COUNT(*), SUM(id) FROM 売上 WHERE {w}")),
            rows(&mut db, &format!("SELECT COUNT(*), SUM(id) FROM 売上 WHERE {slow}")),
            "{w}"
        );
    }
    // 桁が合わない値（12.345 は DECIMAL(10,2) に無い）は全件読みで 0 件
    assert_eq!(s(&mut db, "SELECT COUNT(*) FROM 売上 WHERE 金額 = 12.345"), "0");
}

#[test]
fn aggregates_on_new_types() {
    let (_f, mut db) = open();
    db.execute(
        "CREATE TABLE t (g TEXT, d DATE, x DECIMAL(6,2), j JSON);
         INSERT INTO t VALUES ('a', '2026-01-05', 1.10, '{\"k\": 1}'), ('a', '2026-03-01', 2.20, '[1]'),
                              ('b', '2025-12-31', 3.30, NULL);",
    )
    .unwrap();
    assert_eq!(s(&mut db, "SELECT MIN(d) FROM t"), "2025-12-31");
    assert_eq!(s(&mut db, "SELECT MAX(d) FROM t WHERE g = 'a'"), "2026-03-01");
    assert_eq!(s(&mut db, "SELECT SUM(x) FROM t"), "6.60");
    assert_eq!(s(&mut db, "SELECT JSON_ARRAYAGG(g) FROM t"), r#"["a", "a", "b"]"#);
    assert_eq!(s(&mut db, "SELECT JSON_OBJECTAGG(g, x) FROM t WHERE g = 'b'"), r#"{"b": 3.3}"#);
    assert_eq!(
        rows(&mut db, "SELECT YEAR(d) AS y, COUNT(*) FROM t GROUP BY y ORDER BY y")
            .iter()
            .map(|r| format!("{}:{}", r[0], r[1]))
            .collect::<Vec<_>>(),
        vec!["2025:1", "2026:2"]
    );
    assert_eq!(s(&mut db, "SELECT STDDEV_POP(x) FROM t"), format!("{}", (((1.1f64 - 2.2).powi(2) + 0.0 + (3.3f64 - 2.2).powi(2)) / 3.0).sqrt()));
}

#[test]
fn kana_and_width_insensitive_text() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    let r = |db: &mut Database, sql: &str| -> Vec<String> {
        match db.execute(sql).unwrap().pop().unwrap() {
            Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect(),
            o => panic!("{o:?}"),
        }
    };
    // ひらがな・カタカナ・半角カナ・全角英数字・大文字小文字は同じ。濁点・半濁点は区別する
    assert_eq!(
        r(&mut db, "SELECT 'アイウ' = 'あいう', 'ｶﾞｷﾞ' = 'ガギ', 'ﾊﾟﾝ' = 'ぱん', 'ハハ' = 'パパ', 'ＡＢＣ' = 'abc', 'ヴァ' = 'ゔぁ'"),
        ["TRUE|TRUE|TRUE|FALSE|TRUE|TRUE"]
    );
    // 区別したいとき
    assert_eq!(r(&mut db, "SELECT 'カ' = BINARY 'か', 'カ' = 'か' COLLATE utf8mb4_ja_0900_as_cs, 'カ' = 'か' COLLATE utf8mb4_0900_ai_ci"), ["FALSE|FALSE|TRUE"]);
    // LIKE・INSTR・LOCATE・STRCMP も同じ（位置は元の文字で数える）
    assert_eq!(
        r(&mut db, "SELECT 'トウキョウト' LIKE '%きょう%', INSTR('ﾄｳｷｮｳﾀﾞ', 'だ'), LOCATE('キョ', 'とうきょう'), STRCMP('あ', 'ア')"),
        ["TRUE|6|3|0"]
    );
    // インデックス・一意・GROUP BY・全文検索も同じ
    db.execute(
        "CREATE TABLE p (id INT PRIMARY KEY, name VARCHAR(20) UNIQUE, kana VARCHAR(20), INDEX (kana), FULLTEXT (kana));
         INSERT INTO p VALUES (1, 'りんご', 'リンゴ'), (2, 'ミカン', 'みかん'), (3, 'ﾊﾞﾅﾅ', 'ばなな');",
    )
    .unwrap();
    assert!(db.execute("INSERT INTO p VALUES (4, 'リンゴ', 'x')").unwrap_err().to_string().contains("既に"));
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE kana = 'りんご'"), ["1"]);
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE name = 'バナナ'"), ["3"]);
    assert_eq!(r(&mut db, "SELECT COUNT(*) FROM (SELECT 'ア' AS k UNION ALL SELECT 'あ' UNION ALL SELECT 'ｱ') x GROUP BY k"), ["3"]);
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE MATCH(kana) AGAINST ('ミカン')"), ["2"]);
}

#[test]
fn exact_equality_operator() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    let r = |db: &mut Database, sql: &str| -> Vec<String> {
        match db.execute(sql).unwrap().pop().unwrap() {
            Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect(),
            o => panic!("{o:?}"),
        }
    };
    // == は文字を完全に一致で比べる。数などは = と同じ
    assert_eq!(
        r(&mut db, "SELECT 'カ' == 'カ', 'カ' == 'か', 'abc' == 'ABC', 'ａ' == 'a', 1 == 1.0, NULL == 'x', 'カ' !== 'か', 'カ' = 'か'"),
        ["TRUE|FALSE|FALSE|FALSE|TRUE|NULL|TRUE|TRUE"]
    );
    db.execute(
        "CREATE TABLE p (id INT PRIMARY KEY, name VARCHAR(20), INDEX (name));
         INSERT INTO p VALUES (1, 'りんご'), (2, 'リンゴ'), (3, 'ﾘﾝｺﾞ'), (4, 'RINGO'), (5, 'ringo');",
    )
    .unwrap();
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE name = 'りんご' ORDER BY id"), ["1", "2", "3"]);
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE name == 'リンゴ'"), ["2"]);
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE name == 'ringo'"), ["5"]);
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE name !== 'りんご' AND name = 'りんご' ORDER BY id"), ["2", "3"]);
    // インデックスで候補を絞ってから確かめる
    assert!(r(&mut db, "EXPLAIN SELECT id FROM p WHERE name == 'リンゴ'")[0].contains("インデックス"));
    // 結合・UPDATE・ANY でも
    assert_eq!(r(&mut db, "SELECT a.id, b.id FROM p a JOIN p b ON a.name == b.name WHERE a.id <= 3 ORDER BY 1"), ["1|1", "2|2", "3|3"]);
    db.execute("UPDATE p SET name = 'x' WHERE name == 'ﾘﾝｺﾞ'").unwrap();
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE name = 'x'"), ["3"]);
    assert_eq!(r(&mut db, "SELECT 'りんご' == ANY (SELECT name FROM p), 'リンゴ' == ALL (SELECT name FROM p)"), ["TRUE|FALSE"]);
}

#[test]
fn exact_compare_setting() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    let r = |db: &mut Database, sql: &str| -> Vec<String> {
        match db.execute(sql).unwrap().pop().unwrap() {
            Output::Rows { rows, .. } => rows.iter().map(|r| r.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("|")).collect(),
            o => panic!("{o:?}"),
        }
    };
    db.execute(
        "CREATE TABLE p (id INT PRIMARY KEY, name VARCHAR(20), INDEX (name));
         INSERT INTO p VALUES (1, 'りんご'), (2, 'リンゴ'), (3, 'ﾘﾝｺﾞ'), (4, 'RINGO'), (5, 'ringo');
         CREATE TABLE q (name VARCHAR(20)); INSERT INTO q VALUES ('リンゴ'), ('ringo');",
    )
    .unwrap();
    assert_eq!(r(&mut db, "SELECT @@kurasql_exact_compare, 'カ' = 'か'"), ["0|TRUE"]);
    db.execute("SET kurasql_exact_compare = ON").unwrap();
    // = <> IN LIKE <=> ANY も完全に一致で比べる。数は今までどおり
    assert_eq!(
        r(&mut db, "SELECT @@kurasql_exact_compare, 'カ' = 'か', 'カ' <> 'か', 'a' IN ('A', 'b'), 'ABC' LIKE 'a%', 'カ' <=> 'か', 1 = 1.0, 'カ' = 'カ'"),
        ["1|FALSE|TRUE|FALSE|FALSE|FALSE|TRUE|TRUE"]
    );
    // インデックス・結合・サブクエリ・UPDATE でも（候補を取ってから確かめる）
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE name = 'リンゴ'"), ["2"]);
    assert_eq!(r(&mut db, "SELECT p.id FROM p JOIN q ON p.name = q.name ORDER BY p.id"), ["2", "5"]);
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.name = p.name) ORDER BY id"), ["2", "5"]);
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE name IN (SELECT name FROM q) ORDER BY id"), ["2", "5"]);
    db.execute("UPDATE p SET name = 'x' WHERE name = 'ﾘﾝｺﾞ'").unwrap();
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE name = 'x'"), ["3"]);
    // 一意・GROUP BY は表の決まりなので変わらない
    assert_eq!(r(&mut db, "SELECT COUNT(*) FROM (SELECT name FROM q UNION SELECT 'りんご') t"), ["2"]);
    db.execute("SET kurasql_exact_compare = 0").unwrap();
    // 設定なしでも、相関サブクエリの == は行ごとに正しく比べる
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE EXISTS (SELECT 1 FROM q WHERE q.name == p.name) ORDER BY id"), ["2", "5"]);
    assert_eq!(r(&mut db, "SELECT id FROM p WHERE name = 'リンゴ' ORDER BY id"), ["1", "2"]);
}

#[test]
fn blob_text_limits_and_binary_padding() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE c (id INT AUTO_INCREMENT PRIMARY KEY, t TINYBLOB, b BLOB, m MEDIUMBLOB, tt TINYTEXT, tx TEXT, bn BINARY(3), vb VARBINARY(3))").unwrap();
    let ok = |db: &mut Database, sql: &str| db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let too_long = |db: &mut Database, sql: &str| {
        let e = db.execute(sql).unwrap_err().to_string();
        assert!(e.contains("バイトまで") || e.contains("文字まで"), "{sql}: {e}");
    };
    ok(&mut db, "INSERT INTO c (t) VALUES (REPEAT('x', 255))");
    too_long(&mut db, "INSERT INTO c (t) VALUES (REPEAT('x', 256))");
    ok(&mut db, "INSERT INTO c (b) VALUES (REPEAT('x', 65535))");
    too_long(&mut db, "INSERT INTO c (b) VALUES (REPEAT('x', 65536))");
    ok(&mut db, "INSERT INTO c (m) VALUES (REPEAT('x', 70000))");
    // TEXT もバイト数で数える（あ は 3 バイト）
    ok(&mut db, "INSERT INTO c (tt) VALUES (REPEAT('あ', 85))");
    too_long(&mut db, "INSERT INTO c (tt) VALUES (REPEAT('あ', 86))");
    too_long(&mut db, "INSERT INTO c (tx) VALUES (REPEAT('x', 65536))");
    too_long(&mut db, "UPDATE c SET t = REPEAT('y', 300) WHERE id = 1");
    // BINARY(n) は 0x00 で埋める
    ok(&mut db, "INSERT INTO c (bn, vb) VALUES ('a', 'a')");
    let r = match db.execute("SELECT HEX(bn), LENGTH(bn), bn = 'a', bn = 'a\\0\\0', HEX(vb) FROM c WHERE bn IS NOT NULL").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows[0].iter().map(|v| v.to_string()).collect::<Vec<_>>(),
        o => panic!("{o:?}"),
    };
    assert_eq!(r, ["610000", "3", "FALSE", "TRUE", "61"]);
    // 厳密でないとき（sql_mode に STRICT が無い）は切り詰めて警告
    ok(&mut db, "SET SESSION sql_mode = ''");
    ok(&mut db, "INSERT INTO c (t, bn, tt) VALUES (REPEAT('z', 300), 'abcdef', REPEAT('あ', 100))");
    match db.execute("SHOW WARNINGS").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => assert!(rows.iter().all(|r| r[1] == Value::Int(1265)) && rows.len() == 3, "{rows:?}"),
        o => panic!("{o:?}"),
    }
    let r = match db.execute("SELECT LENGTH(t), HEX(bn), OCTET_LENGTH(tt) FROM c WHERE t LIKE 'z%'").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => rows[0].iter().map(|v| v.to_string()).collect::<Vec<_>>(),
        o => panic!("{o:?}"),
    };
    assert_eq!(r, ["255", "616263", "255"]);
}

#[test]
fn auto_increment_like_mysql() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    let ids = |db: &mut Database, sql: &str| -> Vec<String> {
        match db.execute(sql).unwrap().pop().unwrap() {
            Output::Rows { rows, .. } => rows.iter().map(|r| r[0].to_string()).collect(),
            o => panic!("{o:?}"),
        }
    };
    db.execute("CREATE TABLE a (id INT AUTO_INCREMENT PRIMARY KEY, v INT)").unwrap();
    // increment・offset
    db.execute("INSERT INTO a (v) VALUES (1); SET @@auto_increment_increment = 10; SET @@auto_increment_offset = 3").unwrap();
    db.execute("INSERT INTO a (v) VALUES (2), (3)").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM a ORDER BY id"), ["1", "3", "13"]);
    assert_eq!(ids(&mut db, "SELECT LAST_INSERT_ID()"), ["3"]);
    db.execute("SET @@auto_increment_increment = 1; SET @@auto_increment_offset = 1").unwrap();
    // NO_AUTO_VALUE_ON_ZERO（mysqldump の出力を戻すとき）
    db.execute("SET sql_mode = 'NO_AUTO_VALUE_ON_ZERO'; INSERT INTO a VALUES (0, 0); SET sql_mode = DEFAULT; INSERT INTO a VALUES (0, 9)").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM a ORDER BY id"), ["0", "1", "3", "13", "14"]);
    // 型の上限に達したら、上限の値をもう一度使う（重複のエラー）
    db.execute("CREATE TABLE s (id TINYINT AUTO_INCREMENT PRIMARY KEY, v INT) AUTO_INCREMENT = 126").unwrap();
    db.execute("INSERT INTO s (v) VALUES (1); INSERT INTO s (v) VALUES (2)").unwrap();
    assert_eq!(ids(&mut db, "SELECT id FROM s ORDER BY id"), ["126", "127"]);
    let e = db.execute("INSERT INTO s (v) VALUES (3)").unwrap_err().to_string();
    assert!(e.contains("127") && e.contains("既に"), "{e}");
}

#[test]
fn headers_are_written_text_and_origins_follow_the_table() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute("CREATE TABLE t (id INT UNSIGNED NOT NULL AUTO_INCREMENT PRIMARY KEY, vc VARCHAR(20), tm TIME(3))").unwrap();
    db.execute("INSERT INTO t (vc, tm) VALUES ('x', '10:11:12.25')").unwrap();
    // 見出しは書いたまま（MySQL と同じ）。文字列の定数は中身、列は列名
    let out = db.execute("SELECT count(*), 1+1, 1 + 1, 'あ', t.vc, (id) FROM t GROUP BY id, vc").unwrap().pop().unwrap();
    let Output::Rows { columns, .. } = out else { panic!() };
    assert_eq!(columns, vec!["count(*)", "1+1", "1 + 1", "あ", "vc", "(id)"]);
    // 列の元：表の列そのものなら定義が分かる
    db.execute("SELECT *, id AS x, id + 1 FROM t").unwrap();
    let o = kurasql::resultmeta::take_result_origins();
    assert_eq!(o.len(), 5);
    let id = o[0].as_ref().unwrap();
    assert!(id.primary_key && id.auto_increment && id.not_null && id.info.unsigned);
    assert_eq!(o[2].as_ref().unwrap().info.fsp, 3);
    assert_eq!(o[3].as_ref().unwrap().column, "id");
    assert!(o[4].is_none());
    // ビューの見出しも書いたまま
    db.execute("CREATE VIEW v AS SELECT id*2, vc FROM t").unwrap();
    let Output::Rows { columns, .. } = db.execute("SELECT * FROM v").unwrap().pop().unwrap() else { panic!() };
    assert_eq!(columns, vec!["id*2", "vc"]);
}

/// 日時の式の結果の列にも、秒の小数の桁数が付く（MySQL と同じ桁数で返す）
#[test]
fn temporal_expression_fsp() {
    let (_f, mut db) = open();
    db.execute("CREATE TABLE f (id INT PRIMARY KEY, a DATETIME, b DATETIME(3), c TIME(2), d TIMESTAMP(6))").unwrap();
    db.execute("INSERT INTO f VALUES (1, '2026-01-02 03:04:05', '2026-01-02 03:04:05.123456', '03:04:05.9876', '2026-01-02 03:04:05.5')").unwrap();
    let fsps = |db: &mut Database, sql: &str| -> Vec<Option<u8>> {
        db.execute(sql).unwrap();
        kurasql::resultmeta::take_result_origins().into_iter().map(|o| o.map(|o| o.info.fsp)).collect()
    };
    assert_eq!(fsps(&mut db, "SELECT MAX(b), MIN(c) FROM f"), vec![Some(3), Some(2)]);
    assert_eq!(
        fsps(&mut db, "SELECT b + INTERVAL 1 SECOND, IFNULL(b, a), NOW(3), CURTIME(2), CAST(a AS DATETIME(4)), CASE WHEN id = 1 THEN b ELSE d END FROM f"),
        vec![Some(3), Some(3), Some(3), Some(2), Some(4), Some(6)]
    );
    // 日時でない式は付けない
    assert_eq!(fsps(&mut db, "SELECT id + 1, CONCAT(b) FROM f"), vec![None, None]);
    // 桁数ちょうどの文字にする
    let v = rows(&mut db, "SELECT b, c FROM f").remove(0);
    assert_eq!(kurasql::value::temporal_text(&v[0], 3).as_deref(), Some("2026-01-02 03:04:05.123"));
    assert_eq!(kurasql::value::temporal_text(&v[0], 0).as_deref(), Some("2026-01-02 03:04:05"));
    assert_eq!(kurasql::value::temporal_text(&v[1], 2).as_deref(), Some("03:04:05.99"));
    // NULL を許す TIMESTAMP は NULL と書く（MySQL と同じ）
    assert!(rows(&mut db, "SHOW CREATE TABLE f")[0][1].to_string().contains("`d` timestamp(6) NULL DEFAULT NULL"));
}

#[test]
fn year_column_two_digits_and_decimal_unsigned() {
    let (_f, mut db) = open();
    db.execute("CREATE TABLE y (a YEAR, d DECIMAL(5,2) UNSIGNED)").unwrap();
    db.execute("INSERT INTO y (a) VALUES (99), (5), ('0'), (0), (2155)").unwrap();
    let r = rows(&mut db, "SELECT a FROM y ORDER BY a");
    let got: Vec<String> = r.iter().map(|x| x[0].to_string()).collect();
    assert_eq!(got, ["0", "1999", "2000", "2005", "2155"]);
    assert!(db.execute("INSERT INTO y (a) VALUES (1900)").is_err());
    assert!(db.execute("INSERT INTO y (d) VALUES (-1)").is_err());
    db.execute("INSERT INTO y (d) VALUES (1.5)").unwrap();
    // 書き込みの値で数でない文字を計算に使うと、厳格モードではエラー（SELECT では警告）
    assert!(db.execute("INSERT INTO y (d) VALUES ('x' + 1)").is_err());
    match db.execute("SHOW CREATE TABLE y").unwrap().pop().unwrap() {
        Output::Rows { rows, .. } => assert!(rows[0][1].to_string().contains("decimal(5,2) unsigned"), "{}", rows[0][1]),
        _ => panic!(),
    }
}

/// ORDER BY の ENUM の列は、定義した順で並ぶ（MySQL と同じ。文字の順ではない）
#[test]
fn enum_orders_by_definition() {
    let (_f, mut db) = open();
    db.execute(
        "CREATE TABLE e1 (id INT PRIMARY KEY, t ENUM('income','expense','zz') NULL, s INT, KEY (t));
         INSERT INTO e1 VALUES (1,'expense',2),(2,'income',1),(3,NULL,0),(4,'zz',5),(5,'income',0),(6,'expense',1);
         CREATE TABLE e2 (id INT PRIMARY KEY, e1_id INT);
         INSERT INTO e2 VALUES (10,1),(11,2),(12,4)",
    )
    .unwrap();
    let ids = |db: &mut Database, q: &str| rows(db, q).into_iter().map(|r| r[0].to_string()).collect::<Vec<_>>().join(" ");
    assert_eq!(ids(&mut db, "SELECT id FROM e1 ORDER BY t, s"), "3 5 2 6 1 4");
    assert_eq!(ids(&mut db, "SELECT id FROM e1 ORDER BY t DESC, id"), "4 1 6 2 5 3");
    assert_eq!(ids(&mut db, "SELECT DISTINCT t FROM e1 ORDER BY t"), "NULL income expense zz");
    assert_eq!(ids(&mut db, "SELECT t, COUNT(*) FROM e1 GROUP BY t ORDER BY t"), "NULL income expense zz");
    assert_eq!(ids(&mut db, "SELECT e2.id FROM e2 JOIN e1 x ON x.id = e2.e1_id ORDER BY x.t"), "11 10 12");
    assert_eq!(ids(&mut db, "SELECT id FROM e1 ORDER BY t LIMIT 3"), "3 2 5");
    // 別名が同じ名前の式なら、その式（文字）の順
    assert_eq!(ids(&mut db, "SELECT id, CONCAT('', t) AS t FROM e1 WHERE t IS NOT NULL ORDER BY t, id"), "1 6 2 5 4");
    // 比べるのは文字どうし
    assert_eq!(ids(&mut db, "SELECT id FROM e1 WHERE t > 'f' ORDER BY id"), "2 4 5");
}
