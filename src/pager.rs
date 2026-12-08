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
//!   1. 変更したページの全体を、WAL ファイル（<データファイル>-wal）の終わりに足し、ディスクまで届ける
//!   2. 本体のファイルに書く（ディスクまで届くのは待たない。OS の中にあるので、ほかの読み手には見える）
//!
//! WAL は 2 つ（<データファイル>-wal と -wal2）を交互に使う。チェックポイント：
//!   使っている WAL が CHECKPOINT_BYTES を超えたら、新しい確定はもう片方に書くことにして、
//!   裏のスレッドで本体をディスクまで届けてから古い WAL を空にする（確定は待たされない）。
//!   閉じるときは、その場で本体を届けて両方を空にする。
//!
//! 落ちたら、次に開いたとき両方の WAL の記録を通し番号の順にやり直す（本体に届いていなかった書き込みも戻る）。
//! 足している途中で落ちた記録はチェックサムが合わないので、そこから先を捨てる（その確定の前の状態に戻る）。
//! 確定 1 回で待つ同期は WAL の 1 回だけ（前は本体と合わせて 2 回）。
//!
//! 同期の仕方（MySQL の innodb_flush_log_at_trx_commit と同じ）：
//!   1（既定）… 確定のたびに WAL を同期する
//!   0・2 … WAL には書くが、同期は 1 秒に 1 回まとめる（プログラムが落ちても失われない。
//!          OS ごと・電源ごと落ちたときは、最後の約 1 秒の確定が失われることがある）
use crate::error::{DbError, Result};
/// ページ番号（整数）用の軽いハッシュ（標準の SipHash は、ここでは重すぎる）
#[derive(Default, Clone, Copy)]
pub struct IdHasher(u64);

impl std::hash::Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x100000001b3);
        }
    }
    fn write_u32(&mut self, x: u32) {
        self.0 = (self.0 ^ x as u64).wrapping_mul(0x9E3779B97F4A7C15);
    }
}

type IdBuild = std::hash::BuildHasherDefault<IdHasher>;
type HashMap<K, V> = std::collections::HashMap<K, V, IdBuild>;
type HashSet<K> = std::collections::HashSet<K, IdBuild>;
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
/// 前の形の WAL（1 つの記録だけ。開くときに読めるように残す）
const WAL_MAGIC: &[u8; 8] = b"HAKOWAL1";
/// 今の形の WAL の記録：目印 8 + 通し番号 8 + ページ数 4 +（ページ番号 4 + ページ）× ページ数 + WAL_END 8 + チェックサム 8
const WAL2_MAGIC: &[u8; 8] = b"HAKOWAL2";
const WAL2_HEAD: usize = 8 + 8 + 4;
/// 今の形の WAL の記録：目印 8 + 通し番号 8 + 中身の長さ 4 + 項目の数 4 + 項目… + WAL_END 8 + チェックサム 8。
/// 項目：ページ番号 4 + 種類 1（0 = ページ丸ごと 4096、1 = 差分：範囲の数 2 +（位置 2 + 長さ 2 + バイト）…）。
/// 差分は「その範囲の新しいバイト」なので、本体のページがチェックポイント以降のどの版でも、順に当てれば最新になる。
/// 書きかけで壊れたページは、本体に書く前に -dblwr に書いて同期しておく写し（ダブルライト。InnoDB と同じ考え）から戻す
const WAL3_MAGIC: &[u8; 8] = b"HAKOWAL3";
const WAL3_HEAD: usize = 8 + 8 + 4 + 4;
/// ダブルライトの写し：目印 8 + ページ数 4 +（ページ番号 4 + ページ）… + チェックサム 8
const DBLWR_MAGIC: &[u8; 8] = b"HAKODBLW";
/// WAL がこれを超えたらチェックポイント
const CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;
const WAL_END: &[u8; 8] = b"COMMIT!!";
/// これを超えたら、変更していないページをメモリから捨てる（32MB）
const CACHE_MAX: usize = 8192;
/// 読み取りの窓口どうしで共有するページの数の上限（64MB）
const SHARED_MAX: usize = 16384;
/// 本体にまだ書いていないページがこれを超えたら書く（32MB）
const UNFLUSHED_MAX: usize = 8192;

/// まとめて確定（グループコミット。サーバーで使う）：確定では WAL に書くだけにして、
/// 返事を返す前に wait で同期を待つ。待っている接続のうち 1 つが、それまでに書かれた分をまとめて 1 回同期する
pub struct GroupSync {
    st: std::sync::Mutex<GroupState>,
    cv: std::sync::Condvar,
}

