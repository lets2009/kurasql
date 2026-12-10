//! 1 つの SQL を繰り返し流す（sample などで重いところを見る用）
//!   cargo run --release --example prof -- 秒数 "SQL（{i} は回数に置き換え）"
use kurasql::Database;
use std::time::{Duration, Instant};

fn main() {
    let mut args = std::env::args().skip(1);
    let secs: f64 = args.next().and_then(|s| s.parse().ok()).unwrap_or(5.0);
    let sql = args.next().unwrap_or_else(|| "SELECT COUNT(*) FROM item WHERE price < 100".into());
    let n = 100_000;
    let dir = std::env::temp_dir().join(format!("kurasql-prof-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Database::open(dir.join("p.hdb")).unwrap();
    db.set_flush_log_at_trx_commit(2).unwrap();
    db.execute("CREATE TABLE item (id INT PRIMARY KEY, cat INT, name VARCHAR(50), price INT, note TEXT, INDEX (cat)); CREATE TABLE cat (id INT PRIMARY KEY, name VARCHAR(50))").unwrap();
    db.execute(&format!("INSERT INTO cat VALUES {}", (0..100).map(|i| format!("({i}, '分類{i}')")).collect::<Vec<_>>().join(","))).unwrap();
    db.execute("BEGIN").unwrap();
    for b in 0..n / 1000 {
        db.execute(&format!("INSERT INTO item VALUES {}", (b * 1000..(b + 1) * 1000)
            .map(|i| format!("({i}, {}, '商品{i}', {}, 'メモ')", i % 100, (i * 37) % 10000)).collect::<Vec<_>>().join(","))).unwrap();
    }
    db.execute("COMMIT").unwrap();
    eprintln!("準備ができました（pid {}）", std::process::id());
    let t0 = Instant::now();
    let mut k = 0u64;
    while t0.elapsed() < Duration::from_secs_f64(secs) {
        db.execute(&sql.replace("{i}", &((k * 7919) % n as u64).to_string())).unwrap();
        k += 1;
    }
    let el = t0.elapsed().as_secs_f64();
    eprintln!("{k} 回、{:.3} ミリ秒/回", el * 1000.0 / k as f64);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
