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
use crate::sys::PosIo;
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
/// WAL がこれを超えたらチェックポイント（256MB。2 本を交互に使うので、合わせて 512MB まで。
/// 小さいと、索引がメモリより大きい表への読み込みで同じページを何度も本体に書くことになる）
pub const CHECKPOINT_BYTES: u64 = 256 * 1024 * 1024;
const WAL_END: &[u8; 8] = b"COMMIT!!";
/// 書き手の手元に置くページの上限（64MB）。超えたら変更していないページを捨てる（バッファプールから読み直せる）
const CACHE_MAX: usize = 16384;
/// 読み手（トランザクションの外の読み取りの文ごとに作る）の手元のページの上限（4MB）。
/// 読み手はページを書き換えないので、捨ててもバッファプールから読み直せる。
/// 書き手と同じ 64MB にしていると、同時に大きな表を読む文の数だけ積み上がる（9 本で 700MB を超えた）
const READER_CACHE_MAX: usize = 1024;
/// 本体にまだ書いていないページがこれを超えたら書く（512MB。バッファプールと中身を共有するので、メモリは二重にならない）。
/// 大きい索引にばらばらにキーを入れるとき、同じ葉を何度も書き出さないように大きめにする
/// （1 千万行・ばらばらな索引 2 本の読み込みで、256MB 980 秒 → 512MB 461 秒 → 1GB 365 秒）
pub const UNFLUSHED_MAX: usize = 131072;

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
/// 中身は Arc（裏のチェックポイントが写しを取ってから書き、同じ中身のままなら外す）
/// WAL に書いたバイト数（SHOW STATUS の Innodb_os_log_written）
pub static LOG_WRITTEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 本体に書き出したページ数（SHOW STATUS の Innodb_buffer_pool_pages_flushed）
pub static PAGES_FLUSHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub type SharedPages = Arc<RwLock<HashMap<PageId, Arc<PageBuf>>>>;

/// ページの古い版。確定で書き換えたページの前の中身を、それより前の時点を見ている読み手がいる間だけ残す。
/// これで確定は長い読み取りを待たない（読み手は文の間、始めた時点のページを見続ける）
#[derive(Default)]
pub struct Versions {
    inner: std::sync::Mutex<VerInner>,
}

#[derive(Default)]
struct VerInner {
    /// 読み手が見ている確定の番号 → 人数
    readers: std::collections::BTreeMap<u64, usize>,
    /// ページ → (この番号の確定で書き換えられた, その前の中身)。番号の小さい順
    old: HashMap<PageId, Vec<(u64, Arc<PageBuf>)>>,
    /// 残しているページの数
    pages: usize,
    /// これを超えたら、だれも見ない版を捨てる
    gc_at: usize,
}

pub type SharedVersions = Arc<Versions>;

/// WAL の記録・変えたページ・ヘッダー・変える前の中身
type Built = (Vec<u8>, Vec<PageId>, Box<PageBuf>, HashMap<PageId, Box<PageBuf>>);

impl VerInner {
    /// だれも見ない版を捨てる（版 i を見るのは、一つ前の版の番号 ≤ 時点 < 版 i の番号 の読み手）
    fn gc(&mut self) {
        if self.readers.is_empty() {
            self.old.clear();
            self.pages = 0;
        } else {
            let readers = &self.readers;
            let mut n = 0;
            self.old.retain(|_, list| {
                let mut prev = 0u64;
                list.retain(|(g, _)| {
                    let keep = readers.range(prev..*g).next().is_some();
                    prev = *g;
                    keep
                });
                n += list.len();
                !list.is_empty()
            });
            self.pages = n;
        }
        self.gc_at = (self.pages * 2).max(1024);
    }
}

impl Versions {
    /// 読み手を登録する（見る時点 = 今の確定の番号）
    pub fn register(&self, generation: &std::sync::atomic::AtomicU64) -> u64 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let r = generation.load(std::sync::atomic::Ordering::SeqCst);
        *g.readers.entry(r).or_default() += 1;
        r
    }

    pub fn unregister(&self, r: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = g.readers.get_mut(&r) {
            *c -= 1;
            if *c == 0 {
                g.readers.remove(&r);
            }
        }
        if g.readers.is_empty() || g.pages > g.gc_at {
            g.gc();
        }
    }

    /// 時点 r で見えるページの中身（r より後に書き換えられていれば、その前の中身）
    fn lookup(&self, id: PageId, r: u64) -> Option<Arc<PageBuf>> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.old.get(&id)?.iter().find(|(v, _)| *v > r).map(|(_, p)| p.clone())
    }

    /// 残している古い版のページの数（SHOW STATUS 用）
    pub fn old_pages(&self) -> usize {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).pages
    }
}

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
    /// 表・索引ごとにまとめて取っておいたページ（持ち主 0 = 空き）
    ext: [Ext; EXT_SLOTS],
}

/// 1 つの持ち主（表の本体・索引）のために、ファイルの終わりからまとめて取っておいたページ。
/// 同じ表・索引のページがファイルの中で続くので、全件を読むときにあちこちを読まずに済む（InnoDB のエクステントと同じ考え）
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Ext {
    owner: PageId,
    /// 次に使うページ（end まで）
    next: PageId,
    end: PageId,
    /// まとまりを取ったことがあれば前に取った数（次は倍にする。8 から 64 まで）。
    /// まだなら（end = 0）、空きページから 1 枚ずつもらった数
    size: u32,
}

