//! 試験用の大きな表を作る：cargo run --release --example mkbig -- ファイル 行数
use kurasql::Database;

fn main() {
    let mut a = std::env::args().skip(1);
    let path = a.next().expect("ファイル");
    let n: usize = a.next().and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
    let mut db = Database::open(&path).unwrap();
    db.set_flush_log_at_trx_commit(2).unwrap();
    db.execute("CREATE TABLE item (id INT PRIMARY KEY, cat INT, name VARCHAR(50), price INT, note TEXT, INDEX (cat))").unwrap();
    let note = "メモ".repeat(20);
    for b in 0..n / 1000 {
        let vals: Vec<String> = (b * 1000..(b + 1) * 1000)
            .map(|i| format!("({i}, {}, '商品{i}', {}, '{note}{i}')", i % 1000, (i * 37) % 10000))
            .collect();
        db.execute(&format!("BEGIN; INSERT INTO item VALUES {}; COMMIT", vals.join(","))).unwrap();
    }
    drop(db);
    eprintln!("{path}：{} MB", std::fs::metadata(&path).unwrap().len() / 1_000_000);
}
