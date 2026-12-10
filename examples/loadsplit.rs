//! 索引 2 本の表に 1000 行ずつ入れ、10 万行ごとに「実行・確定の時間」「WAL の量」「書き出したページ」を出す
//!   cargo run --release --example loadsplit [行数]
use kurasql::Database;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;

fn main() {
    let n: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(2_000_000);
    let dir = std::env::temp_dir().join(format!("kurasql-load-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Database::open(dir.join("p.hdb")).unwrap();
    // DIRTY_MB：本体にまだ書いていないページの上限
    if let Some(m) = std::env::var("DIRTY_MB").ok().and_then(|v| v.parse::<usize>().ok()) {
        db.set_unflushed_max(m * 256);
    }
    // CKPT_MB：WAL を切り替える大きさ
    if let Some(m) = std::env::var("CKPT_MB").ok().and_then(|v| v.parse::<u64>().ok()) {
        db.set_checkpoint_bytes(m << 20);
    }
    db.execute("CREATE TABLE ev (id BIGINT PRIMARY KEY AUTO_INCREMENT, user_id INT NOT NULL, kind VARCHAR(20) NOT NULL, amount DECIMAL(10,2) NOT NULL, body TEXT, created DATETIME NOT NULL, INDEX ix_user (user_id), INDEX ix_created (created))").unwrap();
    let mut r: u64 = 0x9e3779b97f4a7c15;
    let mut rnd = |m: u64| {
        r ^= r << 13;
        r ^= r >> 7;
        r ^= r << 17;
        r % m
    };
    let (mut te, mut tc) = (0.0, 0.0);
    let (mut w0, mut f0) = (kurasql::pager::LOG_WRITTEN.load(Relaxed), kurasql::pager::PAGES_FLUSHED.load(Relaxed));
    let mut done = 0;
    while done < n {
        let vals: Vec<String> = (0..1000)
            .map(|_| format!("({}, 'k{}', {}.5, 'さくら もみじ database rust 注文 発送 東京 大阪 hello world さくら もみじ database rust', '2026-{:02}-{:02} {:02}:{:02}:00')", rnd(100_000), rnd(7), rnd(10_000), 1 + rnd(12), 1 + rnd(28), rnd(24), rnd(60)))
            .collect();
        let t = Instant::now();
        db.execute("BEGIN").unwrap();
        db.execute(&format!("INSERT INTO ev (user_id, kind, amount, body, created) VALUES {}", vals.join(","))).unwrap();
        let t1 = Instant::now();
        db.execute("COMMIT").unwrap();
        te += (t1 - t).as_secs_f64();
        tc += t1.elapsed().as_secs_f64();
        done += 1000;
        if done % 100_000 == 0 {
            let (w, f) = (kurasql::pager::LOG_WRITTEN.load(Relaxed), kurasql::pager::PAGES_FLUSHED.load(Relaxed));
            let rss = std::fs::read_to_string("/proc/self/status").ok().and_then(|s| s.lines().find(|l| l.starts_with("VmRSS")).map(|l| l.split_whitespace().nth(1).unwrap_or("0").parse::<u64>().unwrap_or(0) / 1024)).unwrap_or(0);
            println!("{:>8} 行：実行 {:.2} 秒・確定 {:.2} 秒／WAL {} MB・書き出し {} ページ・メモリ {rss} MB", done, te, tc, (w - w0) >> 20, f - f0);
            (te, tc, w0, f0) = (0.0, 0.0, w, f);
        }
    }
    // 大きな表への問い合わせでのメモリ
    let rss = || std::fs::read_to_string("/proc/self/status").ok().and_then(|s| s.lines().find(|l| l.starts_with("VmHWM")).map(|l| l.split_whitespace().nth(1).unwrap_or("0").parse::<u64>().unwrap_or(0) / 1024)).unwrap_or(0);
    for q in ["SELECT COUNT(*) FROM ev", "SELECT MAX(id) FROM ev", "SELECT COUNT(*) FROM ev WHERE user_id >= 0", "SELECT kind, COUNT(*), SUM(amount) FROM ev GROUP BY kind", "SELECT COUNT(*) FROM ev WHERE created >= '2026-03-01' AND created < '2026-03-03'"] {
        let t = Instant::now();
        let r = db.execute(q).unwrap();
        println!("{q}：{:.2} 秒・最大メモリ {} MB（{:?}）", t.elapsed().as_secs_f64(), rss(), match r.last() { Some(kurasql::Output::Rows { rows, .. }) => rows.first().map(|r| r[0].to_string()), _ => None });
    }
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