/// ヘッダーに持てる持ち主の数（ヘッダーのページの 64 バイト目から 16 バイトずつ）
const EXT_SLOTS: usize = 200;
const EXT_OFF: usize = 64;
const EXT_FIRST: u32 = 8;
/// まとまりの大きさの上限（1MB）。全件を読むとき、まとまりの境目ごとに飛ぶので大きめにする
pub const EXT_MAX: u32 = 256;
/// 持ち主の最初のこれだけのページは、空きページがあればそれを使う（小さい表は空きを使い回す。InnoDB と同じ考え）
const FRAG_PAGES: u32 = 16;
/// あふれページの持ち主（表の本体の持ち主と分ける）
pub const OVERFLOW_OWNER: PageId = 0x8000_0000;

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
    /// ほかのプログラムが同じファイルを開かないためのロック（開いている間持つ。読み取り専用の窓口は None）
    _lock: Option<File>,
    /// 読み取り専用（ほかの接続の SELECT 用）
    readonly: bool,
    /// 確定の反映中は読み取りを止める（反映は書き込み、読み取りは読み取りで取る）
    io_lock: Option<Arc<RwLock<()>>>,
    wal_path: PathBuf,
    cache: HashMap<PageId, Box<PageBuf>>,
    /// 手元に置くページの上限（書き手は CACHE_MAX、読み手は READER_CACHE_MAX）
    cache_max: usize,
    dirty: HashSet<PageId>,
    h: Header,
    header_dirty: bool,
    undo: Option<Undo>,
    /// 表の形を変えるトランザクションの取り消し用：ひとり占めを始めてから変えたページの元の中身
    capture: Option<Undo>,
    /// WAL（-wal と -wal2）。読み取り専用の窓口では空。
    /// 動いている間は切り詰めずに頭から上書きして使い回す（ファイルの大きさが変わらないので、同期が速い。MySQL の redo ログと同じ）
    wal: Vec<Arc<File>>,
    /// 今の WAL ファイルで、書いてある（ディスクの場所が確保してある）大きさ。
    /// この中に書くあいだは、ファイルの大きさが変わらないので同期が速い
    wal_alloc: u64,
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
    /// バッファプール（確定済みのページ。全部の接続で共有）
    pool: Arc<crate::pool::Pool>,
    /// 確定のたびに進む番号（読み手が表の定義を読み直すか決める）
    generation: Arc<std::sync::atomic::AtomicU64>,
    /// 確定したが本体のファイルにまだ書いていないページ（読み手も書き手も、ファイルより先に見る）。
    /// 中身の変更は io_lock の書き込みの鍵を持っている間だけ（読み手は文の間ずっと同じ中身を見る）
    unflushed: SharedPages,
    /// ページの古い版（読み手と共有）
    versions: SharedVersions,
    /// 読み手：見ている確定の番号（None は書き手）
    snap: Option<u64>,
    /// ファイルから最後に読んだページと、先読みを頼んだ終わり（順に読んでいるときに先を OS に読ませる）
    ahead: std::cell::Cell<(PageId, PageId)>,
    /// 読むページを呼び出し側がちょうどの範囲で先読みさせているので、順に読むときの先読みはしない
    exact_ahead: std::cell::Cell<bool>,
    /// unflushed がこれを超えたら本体に書く
    unflushed_max: usize,
    /// まとめて確定（None なら確定のたびに自分で同期する）
    group: Option<Arc<GroupSync>>,
    /// この確定の前の中身（変えたページの、最初に変える前。差分を作るため）
    before: HashMap<PageId, Box<PageBuf>>,
    /// 前の確定で書いたヘッダー（差分を作るため）
    last_hdr: Option<Box<PageBuf>>,
    /// 今の WAL ファイルに、丸ごとの記録をもう書いたページ（その後は「前の中身を写す」差分を使ってよい）
    imaged: std::collections::HashSet<PageId, std::hash::BuildHasherDefault<IdHasher>>,
    /// 組み立て中の記録で丸ごと書いたページ（WAL に書けたら imaged に入れる）
    newly_imaged: Vec<PageId>,
}

