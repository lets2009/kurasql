//! バッファプール：確定した内容のページを、全部の接続で共有してメモリに置く。
//!
//! - いっぱいになったら CLOCK 方式（読まれると印が付き、針が回って印の無いページから外す）で 1 枚ずつ入れ替える
//! - 大きさは --buffer-pool・SET GLOBAL innodb_buffer_pool_size で変えられる（既定 128MB。MySQL と同じ）
//! - 中身は確定済みのページだけ。書き手の確定していない変更は、書き手の手元（Pager の cache）にだけある
//! - ページを書き換えるのは確定のとき（io_lock の書き込みの鍵を持つ間）だけなので、読み手は文の間ずっと同じ中身を見る
use crate::pager::{PageBuf, PageId, PAGE_SIZE};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::RwLock;

/// 既定の大きさ（128MB）
pub const DEFAULT_BYTES: usize = 128 * 1024 * 1024;

struct Slot {
    id: PageId,
    data: Box<PageBuf>,
    /// 最近読まれた印（CLOCK）
    used: AtomicBool,
}

#[derive(Default)]
struct Inner {
    map: HashMap<PageId, usize, std::hash::BuildHasherDefault<crate::pager::IdHasher>>,
    slots: Vec<Slot>,
    hand: usize,
}

/// 区画の数（同時に読む接続どうしが同じ鍵を取り合わないように、ページ番号で振り分ける）
const SHARDS: usize = 16;

pub struct Pool {
    shards: Vec<RwLock<Inner>>,
    /// 入れられるページの数
    cap: AtomicUsize,
    /// 読もうとした回数・置き場に無くてファイルから読んだ回数（SHOW STATUS）
    requests: AtomicU64,
    misses: AtomicU64,
}

impl Default for Pool {
    fn default() -> Self {
        Pool::new(DEFAULT_BYTES)
    }
}

impl Pool {
    pub fn new(bytes: usize) -> Pool {
        Pool {
            shards: (0..SHARDS).map(|_| RwLock::new(Inner::default())).collect(),
            cap: AtomicUsize::new(bytes / PAGE_SIZE),
            requests: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    fn shard(&self, id: PageId) -> &RwLock<Inner> {
        &self.shards[(id as usize).wrapping_mul(0x9E37_79B9) >> 7 & (SHARDS - 1)]
    }

    /// 1 つの区画に入れられるページの数
    fn shard_cap(&self) -> usize {
        self.cap.load(Ordering::Relaxed).div_ceil(SHARDS)
    }

    /// ページがあれば out に写す
    pub fn get(&self, id: PageId, out: &mut [u8]) -> bool {
        self.requests.fetch_add(1, Ordering::Relaxed);
        let g = self.shard(id).read().unwrap_or_else(|e| e.into_inner());
        match g.map.get(&id) {
            Some(&i) => {
                let s = &g.slots[i];
                out.copy_from_slice(&s.data[..]);
                s.used.store(true, Ordering::Relaxed);
                true
            }
            None => {
                self.misses.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    /// ページを入れる（あれば書き換える）。いっぱいなら、最近読まれていないページと入れ替える
    pub fn put(&self, id: PageId, data: &[u8]) {
        let cap = if self.cap.load(Ordering::Relaxed) == 0 { 0 } else { self.shard_cap() };
        let mut g = self.shard(id).write().unwrap_or_else(|e| e.into_inner());
        if let Some(&i) = g.map.get(&id) {
            g.slots[i].data.copy_from_slice(data);
            g.slots[i].used.store(true, Ordering::Relaxed);
            return;
        }
        if cap == 0 {
            return;
        }
        let mut b = Box::new([0u8; PAGE_SIZE]);
        b.copy_from_slice(data);
        if g.slots.len() < cap {
            let i = g.slots.len();
            g.slots.push(Slot { id, data: b, used: AtomicBool::new(false) });
            g.map.insert(id, i);
            return;
        }
        // CLOCK：印のあるページは印を消して進み、印の無いページを外す
        let n = g.slots.len();
        loop {
            let h = g.hand % n;
            g.hand = (h + 1) % n;
            if g.slots[h].used.swap(false, Ordering::Relaxed) {
                continue;
            }
            let old = g.slots[h].id;
            g.map.remove(&old);
            g.slots[h] = Slot { id, data: b, used: AtomicBool::new(false) };
            g.map.insert(id, h);
            return;
        }
    }

    /// 入っていれば書き換える（無ければ入れない）
    pub fn update(&self, id: PageId, data: &[u8]) {
        let mut g = self.shard(id).write().unwrap_or_else(|e| e.into_inner());
        if let Some(&i) = g.map.get(&id) {
            g.slots[i].data.copy_from_slice(data);
        }
    }

    /// ページ数が減った（ファイルを切り詰めた）：その先のページを外す
    pub fn truncate(&self, page_count: PageId) {
        for sh in &self.shards {
            let mut g = sh.write().unwrap_or_else(|e| e.into_inner());
            if !g.map.keys().any(|&k| k >= page_count) {
                continue;
            }
            let slots = std::mem::take(&mut g.slots);
            g.map.clear();
            for s in slots.into_iter().filter(|s| s.id < page_count) {
                let i = g.slots.len();
                g.map.insert(s.id, i);
                g.slots.push(s);
            }
            g.hand = 0;
        }
    }

    /// 大きさを変える（小さくするときは、あふれた分を外す）
    pub fn set_bytes(&self, bytes: usize) {
        let cap = bytes / PAGE_SIZE;
        self.cap.store(cap, Ordering::Relaxed);
        let per = if cap == 0 { 0 } else { self.shard_cap() };
        for sh in &self.shards {
            let mut g = sh.write().unwrap_or_else(|e| e.into_inner());
            if g.slots.len() > per {
                // 最近読まれたページを先に残す
                let mut slots = std::mem::take(&mut g.slots);
                slots.sort_by_key(|s| !s.used.load(Ordering::Relaxed));
                slots.truncate(per);
                g.map.clear();
                for (i, s) in slots.iter().enumerate() {
                    g.map.insert(s.id, i);
                }
                g.slots = slots;
                g.hand = 0;
            }
        }
    }

    pub fn bytes(&self) -> usize {
        self.cap.load(Ordering::Relaxed) * PAGE_SIZE
    }

    /// (入っているページの数, 入れられる数, 読もうとした回数, ファイルから読んだ回数)
    pub fn stats(&self) -> (usize, usize, u64, u64) {
        let n: usize = self.shards.iter().map(|sh| sh.read().unwrap_or_else(|e| e.into_inner()).slots.len()).sum();
        (n, self.cap.load(Ordering::Relaxed), self.requests.load(Ordering::Relaxed), self.misses.load(Ordering::Relaxed))
    }
}
