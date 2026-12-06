//! ページ管理：データファイルを 4KB のページに区切って読み書きする。
//!
//! ページ 0 はヘッダー：
//!   0..8   目印 "HAKODB\0\x01"
//!   8..12  ページ数
//!   12..16 テーブル定義（カタログ）の先頭ページ（0 = まだ無い）
//!   16..20 空きページのつながりの先頭（0 = 無い）
use crate::error::{DbError, Result};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

pub const PAGE_SIZE: usize = 4096;
pub type PageId = u32;
pub type PageBuf = [u8; PAGE_SIZE];

const MAGIC: &[u8; 8] = b"HAKODB\x00\x01";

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

pub struct Pager {
    file: File,
    cache: HashMap<PageId, Box<PageBuf>>,
    dirty: HashSet<PageId>,
    page_count: u32,
    catalog_page: PageId,
    free_head: PageId,
    header_dirty: bool,
}

impl Pager {
    pub fn open(path: impl AsRef<Path>) -> Result<Pager> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let len = file.metadata()?.len();
        let mut p = Pager {
            file,
            cache: HashMap::new(),
            dirty: HashSet::new(),
            page_count: 1,
            catalog_page: 0,
            free_head: 0,
            header_dirty: false,
        };
        if len == 0 {
            p.header_dirty = true;
            p.flush()?;
        } else {
            if len % PAGE_SIZE as u64 != 0 {
                return Err(DbError::Corrupt("ファイルの大きさがページの倍数ではありません".into()));
            }
            p.read_header()?;
            if (p.page_count as u64) * PAGE_SIZE as u64 > len {
                return Err(DbError::Corrupt("ページ数がファイルの大きさと合いません".into()));
            }
        }
        Ok(p)
    }

    fn read_header(&mut self) -> Result<()> {
        let mut b = [0u8; PAGE_SIZE];
        self.file.seek(SeekFrom::Start(0))?;
        self.file.read_exact(&mut b)?;
        if &b[0..8] != MAGIC {
            return Err(DbError::Corrupt("hakodb のデータファイルではありません".into()));
        }
        self.page_count = get_u32(&b, 8);
        self.catalog_page = get_u32(&b, 12);
        self.free_head = get_u32(&b, 16);
        self.header_dirty = false;
        Ok(())
    }

    pub fn catalog_page(&self) -> PageId {
        self.catalog_page
    }

    pub fn set_catalog_page(&mut self, id: PageId) {
        self.catalog_page = id;
        self.header_dirty = true;
    }

    pub fn page_count(&self) -> u32 {
        self.page_count
    }

    fn load(&mut self, id: PageId) -> Result<()> {
        if id == 0 || id >= self.page_count {
            return Err(DbError::Corrupt(format!("ページ番号 {id} は範囲外です")));
        }
        if !self.cache.contains_key(&id) {
            let mut b = Box::new([0u8; PAGE_SIZE]);
            self.file.seek(SeekFrom::Start(id as u64 * PAGE_SIZE as u64))?;
            self.file.read_exact(&mut b[..])?;
            self.cache.insert(id, b);
        }
        Ok(())
    }

    /// 読むだけ
    pub fn page(&mut self, id: PageId) -> Result<&PageBuf> {
        self.load(id)?;
        Ok(self.cache.get(&id).unwrap())
    }

    /// 書き換える（あとで flush するとファイルに書かれる）
    pub fn page_mut(&mut self, id: PageId) -> Result<&mut PageBuf> {
        self.load(id)?;
        self.dirty.insert(id);
        Ok(self.cache.get_mut(&id).unwrap())
    }

    /// 新しいページを 1 枚もらう（中身は 0）
    pub fn allocate(&mut self) -> Result<PageId> {
        if self.free_head != 0 {
            let id = self.free_head;
            let next = get_u32(self.page(id)?, 0);
            self.free_head = next;
            self.header_dirty = true;
            self.page_mut(id)?.fill(0);
            return Ok(id);
        }
        let id = self.page_count;
        self.page_count += 1;
        self.header_dirty = true;
        self.cache.insert(id, Box::new([0u8; PAGE_SIZE]));
        self.dirty.insert(id);
        Ok(id)
    }

    /// 使わなくなったページを空きに戻す
    pub fn free(&mut self, id: PageId) -> Result<()> {
        let head = self.free_head;
        let b = self.page_mut(id)?;
        b.fill(0);
        put_u32(b, 0, head);
        self.free_head = id;
        self.header_dirty = true;
        Ok(())
    }

    /// 変更をファイルに書いて、ディスクまで確実に届ける
    pub fn flush(&mut self) -> Result<()> {
        if self.dirty.is_empty() && !self.header_dirty {
            return Ok(());
        }
        let mut ids: Vec<PageId> = self.dirty.drain().collect();
        ids.sort_unstable();
        for id in ids {
            let b = self.cache.get(&id).unwrap();
            self.file.seek(SeekFrom::Start(id as u64 * PAGE_SIZE as u64))?;
            self.file.write_all(&b[..])?;
        }
        if self.header_dirty {
            let mut h = [0u8; PAGE_SIZE];
            h[0..8].copy_from_slice(MAGIC);
            put_u32(&mut h, 8, self.page_count);
            put_u32(&mut h, 12, self.catalog_page);
            put_u32(&mut h, 16, self.free_head);
            self.file.seek(SeekFrom::Start(0))?;
            self.file.write_all(&h)?;
            self.header_dirty = false;
        }
        self.file.sync_all()?;
        Ok(())
    }

    /// まだ flush していない変更を捨てて、ファイルの状態に戻す
    pub fn rollback(&mut self) -> Result<()> {
        for id in self.dirty.drain() {
            self.cache.remove(&id);
        }
        self.read_header()
    }
}
