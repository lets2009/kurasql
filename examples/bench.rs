//! 速さを測る：cargo run --release --example bench [行数]
//! よく使う操作を順に流し、それぞれの時間を表示する
use kurasql::{Database, Output};
use std::time::Instant;

fn main() {
    let n: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(100_000);
    let dir = std::env::temp_dir().join(format!("kurasql-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("b.hdb");
    let mut db = Database::open(&path).unwrap();
    // BENCH_SYNC=2：確定の同期を 1 秒ごとにまとめる（innodb_flush_log_at_trx_commit = 2）
    if let Ok(m) = std::env::var("BENCH_SYNC") {
        db.set_flush_log_at_trx_commit(m.parse().unwrap()).unwrap();
    }
    let mut run = |label: &str, sqls: &mut dyn Iterator<Item = String>| {
        let t0 = Instant::now();
        let mut k = 0;
        let mut last = None;
        for s in sqls {
            last = Some(db.execute(&s).unwrap_or_else(|e| panic!("{s}: {e}")));
            k += 1;
        }
        let el = t0.elapsed().as_secs_f64();
        let rows = match last.and_then(|mut v| v.pop()) {
            Some(Output::Rows { rows, .. }) => format!("{} 行", rows.len()),
            _ => String::new(),
        };
        println!("{label:<40} {:>8.3} 秒  {:>7} 回  {:>9.1} 回/秒  {rows}", el, k, k as f64 / el);
    };
    run("CREATE", &mut std::iter::once(
        "CREATE TABLE item (id INT PRIMARY KEY, cat INT, name VARCHAR(50), price INT, note TEXT, INDEX (cat)); \
         CREATE TABLE cat (id INT PRIMARY KEY, name VARCHAR(50))".to_string()));
    run("cat 100 行", &mut std::iter::once(format!("INSERT INTO cat VALUES {}",
        (0..100).map(|i| format!("({i}, '分類{i}')")).collect::<Vec<_>>().join(","))));
    // 1 文 1000 行ずつ
    run("INSERT 1000 行ずつ（自動確定）", &mut (0..n / 1000).map(|b| format!("INSERT INTO item VALUES {}",
        (b * 1000..(b + 1) * 1000).map(|i| format!("({i}, {}, '商品{i}', {}, 'メモ')", i % 100, (i * 37) % 10000)).collect::<Vec<_>>().join(","))));
    run("INSERT 1 行ずつ 2000 回（自動確定）", &mut (n..n + 2000).map(|i| format!("INSERT INTO item VALUES ({i}, 1, 'x', 1, '')")));
    run("INSERT 1 行ずつ 20000 回（1 トランザクション）", &mut std::iter::once("BEGIN".to_string())
        .chain((n + 2000..n + 22000).map(|i| format!("INSERT INTO item VALUES ({i}, 2, 'y', 2, '')")))
        .chain(std::iter::once("COMMIT".to_string())));
    run("主キーで 1 行 SELECT × 20000", &mut (0..20000).map(|i| format!("SELECT * FROM item WHERE id = {}", (i * 7919) % n)));
    run("索引で SELECT（cat = k）× 200", &mut (0..200).map(|i| format!("SELECT COUNT(*) FROM item WHERE cat = {}", i % 100)));
    run("全件 COUNT(*) × 20", &mut (0..20).map(|_| "SELECT COUNT(*) FROM item".to_string()));
    run("全件 WHERE price < 100 × 20", &mut (0..20).map(|_| "SELECT COUNT(*) FROM item WHERE price < 100".to_string()));
    run("範囲 id BETWEEN（100 行）× 2000", &mut (0..2000).map(|i| format!("SELECT * FROM item WHERE id BETWEEN {} AND {}", i * 10, i * 10 + 99)));
    run("GROUP BY cat × 10", &mut (0..10).map(|_| "SELECT cat, COUNT(*), SUM(price), AVG(price) FROM item GROUP BY cat".to_string()));
    run("ORDER BY price LIMIT 10 × 10", &mut (0..10).map(|_| "SELECT * FROM item ORDER BY price DESC LIMIT 10".to_string()));
    run("JOIN（全件 × cat）× 5", &mut (0..5).map(|_| "SELECT c.name, COUNT(*) FROM item i JOIN cat c ON i.cat = c.id GROUP BY c.name".to_string()));
    run("LIKE '商品12%' × 20", &mut (0..20).map(|_| "SELECT COUNT(*) FROM item WHERE name LIKE '商品12%'".to_string()));
    run("UPDATE 主キー × 5000（自動確定）", &mut (0..5000).map(|i| format!("UPDATE item SET price = price + 1 WHERE id = {}", (i * 7919) % n)));
    run("UPDATE 全件の 1%（cat = 5）", &mut std::iter::once("UPDATE item SET price = price + 1 WHERE cat = 5".to_string()));
    run("DELETE 主キー × 2000（自動確定）", &mut (0..2000).map(|i| format!("DELETE FROM item WHERE id = {}", n + i)));
    drop(db);
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    println!("ファイル：{:.1} MB", size as f64 / 1e6);
    let _ = std::fs::remove_dir_all(&dir);
}
