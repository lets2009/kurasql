//! 1% の UPDATE（1000 行）を「実行」と「確定」に分けて測る
//!   cargo run --release --example updsplit [同期の仕方 0/1/2]
use kurasql::Database;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

fn main() {
    let mode: u8 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(1);
    let n = 110_000;
    let dir = std::env::temp_dir().join(format!("kurasql-upd-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Database::open(dir.join("p.hdb")).unwrap();
    // HIST=off：履歴を残さない表で測る
    let opt = if std::env::var("HIST").is_ok_and(|v| v == "off") { " HISTORY = OFF" } else { "" };
    db.execute(&format!("CREATE TABLE item (id INT PRIMARY KEY, cat INT, name VARCHAR(50), price INT, note TEXT, INDEX (cat)){opt}")).unwrap();
    db.execute("BEGIN").unwrap();
    for b in 0..n / 1000 {
        db.execute(&format!("INSERT INTO item VALUES {}", (b * 1000..(b + 1) * 1000)
            .map(|i| format!("({i}, {}, '商品{i}', {}, 'メモ')", i % 100, (i * 37) % 10000)).collect::<Vec<_>>().join(","))).unwrap();
    }
    db.execute("COMMIT").unwrap();
    db.set_flush_log_at_trx_commit(mode).unwrap();
    if let Some(u) = std::env::var("UNF").ok().and_then(|v| v.parse().ok()) {
        db.set_unflushed_max(u);
    }
    // 読み込みの後の裏の書き出しが終わるまで、少し流してから測る
    for i in 0..40 {
        db.execute(&format!("UPDATE item SET price = price + 1 WHERE cat = {i}")).unwrap();
    }
    std::thread::sleep(std::time::Duration::from_secs(3));
    let log0 = kurasql::pager::LOG_WRITTEN.load(Relaxed);
    let fl0 = kurasql::pager::PAGES_FLUSHED.load(Relaxed);
    let (mut te, mut tc, mut ta) = (0.0, 0.0, 0.0);
    let k: usize = std::env::var("K").ok().and_then(|v| v.parse().ok()).unwrap_or(60);
    for i in 0..k {
        let sql = format!("UPDATE item SET price = price + 1 WHERE cat = {}", i * 7 % 100);
        let t = Instant::now();
        db.execute("BEGIN").unwrap();
        db.execute(&sql).unwrap();
        let t1 = Instant::now();
        db.execute("COMMIT").unwrap();
        te += (t1 - t).as_secs_f64();
        tc += t1.elapsed().as_secs_f64();
        let t = Instant::now();
        db.execute(&sql).unwrap();
        ta += t.elapsed().as_secs_f64();
    }
    let ms = |x: f64| x * 1000.0 / k as f64;
    println!("同期 {mode}：実行 {:.2} ms + 確定 {:.2} ms ／ 自動確定 1 文 {:.2} ms", ms(te), ms(tc), ms(ta));
    println!("  WAL に書いた量 確定 1 回あたり {} KB", (kurasql::pager::LOG_WRITTEN.load(Relaxed) - log0) / (2 * k as u64) / 1024);
    println!("  本体に書き出したページ 確定 1 回あたり {}", (kurasql::pager::PAGES_FLUSHED.load(Relaxed) - fl0) / (2 * k as u64));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
