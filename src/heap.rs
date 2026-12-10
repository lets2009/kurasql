//! 行の格納：テーブルの行をページのつながり（ヒープ）に入れる。
//!
//! 行ページの形（スロット方式）：
//!   0..4  次のページ（0 = 最後）
//!   4..6  スロット数
//!   6..8  データ領域の先頭（ページの後ろから前へ詰めていく）
//!   8..   スロット（位置 2 バイト + 長さ 2 バイト）。位置 0 = 削除済み
//!
//! 大きな行（INLINE_MAX を超える）は、先頭 INLINE_KEEP バイトだけをページに残し、残りを
//! 「あふれページ」のつながりに置く。スロットの長さの最上位ビットが、あふれありの印。
//!   ページに残す形：[先頭 INLINE_KEEP バイト][あふれの最初のページ 4][全体の長さ 8]
//!   あふれページの形：0..4 次のページ（0 = 最後）、4..6 このページのデータの長さ、6.. データ
//! 先頭（版の有効・終わりの時刻）は write_at でその場で書き換えるので、いつもページに残す。
use crate::catalog::TableMeta;
use crate::error::{exec_err, DbError, Result};
use crate::pager::{get_u16, get_u32, put_u16, put_u32, PageId, Pager, PAGE_SIZE};

const HDR: usize = 8;
const SLOT: usize = 4;
/// これを超える行は、あふれページに置く（1 ページに 2 行は入るように）
const INLINE_MAX: usize = 2000;
/// あふれのある行で、ページに残す先頭のバイト数（版の有効・終わりの時刻）
const INLINE_KEEP: usize = 16;
/// ページに残す形の長さ
const STUB_LEN: usize = INLINE_KEEP + 4 + 8;
/// あふれありの印（スロットの長さの最上位ビット）
const BIG: usize = 0x8000;
/// あふれページ 1 枚に入るデータ
const OVF_DATA: usize = PAGE_SIZE - 6;
/// 1 行の最大バイト数（MySQL の max_allowed_packet の既定と同じ 64MB）
pub const MAX_ROW: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RowId {
    pub page: PageId,
    pub slot: u16,
}

fn init_page(b: &mut [u8]) {
    b.fill(0);
    put_u16(b, 6, PAGE_SIZE as u16);
}

/// (位置, ページの中の長さ, あふれありか)
fn slot_raw(b: &[u8], i: usize) -> (usize, usize, bool) {
    let o = HDR + i * SLOT;
    let len = get_u16(b, o + 2) as usize;
    (get_u16(b, o) as usize, len & !BIG, len & BIG != 0)
}

fn slot(b: &[u8], i: usize) -> (usize, usize) {
    let (off, len, _) = slot_raw(b, i);
    (off, len)
}

fn set_slot(b: &mut [u8], i: usize, off: usize, len: usize) {
    let o = HDR + i * SLOT;
    put_u16(b, o, off as u16);
    put_u16(b, o + 2, len as u16);
}

/// 削除で空いた隙間を詰める
fn compact(b: &mut [u8]) {
    let n = get_u16(b, 4) as usize;
    let mut live: Vec<(usize, Vec<u8>, bool)> = Vec::new();
    for i in 0..n {
        let (off, len, big) = slot_raw(b, i);
        if off != 0 {
            live.push((i, b[off..off + len].to_vec(), big));
        }
    }
    let mut end = PAGE_SIZE;
    for (i, data, big) in live {
        end -= data.len();
        b[end..end + data.len()].copy_from_slice(&data);
        set_slot(b, i, end, data.len() | if big { BIG } else { 0 });
    }
    put_u16(b, 6, end as u16);
}

/// ページに行を入れる。入らなければ None。
fn insert_into_page(b: &mut [u8], data: &[u8], big: bool) -> Option<u16> {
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
    set_slot(b, idx, off, data.len() | if big { BIG } else { 0 });
    Some(idx as u16)
}