#[derive(Default)]
struct GroupState {
    /// WAL に書いた最後の記録の番号
    written: u64,
    /// 同期が済んだ記録の番号
    synced: u64,
    syncing: bool,
    /// 今足している WAL
    file: Option<Arc<File>>,
}

impl GroupSync {
    /// 記録 upto までがディスクに届くのを待つ（誰も同期していなければ自分がする）
    pub fn wait(&self, upto: u64) -> Result<()> {
        let mut s = self.st.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if s.synced >= upto {
                return Ok(());
            }
            if s.syncing {
                s = self.cv.wait(s).unwrap_or_else(|e| e.into_inner());
                continue;
            }
            s.syncing = true;
            let (target, file) = (s.written, s.file.clone());
            drop(s);
            let r = file.map(|f| f.sync_data()).transpose();
            s = self.st.lock().unwrap_or_else(|e| e.into_inner());
            s.syncing = false;
            if r.is_ok() {
                s.synced = s.synced.max(target);
            }
            self.cv.notify_all();
            r?;
        }
    }

    fn mark_all_synced(&self) {
        let mut s = self.st.lock().unwrap_or_else(|e| e.into_inner());
        s.synced = s.written;
        self.cv.notify_all();
    }
}

/// 読み取りの窓口どうしで共有するページ（確定済みの内容）。
/// 書き手は確定で本体に書くとき（io_lock の書き込みの鍵を持っている間）に、入っているページを書き換える
pub type SharedPages = Arc<RwLock<HashMap<PageId, Box<PageBuf>>>>;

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

