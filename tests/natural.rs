//! 普段の言葉での問い合わせ（日本語のお願い → SQL）
use hakodb::{Database, Output};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

static N: AtomicUsize = AtomicUsize::new(0);

struct TempFile(PathBuf);
impl TempFile {
    fn new() -> TempFile {
        let p = std::env::temp_dir().join(format!("hakodb-nl-{}-{}.hdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
        let t = TempFile(p);
        t.clean();
        t
    }
    fn clean(&self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(format!("{}-wal", self.0.display()));
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        self.clean();
    }
}

fn setup() -> (TempFile, Database) {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE 商品 (番号 INT PRIMARY KEY, 名前 VARCHAR(20), 分類 VARCHAR(10), 価格 INT COMMENT '別名：値段、金額', 入荷日 DATE);
         INSERT INTO 商品 VALUES (1,'りんご','果物',120,'2026-11-03'),(2,'みかん','果物',80,'2026-12-01'),(3,'バナナ','果物',60,'2026-12-05'),
           (4,'牛乳','飲料',180,'2026-12-06'),(5,'お茶','飲料',100,'2026-11-20'),(6,'パン','食品',150,NULL),(7,'りんごジュース','飲料',130,'2026-12-07');",
    )
    .unwrap();
    (f, db)
}

fn sql(db: &mut Database, text: &str) -> String {
    db.natural_to_sql(text).unwrap_or_else(|e| panic!("{text}\n→ {e}"))
}

/// 結果の 1 列目を並べる
fn col(db: &mut Database, text: &str) -> Vec<String> {
    match db.ask(text).unwrap_or_else(|e| panic!("{text}\n→ {e}")).1 {
        Output::Rows { rows, .. } => rows.iter().map(|r| r[0].to_string()).collect(),
        o => panic!("{o:?}"),
    }
}

#[test]
fn reads_everyday_requests() {
    let (_f, mut db) = setup();
    for (text, want) in [
        ("商品から値段が100円以下のものを抽出してほしい、先頭10件だけ出して", "SELECT * FROM `商品` WHERE `価格` <= 100 LIMIT 10"),
        ("値段が高い順に3つ見せて", "SELECT * FROM `商品` ORDER BY `価格` DESC LIMIT 3"),
        ("りんごの値段は？", "SELECT `価格` FROM `商品` WHERE `名前` = 'りんご'"),
        ("商品は全部で何件？", "SELECT COUNT(*) AS `件数` FROM `商品`"),
        ("分類ごとの平均の値段", "SELECT `分類`, AVG(`価格`) AS `平均_価格` FROM `商品` GROUP BY `分類`"),
        ("一番安い商品", "SELECT * FROM `商品` WHERE `価格` IS NOT NULL ORDER BY `価格` LIMIT 1"),
        ("名前に「りんご」を含む商品", "SELECT * FROM `商品` WHERE `名前` LIKE '%りんご%'"),
        ("値段が100円から150円までの商品を安い順に", "SELECT * FROM `商品` WHERE `価格` BETWEEN 100 AND 150 ORDER BY `価格`"),
        ("果物の名前と値段", "SELECT `名前`, `価格` FROM `商品` WHERE `分類` = '果物'"),
        ("入荷日が空の商品", "SELECT * FROM `商品` WHERE `入荷日` IS NULL"),
        ("値段が100円以上で果物の商品", "SELECT * FROM `商品` WHERE `価格` >= 100 AND `分類` = '果物'"),
        ("値段が150円を超える商品の数", "SELECT COUNT(*) AS `件数` FROM `商品` WHERE `価格` > 150"),
        ("飲料の合計金額", "SELECT SUM(`価格`) AS `合計_価格` FROM `商品` WHERE `分類` = '飲料'"),
        ("名前がりで始まる商品", "SELECT * FROM `商品` WHERE `名前` LIKE 'り%'"),
        ("値段が安い順に先頭3件の名前を見せて", "SELECT `名前` FROM `商品` ORDER BY `価格` LIMIT 3"),
        ("値段が１２０円の商品", "SELECT * FROM `商品` WHERE `価格` = 120"),
        ("1万円以下の商品は何件", "SELECT COUNT(*) AS `件数` FROM `商品` WHERE `価格` <= 10000"),
        ("分類ごとの件数", "SELECT `分類`, COUNT(*) AS `件数` FROM `商品` GROUP BY `分類`"),
        ("果物の一番高いもの", "SELECT * FROM `商品` WHERE `分類` = '果物' AND `価格` IS NOT NULL ORDER BY `価格` DESC LIMIT 1"),
        ("分類が飲料または果物の商品の名前", "SELECT `名前` FROM `商品` WHERE `分類` = '飲料' OR `分類` = '果物'"),
        ("値段が100円未満の名前は？", "SELECT `名前` FROM `商品` WHERE `価格` < 100"),
    ] {
        assert_eq!(sql(&mut db, text), want, "{text}");
    }
    // 実際に実行した結果
    assert_eq!(col(&mut db, "商品から値段が100円以下のものを抽出してほしい、先頭10件だけ出して"), ["2", "3", "5"]);
    assert_eq!(col(&mut db, "りんごの値段は？"), ["120"]);
    assert_eq!(col(&mut db, "商品は全部で何件？"), ["7"]);
    // 日付（今月）は、表の日付の列が 1 つならそれ。「入荷した」は列「入荷日」のこと
    assert!(sql(&mut db, "今月入荷した商品の名前").contains("`入荷日` >= CURDATE()"));
    // SQL にして：実行せずに SQL を返す
    assert_eq!(col(&mut db, "値段が100以上の名前をSQLにして"), ["SELECT `名前` FROM `商品` WHERE `価格` >= 100"]);
}

#[test]
fn refuses_what_it_cannot_read() {
    let (_f, mut db) = setup();
    let err = |db: &mut Database, t: &str| db.natural_to_sql(t).unwrap_err().to_string();
    assert!(err(&mut db, "パイナップルの値段").contains("パイナップル"));
    db.execute("CREATE TABLE 顧客 (番号 INT PRIMARY KEY, 名前 VARCHAR(20))").unwrap();
    // 表が 2 つあって、どちらか決められない
    assert!(err(&mut db, "名前の一覧").contains("決められません"));
    // 表の名前があれば決まる
    assert_eq!(sql(&mut db, "顧客の名前の一覧"), "SELECT `名前` FROM `顧客`");
    // SQL もそのまま使える（英語で始まる文は SQL）
    assert!(db.execute("SELECT COUNT(*) FROM 商品").is_ok());
}

#[test]
fn joins_tables_by_foreign_keys() {
    let f = TempFile::new();
    let mut db = Database::open(&f.0).unwrap();
    db.execute(
        "CREATE TABLE 顧客 (番号 INT PRIMARY KEY, 名前 VARCHAR(20), 地域 VARCHAR(10));
         CREATE TABLE 注文 (番号 INT PRIMARY KEY, 顧客番号 INT, 金額 INT COMMENT '別名：値段、売上', 注文日 DATE, FOREIGN KEY (顧客番号) REFERENCES 顧客(番号));
         INSERT INTO 顧客 VALUES (1,'山田','東京'),(2,'佐藤','大阪'),(3,'鈴木','東京');
         INSERT INTO 注文 VALUES (1,1,1000,'2026-12-01'),(2,1,2500,'2026-12-03'),(3,2,800,'2026-11-20'),(4,3,4000,'2026-12-05');",
    )
    .unwrap();
    let j = "FROM `注文` JOIN `顧客` ON `注文`.`顧客番号` = `顧客`.`番号`";
    for (text, want) in [
        ("山田さんの注文", format!("SELECT `注文`.* {j} WHERE `顧客`.`名前` = '山田'")),
        ("顧客ごとの注文の合計金額", format!("SELECT `顧客`.`名前`, SUM(`注文`.`金額`) AS `合計_金額` {j} GROUP BY `顧客`.`名前`")),
        ("東京の顧客の注文の件数", format!("SELECT COUNT(*) AS `件数` {j} WHERE `顧客`.`地域` = '東京'")),
        ("注文の金額が1000円以上の顧客の名前", format!("SELECT DISTINCT `顧客`.`名前` {j} WHERE `注文`.`金額` >= 1000")),
        ("顧客の名前と注文の金額を金額の高い順に", format!("SELECT `顧客`.`名前`, `注文`.`金額` {j} ORDER BY `注文`.`金額` DESC")),
        ("佐藤様の注文の金額", format!("SELECT `注文`.`金額` {j} WHERE `顧客`.`名前` = '佐藤'")),
    ] {
        assert_eq!(sql(&mut db, text), want, "{text}");
    }
    assert!(sql(&mut db, "今月の注文の合計").starts_with("SELECT SUM(`金額`) AS `合計_金額` FROM `注文` WHERE `注文日` >="));
    assert_eq!(col(&mut db, "顧客ごとの注文の合計金額"), ["山田", "佐藤", "鈴木"]);
    assert_eq!(col(&mut db, "注文の金額が1000円以上の顧客の名前"), ["山田", "鈴木"]);
}

#[test]
fn writes_wait_for_confirmation() {
    let (_f, mut db) = setup();
    let ask = |db: &mut Database, t: &str| db.ask(t).unwrap_or_else(|e| panic!("{t}\n→ {e}"));
    // 変更：何行変わるかを見せて「はい」を待つ
    let (sql, out) = ask(&mut db, "りんごの値段を150円に変更して");
    assert_eq!(sql, "UPDATE `商品` SET `価格` = 150 WHERE `名前` = 'りんご'");
    match out {
        Output::Rows { rows, .. } => assert!(rows[0][0].to_string().starts_with("1 行を変更します")),
        o => panic!("{o:?}"),
    }
    assert_eq!(col(&mut db, "りんごの値段は？"), ["120"]);
    assert!(matches!(ask(&mut db, "はい").1, Output::Affected(1)));
    assert_eq!(col(&mut db, "りんごの値段は？"), ["150"]);
    // 削除：「いいえ」で取りやめ
    let (sql, _) = ask(&mut db, "値段が70円未満の商品を削除");
    assert_eq!(sql, "DELETE FROM `商品` WHERE `価格` < 70");
    ask(&mut db, "いいえ");
    assert_eq!(col(&mut db, "商品は全部で何件？"), ["7"]);
    assert!(db.ask("はい").is_err());
    // 追加
    let (sql, _) = ask(&mut db, "商品に番号が8、名前がぶどう、値段が300で追加");
    assert_eq!(sql, "INSERT INTO `商品` (`番号`, `名前`, `価格`) VALUES (8, 'ぶどう', 300)");
    ask(&mut db, "はい。");
    assert_eq!(col(&mut db, "ぶどうの値段"), ["300"]);
    // 条件の無い削除・変更は受け付けない
    assert!(db.ask("商品を全部消して").unwrap_err().to_string().contains("全部の行"));
}

#[test]
fn more_phrases() {
    let (_f, mut db) = setup();
    for (text, want) in [
        ("果物以外の商品", "SELECT * FROM `商品` WHERE `分類` <> '果物'"),
        ("りんごを除いて値段が100円以上の商品", "SELECT * FROM `商品` WHERE `名前` <> 'りんご' AND `価格` >= 100"),
        ("値段が3番目に高い商品", "SELECT * FROM `商品` WHERE `価格` IS NOT NULL ORDER BY `価格` DESC LIMIT 1 OFFSET 2"),
        ("上から2番目に安い商品の名前", "SELECT `名前` FROM `商品` WHERE `価格` IS NOT NULL ORDER BY `価格` LIMIT 1 OFFSET 1"),
        ("値段が平均より高い商品", "SELECT * FROM `商品` WHERE `価格` > (SELECT AVG(`価格`) FROM `商品`)"),
        ("平均以上の商品の名前", "SELECT `名前` FROM `商品` WHERE `価格` >= (SELECT AVG(`価格`) FROM `商品`)"),
        ("りんごかみかんの値段", "SELECT `価格` FROM `商品` WHERE `名前` IN ('りんご', 'みかん')"),
        ("りんごとバナナと牛乳の値段", "SELECT `価格` FROM `商品` WHERE `名前` IN ('りんご', 'バナナ', '牛乳')"),
        ("分類の種類", "SELECT DISTINCT `分類` FROM `商品`"),
        ("分類は何種類？", "SELECT COUNT(DISTINCT `分類`) AS `種類_分類` FROM `商品`"),
        ("最新の3件", "SELECT * FROM `商品` WHERE `入荷日` IS NOT NULL ORDER BY `入荷日` DESC LIMIT 3"),
        ("一番古い商品", "SELECT * FROM `商品` WHERE `入荷日` IS NOT NULL ORDER BY `入荷日` LIMIT 1"),
        ("入荷日が新しい順に5件の名前", "SELECT `名前` FROM `商品` ORDER BY `入荷日` DESC LIMIT 5"),
        ("2番目に新しい商品", "SELECT * FROM `商品` WHERE `入荷日` IS NOT NULL ORDER BY `入荷日` DESC LIMIT 1 OFFSET 1"),
    ] {
        assert_eq!(sql(&mut db, text), want, "{text}");
    }
    assert_eq!(col(&mut db, "値段が3番目に高い商品"), ["7"]);
    assert_eq!(col(&mut db, "一番古い商品"), ["1"]);
    assert_eq!(col(&mut db, "分類は何種類？"), ["3"]);
}