/// テーブルに 1 行足す
pub fn insert(pager: &mut Pager, t: &mut TableMeta, data: &[u8]) -> Result<RowId> {
    if data.len() > MAX_ROW {
        return exec_err(format!(
            "1 行が大きすぎます（{} バイト。{} バイトまで）",
            data.len(),
            MAX_ROW
        ));
    }
    // 大きな行は、先頭だけをページに残して、残りをあふれページへ
    let big = data.len() > INLINE_MAX;
    let stub;
    let data: &[u8] = if big {
        // あふれページは本体のページと分けて、表ごとにまとめる（全件を読むときに本体のページが続くように）
        let owner = (t.first_page != 0).then_some(t.first_page | crate::pager::OVERFLOW_OWNER);
        let first = write_overflow(pager, &data[INLINE_KEEP..], owner)?;
        let mut s = Vec::with_capacity(STUB_LEN);
        s.extend_from_slice(&data[..INLINE_KEEP]);
        s.extend_from_slice(&first.to_le_bytes());
        s.extend_from_slice(&(data.len() as u64).to_le_bytes());
        stub = s;
        &stub
    } else {
        data
    };
    if t.last_page != 0
        && let Some(s) = insert_into_page(pager.page_mut(t.last_page)?, data, big)
    {
        return Ok(RowId {
            page: t.last_page,
            slot: s,
        });
    }
    // 空きのできたページ（差分にした古い版・消した行の跡）に入れる。入らなければ候補から外す
    while let Some(&p) = t.space.last() {
        if let Some(s) = insert_into_page(pager.page_mut(p)?, data, big) {
            if page_free(pager.page(p)?) < SPACE_MIN {
                t.space.pop();
            }
            return Ok(RowId { page: p, slot: s });
        }
        t.space.pop();
    }
    // 表の本体のページは、表ごとのまとまりから取る（最初のページが表の目印）
    let np = pager.allocate_in((t.first_page != 0).then_some(t.first_page))?;
    let s = {
        let b = pager.page_mut(np)?;
        init_page(b);
        insert_into_page(b, data, big).expect("空のページに入らない")
    };
    if t.last_page != 0 {
        put_u32(pager.page_mut(t.last_page)?, 0, np);
    } else {
        t.first_page = np;
    }
    t.last_page = np;
    Ok(RowId { page: np, slot: s })
}

/// これ以上の空きができたページを、行を入れる候補に覚える
const SPACE_MIN: usize = 512;
/// 候補の数の上限（多すぎる分は覚えない。OPTIMIZE で詰められる）
const SPACE_KEEP: usize = 4096;

/// ページの空き（詰め直せば使えるバイト数）
fn page_free(b: &[u8]) -> usize {
    let n = get_u16(b, 4) as usize;
    let live: usize = (0..n).map(|i| slot(b, i)).filter(|s| s.0 != 0).map(|s| s.1).sum();
    PAGE_SIZE.saturating_sub(HDR + n * SLOT + live)
}

/// 行を消した・縮めたページに空きができていれば、行を入れる候補に覚える
pub fn note_space(pager: &mut Pager, t: &mut TableMeta, page: PageId) -> Result<()> {
    if page == t.last_page || t.space.len() >= SPACE_KEEP || t.space.contains(&page) {
        return Ok(());
    }
    if page_free(pager.page(page)?) >= SPACE_MIN {
        t.space.push(page);
    }
    Ok(())
}

/// 空になったページ pid を、前のページ prev の次から外して空きページに戻す（行が残っていれば何もしない）。
/// 外したら true
pub fn unlink_if_empty(pager: &mut Pager, prev: PageId, pid: PageId) -> Result<bool> {
    let (next, rows) = page_rows(pager, pid)?;
    if !rows.is_empty() {
        return Ok(false);
    }
    put_u32(pager.page_mut(prev)?, 0, next);
    pager.free(pid)?;
    Ok(true)
}

/// 表の履歴の置き場に 1 つの版を足す（本体と同じ入れ方を、履歴のページのつながりで）
pub fn insert_hist(pager: &mut Pager, t: &mut TableMeta, data: &[u8]) -> Result<RowId> {
    std::mem::swap(&mut t.first_page, &mut t.hist_first);
    std::mem::swap(&mut t.last_page, &mut t.hist_last);
    std::mem::swap(&mut t.space, &mut t.hist_space);
    let r = insert(pager, t, data);
    std::mem::swap(&mut t.first_page, &mut t.hist_first);
    std::mem::swap(&mut t.last_page, &mut t.hist_last);
    std::mem::swap(&mut t.space, &mut t.hist_space);
    r
}