impl Drop for Pager {
    /// 閉じるとき：本体を同期して WAL を空にする
    fn drop(&mut self) {
        // 裏のチェックポイントはファイルを握っているので、終わるのを待つ（落ちたことにするときも）
        let _ = self.join_checkpoint();
        if let Some(r) = self.snap {
            self.versions.unregister(r);
        }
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
        // 同じファイルを 2 つのプログラムで同時に開かないようにする。
        // Windows のロックは強制で、ロックした範囲はほかから読めなくなる（動かしたままファイルを写せない）ので、
        // 横に置いた印のファイル（<データファイル>-lock）をロックする
        #[cfg(windows)]
        let lock_file = {
            let mut lp = path.as_os_str().to_owned();
            lp.push("-lock");
            OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lp)?
        };
        #[cfg(not(windows))]
        let lock_file = file.try_clone()?;
        if lock_file.try_lock().is_err() {
            return Err(DbError::Exec(format!(
                "{} はほかのプログラムが使っています",
                path.display()
            )));
        }
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        let mut p = Pager {
            file: Arc::new(file),
            _lock: Some(lock_file),
            readonly: false,
            io_lock: None,
            wal_path: PathBuf::from(wal),
            cache: HashMap::default(),
            cache_max: CACHE_MAX,
            dirty: HashSet::default(),
            h: Header {
                page_count: 1,
                catalog_page: 0,
                free_head: 0,
                last_ts: 0,
                pending: 0,
                ext: [Ext::default(); EXT_SLOTS],
            },
            header_dirty: false,
            undo: None,
            capture: None,
            wal: Vec::new(),
            wal_active: 0,
            wal_alloc: 0,
            wal_len: 0,
            wal_seq: 1,
            ckpt_bytes: CHECKPOINT_BYTES,
            ckpt: None,
            sync_mode: Arc::new(std::sync::atomic::AtomicU8::new(1)),
            wal_unsynced: Default::default(),
            crashed: false,
            pool: Default::default(),
            generation: Default::default(),
            unflushed: Default::default(),
            versions: Default::default(),
            snap: None,
            ahead: Default::default(),
            exact_ahead: Default::default(),
            unflushed_max: UNFLUSHED_MAX,
            group: None,
            before: HashMap::default(),
            last_hdr: None,
            imaged: Default::default(),
            newly_imaged: Vec::new(),
        };
        p.recover()?;
        let mut created = false;
        for wp in [p.wal_path.clone(), p.wal_path2()] {
            created |= !wp.exists();
            // 書く位置は自分で決める（使い回すので、追記ではない）
            p.wal.push(Arc::new(OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&wp)?));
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
            let want = p.h.page_count as u64 * PAGE_SIZE as u64;
            if want > len {
                // 足りないのが、取っておいただけでまだ書いていないページだけなら正しい（0 で伸ばす）
                let have = (len / PAGE_SIZE as u64) as PageId;
                let reserved = |id: PageId| p.h.ext.iter().any(|e| e.owner != 0 && e.next <= id && id < e.end);
                if !(have..p.h.page_count).all(reserved) {
                    return Err(DbError::Corrupt("ページ数がファイルの大きさと合いません".into()));
                }
                p.file.set_len(want)?;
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
                        Entry::Delta(d) => {
                            // 同じ WAL ファイルの前の記録（丸ごと）から組み立てた中身に当てる
                            let new = pages
                                .get(id)
                                .and_then(|old| delta_apply(&old[..], d))
                                .ok_or_else(|| DbError::Corrupt(format!("WAL のページ {id} の差分を当てられません")))?;
                            pages.insert(*id, new);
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
        // 古い WAL の分のページ（本体にまだ書いていないもの）は、裏で本体に書いてから同期する。
        // 確定は待たせない（新しい WAL はどのページもまず丸ごと書くので、古い WAL と本体だけで戻せればよい）
        let snap: Vec<(PageId, Arc<PageBuf>)> = {
            let m = self.unflushed.read().unwrap_or_else(|e| e.into_inner());
            let mut v: Vec<_> = m.iter().map(|(k, p)| (*k, p.clone())).collect();
            v.sort_unstable_by_key(|(k, _)| *k);
            v
        };
        let shared = self.unflushed.clone();
        let dblwr = self.dblwr_path();
        let old = self.wal[self.wal_active].clone();
        // まとめて確定：古い WAL のまだ同期していない記録を、切り替える前に届けておく
        if let Some(g) = &self.group {
            old.sync_data()?;
            g.mark_all_synced();
        }
        self.wal_active = 1 - self.wal_active;
        self.wal_len = 0;
        // 前の周回で書いた大きさは残っている（切り詰めないので）。その中は上書きになる
        self.wal_alloc = self.wal[self.wal_active].metadata()?.len();
        // 新しい WAL には、どのページもまず丸ごと書く
        self.last_hdr = None;
        self.imaged.clear();
        let data = self.file.clone();
        self.ckpt = Some(std::thread::spawn(move || {
            write_pages(&data, &dblwr, &snap)?;
            // 書いたページは置き場から外す（その後に確定で書き換わったページは残す）
            {
                let mut m = shared.write().unwrap_or_else(|e| e.into_inner());
                for (id, p) in &snap {
                    if m.get(id).is_some_and(|q| Arc::ptr_eq(p, q)) {
                        m.remove(id);
                    }
                }
            }
            data.sync_all()?;
            // 古い WAL は切り詰めずに空にする（先頭の記録を消す）。大きさは残し、次に使うときは上書きする
            old.write_all_at(&[0u8; 64], 0)?;
            old.sync_data()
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

    /// メモリの内訳（SHOW STATUS 用）：(手元のページ, 本体にまだ書いていないページ, 読み手のために残す古い版のページ)
    pub fn memory_pages(&self) -> (usize, usize, usize) {
        let unflushed = self.unflushed.read().unwrap_or_else(|e| e.into_inner()).len();
        (self.cache.len(), unflushed, self.versions.old_pages())
    }

    pub fn set_unflushed_max(&mut self, n: usize) {
        self.unflushed_max = n;
    }

    pub fn unflushed_max(&self) -> usize {
        self.unflushed_max
    }

    #[doc(hidden)]
    pub fn checkpoint_bytes(&self) -> u64 {
        self.ckpt_bytes
    }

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
        self.wal_alloc = 0;
        self.wal_len = 0;
        self.last_hdr = None;
        self.imaged.clear();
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
        use std::sync::atomic::Ordering::SeqCst;
        let g0 = self.generation.load(SeqCst);
        if !self.read_unflushed(id, b) && !self.pool.get(id, b) {
            self.read_ahead(id);
            self.file.read_exact_at(b, id as u64 * PAGE_SIZE as u64)?;
            // 読む間に確定が無かったときだけ共有に入れる（古い中身で新しい中身を上書きしない）
            self.pool.put_if_generation(id, b, &self.generation, g0);
        }
        // 読み手：始めた後に確定があれば、そのページの古い版を見る
        // （確定は番号を進めてから中身を入れ替えるので、番号が同じなら読んだ中身は始めた時点のもの）
        if let Some(r) = self.snap
            && self.generation.load(SeqCst) != r
            && let Some(p) = self.versions.lookup(id, r)
        {
            b.copy_from_slice(&p[..]);
        }
        Ok(())
    }

    /// ほぼ順に読んでいるなら、先の 1MB を OS に読んでおいてもらう（全件読みでキャッシュに無いとき、
    /// 4KB ずつ待たずに済む）。バッファプールには入れない
    fn read_ahead(&self, id: PageId) {
        // 1 つのまとまり（1MB）の分だけ（それより先はほかの表・索引のまとまりのことが多い）
        const WINDOW: PageId = EXT_MAX;
        if self.exact_ahead.get() {
            return;
        }
        let (last, until) = self.ahead.get();
        let sequential = id > last && id - last <= 8;
        let mut until = until;
        if sequential && id + WINDOW / 4 >= until {
            let from = until.max(id + 1);
            until = id + 1 + WINDOW;
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                // SAFETY: 開いているファイルの番号と範囲を渡すだけ（結果は使わない）
                unsafe {
                    libc::posix_fadvise(
                        self.file.as_raw_fd(),
                        from as i64 * PAGE_SIZE as i64,
                        (until - from) as i64 * PAGE_SIZE as i64,
                        libc::POSIX_FADV_WILLNEED,
                    );
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = from;
        }
        self.ahead.set((id, until));
    }

    /// これから読むページ（番号の小さい順）を、続いた範囲ごとに OS に先読みしてもらう。
    /// on = true の間は、順に読むときの先読み（先の 2MB）をしない（ほかの表のページまで読んでしまうので）
    pub fn prefetch_runs(&self, ids: &[PageId], on: bool) {
        self.exact_ahead.set(on);
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let fd = self.file.as_raw_fd();
            let mut i = 0;
            while i < ids.len() {
                let mut j = i + 1;
                while j < ids.len() && ids[j] == ids[j - 1] + 1 {
                    j += 1;
                }
                // SAFETY: 開いているファイルの番号と範囲を渡すだけ（結果は使わない）
                unsafe {
                    libc::posix_fadvise(fd, ids[i] as i64 * PAGE_SIZE as i64, (j - i) as i64 * PAGE_SIZE as i64, libc::POSIX_FADV_WILLNEED);
                }
                i = j;
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = ids;
    }

    /// id から n ページを OS に先読みしてもらう（つながりをたどって読む側が、飛んだ先のまとまりを頼む）
    pub fn prefetch_span(&self, id: PageId, n: u32) {
        let end = id.saturating_add(n).min(self.h.page_count.max(id + 1));
        let ids: Vec<PageId> = (id..end).collect();
        self.prefetch_runs(&ids, true);
    }

    /// 読み手が見ている確定の番号
    pub fn snapshot(&self) -> Option<u64> {
        self.snap
    }

    pub fn versions(&self) -> SharedVersions {
        self.versions.clone()
    }

    pub fn pool(&self) -> Arc<crate::pool::Pool> {
        self.pool.clone()
    }

    pub fn generation(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.generation.clone()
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
        // 裏のチェックポイントと同じページ・ダブルライトの写しを同時に書かない
        self.join_checkpoint()?;
        // 読み取りは待たせない（書いてから置き場から外すので、読み手はどちらかで同じ中身を見る）
        let mut m = self.unflushed.write().unwrap_or_else(|e| e.into_inner());
        if m.is_empty() {
            return Ok(());
        }
        let mut pages: Vec<(PageId, Arc<PageBuf>)> = m.iter().map(|(k, p)| (*k, p.clone())).collect();
        pages.sort_unstable_by_key(|(k, _)| *k);
        write_pages(&self.file, &self.dblwr_path(), &pages)?;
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
                return Err(DbError::Corrupt("古い形式の KuraSQL ファイルです（作り直してください）".into()));
            }
            return Err(DbError::Corrupt("KuraSQL のデータファイルではありません".into()));
        }
        self.h = Header {
            page_count: get_u32(&b, 8),
            catalog_page: get_u32(&b, 12),
            free_head: get_u32(&b, 16),
            last_ts: i64::from_le_bytes(b[20..28].try_into().unwrap()),
            pending: get_u32(&b, 28),
            ext: std::array::from_fn(|i| {
                let o = EXT_OFF + i * 16;
                Ext { owner: get_u32(&b, o), next: get_u32(&b, o + 4), end: get_u32(&b, o + 8), size: get_u32(&b, o + 12) }
            }),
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
        for (i, e) in self.h.ext.iter().enumerate().filter(|(_, e)| e.owner != 0) {
            let o = EXT_OFF + i * 16;
            put_u32(&mut h[..], o, e.owner);
            put_u32(&mut h[..], o + 4, e.next);
            put_u32(&mut h[..], o + 8, e.end);
            put_u32(&mut h[..], o + 12, e.size);
        }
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

    /// 手元のページが多すぎたら、変更していないページを捨てる（バッファプールから読み直せる）
    fn trim_cache(&mut self) {
        if self.cache.len() >= self.cache_max {
            let dirty = &self.dirty;
            self.cache.retain(|k, _| dirty.contains(k));
        }
    }

    fn load(&mut self, id: PageId) -> Result<()> {
        if id == 0 || id >= self.h.page_count {
            return Err(DbError::Corrupt(format!("ページ番号 {id} は範囲外です")));
        }
        if !self.cache.contains_key(&id) {
            self.trim_cache();
            // 書き手も読み手も、確定済みの中身はバッファプールから（無ければファイルから読んで入れる）
            let mut b = Box::new([0u8; PAGE_SIZE]);
            self.read_shared(id, &mut b[..])?;
            self.cache.insert(id, b);
        }
        Ok(())
    }

    /// ほかの接続の読み取り用に、同じファイルを読む窓口を作る（確定済みの内容だけが見える）
    pub fn open_reader(
        file: Arc<File>,
        sync_mode: Arc<std::sync::atomic::AtomicU8>,
        pool: Arc<crate::pool::Pool>,
        generation: Arc<std::sync::atomic::AtomicU64>,
        unflushed: SharedPages,
        versions: SharedVersions,
    ) -> Result<Pager> {
        let snap = versions.register(&generation);
        let mut p = Pager {
            file,
            _lock: None,
            readonly: true,
            io_lock: None,
            wal_path: PathBuf::new(),
            cache: HashMap::default(),
            cache_max: READER_CACHE_MAX,
            dirty: HashSet::default(),
            h: Header { page_count: 1, catalog_page: 0, free_head: 0, last_ts: 0, pending: 0, ext: [Ext::default(); EXT_SLOTS] },
            header_dirty: false,
            undo: None,
            capture: None,
            wal: Vec::new(),
            wal_active: 0,
            wal_alloc: 0,
            wal_len: 0,
            wal_seq: 1,
            ckpt_bytes: CHECKPOINT_BYTES,
            ckpt: None,
            sync_mode,
            wal_unsynced: Default::default(),
            crashed: false,
            pool,
            generation,
            unflushed,
            versions,
            snap: Some(snap),
            ahead: Default::default(),
            exact_ahead: Default::default(),
            unflushed_max: UNFLUSHED_MAX,
            group: None,
            before: HashMap::default(),
            last_hdr: None,
            imaged: Default::default(),
            newly_imaged: Vec::new(),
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
        self.release_extents();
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
        self.trim_cache();
        self.cache.insert(id, Box::new([0u8; PAGE_SIZE]));
        self.dirty.insert(id);
        Ok(id)
    }

    /// 持ち主（表の本体・索引）のページを 1 枚もらう。持ち主のためにまとめて取っておいたページから順に使い、
    /// 無くなったらファイルの終わりから次のまとまり（前の倍、64 ページまで）を取る。
    /// owner が None なら新しい持ち主で、返すページがその持ち主の目印になる
    pub fn allocate_in(&mut self, owner: Option<PageId>) -> Result<PageId> {
        if self.readonly {
            return Err(DbError::Exec("読み取り専用の接続では書き込めません".into()));
        }
        let slot = owner.and_then(|o| self.h.ext.iter().position(|e| e.owner == o));
        if let Some(i) = slot {
            let e = &mut self.h.ext[i];
            if e.next < e.end {
                let id = e.next;
                e.next += 1;
                self.header_dirty = true;
                return Ok(self.fresh_page(id));
            }
        }
        // 取っておいたまとまりを使い切った：空きページがあれば先に使う（消した行・縮めた古い版・
        // インデックスの詰め直しで空いたページ。使わずに新しいまとまりを取るとファイルが伸び続ける）
        if self.h.free_head != 0 && slot.is_some_and(|i| self.h.ext[i].end != 0) {
            return self.allocate();
        }
        // 小さいうちは空きページを 1 枚ずつ使う
        let frag = slot.map(|i| self.h.ext[i]).filter(|e| e.end == 0).map_or(0, |e| e.size);
        if self.h.free_head != 0 && frag < FRAG_PAGES && slot.is_none_or(|i| self.h.ext[i].end == 0) {
            let id = self.allocate()?;
            let o = owner.unwrap_or(id);
            if let Some(i) = slot.or_else(|| self.h.ext.iter().position(|e| e.owner == 0)) {
                self.h.ext[i] = Ext { owner: o, next: 0, end: 0, size: frag + 1 };
            }
            return Ok(id);
        }
        let size = match slot.map(|i| self.h.ext[i]) {
            Some(e) if e.end != 0 => (e.size * 2).min(EXT_MAX),
            _ => EXT_FIRST,
        };
        let i = match slot.or_else(|| self.h.ext.iter().position(|e| e.owner == 0)) {
            Some(i) => i,
            None => {
                // 空きが無ければ、残りのいちばん少ない持ち主の残りを空きページに戻して入れ替える
                let i = (0..EXT_SLOTS).min_by_key(|&i| self.h.ext[i].end - self.h.ext[i].next).unwrap_or(0);
                self.release_ext(i);
                i
            }
        };
        let start = self.h.page_count;
        self.h.page_count += size;
        // ファイルの領域もまとめて取っておく（後で書いたときにディスクの上でも続いて並ぶように。
        // 書いた順に領域が決まると、ファイルの中で続いていてもディスクではばらばらになる）
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: 開いているファイルの番号と範囲を渡すだけ（失敗しても、書くときに領域が取られるだけ）
            unsafe {
                libc::fallocate(self.file.as_raw_fd(), 0, start as i64 * PAGE_SIZE as i64, size as i64 * PAGE_SIZE as i64);
            }
        }
        self.h.ext[i] = Ext { owner: owner.unwrap_or(start), next: start + 1, end: start + size, size };
        self.header_dirty = true;
        Ok(self.fresh_page(start))
    }

    /// 持ち主の目印を変える（索引の根が分かれて、新しい根になったとき）
    pub fn rename_owner(&mut self, from: PageId, to: PageId) {
        if let Some(e) = self.h.ext.iter_mut().find(|e| e.owner == from) {
            e.owner = to;
            self.header_dirty = true;
        }
    }

    /// 取っておいたまま使っていないページを、全部空きページに戻す（OPTIMIZE でファイルを切り詰める前）
    pub fn release_extents(&mut self) {
        for i in 0..EXT_SLOTS {
            if self.h.ext[i].owner != 0 {
                self.release_ext(i);
            }
        }
    }

    fn release_ext(&mut self, i: usize) {
        let e = self.h.ext[i];
        // まだ一度も書いていないページなので、読まずに空きページにする
        for id in e.next..e.end {
            self.fresh_page(id);
            let head = self.h.free_head;
            put_u32(&mut self.cache.get_mut(&id).unwrap()[..], 0, head);
            self.h.free_head = id;
        }
        self.h.ext[i] = Ext::default();
        self.header_dirty = true;
    }

    /// 中身が 0 の新しいページを手元に置く（変更したことにする）
    fn fresh_page(&mut self, id: PageId) -> PageId {
        self.note(id);
        self.trim_cache();
        self.cache.insert(id, Box::new([0u8; PAGE_SIZE]));
        self.dirty.insert(id);
        id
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

    fn build_wal(&mut self) -> Built {
        self.newly_imaged.clear();
        let mut ids: Vec<PageId> = self.dirty.iter().copied().collect();
        ids.sort_unstable();
        let hdr = self.header_page();
        let mut w = Vec::with_capacity(WAL3_HEAD + 16 + ids.len() * 256);
        w.extend_from_slice(WAL3_MAGIC);
        w.extend_from_slice(&self.wal_seq.to_le_bytes());
        w.extend_from_slice(&0u32.to_le_bytes()); // 中身の長さ（後で書く）
        w.extend_from_slice(&(ids.len() as u32 + 1).to_le_bytes());
        let hdr_before = self.last_hdr.take();
        put_entry(&mut w, 0, &hdr[..], hdr_before.as_deref().map(|b| &b[..]), false);
        self.last_hdr = Some(hdr.clone());
        for id in &ids {
            if put_entry(&mut w, *id, &self.cache[id][..], self.before.get(id).map(|b| &b[..]), self.imaged.contains(id)) {
                // WAL に書けてから「丸ごと書いた」ことにする（書けなかった記録を当てにしない）
                self.newly_imaged.push(*id);
            }
        }
        LOG_WRITTEN.fetch_add(w.len() as u64 + 16, std::sync::atomic::Ordering::Relaxed);
        let befores = std::mem::take(&mut self.before);
        let body = (w.len() - WAL3_HEAD) as u32;
        w[16..20].copy_from_slice(&body.to_le_bytes());
        let sum = sum64(&w);
        w.extend_from_slice(WAL_END);
        w.extend_from_slice(&sum.to_le_bytes());
        (w, ids, hdr, befores)
    }

    /// WAL の終わりに記録を足す（同期の仕方 1 なら、ディスクまで届ける）
    fn write_wal(&mut self, w: &[u8]) -> Result<()> {
        let Some(f) = self.wal.get(self.wal_active) else {
            return Err(DbError::Exec("読み取り専用の接続では書き込めません".into()));
        };
        // 書く先がまだ確保していない所なら、先に 8MB ぶん 0 を書いて確保する（たまにだけ。
        // それ以外の確定はファイルの大きさを変えない上書きになり、同期が速い。MySQL の redo ログと同じ考え方）
        let end = self.wal_len + w.len() as u64;
        if end > self.wal_alloc {
            const STEP: u64 = 8 << 20;
            let target = end.div_ceil(STEP) * STEP;
            let zero = vec![0u8; 1 << 20];
            let mut pos = self.wal_alloc.max(end);
            while pos < target {
                let n = (target - pos).min(zero.len() as u64) as usize;
                f.write_all_at(&zero[..n], pos)?;
                pos += n as u64;
            }
            self.wal_alloc = target;
        }
        f.write_all_at(w, self.wal_len)?;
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
        let (w, ids, hdr, befores) = self.build_wal();
        self.write_wal(&w)?;
        let ni = std::mem::take(&mut self.newly_imaged);
        self.imaged.extend(ni);
        {
            // ページ数が減る（OPTIMIZE で終わりを切り詰める）ときだけ、ほかの接続の読み取りを待たせる。
            // ふだんは待たせない：書き換えるページの前の中身を古い版として残し、読み手はそれを見る
            let want = self.h.page_count as u64 * PAGE_SIZE as u64;
            let shrinking = self.file.metadata()?.len() > want;
            let lock = self.io_lock.clone();
            let _g = lock.as_ref().filter(|_| shrinking).map(|l| l.write().unwrap_or_else(|e| e.into_inner()));
            // ヘッダーの前の中身（読み手がいるときだけ要る）
            let mut old_hdr = [0u8; PAGE_SIZE];
            let have_old_hdr = self.read_shared(0, &mut old_hdr).is_ok();
            // 番号を進めてから中身を入れ替える。読み手の登録と重ならないよう、入れ替え終わるまで版の台帳を握る
            let mut vg = self.versions.inner.lock().unwrap_or_else(|e| e.into_inner());
            let g_new = self.generation.load(std::sync::atomic::Ordering::SeqCst) + 1;
            if !vg.readers.is_empty() {
                let saves = ids.iter().filter_map(|id| befores.get(id).map(|b| (*id, crate::pool::shared_page(&b[..]))));
                let hdr_save = have_old_hdr.then(|| (0, crate::pool::shared_page(&old_hdr)));
                for (id, p) in saves.chain(hdr_save) {
                    let last = vg.old.get(&id).and_then(|l| l.last()).map(|(g, _)| *g);
                    // 前の版より後の時点を見ている読み手がいなければ、この版はだれも見ない
                    if last.is_none_or(|lg| vg.readers.range(lg..).next().is_some()) {
                        vg.old.entry(id).or_default().push((g_new, p));
                        vg.pages += 1;
                    }
                }
                if vg.pages > vg.gc_at {
                    vg.gc();
                }
            }
            self.generation.store(g_new, std::sync::atomic::Ordering::SeqCst);
            // 本体には後でまとめて書く（同じページを何度も変えても 1 回で済む）
            // 確定した中身は 1 回だけ写し、本体にまだ書いていないページの置き場とバッファプールで共有する
            let pages: Vec<Arc<PageBuf>> = ids.iter().map(|id| crate::pool::shared_page(&self.cache[id][..])).collect();
            let hdr: Arc<PageBuf> = crate::pool::shared_page(&hdr[..]);
            let flush_now = {
                let mut m = self.unflushed.write().unwrap_or_else(|e| e.into_inner());
                for (id, p) in ids.iter().zip(&pages) {
                    m.insert(*id, p.clone());
                }
                m.insert(0, hdr.clone());
                let count = self.h.page_count;
                m.retain(|&k, _| k < count);
                m.len() >= self.unflushed_max
            };
            // バッファプールにも確定した中身を入れる（よく使うページが残る）
            for (id, p) in ids.iter().zip(pages) {
                self.pool.put_shared(*id, p);
            }
            self.pool.update(0, hdr);
            self.pool.truncate(self.h.page_count);
            drop(vg);
            // ページ数が減った（OPTIMIZE で終わりが空いた）ら、ファイルを切り詰める
            if shrinking {
                // 裏で書いているページが、切り詰めた先を書き戻さないように待つ
                self.join_checkpoint()?;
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
        // 確定した中身はバッファプールにあるので、手元が多すぎれば捨てる
        self.trim_cache();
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
        let (w, _, _, _) = self.build_wal();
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
    /// 前の中身から作る手順（delta_encode）。同じ WAL ファイルの前の記録で組み立てた中身に当てる
    Delta(&'a [u8]),
}

type WalRecord<'a> = (u64, Vec<(PageId, Entry<'a>)>);

/// 差分の範囲（8 バイト単位で比べ、近い範囲はつなぐ）
fn diff_ranges(old: &[u8], new: &[u8]) -> Vec<(usize, usize)> {
    // 8 バイトずつ整数として比べる（memcmp を何度も呼ばない）
    let (o, _) = old[..PAGE_SIZE].as_chunks::<8>();
    let (n, _) = new[..PAGE_SIZE].as_chunks::<8>();
    let differs = |k: usize| u64::from_ne_bytes(o[k]) != u64::from_ne_bytes(n[k]);
    let words = PAGE_SIZE / 8;
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut k = 0;
    while k < words {
        // 同じところは 4 語ずつ飛ばす
        if k + 4 <= words && !differs(k) && !differs(k + 1) && !differs(k + 2) && !differs(k + 3) {
            k += 4;
            continue;
        }
        if differs(k) {
            let i = k * 8;
            let mut m = k + 1;
            while m < words && differs(m) {
                m += 1;
            }
            let j = m * 8;
            match out.last_mut() {
                Some((s, e)) if i - (*s + *e) <= 16 => *e = j - *s,
                _ => out.push((i, j - i)),
            }
            k = m;
        } else {
            k += 1;
        }
    }
    out
}

/// ページを本体に書く（番号の順に。先にダブルライトの写しに書いて同期する：本体のページが書きかけで壊れても、ここから戻せる）
fn write_pages(file: &File, dblwr: &Path, pages: &[(PageId, Arc<PageBuf>)]) -> std::io::Result<()> {
    // ダブルライトの写しは 64MB ずつ作る（全部をまとめて写すと、書き出す量と同じだけメモリを使う）
    for chunk in pages.chunks(16384) {
        write_chunk(file, dblwr, chunk)?;
    }
    Ok(())
}

fn write_chunk(file: &File, dblwr: &Path, pages: &[(PageId, Arc<PageBuf>)]) -> std::io::Result<()> {
    if pages.is_empty() {
        return Ok(());
    }
    PAGES_FLUSHED.fetch_add(pages.len() as u64, std::sync::atomic::Ordering::Relaxed);
    // 前に書いたページを先にディスクへ届ける（ダブルライトの写しを書き直すと、前の分は直せなくなる）
    file.sync_data()?;
    {
        let mut d = Vec::with_capacity(12 + pages.len() * (4 + PAGE_SIZE) + 8);
        d.extend_from_slice(DBLWR_MAGIC);
        d.extend_from_slice(&(pages.len() as u32).to_le_bytes());
        for (id, p) in pages {
            d.extend_from_slice(&id.to_le_bytes());
            d.extend_from_slice(&p[..]);
        }
        let sum = sum64(&d);
        d.extend_from_slice(&sum.to_le_bytes());
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(dblwr)?;
        f.write_all(&d)?;
        f.sync_data()?;
    }
    // 続いた番号はまとめて 1 回で書く
    let mut i = 0;
    let mut buf = Vec::new();
    while i < pages.len() {
        let mut j = i + 1;
        while j < pages.len() && pages[j].0 == pages[j - 1].0 + 1 && j - i < 256 {
            j += 1;
        }
        buf.clear();
        for (_, p) in &pages[i..j] {
            buf.extend_from_slice(&p[..]);
        }
        file.write_all_at(&buf, pages[i].0 as u64 * PAGE_SIZE as u64)?;
        i = j;
    }
    Ok(())
}

/// WAL の項目を書く（before があり、差分の方が小さければ差分で）。丸ごと書いたら true。
/// imaged：この WAL ファイルにこのページの丸ごとの記録がもうある（なら「前の中身を写す」差分も使える。
/// キーの差し込みで後ろがずれたページも小さく書ける。戻すときは、丸ごとの記録から組み立てた中身に当てる）
fn put_entry(w: &mut Vec<u8>, id: PageId, page: &[u8], before: Option<&[u8]>, imaged: bool) -> bool {
    w.extend_from_slice(&id.to_le_bytes());
    if let Some(old) = before {
        let ranges = diff_ranges(old, page);
        let size: usize = ranges.iter().map(|(_, l)| 4 + l).sum::<usize>() + 2;
        if imaged && size > 256 {
            let mut d = Vec::new();
            if delta_encode(old, page, size.min(PAGE_SIZE / 2), &mut d) {
                w.push(2);
                w.extend_from_slice(&(d.len() as u16).to_le_bytes());
                w.extend_from_slice(&d);
                return false;
            }
        }
        if size < PAGE_SIZE / 2 {
            w.push(1);
            w.extend_from_slice(&(ranges.len() as u16).to_le_bytes());
            for (off, len) in ranges {
                w.extend_from_slice(&(off as u16).to_le_bytes());
                w.extend_from_slice(&(len as u16).to_le_bytes());
                w.extend_from_slice(&page[off..off + len]);
            }
            return false;
        }
    }
    w.push(0);
    w.extend_from_slice(page);
    true
}

/// 前の中身 old から新しい中身 new を作る手順（[0][元の位置 2][長さ 2]＝old から写す、[1][長さ 2][バイト]＝そのまま置く）。
/// limit バイト以内に収まらなければ false
fn delta_encode(old: &[u8], new: &[u8], limit: usize, out: &mut Vec<u8>) -> bool {
    const ANCHOR: usize = 8;
    const WINDOW: usize = 1100;
    let n = PAGE_SIZE;
    let (mut i, mut j) = (0usize, 0usize);
    let mut lit = 0usize; // そのまま置くバイトの始まり（i までがまだ出していない分）
    let mut misses = 0;
    let flush = |out: &mut Vec<u8>, from: usize, to: usize| {
        let mut a = from;
        while a < to {
            let len = (to - a).min(u16::MAX as usize);
            out.push(1);
            out.extend_from_slice(&(len as u16).to_le_bytes());
            out.extend_from_slice(&new[a..a + len]);
            a += len;
        }
    };
    while i < n {
        if out.len() + (i - lit) > limit {
            return false;
        }
        // 同じところが続けば写す
        if j < n && old[j] == new[i] {
            // 同じところの長さ（8 バイトずつ整数で比べ、残りを 1 バイトずつ）
            let mut k = 0;
            let w8 = |b: &[u8], at: usize| u64::from_ne_bytes(b[at..at + 8].try_into().unwrap());
            while i + k + 8 <= n && j + k + 8 <= n && w8(old, j + k) == w8(new, i + k) {
                k += 8;
            }
            while i + k < n && j + k < n && old[j + k] == new[i + k] {
                k += 1;
            }
            if k >= ANCHOR || i + k == n {
                flush(out, lit, i);
                out.push(0);
                out.extend_from_slice(&(j as u16).to_le_bytes());
                out.extend_from_slice(&(k as u16).to_le_bytes());
                i += k;
                j += k;
                lit = i;
                continue;
            }
        }
        // 食い違い：差し込み（new が d バイト多い）か、取り除き（old が d バイト多い）を探す
        misses += 1;
        if misses > 64 {
            return false;
        }
        // 8 バイトをまとめて整数で比べる
        let word = |b: &[u8], at: usize| u64::from_ne_bytes(b[at..at + ANCHOR].try_into().unwrap());
        let ins = (j + ANCHOR <= n)
            .then(|| {
                let a = word(old, j);
                (1..=WINDOW.min(n.saturating_sub(i + ANCHOR))).find(|&d| word(new, i + d) == a)
            })
            .flatten();
        if let Some(d) = ins {
            i += d;
            continue;
        }
        let del = (i + ANCHOR <= n)
            .then(|| {
                let a = word(new, i);
                (1..=WINDOW.min(n.saturating_sub(j + ANCHOR))).find(|&d| word(old, j + d) == a)
            })
            .flatten();
        if let Some(d) = del {
            j += d;
            continue;
        }
        // 置き換わった 1 バイト
        i += 1;
        j += 1;
    }
    flush(out, lit, n);
    out.len() <= limit
}

/// delta_encode の手順を old に当てて、新しい中身を作る（形がおかしければ None）
fn delta_apply(old: &[u8], d: &[u8]) -> Option<Box<PageBuf>> {
    let mut b = Box::new([0u8; PAGE_SIZE]);
    let (mut p, mut at) = (0usize, 0usize);
    while p < d.len() {
        match d[p] {
            0 => {
                let src = get_u16(d.get(p + 1..p + 3)?, 0) as usize;
                let len = get_u16(d.get(p + 3..p + 5)?, 0) as usize;
                b.get_mut(at..at + len)?.copy_from_slice(old.get(src..src + len)?);
                at += len;
                p += 5;
            }
            1 => {
                let len = get_u16(d.get(p + 1..p + 3)?, 0) as usize;
                b.get_mut(at..at + len)?.copy_from_slice(d.get(p + 3..p + 3 + len)?);
                at += len;
                p += 3 + len;
            }
            _ => return None,
        }
    }
    (at == PAGE_SIZE).then_some(b)
}

/// 今の形（HAKOWAL3）の WAL：読める記録を前から順に（壊れた記録から先は捨てる）
fn parse_wal3(d: &[u8]) -> Vec<WalRecord<'_>> {
    let mut out: Vec<WalRecord<'_>> = Vec::new();
    let mut pos = 0;
    while d.len() >= pos + WAL3_HEAD && &d[pos..pos + 8] == WAL3_MAGIC {
        let seq = u64::from_le_bytes(d[pos + 8..pos + 16].try_into().unwrap());
        // 通し番号が続かなければ、使い回す前の古い記録（ここで終わり）
        if out.last().is_some_and(|(prev, _)| seq != prev + 1) {
            break;
        }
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
            2 => {
                let len = get_u16(b.get(p..p + 2)?, 0) as usize;
                out.push((id, Entry::Delta(b.get(p + 2..p + 2 + len)?)));
                p += 2 + len;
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

#[cfg(test)]
mod delta_tests {
    use super::*;

    fn rnd(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    /// 葉のようなページ（キーを詰めて並べ、後ろは 0）に、差し込み・取り除き・書き換えをして、
    /// 手順から元どおりに作れるか・小さく書けるかを確かめる
    #[test]
    fn delta_rebuilds_pages_after_inserts_and_deletes() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut small = 0;
        for round in 0..500 {
            let mut keys: Vec<Vec<u8>> = (0..120).map(|_| (0..(8 + rnd(&mut seed) % 20)).map(|_| rnd(&mut seed) as u8).collect()).collect();
            let build = |keys: &Vec<Vec<u8>>| {
                let mut b = vec![0u8; PAGE_SIZE];
                b[0] = 1;
                b[1..3].copy_from_slice(&(keys.len() as u16).to_le_bytes());
                let mut p = 7;
                for k in keys {
                    if p + 2 + k.len() > PAGE_SIZE {
                        break;
                    }
                    b[p..p + 2].copy_from_slice(&(k.len() as u16).to_le_bytes());
                    b[p + 2..p + 2 + k.len()].copy_from_slice(k);
                    p += 2 + k.len();
                }
                b
            };
            let old = build(&keys);
            for _ in 0..(1 + round % 6) {
                let at = (rnd(&mut seed) as usize) % (keys.len() + 1);
                match rnd(&mut seed) % 3 {
                    0 | 1 => keys.insert(at, (0..(10 + rnd(&mut seed) % 15)).map(|_| rnd(&mut seed) as u8).collect()),
                    _ if !keys.is_empty() => {
                        keys.remove(at.min(keys.len() - 1));
                    }
                    _ => {}
                }
            }
            let new = build(&keys);
            let mut d = Vec::new();
            if delta_encode(&old, &new, PAGE_SIZE, &mut d) {
                let got = delta_apply(&old, &d).expect("当てられる");
                assert_eq!(&got[..], &new[..], "{round} 回目");
                if d.len() < 400 {
                    small += 1;
                }
            }
            // まったく違う中身でも、作れるか諦めるかのどちらか（壊れた手順は出さない）
            let junk: Vec<u8> = (0..PAGE_SIZE).map(|_| rnd(&mut seed) as u8).collect();
            let mut d = Vec::new();
            if delta_encode(&old, &junk, PAGE_SIZE, &mut d) {
                assert_eq!(&delta_apply(&old, &d).unwrap()[..], &junk[..]);
            }
        }
        assert!(small > 400, "小さく書けたのは {small} 回");
    }
}
