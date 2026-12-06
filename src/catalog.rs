//! カタログ：テーブルと列の定義。データファイルの中にページのつながりとして保存する。
//!
//! カタログページの形：0..4 次のページ / 4..8 このページのデータ長 / 8.. データ
use crate::error::{DbError, Result};
use crate::pager::{get_u32, put_u32, PageId, Pager, PAGE_SIZE};
use crate::value::{DataType, TypeInfo};

const CAP: usize = PAGE_SIZE - 8;

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub ty: DataType,
    pub primary_key: bool,
    pub not_null: bool,
    pub info: TypeInfo,
}

#[derive(Debug, Clone)]
pub struct IndexMeta {
    pub name: String,
    /// 列の位置
    pub column: usize,
    pub unique: bool,
    /// B+木の根のページ
    pub root: PageId,
}

/// 主キーに自動で作るインデックスの名前
pub const PRIMARY: &str = "PRIMARY";

#[derive(Debug, Clone)]
pub struct TableMeta {
    pub name: String,
    pub columns: Vec<Column>,
    pub first_page: PageId,
    pub last_page: PageId,
    pub indexes: Vec<IndexMeta>,
}

impl TableMeta {
    pub fn col_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn index_pos(&self, name: &str) -> Option<usize> {
        self.indexes
            .iter()
            .position(|i| i.name.eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub tables: Vec<TableMeta>,
}

impl Catalog {
    pub fn find(&self, name: &str) -> Option<usize> {
        self.tables
            .iter()
            .position(|t| t.name.eq_ignore_ascii_case(name))
    }

    pub fn load(pager: &mut Pager) -> Result<Catalog> {
        let mut bytes = Vec::new();
        let mut pid = pager.catalog_page();
        while pid != 0 {
            let b = pager.page(pid)?;
            let len = get_u32(b, 4) as usize;
            if len > CAP {
                return Err(DbError::Corrupt("カタログページの長さが不正です".into()));
            }
            bytes.extend_from_slice(&b[8..8 + len]);
            pid = get_u32(b, 0);
        }
        if bytes.is_empty() {
            return Ok(Catalog::default());
        }
        Self::decode(&bytes)
    }

    pub fn save(&self, pager: &mut Pager) -> Result<()> {
        let bytes = self.encode();
        let mut pid = pager.catalog_page();
        let mut prev: PageId = 0;
        for chunk in bytes.chunks(CAP) {
            // 前回のページがあれば使い回す
            let cur = if pid != 0 {
                let c = pid;
                pid = get_u32(pager.page(c)?, 0);
                c
            } else {
                pager.allocate()?
            };
            if prev == 0 {
                if pager.catalog_page() != cur {
                    pager.set_catalog_page(cur);
                }
            } else {
                put_u32(pager.page_mut(prev)?, 0, cur);
            }
            let b = pager.page_mut(cur)?;
            put_u32(b, 0, 0);
            put_u32(b, 4, chunk.len() as u32);
            b[8..8 + chunk.len()].copy_from_slice(chunk);
            prev = cur;
        }
        // 余ったページは空きに戻す
        while pid != 0 {
            let next = get_u32(pager.page(pid)?, 0);
            pager.free(pid)?;
            pid = next;
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        put_str(&mut out, "hakodb-catalog-v3");
        out.extend_from_slice(&(self.tables.len() as u32).to_le_bytes());
        for t in &self.tables {
            put_str(&mut out, &t.name);
            out.extend_from_slice(&t.first_page.to_le_bytes());
            out.extend_from_slice(&t.last_page.to_le_bytes());
            out.extend_from_slice(&(t.columns.len() as u32).to_le_bytes());
            for c in &t.columns {
                put_str(&mut out, &c.name);
                out.push(c.ty.to_u8());
                out.push((c.primary_key as u8) | ((c.not_null as u8) << 1));
                let i = &c.info;
                put_str(&mut out, &i.display);
                out.extend_from_slice(&i.len.unwrap_or(u32::MAX).to_le_bytes());
                out.extend_from_slice(&[i.prec, i.scale, i.fsp, i.int_bits, i.unsigned as u8]);
                out.extend_from_slice(&(i.enums.len() as u32).to_le_bytes());
                for e in &i.enums {
                    put_str(&mut out, e);
                }
            }
            out.extend_from_slice(&(t.indexes.len() as u32).to_le_bytes());
            for ix in &t.indexes {
                put_str(&mut out, &ix.name);
                out.extend_from_slice(&(ix.column as u32).to_le_bytes());
                out.push(ix.unique as u8);
                out.extend_from_slice(&ix.root.to_le_bytes());
            }
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<Catalog> {
        let mut r = Reader { b: bytes, p: 0 };
        if r.str()? != "hakodb-catalog-v3" {
            return Err(DbError::Corrupt("古い形式の hakodb ファイルです（作り直してください）".into()));
        }
        let nt = r.u32()?;
        let mut tables = Vec::new();
        for _ in 0..nt {
            let name = r.str()?;
            let first_page = r.u32()?;
            let last_page = r.u32()?;
            let nc = r.u32()?;
            let mut columns = Vec::new();
            for _ in 0..nc {
                let cname = r.str()?;
                let ty = DataType::from_u8(r.u8()?)
                    .ok_or_else(|| DbError::Corrupt("列の型が不明です".into()))?;
                let flags = r.u8()?;
                let display = r.str()?;
                let len = r.u32()?;
                let (prec, scale, fsp, int_bits, unsigned) = (r.u8()?, r.u8()?, r.u8()?, r.u8()?, r.u8()? != 0);
                let ne = r.u32()?;
                let mut enums = Vec::new();
                for _ in 0..ne {
                    enums.push(r.str()?);
                }
                columns.push(Column {
                    name: cname,
                    ty,
                    primary_key: flags & 1 != 0,
                    not_null: flags & 2 != 0,
                    info: TypeInfo {
                        len: (len != u32::MAX).then_some(len),
                        prec,
                        scale,
                        fsp,
                        int_bits,
                        unsigned,
                        enums,
                        display,
                    },
                });
            }
            let ni = r.u32()?;
            let mut indexes = Vec::new();
            for _ in 0..ni {
                let iname = r.str()?;
                let column = r.u32()? as usize;
                if column >= columns.len() {
                    return Err(DbError::Corrupt("インデックスの列が不正です".into()));
                }
                let unique = r.u8()? != 0;
                let root = r.u32()?;
                indexes.push(IndexMeta {
                    name: iname,
                    column,
                    unique,
                    root,
                });
            }
            tables.push(TableMeta {
                name,
                columns,
                first_page,
                last_page,
                indexes,
            });
        }
        Ok(Catalog { tables })
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

struct Reader<'a> {
    b: &'a [u8],
    p: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let s = self
            .b
            .get(self.p..self.p + n)
            .ok_or_else(|| DbError::Corrupt("カタログが途中で切れています".into()))?;
        self.p += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn str(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec())
            .map_err(|_| DbError::Corrupt("カタログの文字が不正です".into()))
    }
}