/// 履歴の置き場の、行を消したページを候補に覚える
pub fn note_hist_space(pager: &mut Pager, t: &mut TableMeta, page: PageId) -> Result<()> {
    std::mem::swap(&mut t.last_page, &mut t.hist_last);
    std::mem::swap(&mut t.space, &mut t.hist_space);
    let r = note_space(pager, t, page);
    std::mem::swap(&mut t.last_page, &mut t.hist_last);
    std::mem::swap(&mut t.space, &mut t.hist_space);
    r
}

/// あふれページのつながりにデータを書き、最初のページを返す
fn write_overflow(pager: &mut Pager, data: &[u8], owner: Option<PageId>) -> Result<PageId> {
    let chunks: Vec<&[u8]> = data.chunks(OVF_DATA).collect();
    let mut ids = Vec::with_capacity(chunks.len());
    for _ in &chunks {
        ids.push(match owner {
            Some(o) => pager.allocate_in(Some(o))?,
            None => pager.allocate()?,
        });
    }
    for (k, c) in chunks.iter().enumerate() {
        let next = ids.get(k + 1).copied().unwrap_or(0);
        let b = pager.page_mut(ids[k])?;
        b.fill(0);
        put_u32(b, 0, next);
        put_u16(b, 4, c.len() as u16);
        b[6..6 + c.len()].copy_from_slice(c);
    }
    Ok(ids.first().copied().unwrap_or(0))
}

/// あふれページのつながりを読む
fn read_overflow(pager: &mut Pager, first: PageId, len: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    let mut pid = first;
    while pid != 0 && out.len() < len {
        let b = pager.page(pid)?;
        let n = (get_u16(b, 4) as usize).min(OVF_DATA);
        out.extend_from_slice(&b[6..6 + n]);
        pid = get_u32(b, 0);
    }
    if out.len() != len {
        return Err(DbError::Corrupt("あふれページの長さが合いません".into()));
    }
    Ok(out)
}

fn free_overflow(pager: &mut Pager, first: PageId) -> Result<()> {
    let mut pid = first;
    while pid != 0 {
        let next = get_u32(pager.page(pid)?, 0);
        pager.free(pid)?;
        pid = next;
    }
    Ok(())
}

/// ページに残した形から、あふれの最初のページと全体の長さを取り出す
fn stub_info(stub: &[u8]) -> (PageId, usize) {
    let first = get_u32(stub, INLINE_KEEP);
    let mut n = [0u8; 8];
    n.copy_from_slice(&stub[INLINE_KEEP + 4..INLINE_KEEP + 12]);
    (first, u64::from_le_bytes(n) as usize)
}

/// ページに残した形から、行の全体を戻す
fn whole(pager: &mut Pager, stub: Vec<u8>, big: bool) -> Result<Vec<u8>> {
    if !big {
        return Ok(stub);
    }
    let (first, total) = stub_info(&stub);
    let mut v = Vec::with_capacity(total);
    v.extend_from_slice(&stub[..INLINE_KEEP]);
    v.extend(read_overflow(pager, first, total - INLINE_KEEP)?);
    Ok(v)
}

/// ページの中の、あふれのある行のあふれの最初のページ
fn overflow_firsts(b: &[u8]) -> Vec<PageId> {
    let n = get_u16(b, 4) as usize;
    (0..n)
        .map(|i| slot_raw(b, i))
        .filter(|(off, _, big)| *off != 0 && *big)
        .map(|(off, len, _)| stub_info(&b[off..off + len]).0)
        .collect()
}

/// 行を消す
pub fn delete(pager: &mut Pager, rid: RowId) -> Result<()> {
    let b = pager.page(rid.page)?;
    if (rid.slot as usize) < get_u16(b, 4) as usize {
        let (off, len, big) = slot_raw(b, rid.slot as usize);
        if off != 0 && big {
            let (first, _) = stub_info(&b[off..off + len]);
            free_overflow(pager, first)?;
        }
    }
    let b = pager.page_mut(rid.page)?;
    set_slot(b, rid.slot as usize, 0, 0);
    Ok(())
}

