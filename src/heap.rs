//! 行の格納：テーブルの行をページのつながり（ヒープ）に入れる。
//!
//! 行ページの形（スロット方式）：
//!   0..4  次のページ（0 = 最後）
//!   4..6  スロット数
//!   6..8  データ領域の先頭（ページの後ろから前へ詰めていく）
//!   8..   スロット（位置 2 バイト + 長さ 2 バイト）。位置 0 = 削除済み
use crate::catalog::TableMeta;
use crate::error::{exec_err, Result};
use crate::pager::{get_u16, get_u32, put_u16, put_u32, PageId, Pager, PAGE_SIZE};

const HDR: usize = 8;
const SLOT: usize = 4;
/// 1 行の最大バイト数（今は 1 行が 1 ページに収まる必要がある）
pub const MAX_ROW: usize = PAGE_SIZE - HDR - SLOT;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RowId {
    pub page: PageId,
    pub slot: u16,
}

fn init_page(b: &mut [u8]) {
    b.fill(0);
    put_u16(b, 6, PAGE_SIZE as u16);
}

fn slot(b: &[u8], i: usize) -> (usize, usize) {
    let o = HDR + i * SLOT;
    (get_u16(b, o) as usize, get_u16(b, o + 2) as usize)
}

fn set_slot(b: &mut [u8], i: usize, off: usize, len: usize) {
    let o = HDR + i * SLOT;
    put_u16(b, o, off as u16);
    put_u16(b, o + 2, len as u16);
}

/// 削除で空いた隙間を詰める
fn compact(b: &mut [u8]) {
    let n = get_u16(b, 4) as usize;
    let mut live: Vec<(usize, Vec<u8>)> = Vec::new();
    for i in 0..n {
        let (off, len) = slot(b, i);
        if off != 0 {
            live.push((i, b[off..off + len].to_vec()));
        }
    }
    let mut end = PAGE_SIZE;
    for (i, data) in live {
        end -= data.len();
        b[end..end + data.len()].copy_from_slice(&data);
        set_slot(b, i, end, data.len());
    }
    put_u16(b, 6, end as u16);
}

/// ページに行を入れる。入らなければ None。
fn insert_into_page(b: &mut [u8], data: &[u8]) -> Option<u16> {
    let n = get_u16(b, 4) as usize;
    let reuse = (0..n).find(|&i| slot(b, i).0 == 0);
    let need = data.len() + if reuse.is_some() { 0 } else { SLOT };
    let slots_end = HDR + n * SLOT;
    let mut free_end = get_u16(b, 6) as usize;
    if free_end - slots_end < need {
        let live: usize = (0..n).map(|i| slot(b, i)).filter(|s| s.0 != 0).map(|s| s.1).sum();
        if PAGE_SIZE - slots_end - live < need {
            return None;
        }
        compact(b);
        free_end = get_u16(b, 6) as usize;
    }
    let off = free_end - data.len();
    b[off..off + data.len()].copy_from_slice(data);
    put_u16(b, 6, off as u16);
    let idx = match reuse {
        Some(i) => i,
        None => {
            put_u16(b, 4, (n + 1) as u16);
            n
        }
    };
    set_slot(b, idx, off, data.len());
    Some(idx as u16)
}

/// テーブルに 1 行足す
pub fn insert(pager: &mut Pager, t: &mut TableMeta, data: &[u8]) -> Result<RowId> {
    if data.len() > MAX_ROW {
        return exec_err(format!(
            "1 行が大きすぎます（{} バイト。今は {} バイトまで）",
            data.len(),
            MAX_ROW
        ));
    }
    if t.last_page != 0
        && let Some(s) = insert_into_page(pager.page_mut(t.last_page)?, data)
    {
        return Ok(RowId {
            page: t.last_page,
            slot: s,
        });
    }
    let np = pager.allocate()?;
    let s = {
        let b = pager.page_mut(np)?;
        init_page(b);
        insert_into_page(b, data).expect("空のページに入らない")
    };
    if t.last_page != 0 {
        put_u32(pager.page_mut(t.last_page)?, 0, np);
    } else {
        t.first_page = np;
    }
    t.last_page = np;
    Ok(RowId { page: np, slot: s })
}

/// 行を消す
pub fn delete(pager: &mut Pager, rid: RowId) -> Result<()> {
    let b = pager.page_mut(rid.page)?;
    set_slot(b, rid.slot as usize, 0, 0);
    Ok(())
}

/// テーブルの全行を読む
pub fn scan(pager: &mut Pager, first: PageId) -> Result<Vec<(RowId, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut pid = first;
    while pid != 0 {
        let b = pager.page(pid)?;
        let n = get_u16(b, 4) as usize;
        for i in 0..n {
            let (off, len) = slot(b, i);
            if off != 0 {
                out.push((
                    RowId {
                        page: pid,
                        slot: i as u16,
                    },
                    b[off..off + len].to_vec(),
                ));
            }
        }
        pid = get_u32(b, 0);
    }
    Ok(out)
}

/// テーブルのページをすべて空きに戻す
pub fn free_chain(pager: &mut Pager, first: PageId) -> Result<()> {
    let mut pid = first;
    while pid != 0 {
        let next = get_u32(pager.page(pid)?, 0);
        pager.free(pid)?;
        pid = next;
    }
    Ok(())
}

/// 1 行を読む（消えていれば None）
pub fn get(pager: &mut Pager, rid: RowId) -> Result<Option<Vec<u8>>> {
    let b = pager.page(rid.page)?;
    if rid.slot as usize >= get_u16(b, 4) as usize {
        return Ok(None);
    }
    let (off, len) = slot(b, rid.slot as usize);
    Ok(if off == 0 { None } else { Some(b[off..off + len].to_vec()) })
}

/// 行の一部をその場で書き換える（長さは変えない）
pub fn write_at(pager: &mut Pager, rid: RowId, pos: usize, bytes: &[u8]) -> Result<()> {
    let b = pager.page_mut(rid.page)?;
    let (off, len) = slot(b, rid.slot as usize);
    if off == 0 || pos + bytes.len() > len {
        return Err(crate::error::DbError::Corrupt("書き換える行がありません".into()));
    }
    b[off + pos..off + pos + bytes.len()].copy_from_slice(bytes);
    Ok(())
}