/// WAL の記録のチェックサム（8 バイトずつ混ぜる。長さは 4 の倍数）
fn sum64(d: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let (words, rest) = d.as_chunks::<8>();
    for c in words {
        h ^= u64::from_le_bytes(*c);
        h = h.wrapping_mul(0x100000001b3).rotate_left(29);
    }
    for &b in rest {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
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
    /// WAL（-wal と -wal2。終わりに足していく）。読み取り専用の窓口では空
    wal: Vec<Arc<File>>,
    /// 今足している WAL（0 か 1）
    wal_active: usize,
    /// 今足している WAL のバイト数
    wal_len: u64,
    /// 次の記録の通し番号
    wal_seq: u64,
    /// これを超えたら WAL を切り替えてチェックポイント
    ckpt_bytes: u64,
    /// 裏で動いているチェックポイント
    ckpt: Option<std::thread::JoinHandle<std::io::Result<()>>>,
    /// 同期の仕方（innodb_flush_log_at_trx_commit：0・1・2）。読み取りの窓口と共有して @@ で見せる
    sync_mode: Arc<std::sync::atomic::AtomicU8>,
    /// 同期していない WAL がある（0・2 のとき、1 秒ごとの同期の係が見る）
    wal_unsynced: Arc<std::sync::atomic::AtomicBool>,
    /// テスト用：閉じるときのチェックポイントをしない（落ちたことにする）
    crashed: bool,
    /// 読み取りの窓口どうしで共有するページ
    shared: SharedPages,
    /// 確定したが本体のファイルにまだ書いていないページ（読み手も書き手も、ファイルより先に見る）。
    /// 中身の変更は io_lock の書き込みの鍵を持っている間だけ（読み手は文の間ずっと同じ中身を見る）
    unflushed: SharedPages,
    /// unflushed がこれを超えたら本体に書く
    unflushed_max: usize,
    /// まとめて確定（None なら確定のたびに自分で同期する）
    group: Option<Arc<GroupSync>>,
    /// この確定の前の中身（変えたページの、最初に変える前。差分を作るため）
    before: HashMap<PageId, Box<PageBuf>>,
    /// 前の確定で書いたヘッダー（差分を作るため）
    last_hdr: Option<Box<PageBuf>>,
}

impl Drop for Pager {
    /// 閉じるとき：本体を同期して WAL を空にする
    fn drop(&mut self) {
        // 裏のチェックポイントはファイルを握っているので、終わるのを待つ（落ちたことにするときも）
        let _ = self.join_checkpoint();
        if !self.readonly && !self.crashed {
            let _ = self.checkpoint();
        }
    }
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
            cache: HashMap::default(),
            dirty: HashSet::default(),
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
            wal: Vec::new(),
            wal_active: 0,
            wal_len: 0,
            wal_seq: 1,
            ckpt_bytes: CHECKPOINT_BYTES,
            ckpt: None,
            sync_mode: Arc::new(std::sync::atomic::AtomicU8::new(1)),
            wal_unsynced: Default::default(),
            crashed: false,
            shared: Default::default(),
            unflushed: Default::default(),
            unflushed_max: UNFLUSHED_MAX,
            group: None,
            before: HashMap::default(),
            last_hdr: None,
        };
        p.recover()?;
        let mut created = false;
        for wp in [p.wal_path.clone(), p.wal_path2()] {
            created |= !wp.exists();
            p.wal.push(Arc::new(OpenOptions::new().create(true).append(true).open(&wp)?));
        }
        if created {
            // 作った WAL の名前もディスクまで届ける
            if let Some(dir) = path.parent().map(|d| if d.as_os_str().is_empty() { Path::new(".") } else { d }) {
                let _ = File::open(dir).and_then(|d| d.sync_all());
            }
        }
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
    /// ダブルライトの写し（本体へまとめて書く前に、同じページをここに書いて同期する）
    fn dblwr_path(&self) -> PathBuf {
        let mut p = self.wal_path.clone().into_os_string();
        let s = p.to_string_lossy().trim_end_matches("-wal").to_string();
        p.clear();
        p.push(s);
        p.push("-dblwr");
        PathBuf::from(p)
    }

    /// ダブルライトの写しが完全なら、そのページを本体に書き戻す（書きかけで壊れたページを直す）
    fn restore_dblwr(&mut self) -> Result<()> {
        let d = match std::fs::read(self.dblwr_path()) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        const REC: usize = 4 + PAGE_SIZE;
        if d.len() < 12 + 8 || &d[..8] != DBLWR_MAGIC {
            return Ok(());
        }
        let n = get_u32(&d, 8) as usize;
        let body = 12 + n * REC;
        if d.len() != body + 8 || sum64(&d[..body]) != u64::from_le_bytes(d[body..body + 8].try_into().unwrap()) {
            // 写しを書いている途中で落ちた：本体にはまだ書いていないので、そのままでよい
            return Ok(());
        }
        for c in d[12..body].chunks(REC) {
            self.file.write_all_at(&c[4..], get_u32(c, 0) as u64 * PAGE_SIZE as u64)?;
        }
        Ok(())
    }

    fn wal_path2(&self) -> PathBuf {
        let mut p = self.wal_path.clone().into_os_string();
        p.push("2");
        PathBuf::from(p)
    }

    fn recover(&mut self) -> Result<()> {
        self.restore_dblwr()?;
        let mut datas = Vec::new();
        for wp in [self.wal_path.clone(), self.wal_path2()] {
            match std::fs::read(&wp) {
                Ok(d) => datas.push(d),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        if datas.iter().all(|d| d.is_empty()) {
            return Ok(());
        }
        let mut records: Vec<WalRecord> = Vec::new();
        for d in &datas {
            if d.starts_with(WAL_MAGIC) {
                records.extend(parse_wal(d).map(|r| (0, r.into_iter().map(|(id, b)| (id, Entry::Full(b))).collect())));
            } else if d.starts_with(WAL2_MAGIC) {
                records.extend(parse_wal2(d));
            } else {
                records.extend(parse_wal3(d));
            }
        }
        records.sort_by_key(|r| r.0);
        if let Some(last) = records.last() {
            self.wal_seq = last.0 + 1;
        }
        if !records.is_empty() {
            // 通し番号の順に組み立てる（丸ごとの上に差分を当てる）
            let mut pages: HashMap<PageId, Box<PageBuf>> = HashMap::default();
            for (_, entries) in &records {
                for (id, e) in entries {
                    match e {
                        Entry::Full(img) => {
                            let mut b = Box::new([0u8; PAGE_SIZE]);
                            b.copy_from_slice(img);
                            pages.insert(*id, b);
                        }
                        Entry::Diff(ranges) => {
                            if !pages.contains_key(id) {
                                let mut b = Box::new([0u8; PAGE_SIZE]);
                                let _ = self.file.read_exact_at(&mut b[..], *id as u64 * PAGE_SIZE as u64);
                                pages.insert(*id, b);
                            }
                            let b = pages.get_mut(id).unwrap();
                            for (off, bytes) in ranges {
                                b[*off..*off + bytes.len()].copy_from_slice(bytes);
                            }
                        }
                    }
                }
            }
            let page_count = pages.get(&0).map(|h| get_u32(&h[..], 8)).unwrap_or(0);
            for (id, b) in &pages {
                self.file.write_all_at(&b[..], *id as u64 * PAGE_SIZE as u64)?;
            }
            // 最後の確定よりファイルが長ければ切り詰める（後で詰めて短くなったことがある）
            let want = page_count as u64 * PAGE_SIZE as u64;
            if want > 0 && self.file.metadata()?.len() > want {
                self.file.set_len(want)?;
            }
            self.file.sync_all()?;
        }
        for wp in [self.wal_path.clone(), self.wal_path2(), self.dblwr_path()] {
            if let Ok(w) = OpenOptions::new().write(true).open(&wp) {
                w.set_len(0)?;
                w.sync_all()?;
            }
        }
        Ok(())
    }

    /// 裏のチェックポイントが終わるのを待つ
    fn join_checkpoint(&mut self) -> Result<()> {
        if let Some(h) = self.ckpt.take() {
            h.join().map_err(|_| DbError::Exec("チェックポイントのスレッドが止まりました".into()))??;
        }
        Ok(())
    }

    /// 使っている WAL を切り替え、古い方を裏でチェックポイントする
    /// （前のチェックポイントがまだ終わっていなければ、今の WAL に足し続ける）
    fn rotate_wal(&mut self) -> Result<()> {
        if self.ckpt.as_ref().is_some_and(|h| !h.is_finished()) {
            return Ok(());
        }
        self.join_checkpoint()?;
        // 古い WAL の分は、本体に書いてから同期する
        self.flush_unflushed()?;
        let old = self.wal[self.wal_active].clone();
        // まとめて確定：古い WAL のまだ同期していない記録を、切り替える前に届けておく
        if let Some(g) = &self.group {
            old.sync_data()?;
            g.mark_all_synced();
        }
        self.wal_active = 1 - self.wal_active;
        self.wal_len = 0;
        // 新しい WAL には、どのページもまず丸ごと書く
        self.last_hdr = None;
        let data = self.file.clone();
        self.ckpt = Some(std::thread::spawn(move || {
            data.sync_all()?;
            old.set_len(0)?;
            old.sync_all()
        }));
        Ok(())
    }

    /// まとめて確定を使う（サーバー用。確定のたびに durable_ticket で待つこと）
    pub fn enable_group_commit(&mut self) {
        if !self.readonly && self.group.is_none() {
            self.group = Some(Arc::new(GroupSync { st: Default::default(), cv: Default::default() }));
        }
    }

    /// まだ同期していない確定があれば、それを待つための (GroupSync, 記録の番号)
    pub fn durable_ticket(&self) -> Option<(Arc<GroupSync>, u64)> {
        let g = self.group.as_ref()?;
        let s = g.st.lock().unwrap_or_else(|e| e.into_inner());
        (s.written > s.synced).then(|| (g.clone(), s.written))
    }

    #[doc(hidden)]
    pub fn set_unflushed_max(&mut self, n: usize) {
        self.unflushed_max = n;
    }

    #[doc(hidden)]
    pub fn set_checkpoint_bytes(&mut self, n: u64) {
        self.ckpt_bytes = n;
    }

    /// 本体をディスクまで届けてから、WAL を空にする
    pub fn checkpoint(&mut self) -> Result<()> {
        if self.readonly {
            return Ok(());
        }
        self.join_checkpoint()?;
        if self.wal_len == 0 {
            return Ok(());
        }
        self.flush_unflushed()?;
        self.file.sync_all()?;
        // 本体が届いたので、ダブルライトの写しも要らない
        if let Ok(d) = OpenOptions::new().write(true).open(self.dblwr_path()) {
            d.set_len(0)?;
        }
        for w in &self.wal {
            w.set_len(0)?;
            // 空にしたことも届けておく（届かないまま新しい記録を足すと、古い記録が後ろに残ることがある）
            w.sync_all()?;
        }
        self.wal_len = 0;
        self.last_hdr = None;
        self.wal_unsynced.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Some(g) = &self.group {
            g.mark_all_synced();
        }
        Ok(())
    }

    /// 同期の仕方を変える（innodb_flush_log_at_trx_commit）
    pub fn set_sync_mode(&mut self, mode: u8) -> Result<()> {
        if mode > 2 {
            return Err(DbError::Exec("innodb_flush_log_at_trx_commit には 0・1・2 を指定してください".into()));
        }
        let cur = self.sync_mode();
        if mode != 1 && cur == 1 && !self.readonly {
            // 1 秒ごとに同期する係（Pager が無くなったら終わる）
            let ws: Vec<_> = self.wal.iter().map(Arc::downgrade).collect();
            let flag = self.wal_unsynced.clone();
            std::thread::spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    let fs: Vec<_> = ws.iter().filter_map(|w| w.upgrade()).collect();
                    if fs.is_empty() {
                        return;
                    }
                    if flag.swap(false, std::sync::atomic::Ordering::SeqCst) {
                        for f in fs {
                            let _ = f.sync_data();
                        }
                    }
                }
            });
        }
        if mode == 1 && cur != 1 && self.wal_unsynced.swap(false, std::sync::atomic::Ordering::SeqCst) {
            for w in &self.wal {
                w.sync_data()?;
            }
        }
        self.sync_mode.store(mode, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    pub fn sync_mode(&self) -> u8 {
        self.sync_mode.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn sync_mode_handle(&self) -> Arc<std::sync::atomic::AtomicU8> {
        self.sync_mode.clone()
    }

    /// 読み取りの窓口：共有のページから読む（無ければファイルから読んで共有に入れる）
    fn read_shared(&self, id: PageId, b: &mut [u8]) -> Result<()> {
        if self.read_unflushed(id, b) {
            return Ok(());
        }
        if let Some(p) = self.shared.read().unwrap_or_else(|e| e.into_inner()).get(&id) {
            b.copy_from_slice(&p[..]);
            return Ok(());
        }
        self.file.read_exact_at(b, id as u64 * PAGE_SIZE as u64)?;
        let mut m = self.shared.write().unwrap_or_else(|e| e.into_inner());
        if m.len() >= SHARED_MAX {
            m.clear();
        }
        let mut copy = Box::new([0u8; PAGE_SIZE]);
        copy.copy_from_slice(b);
        m.insert(id, copy);
        Ok(())
    }

    pub fn shared_pages(&self) -> SharedPages {
        self.shared.clone()
    }

    pub fn unflushed_pages(&self) -> SharedPages {
        self.unflushed.clone()
    }

    /// 本体にまだ書いていないページがあれば写す
    fn read_unflushed(&self, id: PageId, b: &mut [u8]) -> bool {
        match self.unflushed.read().unwrap_or_else(|e| e.into_inner()).get(&id) {
            Some(p) => {
                b.copy_from_slice(&p[..]);
                true
            }
            None => false,
        }
    }

    /// 本体にまだ書いていないページを、番号の順に書く（続いた番号はまとめて 1 回で）。
    /// 書いてから置き場から外す（その間に読んでも、どちらかに同じ中身がある）
    pub fn flush_unflushed(&mut self) -> Result<()> {
        if self.readonly {
            return Ok(());
        }
        let lock = self.io_lock.clone();
        let _g = lock.as_ref().map(|l| l.write().unwrap_or_else(|e| e.into_inner()));
        let mut m = self.unflushed.write().unwrap_or_else(|e| e.into_inner());
        if m.is_empty() {
            return Ok(());
        }
        let mut ids: Vec<PageId> = m.keys().copied().collect();
        ids.sort_unstable();
        // まずダブルライトの写しに書いて同期する（本体のページが書きかけで壊れても、ここから戻せる）
        {
            let mut d = Vec::with_capacity(12 + ids.len() * (4 + PAGE_SIZE) + 8);
            d.extend_from_slice(DBLWR_MAGIC);
            d.extend_from_slice(&(ids.len() as u32).to_le_bytes());
            for id in &ids {
                d.extend_from_slice(&id.to_le_bytes());
                d.extend_from_slice(&m[id][..]);
            }
            let sum = sum64(&d);
            d.extend_from_slice(&sum.to_le_bytes());
            let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(self.dblwr_path())?;
            f.write_all(&d)?;
            f.sync_data()?;
        }
        let mut i = 0;
        let mut buf = Vec::new();
        while i < ids.len() {
            let mut j = i + 1;
            while j < ids.len() && ids[j] == ids[j - 1] + 1 && j - i < 256 {
                j += 1;
            }
            buf.clear();
            for id in &ids[i..j] {
                buf.extend_from_slice(&m[id][..]);
            }
            self.file.write_all_at(&buf, ids[i] as u64 * PAGE_SIZE as u64)?;
            i = j;
        }
        m.clear();
        Ok(())
    }

    fn read_header(&mut self) -> Result<()> {
        let mut b = [0u8; PAGE_SIZE];
        if self.readonly {
            self.read_shared(0, &mut b)?;
        } else if !self.read_unflushed(0, &mut b) {
            self.file.read_exact_at(&mut b, 0)?;
        }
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
            if self.readonly {
                self.read_shared(id, &mut b[..])?;
            } else if !self.read_unflushed(id, &mut b[..]) {
                self.file.read_exact_at(&mut b[..], id as u64 * PAGE_SIZE as u64)?;
            }
            self.cache.insert(id, b);
        }
        Ok(())
    }

    /// ほかの接続の読み取り用に、同じファイルを読む窓口を作る（確定済みの内容だけが見える）
    pub fn open_reader(file: Arc<File>, sync_mode: Arc<std::sync::atomic::AtomicU8>, shared: SharedPages, unflushed: SharedPages) -> Result<Pager> {
        let mut p = Pager {
            file,
            readonly: true,
            io_lock: None,
            wal_path: PathBuf::new(),
            cache: HashMap::default(),
            dirty: HashSet::default(),
            h: Header { page_count: 1, catalog_page: 0, free_head: 0, last_ts: 0, pending: 0 },
            header_dirty: false,
            undo: None,
            capture: None,
            wal: Vec::new(),
            wal_active: 0,
            wal_len: 0,
            wal_seq: 1,
            ckpt_bytes: CHECKPOINT_BYTES,
            ckpt: None,
            sync_mode,
            wal_unsynced: Default::default(),
            crashed: false,
            shared,
            unflushed,
            unflushed_max: UNFLUSHED_MAX,
            group: None,
            before: HashMap::default(),
            last_hdr: None,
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
        self.capture = Some(Undo { pages: HashMap::default(), header: self.h, header_dirty: self.header_dirty });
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
        if self.dirty.insert(id) {
            // 確定済みの中身を控える（WAL に差分で書くため）
            self.before.insert(id, self.cache[&id].clone());
        }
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
            pages: HashMap::default(),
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

    fn build_wal(&mut self) -> (Vec<u8>, Vec<PageId>, Box<PageBuf>) {
        let mut ids: Vec<PageId> = self.dirty.iter().copied().collect();
        ids.sort_unstable();
        let hdr = self.header_page();
        let mut w = Vec::with_capacity(WAL3_HEAD + 16 + ids.len() * 256);
        w.extend_from_slice(WAL3_MAGIC);
        w.extend_from_slice(&self.wal_seq.to_le_bytes());
        w.extend_from_slice(&0u32.to_le_bytes()); // 中身の長さ（後で書く）
        w.extend_from_slice(&(ids.len() as u32 + 1).to_le_bytes());
        let hdr_before = self.last_hdr.take();
        put_entry(&mut w, 0, &hdr[..], hdr_before.as_deref().map(|b| &b[..]));
        self.last_hdr = Some(hdr.clone());
        for id in &ids {
            put_entry(&mut w, *id, &self.cache[id][..], self.before.get(id).map(|b| &b[..]));
        }
        self.before.clear();
        let body = (w.len() - WAL3_HEAD) as u32;
        w[16..20].copy_from_slice(&body.to_le_bytes());
        let sum = sum64(&w);
        w.extend_from_slice(WAL_END);
        w.extend_from_slice(&sum.to_le_bytes());
        (w, ids, hdr)
    }

    /// WAL の終わりに記録を足す（同期の仕方 1 なら、ディスクまで届ける）
    fn write_wal(&mut self, w: &[u8]) -> Result<()> {
        let Some(f) = self.wal.get(self.wal_active) else {
            return Err(DbError::Exec("読み取り専用の接続では書き込めません".into()));
        };
        (&**f).write_all(w)?;
        if self.sync_mode() == 1 {
            match &self.group {
                // まとめて確定：同期は返事の前に wait でする
                Some(g) => {
                    let mut s = g.st.lock().unwrap_or_else(|e| e.into_inner());
                    s.written = self.wal_seq;
                    s.file = Some(f.clone());
                }
                None => f.sync_data()?,
            }
        } else {
            self.wal_unsynced.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.wal_len += w.len() as u64;
        self.wal_seq += 1;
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
            // 本体には後でまとめて書く（同じページを何度も変えても 1 回で済む）
            let flush_now = {
                let mut m = self.unflushed.write().unwrap_or_else(|e| e.into_inner());
                for id in &ids {
                    m.insert(*id, self.cache[id].clone());
                }
                m.insert(0, hdr.clone());
                let count = self.h.page_count;
                m.retain(|&k, _| k < count);
                m.len() >= self.unflushed_max
            };
            // 読み取りの窓口が共有しているページも書き換える
            {
                let mut m = self.shared.write().unwrap_or_else(|e| e.into_inner());
                if !m.is_empty() {
                    for id in &ids {
                        if let Some(p) = m.get_mut(id) {
                            p.copy_from_slice(&self.cache[id][..]);
                        }
                    }
                    if let Some(p) = m.get_mut(&0) {
                        p.copy_from_slice(&hdr[..]);
                    }
                    let count = self.h.page_count;
                    m.retain(|&k, _| k < count);
                }
            }
            // ページ数が減った（OPTIMIZE で終わりが空いた）ら、ファイルを切り詰める
            let want = self.h.page_count as u64 * PAGE_SIZE as u64;
            if self.file.metadata()?.len() > want {
                self.file.set_len(want)?;
            }
            drop(_g);
            if flush_now {
                self.flush_unflushed()?;
            }
        }
        // 本体の同期は待たない（WAL に残っているので、落ちてもやり直せる）
        self.dirty.clear();
        self.header_dirty = false;
        if self.wal_len >= self.ckpt_bytes {
            self.rotate_wal()?;
        }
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
        // 本体にまだ書いていないページは、写しに重ねる（ヘッダーもそちらが新しい）
        let pending = self.unflushed.read().unwrap_or_else(|e| e.into_inner());
        let mut h = [0u8; PAGE_SIZE];
        match pending.get(&0) {
            Some(p) => h.copy_from_slice(&p[..]),
            None => self.file.read_exact_at(&mut h[..12], 0)?,
        }
        let total = get_u32(&h, 8) as u64 * PAGE_SIZE as u64;
        let on_disk = self.file.metadata()?.len().min(total);
        let mut tmp = dest.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let res = (|| -> Result<()> {
            let mut out = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            // 1MB ずつ写す
            let mut buf = vec![0u8; 256 * PAGE_SIZE];
            let mut pos = 0u64;
            while pos < on_disk {
                let n = (on_disk - pos).min(buf.len() as u64) as usize;
                self.file.read_exact_at(&mut buf[..n], pos)?;
                out.write_all(&buf[..n])?;
                pos += n as u64;
            }
            out.set_len(total)?;
            for (id, p) in pending.iter() {
                if (*id as u64) * (PAGE_SIZE as u64) < total {
                    out.write_all_at(&p[..], *id as u64 * PAGE_SIZE as u64)?;
                }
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
        self.before.clear();
        for id in self.dirty.drain() {
            self.cache.remove(&id);
        }
        self.read_header()
    }

    /// テスト用：WAL だけ書いて、本体に書く前に「落ちた」ことにする
    #[doc(hidden)]
    pub fn crash_after_wal(&mut self) -> Result<()> {
        let (w, _, _) = self.build_wal();
        self.crashed = true;
        self.write_wal(&w)
    }

    /// テスト用：閉じるときのチェックポイントをしない（このまま捨てると「落ちた」ことになる）
    #[doc(hidden)]
    pub fn simulate_crash(&mut self) {
        self.crashed = true;
    }
}

/// 今の形の WAL：読める記録を前から順に（壊れた記録から先は捨てる）
/// WAL の 1 つの記録（通し番号, (ページ番号, ページの中身)）
/// WAL の 1 つの項目
enum Entry<'a> {
    Full(&'a [u8]),
    /// (位置, バイト) の並び
    Diff(Vec<(usize, &'a [u8])>),
}

type WalRecord<'a> = (u64, Vec<(PageId, Entry<'a>)>);

/// 差分の範囲（8 バイト単位で比べ、近い範囲はつなぐ）
fn diff_ranges(old: &[u8], new: &[u8]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < PAGE_SIZE {
        if old[i..i + 8] != new[i..i + 8] {
            let mut j = i + 8;
            while j < PAGE_SIZE && old[j..j + 8] != new[j..j + 8] {
                j += 8;
            }
            match out.last_mut() {
                Some((s, e)) if i - (*s + *e) <= 16 => *e = j - *s,
                _ => out.push((i, j - i)),
            }
            i = j;
        } else {
            i += 8;
        }
    }
    out
}

/// WAL の項目を書く（before があり、差分の方が小さければ差分で）
fn put_entry(w: &mut Vec<u8>, id: PageId, page: &[u8], before: Option<&[u8]>) {
    w.extend_from_slice(&id.to_le_bytes());
    if let Some(old) = before {
        let ranges = diff_ranges(old, page);
        let size: usize = ranges.iter().map(|(_, l)| 4 + l).sum::<usize>() + 2;
        if size < PAGE_SIZE / 2 {
            w.push(1);
            w.extend_from_slice(&(ranges.len() as u16).to_le_bytes());
            for (off, len) in ranges {
                w.extend_from_slice(&(off as u16).to_le_bytes());
                w.extend_from_slice(&(len as u16).to_le_bytes());
                w.extend_from_slice(&page[off..off + len]);
            }
            return;
        }
    }
    w.push(0);
    w.extend_from_slice(page);
}

/// 今の形（HAKOWAL3）の WAL：読める記録を前から順に（壊れた記録から先は捨てる）
fn parse_wal3(d: &[u8]) -> Vec<WalRecord<'_>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while d.len() >= pos + WAL3_HEAD && &d[pos..pos + 8] == WAL3_MAGIC {
        let seq = u64::from_le_bytes(d[pos + 8..pos + 16].try_into().unwrap());
        let body_len = get_u32(d, pos + 16) as usize;
        let n = get_u32(d, pos + 20) as usize;
        let body = pos + WAL3_HEAD + body_len;
        if n == 0 || d.len() < body + 16 || &d[body..body + 8] != WAL_END {
            break;
        }
        let sum = u64::from_le_bytes(d[body + 8..body + 16].try_into().unwrap());
        if sum64(&d[pos..body]) != sum {
            break;
        }
        let Some(entries) = parse_entries(&d[pos + WAL3_HEAD..body], n) else { break };
        out.push((seq, entries));
        pos = body + 16;
    }
    out
}

fn parse_entries(b: &[u8], n: usize) -> Option<Vec<(PageId, Entry<'_>)>> {
    let mut out = Vec::with_capacity(n);
    let mut p = 0;
    for _ in 0..n {
        let id = get_u32(b.get(p..p + 4)?, 0);
        let kind = *b.get(p + 4)?;
        p += 5;
        match kind {
            0 => {
                out.push((id, Entry::Full(b.get(p..p + PAGE_SIZE)?)));
                p += PAGE_SIZE;
            }
            1 => {
                let cnt = get_u16(b.get(p..p + 2)?, 0) as usize;
                p += 2;
                let mut ranges = Vec::with_capacity(cnt);
                for _ in 0..cnt {
                    let off = get_u16(b.get(p..p + 2)?, 0) as usize;
                    let len = get_u16(b.get(p + 2..p + 4)?, 0) as usize;
                    p += 4;
                    if off + len > PAGE_SIZE {
                        return None;
                    }
                    ranges.push((off, b.get(p..p + len)?));
                    p += len;
                }
                out.push((id, Entry::Diff(ranges)));
            }
            _ => return None,
        }
    }
    (p == b.len()).then_some(out)
}


fn parse_wal2(d: &[u8]) -> Vec<WalRecord<'_>> {
    const REC: usize = 4 + PAGE_SIZE;
    let mut out = Vec::new();
    let mut pos = 0;
    while d.len() >= pos + WAL2_HEAD && &d[pos..pos + 8] == WAL2_MAGIC {
        let seq = u64::from_le_bytes(d[pos + 8..pos + 16].try_into().unwrap());
        let n = get_u32(d, pos + 16) as usize;
        let body = pos + WAL2_HEAD + n * REC;
        if n == 0 || d.len() < body + 16 || &d[body..body + 8] != WAL_END {
            break;
        }
        let sum = u64::from_le_bytes(d[body + 8..body + 16].try_into().unwrap());
        if sum64(&d[pos..body]) != sum {
            break;
        }
        out.push((seq, d[pos + WAL2_HEAD..body].chunks(REC).map(|c| (get_u32(c, 0), Entry::Full(&c[4..]))).collect()));
        pos = body + 16;
    }
    out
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