/// テーブルの全行を 1 行ずつ f に渡す（行ごとのコピーをしない。ページを 1 枚ずつ写して読む）
pub fn scan_each(pager: &mut Pager, first: PageId, f: &mut dyn FnMut(RowId, &[u8]) -> Result<()>) -> Result<()> {
    // 本体のページは表ごとのまとまりに続いて並ぶ。まとまりに飛ぶたびに、そのまとまりの分だけ先読みを頼む
    // （順に読むときの先読みは止める。ほかの表・索引のまとまりまで読んでしまうので）
    if first != 0 {
        pager.prefetch_span(first, crate::pager::EXT_MAX);
    }
    let r = scan_pages(pager, first, f);
    pager.prefetch_runs(&[], false);
    r
}

fn scan_pages(pager: &mut Pager, first: PageId, f: &mut dyn FnMut(RowId, &[u8]) -> Result<()>) -> Result<()> {
    let mut page = Box::new([0u8; PAGE_SIZE]);
    let mut pid = first;
    // 先読みを頼んだ範囲の終わり。表のまとまりはファイルの前から後ろへ並ぶ（間にほかの表・索引のまとまりを挟む）ので、
    // 飛ぶのを待たずに、いつも 1〜2 まとまり先まで頼んでおく（飛んだ先がその中なら待たずに済む）
    const EXT: PageId = crate::pager::EXT_MAX;
    let mut asked = first.saturating_add(EXT);
    while pid != 0 {
        if pid < asked.saturating_sub(2 * EXT) || pid >= asked {
            // 遠くへ飛んだ：そこから頼み直す
            pager.prefetch_span(pid, 2 * EXT);
            asked = pid.saturating_add(2 * EXT);
        } else if pid + EXT >= asked {
            pager.prefetch_span(asked, EXT);
            asked = asked.saturating_add(EXT);
        }
        page.copy_from_slice(&pager.page(pid)?[..]);
        let b = &page[..];
        let n = get_u16(b, 4) as usize;
        let next = get_u32(b, 0);
        for i in 0..n {
            let (off, len, big) = slot_raw(b, i);
            if off == 0 {
                continue;
            }
            let rid = RowId { page: pid, slot: i as u16 };
            if big {
                let v = whole(pager, b[off..off + len].to_vec(), true)?;
                f(rid, &v)?;
            } else {
                f(rid, &b[off..off + len])?;
            }
        }
        pid = next;
    }
    Ok(())
}

/// テーブルの全行を読む
pub fn scan(pager: &mut Pager, first: PageId) -> Result<Vec<(RowId, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut pid = first;
    while pid != 0 {
        let b = pager.page(pid)?;
        let n = get_u16(b, 4) as usize;
        let next = get_u32(b, 0);
        let mut rows: Vec<(u16, Vec<u8>, bool)> = Vec::new();
        for i in 0..n {
            let (off, len, big) = slot_raw(b, i);
            if off != 0 {
                rows.push((i as u16, b[off..off + len].to_vec(), big));
            }
        }
        for (i, stub, big) in rows {
            out.push((RowId { page: pid, slot: i }, whole(pager, stub, big)?));
        }
        pid = next;
    }
    Ok(out)
}

/// ページの次のページと、使っている行の位置
pub fn page_rows(pager: &mut Pager, pid: PageId) -> Result<(PageId, Vec<RowId>)> {
    let b = pager.page(pid)?;
    let next = get_u32(b, 0);
    let n = get_u16(b, 4) as usize;
    let rows = (0..n).filter(|&i| slot_raw(b, i).0 != 0).map(|i| RowId { page: pid, slot: i as u16 }).collect();
    Ok((next, rows))
}

/// テーブルのページをすべて空きに戻す（あふれページも）
pub fn free_chain(pager: &mut Pager, first: PageId) -> Result<()> {
    let mut pid = first;
    while pid != 0 {
        let b = pager.page(pid)?;
        let next = get_u32(b, 0);
        for f in overflow_firsts(b) {
            free_overflow(pager, f)?;
        }
        pager.free(pid)?;
        pid = next;
    }
    Ok(())
}

