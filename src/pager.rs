//! ページ管理：データファイルを 4KB のページに区切って読み書きする。
//!
//! ページ 0 はヘッダー：
//!   0..8   目印 "HAKODB\0\x02"
//!   8..12  ページ数
//!   12..16 カタログ（テーブル定義）の先頭ページ（0 = まだ無い）
//!   16..20 空きページのつながりの先頭（0 = 無い）
//!   20..28 最後に使った書き込み時刻（履歴用、UTC マイクロ秒）
//!   28..32 確定していないトランザクションの版が残っているかもしれない（1 = 開くときに掃除する）
//!
//! 確定（commit）の流れ：
//!   1. 変更したページの全体を WAL ファイル（<データファイル>-wal）に書き、ディスクまで届ける
//!   2. 本体のファイルに書き、ディスクまで届ける
//!   3. WAL を空にする
//!
//! 1 と 2 の間で落ちても、次に開いたとき WAL から 2 をやり直す。
//! 1 の途中で落ちた WAL はチェックサムが合わないので捨てる（確定前の状態に戻る）。
use crate::error::{DbError, Result};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

pub const PAGE_SIZE: usize = 4096;
pub type PageId = u32;
pub type PageBuf = [u8; PAGE_SIZE];

const MAGIC: &[u8; 8] = b"HAKODB\x00\x02";
const WAL_MAGIC: &[u8; 8] = b"HAKOWAL1";
const WAL_END: &[u8; 8] = b"COMMIT!!";
/// これを超えたら、変更していないページをメモリから捨てる（32MB）
const CACHE_MAX: usize = 8192;

pub fn get_u16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
pub fn put_u16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
pub fn get_u32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
pub fn put_u32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

