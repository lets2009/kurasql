//! メモリの見張り：プロセスのメモリ（RSS）が上限に近づいたら、サーバーごと落ちる（コンテナの OOM で殺される）代わりに、
//! 実行中の文をエラー（MySQL の 1041 Out of resources）で止め、新しい文は空くまで少し待たせる。
//!
//! 上限は --memory-limit か、Linux のコンテナならメモリの上限（cgroup の memory.max）から自動で決める。
//! 見張りの係が 20 ミリ秒ごとに使用量を測る。上限の 80% を超えたら mimalloc が抱えている空きを OS に返してから測り直す。
//! 90% を超えていれば、行を読む繰り返しの中（KILL を確かめるのと同じ所）でその文を止める（止めた文は取り消す）。
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::error::{DbError, Result};

static LIMIT: AtomicU64 = AtomicU64::new(0);
/// 上限の 80% を超えている（65% を下回るまで続く）。バッファプールを絞り、確定していない変更を早めに逃がす
static PRESSURE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// メモリが足りないときに絞るバッファプール
static POOLS: std::sync::Mutex<Vec<std::sync::Weak<crate::pool::Pool>>> = std::sync::Mutex::new(Vec::new());

/// メモリが足りないか（書き手は確定していない変更を早めに一時ファイルへ逃がす）
pub fn pressure() -> bool {
    PRESSURE.load(Relaxed)
}

/// メモリが足りないときに絞るバッファプールを登録する
pub fn register_pool(p: &std::sync::Arc<crate::pool::Pool>) {
    let mut v = POOLS.lock().unwrap_or_else(|e| e.into_inner());
    v.retain(|w| w.strong_count() > 0);
    v.push(std::sync::Arc::downgrade(p));
}

fn set_pressure(on: bool) {
    if PRESSURE.swap(on, Relaxed) == on {
        return;
    }
    let v = POOLS.lock().unwrap_or_else(|e| e.into_inner());
    for p in v.iter().filter_map(|w| w.upgrade()) {
        p.squeeze(on);
    }
}
static RSS: AtomicU64 = AtomicU64::new(0);
/// メモリが足りずに止めた文・断った文の数（SHOW STATUS の Kurasql_memory_aborts）
pub static ABORTS: AtomicU64 = AtomicU64::new(0);

/// 上限（バイト。0 は見張らない）
pub fn limit() -> u64 {
    LIMIT.load(Relaxed)
}

/// 最後に測ったプロセスのメモリ（バイト）
pub fn rss() -> u64 {
    RSS.load(Relaxed)
}

/// 見張りを始める（上限 0 なら何もしない）。何度呼んでも係は 1 つ
pub fn start(limit: u64) {
    if limit == 0 {
        return;
    }
    let first = LIMIT.swap(limit, Relaxed) == 0;
    RSS.store(sample(), Relaxed);
    if !first {
        return;
    }
    let _ = std::thread::Builder::new().name("kurasql-memguard".into()).spawn(|| {
        loop {
            let l = LIMIT.load(Relaxed);
            let mut r = sample();
            if l != 0 && r > l / 100 * 80 {
                // バッファプールを絞り、抱えている空きを OS に返してから測り直す（mimalloc は空きをすぐには返さない）
                set_pressure(true);
                // SAFETY: 引数を渡すだけの関数（mimalloc を使っていなければ何もしない）
                unsafe { libmimalloc_sys::mi_collect(true) };
                r = sample();
            } else if l != 0 && r < l / 100 * 65 {
                set_pressure(false);
            }
            RSS.store(r, Relaxed);
            std::thread::sleep(Duration::from_millis(20));
        }
    });
}

/// Linux のコンテナ（cgroup）のメモリの上限。無ければ None
pub fn cgroup_limit() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        for p in ["/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"] {
            if let Ok(s) = std::fs::read_to_string(p)
                && let Ok(n) = s.trim().parse::<u64>()
                // 上限なし（とても大きな値）は無いのと同じ
                && n < 1 << 50
            {
                return Some(n);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    None
}

/// プロセスのメモリ（RSS）を測る
fn sample() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(s) = std::fs::read_to_string("/proc/self/statm")
            && let Some(res) = s.split_whitespace().nth(1).and_then(|x| x.parse::<u64>().ok())
        {
            // SAFETY: 引数の無い問い合わせ
            let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            return res * page.max(4096) as u64;
        }
        0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let (mut a, mut b, mut c, mut rss, mut d, mut e, mut f, mut g) = (0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
        // SAFETY: 書き込み先のポインタを渡すだけ
        unsafe { libmimalloc_sys::mi_process_info(&mut a, &mut b, &mut c, &mut rss, &mut d, &mut e, &mut f, &mut g) };
        rss as u64
    }
}

fn over(pct: u64) -> bool {
    let l = LIMIT.load(Relaxed);
    l != 0 && RSS.load(Relaxed) > l / 100 * pct
}

fn too_much() -> DbError {
    ABORTS.fetch_add(1, Relaxed);
    DbError::Exec(format!(
        "Out of resources：メモリが上限（{} MB）の 90% を超えたので、この文を止めました（今 {} MB）。少し待ってやり直してください",
        limit() >> 20,
        rss() >> 20
    ))
}

/// 実行中の文：上限の 90% を超えていれば止める（行を読む繰り返しの中で呼ぶ）
pub fn check() -> Result<()> {
    if over(90) {
        return Err(too_much());
    }
    Ok(())
}

/// 文を始める前：上限の 80% を超えていれば、下がるまで（最大 10 秒）待つ。90% を超えたままなら断る
pub fn admit() -> Result<()> {
    if !over(80) {
        return Ok(());
    }
    let until = Instant::now() + Duration::from_secs(10);
    while over(80) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    check()
}