/// replace で書き換えられるか（書き換えはしない）。(できるか, 長くなるか)
pub fn can_replace(pager: &mut Pager, rid: RowId, new_len: usize) -> Result<(bool, bool)> {
    if new_len > INLINE_MAX {
        return Ok((false, false));
    }
    let b = pager.page(rid.page)?;
    let n = get_u16(b, 4) as usize;
    let i = rid.slot as usize;
    if i >= n {
        return Ok((false, false));
    }
    let (off, len, big) = slot_raw(b, i);
    if off == 0 || big {
        return Ok((false, false));
    }
    if new_len <= len {
        return Ok((true, false));
    }
    let free_end = get_u16(b, 6) as usize;
    Ok((free_end - (HDR + n * SLOT) >= new_len, true))
}

/// 行の中身を、同じ位置のまま書き換える（長さが変わってもよい）。
/// 長くなるときは、ページの空きにそのまま置けるときだけ（詰め直すと WAL の差分が大きくなるので、しない）。
/// 置けない・大きな行（あふれページを使う）なら何もせず false
pub fn replace(pager: &mut Pager, rid: RowId, data: &[u8]) -> Result<bool> {
    if data.len() > INLINE_MAX {
        return Ok(false);
    }
    {
        let b = pager.page(rid.page)?;
        let n = get_u16(b, 4) as usize;
        let i = rid.slot as usize;
        if i >= n {
            return Ok(false);
        }
        let (off, len, big) = slot_raw(b, i);
        if off == 0 || big {
            return Ok(false);
        }
        if data.len() > len {
            let slots_end = HDR + n * SLOT;
            let free_end = get_u16(b, 6) as usize;
            if free_end - slots_end < data.len() {
                return Ok(false);
            }
        }
    }
    let b = pager.page_mut(rid.page)?;
    let i = rid.slot as usize;
    let n = get_u16(b, 4) as usize;
    let (off, len, _) = slot_raw(b, i);
    if data.len() <= len {
        b[off..off + data.len()].copy_from_slice(data);
        set_slot(b, i, off, data.len());
        return Ok(true);
    }
    let _ = n;
    let at = get_u16(b, 6) as usize - data.len();
    b[at..at + data.len()].copy_from_slice(data);
    put_u16(b, 6, at as u16);
    set_slot(b, i, at, data.len());
    Ok(true)
}

/// 1 行を読む（消えていれば None）
pub fn get(pager: &mut Pager, rid: RowId) -> Result<Option<Vec<u8>>> {
    let b = pager.page(rid.page)?;
    if rid.slot as usize >= get_u16(b, 4) as usize {
        return Ok(None);
    }
    let (off, len, big) = slot_raw(b, rid.slot as usize);
    if off == 0 {
        return Ok(None);
    }
    let stub = b[off..off + len].to_vec();
    Ok(Some(whole(pager, stub, big)?))
}

/// 行の一部をその場で書き換える（長さは変えない）。
/// あふれのある行は、ページに残した先頭 INLINE_KEEP バイトだけを書き換えられる
pub fn write_at(pager: &mut Pager, rid: RowId, pos: usize, bytes: &[u8]) -> Result<()> {
    let b = pager.page_mut(rid.page)?;
    let (off, len, big) = slot_raw(b, rid.slot as usize);
    let len = if big { INLINE_KEEP } else { len };
    if off == 0 || pos + bytes.len() > len {
        return Err(DbError::Corrupt("書き換える行がありません".into()));
    }
    b[off + pos..off + pos + bytes.len()].copy_from_slice(bytes);
    Ok(())
}

/// 行のページのつながりのページ数（information_schema.TABLES の DATA_LENGTH 用。あふれページは数えない）
pub fn page_count(pager: &mut Pager, first: PageId) -> Result<i64> {
    let mut n = 0;
    let mut pid = first;
    while pid != 0 {
        n += 1;
        pid = get_u32(pager.page(pid)?, 0);
    }
    Ok(n)
}