fn fnv64(d: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in d {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[derive(Clone, Copy)]
struct Header {
    page_count: u32,
    catalog_page: PageId,
    free_head: PageId,
    last_ts: i64,
    pending: u32,
}

/// 1 つの文の取り消し用：変更前のページと、ヘッダーの値
pub struct Undo {
    /// None = 文の中で新しく作ったページ
    pages: HashMap<PageId, Option<(Box<PageBuf>, bool)>>,
    header: Header,
    header_dirty: bool,
}

/// SAVEPOINT の時点の、確定していない変更の控え
pub struct Savepoint {
    pages: HashMap<PageId, Box<PageBuf>>,
    header: Header,
    header_dirty: bool,
}

pub struct Pager {
    /// データファイル（読み取り専用の窓口と共有する）
    file: Arc<File>,
    /// 読み取り専用（ほかの接続の SELECT 用）
    readonly: bool,
    /// 確定の反映中は読み取りを止める（反映は書き込み、読み取りは読み取りで取る）
    io_lock: Option<Arc<RwLock<()>>>,
    wal_path: PathBuf,
    cache: HashMap<PageId, Box<PageBuf>>,
    dirty: HashSet<PageId>,
    h: Header,
    header_dirty: bool,
    undo: Option<Undo>,
    /// 表の形を変えるトランザクションの取り消し用：ひとり占めを始めてから変えたページの元の中身
    capture: Option<Undo>,
}

impl Pager {
    pub fn open(path: impl AsRef<Path>) -> Result<Pager> {
        let path = path.as_ref();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        // 同じファイルを 2 つのプログラムで同時に開かないようにする
        // SAFETY: 開いているファイルの番号を渡すだけ
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(DbError::Exec(format!(
                "{} はほかのプログラムが使っています",
                path.display()
            )));
        }
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        let mut p = Pager {
            file: Arc::new(file),
            readonly: false,
            io_lock: None,
            wal_path: PathBuf::from(wal),
            cache: HashMap::new(),
            dirty: HashSet::new(),
            h: Header {
                page_count: 1,
                catalog_page: 0,
                free_head: 0,
                last_ts: 0,
                pending: 0,
            },
            header_dirty: false,
            undo: None,
            capture: None,
        };
        p.recover()?;
        let len = p.file.metadata()?.len();
        if len == 0 {
            p.header_dirty = true;
            p.commit()?;
        } else {
            if len % PAGE_SIZE as u64 != 0 {
                return Err(DbError::Corrupt("ファイルの大きさがページの倍数ではありません".into()));
            }
            p.read_header()?;
            if (p.h.page_count as u64) * PAGE_SIZE as u64 > len {
                return Err(DbError::Corrupt("ページ数がファイルの大きさと合いません".into()));
            }
        }
        Ok(p)
    }

    /// 前回、確定の途中で落ちていたら WAL から本体を直す
    fn recover(&mut self) -> Result<()> {
        let data = match std::fs::read(&self.wal_path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        if data.is_empty() {
            return Ok(());
        }
        if let Some(pages) = parse_wal(&data) {
            for (id, img) in pages {
                self.file.write_all_at(img, id as u64 * PAGE_SIZE as u64)?;
            }
            self.file.sync_all()?;
        }
        OpenOptions::new().write(true).open(&self.wal_path)?.set_len(0)?;
        Ok(())
    }

    fn read_header(&mut self) -> Result<()> {
        let mut b = [0u8; PAGE_SIZE];
        self.file.read_exact_at(&mut b, 0)?;
        if &b[0..8] != MAGIC {
            if b[0..7] == MAGIC[0..7] {
                return Err(DbError::Corrupt("古い形式の hakodb ファイルです（作り直してください）".into()));
            }
            return Err(DbError::Corrupt("hakodb のデータファイルではありません".into()));
        }
        self.h = Header {
            page_count: get_u32(&b, 8),
            catalog_page: get_u32(&b, 12),
            free_head: get_u32(&b, 16),
            last_ts: i64::from_le_bytes(b[20..28].try_into().unwrap()),
            pending: get_u32(&b, 28),
        };
        self.header_dirty = false;
        Ok(())
    }

    fn header_page(&self) -> Box<PageBuf> {
        let mut h = Box::new([0u8; PAGE_SIZE]);
        h[0..8].copy_from_slice(MAGIC);
        put_u32(&mut h[..], 8, self.h.page_count);
        put_u32(&mut h[..], 12, self.h.catalog_page);
        put_u32(&mut h[..], 16, self.h.free_head);
        h[20..28].copy_from_slice(&self.h.last_ts.to_le_bytes());
        put_u32(&mut h[..], 28, self.h.pending);
        h
    }

    pub fn catalog_page(&self) -> PageId {
        self.h.catalog_page
    }

    pub fn set_catalog_page(&mut self, id: PageId) {
        self.h.catalog_page = id;
        self.header_dirty = true;
    }

    pub fn page_count(&self) -> u32 {
        self.h.page_count
    }

    pub fn last_ts(&self) -> i64 {
        self.h.last_ts
    }

    pub fn set_last_ts(&mut self, ts: i64) {
        self.h.last_ts = ts;
        self.header_dirty = true;
    }

    fn load(&mut self, id: PageId) -> Result<()> {
        if id == 0 || id >= self.h.page_count {
            return Err(DbError::Corrupt(format!("ページ番号 {id} は範囲外です")));
        }
        if !self.cache.contains_key(&id) {
            if self.cache.len() >= CACHE_MAX {
                let dirty = &self.dirty;
                self.cache.retain(|k, _| dirty.contains(k));
            }
            let mut b = Box::new([0u8; PAGE_SIZE]);
            self.file.read_exact_at(&mut b[..], id as u64 * PAGE_SIZE as u64)?;
            self.cache.insert(id, b);
        }
        Ok(())
    }

    /// ほかの接続の読み取り用に、同じファイルを読む窓口を作る（確定済みの内容だけが見える）
    pub fn open_reader(file: Arc<File>) -> Result<Pager> {
        let mut p = Pager {
            file,
            readonly: true,
            io_lock: None,
            wal_path: PathBuf::new(),
            cache: HashMap::new(),
            dirty: HashSet::new(),
            h: Header { page_count: 1, catalog_page: 0, free_head: 0, last_ts: 0, pending: 0 },
            header_dirty: false,
            undo: None,
            capture: None,
        };
        p.read_header()?;
        Ok(p)
    }

    pub fn shared_file(&self) -> Arc<File> {
        self.file.clone()
    }

    pub fn set_io_lock(&mut self, lock: Arc<RwLock<()>>) {
        self.io_lock = Some(lock);
    }

    /// 文の取り消し用に、変更前の中身を控える
    fn note(&mut self, id: PageId) {
        for u in [self.undo.as_mut(), self.capture.as_mut()].into_iter().flatten() {
            u.pages.entry(id).or_insert_with(|| self.cache.get(&id).map(|b| (b.clone(), self.dirty.contains(&id))));
        }
    }

    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    pub fn pending(&self) -> bool {
        self.h.pending != 0
    }

    pub fn set_pending(&mut self, p: bool) {
        if (self.h.pending != 0) != p {
            self.h.pending = p as u32;
            self.header_dirty = true;
        }
    }

    /// 空きページのつながりを番号の小さい順に並べ直す。ファイルの終わりの空きページは数から外す
    /// （確定のときにファイルを切り詰める）
    pub fn tidy_free_pages(&mut self) -> Result<()> {
        let mut ids = Vec::new();
        let mut p = self.h.free_head;
        while p != 0 {
            ids.push(p);
            p = get_u32(self.page(p)?, 0);
            if ids.len() > self.h.page_count as usize {
                return Err(DbError::Corrupt("空きページのつながりが循環しています".into()));
            }
        }
        if ids.is_empty() {
            return Ok(());
        }
        ids.sort_unstable();
        ids.dedup();
        while ids.last().is_some_and(|&l| l + 1 == self.h.page_count) {
            let l = ids.pop().unwrap();
            self.note(l);
            self.cache.remove(&l);
            self.dirty.remove(&l);
            self.h.page_count -= 1;
        }
        for i in 0..ids.len() {
            let next = ids.get(i + 1).copied().unwrap_or(0);
            put_u32(self.page_mut(ids[i])?, 0, next);
        }
        self.h.free_head = ids.first().copied().unwrap_or(0);
        self.header_dirty = true;
        Ok(())
    }

    /// ひとり占めの始まり：ここからのページの変更を控える
    pub fn begin_capture(&mut self) {
        self.capture = Some(Undo { pages: HashMap::new(), header: self.h, header_dirty: self.header_dirty });
    }

    pub fn end_capture(&mut self) {
        self.capture = None;
    }

    /// ひとり占めの始まりの状態にページを戻す
    pub fn restore_capture(&mut self) {
        if let Some(u) = self.capture.take() {
            let keep = self.undo.take();
            self.undo = Some(u);
            self.undo_statement();
            self.undo = keep;
        }
    }

    /// 読むだけ
    pub fn page(&mut self, id: PageId) -> Result<&PageBuf> {
        self.load(id)?;
        Ok(self.cache.get(&id).unwrap())
    }

    /// 書き換える（確定するまでファイルには書かない）
    pub fn page_mut(&mut self, id: PageId) -> Result<&mut PageBuf> {
        if self.readonly {
            return Err(DbError::Exec("読み取り専用の接続では書き込めません".into()));
        }
        self.load(id)?;
        self.note(id);
        self.dirty.insert(id);
        Ok(self.cache.get_mut(&id).unwrap())
    }

    /// 新しいページを 1 枚もらう（中身は 0）
    pub fn allocate(&mut self) -> Result<PageId> {
        if self.readonly {
            return Err(DbError::Exec("読み取り専用の接続では書き込めません".into()));
        }
        if self.h.free_head != 0 {
            let id = self.h.free_head;
            let next = get_u32(self.page(id)?, 0);
            self.h.free_head = next;
            self.header_dirty = true;
            self.page_mut(id)?.fill(0);
            return Ok(id);
        }
        let id = self.h.page_count;
        self.h.page_count += 1;
        self.header_dirty = true;
        self.note(id);
        self.cache.insert(id, Box::new([0u8; PAGE_SIZE]));
        self.dirty.insert(id);
        Ok(id)
    }

    /// 使わなくなったページを空きに戻す
    pub fn free(&mut self, id: PageId) -> Result<()> {
        let head = self.h.free_head;
        let b = self.page_mut(id)?;
        b.fill(0);
        put_u32(b, 0, head);
        self.h.free_head = id;
        self.header_dirty = true;
        Ok(())
    }

    // ---------- 文の単位 ----------

    pub fn begin_statement(&mut self) {
        self.undo = Some(Undo {
            pages: HashMap::new(),
            header: self.h,
            header_dirty: self.header_dirty,
        });
    }

    pub fn end_statement(&mut self) {
        self.undo = None;
    }

    /// 文の中の変更だけを取り消す（それより前のトランザクション中の変更は残す）
    pub fn undo_statement(&mut self) {
        if let Some(u) = self.undo.take() {
            for (id, pre) in u.pages {
                match pre {
                    Some((b, was_dirty)) => {
                        self.cache.insert(id, b);
                        if was_dirty {
                            self.dirty.insert(id);
                        } else {
                            self.dirty.remove(&id);
                        }
                    }
                    None => {
                        self.cache.remove(&id);
                        self.dirty.remove(&id);
                    }
                }
            }
            self.h = u.header;
            self.header_dirty = u.header_dirty;
        }
    }

    /// 文の中で、さらに小さい単位（1 行分）の取り消しを始める。戻り値は外側の控え
    pub fn begin_nested(&mut self) -> Option<Undo> {
        let outer = self.undo.take();
        self.begin_statement();
        outer
    }

    /// 小さい単位を終える。ok でなければその分だけ取り消す。外側の控えに戻す
    pub fn end_nested(&mut self, outer: Option<Undo>, ok: bool) {
        if !ok {
            self.undo_statement();
        }
        let inner = self.undo.take();
        self.undo = outer;
        if let (Some(o), Some(i)) = (self.undo.as_mut(), inner) {
            // 外側が先に控えたページはそちらを残す（文の始めの状態）
            for (id, pre) in i.pages {
                o.pages.entry(id).or_insert(pre);
            }
        }
    }

    // ---------- SAVEPOINT ----------

    pub fn savepoint(&self) -> Savepoint {
        Savepoint {
            pages: self.dirty.iter().map(|id| (*id, self.cache[id].clone())).collect(),
            header: self.h,
            header_dirty: self.header_dirty,
        }
    }

    pub fn restore_savepoint(&mut self, sp: &Savepoint) {
        // 控えの後で書き換えたページは、ファイルの内容（控えの時点で未変更）に戻す
        let now: Vec<PageId> = self.dirty.iter().copied().collect();
        for id in now {
            if !sp.pages.contains_key(&id) {
                self.cache.remove(&id);
                self.dirty.remove(&id);
            }
        }
        for (id, b) in &sp.pages {
            self.cache.insert(*id, b.clone());
            self.dirty.insert(*id);
        }
        self.h = sp.header;
        self.header_dirty = sp.header_dirty;
        self.undo = None;
    }

    // ---------- 確定・取り消し ----------

    fn build_wal(&self) -> (Vec<u8>, Vec<PageId>, Box<PageBuf>) {
        let mut ids: Vec<PageId> = self.dirty.iter().copied().collect();
        ids.sort_unstable();
        let hdr = self.header_page();
        let mut w = Vec::with_capacity(8 + (ids.len() + 1) * (4 + PAGE_SIZE) + 16);
        w.extend_from_slice(WAL_MAGIC);
        w.extend_from_slice(&0u32.to_le_bytes());
        w.extend_from_slice(&hdr[..]);
        for id in &ids {
            w.extend_from_slice(&id.to_le_bytes());
            w.extend_from_slice(&self.cache[id][..]);
        }
        let sum = fnv64(&w);
        w.extend_from_slice(WAL_END);
        w.extend_from_slice(&sum.to_le_bytes());
        (w, ids, hdr)
    }

    fn write_wal(&self, w: &[u8]) -> Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&self.wal_path)?;
        f.write_all(w)?;
        f.sync_all()?;
        Ok(())
    }

    /// 変更を確定してディスクに書く
    pub fn commit(&mut self) -> Result<()> {
        self.undo = None;
        if self.dirty.is_empty() && !self.header_dirty {
            return Ok(());
        }
        if self.readonly {
            return Err(DbError::Exec("読み取り専用の接続では書き込めません".into()));
        }
        let (w, ids, hdr) = self.build_wal();
        self.write_wal(&w)?;
        {
            // 反映している間は、ほかの接続の読み取りを待たせる
            let lock = self.io_lock.clone();
            let _g = lock.as_ref().map(|l| l.write().unwrap_or_else(|e| e.into_inner()));
            for id in &ids {
                self.file.write_all_at(&self.cache[id][..], *id as u64 * PAGE_SIZE as u64)?;
            }
            self.file.write_all_at(&hdr[..], 0)?;
            // ページ数が減った（OPTIMIZE で終わりが空いた）ら、ファイルを切り詰める
            let want = self.h.page_count as u64 * PAGE_SIZE as u64;
            if self.file.metadata()?.len() > want {
                self.file.set_len(want)?;
            }
            self.file.sync_all()?;
        }
        // 本体に届いたので WAL は要らない（ここで落ちても、やり直しは同じ結果になる）
        OpenOptions::new().write(true).open(&self.wal_path)?.set_len(0)?;
        self.dirty.clear();
        self.header_dirty = false;
        Ok(())
    }

    /// 確定済みの内容を、別のファイルにそのまま写す（動かしたままのバックアップ）。
    /// 確定していないトランザクションの版は、開くときに掃除されるので写しには残らない。
    /// 書き込み側の io_lock の読み取りの鍵を持って呼ぶこと（確定の反映と重ならないように）。
    /// 写し終わるまでは仮の名前で書き、最後に名前を変える。写したバイト数を返す
    pub fn copy_to(&self, dest: &Path) -> Result<u64> {
        if dest.exists() {
            return Err(DbError::Exec(format!("{} はすでにあります（上書きはしません）", dest.display())));
        }
        // ファイルには、いつも最後に確定した内容が入っている（確定していない変更はメモリの中だけ）。
        // ページ数もメモリの中ではなく、ファイルのヘッダーから読む
        let mut h = [0u8; 12];
        self.file.read_exact_at(&mut h, 0)?;
        let total = get_u32(&h, 8) as u64 * PAGE_SIZE as u64;
        let mut tmp = dest.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let res = (|| -> Result<()> {
            let mut out = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            // 1MB ずつ写す
            let mut buf = vec![0u8; 256 * PAGE_SIZE];
            let mut pos = 0u64;
            while pos < total {
                let n = (total - pos).min(buf.len() as u64) as usize;
                self.file.read_exact_at(&mut buf[..n], pos)?;
                out.write_all(&buf[..n])?;
                pos += n as u64;
            }
            out.sync_all()?;
            std::fs::rename(&tmp, dest)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        res.map(|_| total)
    }

    /// 確定していない変更をすべて捨てる
    pub fn rollback(&mut self) -> Result<()> {
        self.undo = None;
        for id in self.dirty.drain() {
            self.cache.remove(&id);
        }
        self.read_header()
    }

    /// テスト用：WAL だけ書いて、本体に書く前に「落ちた」ことにする
    #[doc(hidden)]
    pub fn crash_after_wal(&mut self) -> Result<()> {
        let (w, _, _) = self.build_wal();
        self.write_wal(&w)
    }
}

fn parse_wal(d: &[u8]) -> Option<Vec<(PageId, &[u8])>> {
    const REC: usize = 4 + PAGE_SIZE;
    if d.len() < 8 + REC + 16 || &d[..8] != WAL_MAGIC {
        return None;
    }
    let body = d.len() - 16;
    if !(body - 8).is_multiple_of(REC) || &d[body..body + 8] != WAL_END {
        return None;
    }
    let sum = u64::from_le_bytes(d[body + 8..].try_into().unwrap());
    if fnv64(&d[..body]) != sum {
        return None;
    }
    Some(
        d[8..body]
            .chunks(REC)
            .map(|c| (get_u32(c, 0), &c[4..]))
            .collect(),
    )
}
